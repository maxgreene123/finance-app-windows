//! Pulls balances and transactions from SimpleFIN Bridge into SQLite, then
//! re-runs transfer detection and categorization.

use std::collections::HashSet;

use anyhow::Result;
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use rusqlite::Connection;

use crate::model::*;
use crate::simplefin::{self, AccountSet, Bridge, BridgeError, SAccount, STxn};
use crate::{categorize, db, secrets, transfers};

/// Days re-fetched before the last sync, to pick up late-posting and
/// pending → posted changes.
const OVERLAP_DAYS: i64 = 7;
const PENDING_MATCH_DAYS: i64 = 7;

#[derive(Debug, Default)]
pub struct SyncReport {
    pub accounts: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

impl SyncReport {
    pub fn summary(&self) -> String {
        let mut parts = vec![format!(
            "{} accounts · {} transactions updated",
            self.accounts, self.updated
        )];
        parts.extend(self.errors.iter().cloned());
        parts.join(" · ")
    }
}

fn unix_date(ts: i64) -> Option<NaiveDate> {
    (ts > 0)
        .then(|| DateTime::from_timestamp(ts, 0))
        .flatten()
        .map(|d| d.with_timezone(&Local).date_naive())
}

pub fn item_id(a: &SAccount) -> String {
    format!("sfin:{}", a.org.key())
}

pub fn account_id(a: &SAccount) -> String {
    format!("sfin:{}", a.id)
}

/// SimpleFIN does not report account types, so guess from the account and
/// institution names and the balance sign.
pub fn guess_kind(name: &str, institution: &str, balance: Cents) -> &'static str {
    let n = name.to_lowercase();
    let inst = institution.to_lowercase();
    let brokerage = [
        "investments",
        "brokerage",
        "vanguard",
        "schwab",
        "robinhood",
        "etrade",
        "e*trade",
    ]
    .iter()
    .any(|w| inst.contains(w));
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&[
        "brokerage",
        "ira",
        "401k",
        "401(k)",
        "roth",
        "invest",
        "hsa",
        "529",
    ]) {
        "investment"
    } else if has(&[
        "card",
        "credit",
        "visa",
        "mastercard",
        "amex",
        "platinum",
        "sapphire",
        "quicksilver",
        "venture",
        "discover it",
        "freedom",
    ]) {
        "credit"
    } else if has(&["loan", "mortgage", "auto"]) {
        "loan"
    } else if brokerage {
        "investment"
    } else if balance < 0 {
        "credit"
    } else {
        "depository"
    }
}

/// Banks put the last digits in the name: "Blue Cash Everyday® (1009)",
/// "Clear Access Banking ...2213 (2213)". Returns (clean name, mask).
pub fn split_mask(name: &str) -> (String, Option<String>) {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?:\s*(?:\.{2,}|x+|\*+)\d{3,4}|\s*\((?:\.{2,}|x+|\*+)?\d{3,4}\))+\s*$")
            .unwrap()
    });
    let digits = |s: &str| -> String {
        let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        d[d.len().saturating_sub(4)..].to_string()
    };
    match re.find(name) {
        Some(m) if m.start() > 0 => {
            let tail = &name[m.start()..];
            let last = tail
                .rsplit(|c: char| !c.is_ascii_digit())
                .find(|t| !t.is_empty())
                .map(digits);
            (name[..m.start()].trim_end().to_string(), last)
        }
        _ => (name.to_string(), None),
    }
}

fn to_txn(account: &str, t: &STxn, today: NaiveDate) -> Option<Txn> {
    let date = unix_date(t.posted)
        .or_else(|| t.transacted_at.and_then(unix_date))
        .unwrap_or(today);
    let payee = t.payee.clone().filter(|p| !p.trim().is_empty());
    Some(Txn {
        id: format!("{account}:{}", t.id),
        account_id: account.to_string(),
        date,
        name: if t.description.trim().is_empty() {
            payee.clone().or_else(|| t.memo.clone()).unwrap_or_default()
        } else {
            t.description.clone()
        },
        merchant_name: payee,
        amount_cents: simplefin::amount_cents(&t.amount)?,
        pending: t.pending || t.posted == 0,
        category_id: None,
        category_source: CategorySource::None,
        is_transfer: false,
        notes: None,
        source: "simplefin".into(),
    })
}

