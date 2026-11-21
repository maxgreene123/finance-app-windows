//! Automatic categorization. Order, first match wins:
//! 1. user-set category (never changed)
//! 2. user rules, by priority
//! 3. detected transfers → Transfers
//! 4. built-in merchant rules (`defaults.rs`)
//! 5. uncategorized

mod defaults;

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;

use crate::db;
use crate::model::*;

pub use defaults::DEFAULT_RULES;

/// Uppercases and strips the noise banks add to descriptions: processor
/// prefixes, store numbers, card suffixes, trailing state codes.
pub fn normalize_merchant(raw: &str) -> String {
    static RE: OnceLock<[Regex; 6]> = OnceLock::new();
    let [auth_prefix, card_suffix, processor, star_ref, possessive, state] = RE.get_or_init(|| {
        [
            Regex::new(r"^(?:PURCHASE|RECURRING PAYMENT|PURCHASE RETURN)(?: AUTHORIZED)? ON \d{1,2}/\d{1,2} ").unwrap(),
            Regex::new(r"(?: [SP]\d{6,})?(?: CARD \d{4})$").unwrap(),
            Regex::new(r"^(?:SQ ?\*|TST ?\*|PAYPAL ?\*|PP ?\*|SP ?\*|DD ?\*|CKE ?\*|POS |DEBIT CARD PURCHASE )").unwrap(),
            Regex::new(r"\*[A-Z0-9]+").unwrap(),
            // "TRADER JOE S" (apostrophe stripped by the bank) → "TRADER JOES".
            Regex::new(r"([A-Z]) S\b").unwrap(),
            Regex::new(r" (?:AL|AK|AZ|AR|CA|CO|CT|DE|DC|FL|GA|HI|ID|IL|IN|IA|KS|KY|LA|ME|MD|MA|MI|MN|MS|MO|MT|NE|NV|NH|NJ|NM|NY|NC|ND|OH|OK|OR|PA|RI|SC|SD|TN|TX|UT|VT|VA|WA|WV|WI|WY)$").unwrap(),
        ]
    });
    let mut s = raw.to_uppercase().replace(['\'', '’'], "");
    s = auth_prefix.replace(&s, "").into_owned();
    s = card_suffix.replace(&s, "").into_owned();
    s = processor.replace(&s, "").into_owned();
    s = star_ref.replace_all(&s, " ").into_owned();
    // Keep letters, digits, and a few joiners; everything else is a separator.
    s = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "&.+/-".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect();
    // Drop tokens that are mostly digits (store numbers, reference ids, phone numbers).
    s = s
        .split_whitespace()
        .filter(|tok| tok.chars().filter(|c| c.is_ascii_digit()).count() < 3)
        .collect::<Vec<_>>()
        .join(" ");
    s = possessive.replace_all(&s, "${1}S").into_owned();
    s = state.replace(&s, "").into_owned();
    s.trim_matches(|c: char| c == '-' || c == '.' || c == '/' || c.is_whitespace())
        .to_string()
}

/// True if `needle` appears in `hay` on word boundaries.
pub fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_word = |c: char| c.is_ascii_alphanumeric();
    let mut start = 0;
    while let Some(pos) = hay[start..].find(needle) {
        let i = start + pos;
        let end = i + needle.len();
        let before_ok = hay[..i].chars().next_back().is_none_or(|c| !is_word(c));
        let after_ok = hay[end..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        start = i + needle.chars().next().map_or(1, |c| c.len_utf8());
    }
    false
}

/// Name shown in lists: the bank's payee name, else the cleaned description.
pub fn display_name(t: &Txn) -> String {
    if let Some(m) = t.merchant_name.as_deref().filter(|m| !m.trim().is_empty()) {
        return m.to_string();
    }
    let n = normalize_merchant(&t.name);
    if n.is_empty() { t.name.clone() } else { n }
}