/// Writes one `/accounts` response. Pending rows inside the fetched window
/// that the Bridge no longer reports are removed; the user's category and
/// notes move to the posted transaction that replaced them.
pub fn apply(
    conn: &Connection,
    set: &AccountSet,
    window_start: NaiveDate,
    today: NaiveDate,
) -> Result<SyncReport> {
    let mut report = SyncReport {
        errors: set.messages(),
        ..Default::default()
    };
    let now = Utc::now().to_rfc3339();
    let tx = conn.unchecked_transaction()?;

    for a in &set.accounts {
        let item = item_id(a);
        let institution = a.org.display_name();
        db::upsert_item(&tx, &item, a.org.domain.as_deref(), &institution)?;
        let problem = report
            .errors
            .iter()
            .find(|e| e.to_lowercase().contains(&institution.to_lowercase()))
            .cloned();
        tx.execute(
            "UPDATE items SET last_sync = ?2, status = ?3, error = ?4 WHERE item_id = ?1",
            rusqlite::params![
                item,
                now,
                if problem.is_some() { "error" } else { "ok" },
                problem
            ],
        )?;

        let id = account_id(a);
        let balance = simplefin::amount_cents(&a.balance).unwrap_or(0);
        let kind = guess_kind(&a.name, &institution, balance).to_string();
        let (name, mask) = split_mask(&a.name);
        db::upsert_account(
            &tx,
            &Account {
                id: id.clone(),
                item_id: Some(item.clone()),
                institution: institution.clone(),
                name,
                mask,
                kind,
                balance_cents: balance,
                available_cents: a
                    .available_balance
                    .as_ref()
                    .and_then(simplefin::amount_cents),
                currency: a
                    .currency
                    .clone()
                    .filter(|c| c.len() == 3)
                    .unwrap_or_else(|| "USD".into()),
                hidden: false,
                updated_at: Some(now.clone()),
            },
        )?;
        db::snapshot_balance(&tx, &id, today, balance)?;
        report.accounts += 1;

        let mut seen = HashSet::new();
        let mut posted_new = Vec::new();
        for t in &a.transactions {
            let Some(txn) = to_txn(&id, t, today) else {
                continue;
            };
            seen.insert(txn.id.clone());
            if !txn.pending && db::txn(&tx, &txn.id)?.is_none() {
                posted_new.push(txn.clone());
            }
            db::upsert_txn(&tx, &txn)?;
            report.updated += 1;
        }

        let stale: Vec<Txn> =
            db::txns_for_account_between(&tx, &id, window_start, today + Duration::days(1))?
                .into_iter()
                .filter(|t| t.pending && t.source == "simplefin" && !seen.contains(&t.id))
                .collect();
        for old in stale {
            if old.category_source == CategorySource::User || old.notes.is_some() {
                let replacement = posted_new.iter().position(|p| {
                    p.amount_cents == old.amount_cents
                        && (p.date - old.date).num_days().abs() <= PENDING_MATCH_DAYS
                });
                if let Some(i) = replacement {
                    let p = posted_new.remove(i);
                    tx.execute(
                        "UPDATE transactions SET category_id = ?2, category_source = ?3, notes = ?4 WHERE id = ?1",
                        rusqlite::params![p.id, old.category_id, old.category_source.as_str(), old.notes],
                    )?;
                }
            }
            db::delete_txn(&tx, &old.id)?;
        }
    }
    tx.commit()?;
    Ok(report)
}

/// First day to request: a week before the last sync, never more than the
/// Bridge's 90-day window.
pub fn window_start(conn: &Connection, today: NaiveDate) -> Result<NaiveDate> {
    let earliest = today - Duration::days(simplefin::MAX_WINDOW_DAYS);
    let last = db::meta_get(conn, "last_sync")?
        .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
        .map(|t| t.with_timezone(&Local).date_naive() - Duration::days(OVERLAP_DAYS));
    Ok(last.map_or(earliest, |d| d.max(earliest)))
}

/// Syncs every bank connected on the Bridge, then recomputes transfers and categories.
pub fn sync_all(conn: &Connection, bridge: &Bridge) -> Result<SyncReport> {
    let today = Local::now().date_naive();
    let start = window_start(conn, today)?;
    let start_ts = start
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(Local)
        .single()
        .map_or(0, |d| d.timestamp());
    let set = match bridge.accounts(start_ts) {
        Ok(set) => set,
        Err(e) => {
            if matches!(e, BridgeError::Revoked | BridgeError::PaymentRequired) {
                conn.execute(
                    "UPDATE items SET status = 'relink', error = ?1",
                    [e.to_string()],
                )?;
            }
            return Err(e.into());
        }
    };
    let report = apply(conn, &set, start, today)?;
    db::meta_set(conn, "last_sync", &Utc::now().to_rfc3339())?;
    post_process(conn)?;
    Ok(report)
}

/// Claims a setup token, saves the access URL to the keychain, and syncs.
pub fn connect(conn: &Connection, token: &str) -> Result<String> {
    let access = simplefin::claim(token)?;
    secrets::set(secrets::SIMPLEFIN_ACCESS_URL, &access)?;
    let bridge = Bridge::from_access_url(&access)?;
    Ok(format!(
        "SimpleFIN connected · {}",
        sync_all(conn, &bridge)?.summary()
    ))
}