/// The pattern a learned rule should use for a transaction: the clean payee
/// merchant name when present, else the normalized description.
pub fn learn_pattern(t: &Txn) -> String {
    match &t.merchant_name {
        Some(m) if !normalize_merchant(m).is_empty() => normalize_merchant(m),
        _ => normalize_merchant(&t.name),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sign {
    Any,
    Inflow,
    Outflow,
}

impl Sign {
    fn allows(self, amount: Cents) -> bool {
        match self {
            Sign::Any => true,
            Sign::Inflow => amount > 0,
            Sign::Outflow => amount < 0,
        }
    }
}

struct CompiledRule {
    rule: Rule,
    pattern: String,
    regex: Option<Regex>,
}

impl CompiledRule {
    fn matches(&self, t: &Txn, merchant: &str, name: &str) -> bool {
        if let Some(acc) = &self.rule.account_id
            && acc != &t.account_id
        {
            return false;
        }
        let abs = t.amount_cents.abs();
        if self.rule.min_cents.is_some_and(|m| abs < m)
            || self.rule.max_cents.is_some_and(|m| abs > m)
        {
            return false;
        }
        let test = |hay: &str| -> bool {
            if hay.is_empty() {
                return false;
            }
            match self.rule.match_type {
                MatchType::Contains => contains_word(hay, &self.pattern),
                MatchType::Exact => hay == self.pattern,
                MatchType::Regex => self.regex.as_ref().is_some_and(|r| r.is_match(hay)),
            }
        };
        match self.rule.field {
            RuleField::Merchant => test(merchant),
            RuleField::Name => test(name),
            RuleField::Any => test(merchant) || test(name),
        }
    }
}

pub struct Categorizer {
    rules: Vec<CompiledRule>,
    /// (normalized pattern, sign, category id), longest pattern first.
    defaults: Vec<(String, Sign, i64)>,
    transfers: Option<i64>,
}

impl Categorizer {
    pub fn load(conn: &Connection) -> Result<Self> {
        let by_name: HashMap<String, i64> = db::categories(conn)?
            .into_iter()
            .map(|c| (c.name, c.id))
            .collect();
        let rules = db::rules(conn)?
            .into_iter()
            .map(|rule| {
                let regex = (rule.match_type == MatchType::Regex)
                    .then(|| Regex::new(&format!("(?i){}", rule.pattern)).ok())
                    .flatten();
                let pattern = normalize_merchant(&rule.pattern);
                CompiledRule {
                    rule,
                    pattern,
                    regex,
                }
            })
            .collect();
        let mut defaults: Vec<(String, Sign, i64)> = DEFAULT_RULES
            .iter()
            .filter_map(|(pat, sign, cat)| {
                by_name
                    .get(*cat)
                    .map(|id| (normalize_merchant(pat), *sign, *id))
            })
            .collect();
        defaults.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.len()));
        Ok(Self {
            rules,
            defaults,
            transfers: by_name.get("Transfers").copied(),
        })
    }

    /// Category for a transaction, ignoring any existing user choice.
    pub fn categorize(&self, t: &Txn) -> (Option<i64>, CategorySource) {
        let merchant = t
            .merchant_name
            .as_deref()
            .map(normalize_merchant)
            .unwrap_or_default();
        let name = normalize_merchant(&t.name);
        if let Some(r) = self.rules.iter().find(|r| r.matches(t, &merchant, &name)) {
            return (Some(r.rule.category_id), CategorySource::Rule);
        }
        if t.is_transfer && self.transfers.is_some() {
            return (self.transfers, CategorySource::Default);
        }
        for (pat, sign, cat) in &self.defaults {
            if sign.allows(t.amount_cents)
                && (contains_word(&merchant, pat) || contains_word(&name, pat))
            {
                return (Some(*cat), CategorySource::Default);
            }
        }
        (None, CategorySource::None)
    }
}

/// Adds a "description contains `pattern`" rule and re-applies all rules.
/// Returns how many transactions changed.
pub fn add_contains_rule(conn: &Connection, pattern: &str, category_id: i64) -> Result<usize> {
    db::add_rule(
        conn,
        &Rule {
            id: 0,
            field: RuleField::Any,
            match_type: MatchType::Contains,
            pattern: pattern.to_string(),
            account_id: None,
            min_cents: None,
            max_cents: None,
            category_id,
            priority: 0,
        },
    )?;
    apply_all(conn)
}

/// Re-categorizes every transaction the user has not categorized by hand.
/// Returns how many changed.
pub fn apply_all(conn: &Connection) -> Result<usize> {
    let cat = Categorizer::load(conn)?;
    let tx = conn.unchecked_transaction()?;
    let mut changed = 0;
    for t in db::all_txns(&tx)? {
        if t.category_source == CategorySource::User {
            continue;
        }
        let (id, source) = cat.categorize(&t);
        if id != t.category_id || source != t.category_source {
            db::set_txn_category(&tx, &t.id, id, source)?;
            changed += 1;
        }
    }
    tx.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    #[test]
    fn normalizes_descriptions() {
        assert_eq!(
            normalize_merchant("TRADER JOE'S #552 NEW YORK NY"),
            "TRADER JOES NEW YORK"
        );
        assert_eq!(
            normalize_merchant(
                "PURCHASE AUTHORIZED ON 11/15 TRADER JOE S #552 NEW YORK NY S586319839812345 CARD 1234"
            ),
            "TRADER JOES NEW YORK"
        );
        assert_eq!(
            normalize_merchant("SQ *BLUE BOTTLE COFFEE"),
            "BLUE BOTTLE COFFEE"
        );
        assert_eq!(normalize_merchant("TST* JOES PIZZA 0042"), "JOES PIZZA");
        assert_eq!(normalize_merchant("AMZN Mktp US*2K4L71234"), "AMZN MKTP US");
        assert_eq!(normalize_merchant("Netflix.com"), "NETFLIX.COM");
        assert_eq!(normalize_merchant("AT&T *PAYMENT 800-331-0500 TX"), "AT&T");
    }

    #[test]
    fn word_boundaries() {
        assert!(contains_word("SHELL OIL 123", "SHELL"));
        assert!(!contains_word("SHELLFISH SHACK", "SHELL"));
        assert!(contains_word("UBER EATS", "UBER EATS"));
        assert!(!contains_word("", "X"));
    }

    fn setup() -> Connection {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("a1", "credit", -1000)).unwrap();
        conn
    }

    #[test]
    fn precedence_rule_then_transfer_then_default() {
        let conn = setup();
        let id = |n: &str| db::category_id(&conn, n).unwrap().unwrap();

        let t = sample_txn("t1", "a1", "2026-11-01", "UBER   EATS 8005928996", -2500);
        let c = Categorizer::load(&conn).unwrap();
        // Longest default pattern wins over "UBER".
        assert_eq!(
            c.categorize(&t),
            (Some(id("Dining")), CategorySource::Default)
        );

        let mut tr = sample_txn("t3", "a1", "2026-11-01", "TRADER JOE S", -2500);
        tr.is_transfer = true;
        assert_eq!(
            c.categorize(&tr),
            (Some(id("Transfers")), CategorySource::Default)
        );

        db::add_rule(
            &conn,
            &Rule {
                id: 0,
                field: RuleField::Any,
                match_type: MatchType::Contains,
                pattern: "Uber Eats".into(),
                account_id: None,
                min_cents: None,
                max_cents: None,
                category_id: id("Travel"),
                priority: 0,
            },
        )
        .unwrap();
        let c = Categorizer::load(&conn).unwrap();
        assert_eq!(c.categorize(&t), (Some(id("Travel")), CategorySource::Rule));

        let none = sample_txn("t4", "a1", "2026-11-01", "QWERTY", -100);
        assert_eq!(c.categorize(&none), (None, CategorySource::None));
    }

    #[test]
    fn income_defaults_need_inflow() {
        let conn = setup();
        let c = Categorizer::load(&conn).unwrap();
        let income = db::category_id(&conn, "Income").unwrap();
        let pay = sample_txn("p", "a1", "2026-11-01", "ACME CORP PAYROLL", 250000);
        assert_eq!(c.categorize(&pay).0, income);
        let odd = sample_txn("q", "a1", "2026-11-01", "ACME CORP PAYROLL", -250000);
        assert_ne!(c.categorize(&odd).0, income);
    }

    #[test]
    fn apply_all_skips_user_choices() {
        let conn = setup();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "NETFLIX.COM", -1599);
        db::upsert_txn(&conn, &t).unwrap();
        t.id = "t2".into();
        db::upsert_txn(&conn, &t).unwrap();
        let travel = db::category_id(&conn, "Travel").unwrap();
        db::set_txn_category(&conn, "t2", travel, CategorySource::User).unwrap();
        assert_eq!(apply_all(&conn).unwrap(), 1);
        let subs = db::category_id(&conn, "Subscriptions").unwrap();
        assert_eq!(db::txn(&conn, "t1").unwrap().unwrap().category_id, subs);
        assert_eq!(db::txn(&conn, "t2").unwrap().unwrap().category_id, travel);
        assert_eq!(apply_all(&conn).unwrap(), 0);
    }

    #[test]
    fn learn_pattern_prefers_merchant_name() {
        let mut t = sample_txn("t", "a", "2026-11-01", "TRADER JOE S #552 NEW YORK NY", -1);
        assert_eq!(learn_pattern(&t), "TRADER JOES NEW YORK");
        t.merchant_name = Some("Trader Joe's".into());
        assert_eq!(learn_pattern(&t), "TRADER JOES");
    }
}