/// Run after any data change: transfer detection, then categorization.
pub fn post_process(conn: &Connection) -> Result<()> {
    transfers::detect(conn)?;
    categorize::apply_all(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, day).unwrap()
    }

    #[test]
    fn applies_bridge_data_and_moves_user_category_to_posted() {
        let conn = db::open_in_memory().unwrap();
        let first: AccountSet =
            serde_json::from_str(include_str!("../tests/fixtures/simplefin_1.json")).unwrap();
        let r = apply(&conn, &first, d(1), d(17)).unwrap();
        assert_eq!((r.accounts, r.updated), (3, 4));

        let amex = db::account(&conn, "sfin:ACT-amex").unwrap().unwrap();
        assert_eq!(
            (
                amex.kind.as_str(),
                amex.balance_cents,
                amex.institution.as_str()
            ),
            ("credit", -84210, "American Express")
        );
        assert_eq!(
            db::account(&conn, "sfin:ACT-wf").unwrap().unwrap().kind,
            "depository"
        );
        let items = db::items(&conn).unwrap();
        let disc = items
            .iter()
            .find(|i| i.institution_name == "Discover")
            .unwrap();
        assert_eq!(disc.status, "error");
        assert_eq!(items.iter().filter(|i| i.status == "ok").count(), 2);

        let pending = db::txn(&conn, "sfin:ACT-amex:P-1").unwrap().unwrap();
        assert!(pending.pending);
        assert_eq!(pending.amount_cents, -5421);
        let dining = db::category_id(&conn, "Dining").unwrap();
        db::set_txn_category(&conn, &pending.id, dining, CategorySource::User).unwrap();

        let second: AccountSet =
            serde_json::from_str(include_str!("../tests/fixtures/simplefin_2.json")).unwrap();
        apply(&conn, &second, d(1), d(17)).unwrap();
        assert!(db::txn(&conn, "sfin:ACT-amex:P-1").unwrap().is_none());
        let posted = db::txn(&conn, "sfin:ACT-amex:TRN-9").unwrap().unwrap();
        assert!(!posted.pending);
        assert_eq!(posted.merchant_name.as_deref(), Some("Trader Joe's"));
        assert_eq!(
            (posted.category_id, posted.category_source),
            (dining, CategorySource::User)
        );
        assert!(db::items(&conn).unwrap().iter().all(|i| i.status == "ok"));

        post_process(&conn).unwrap();
        let is_transfer = |id: &str| db::txn(&conn, id).unwrap().unwrap().is_transfer;
        assert!(is_transfer("sfin:ACT-wf:TRN-2") && is_transfer("sfin:ACT-amex:TRN-3"));
        let income = db::category_id(&conn, "Income").unwrap();
        assert_eq!(
            db::txn(&conn, "sfin:ACT-wf:TRN-1")
                .unwrap()
                .unwrap()
                .category_id,
            income
        );
        assert_eq!(
            db::txn(&conn, &posted.id).unwrap().unwrap().category_id,
            dining
        );
    }

    #[test]
    fn window_is_capped() {
        let conn = db::open_in_memory().unwrap();
        assert_eq!(
            window_start(&conn, d(17)).unwrap(),
            d(17) - Duration::days(45)
        );
        db::meta_set(&conn, "last_sync", "2026-11-10T12:00:00+00:00").unwrap();
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(3));
    }

    #[test]
    fn splits_mask_from_name() {
        assert_eq!(
            split_mask("Blue Cash Everyday® (1009)"),
            ("Blue Cash Everyday®".into(), Some("1009".into()))
        );
        assert_eq!(
            split_mask("Clear Access Banking ...2213 (2213)"),
            ("Clear Access Banking".into(), Some("2213".into()))
        );
        assert_eq!(split_mask("ROTH IRA"), ("ROTH IRA".into(), None));
        assert_eq!(split_mask("(1234)"), ("(1234)".into(), None));
    }

    #[test]
    fn guesses_account_types() {
        assert_eq!(
            guess_kind("Individual Brokerage", "Bank", 100),
            "investment"
        );
        assert_eq!(
            guess_kind("Individual (1940)", "Fidelity Investments", 100),
            "investment"
        );
        assert_eq!(
            guess_kind("Visa Signature® Card (8327)", "Fidelity Credit Card", 0),
            "credit"
        );
        assert_eq!(guess_kind("Quicksilver", "Capital One", -100), "credit");
        assert_eq!(
            guess_kind("Everyday Checking", "Wells Fargo", 100),
            "depository"
        );
        assert_eq!(guess_kind("Mystery", "Bank", -5), "credit");
    }
}
