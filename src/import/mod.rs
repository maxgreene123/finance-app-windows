//! File import fallback for history SimpleFIN cannot reach (it keeps ~90 days).

pub mod csv;
pub mod ofx;

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{Duration, NaiveDate, Utc};
use rusqlite::Connection;

use crate::db;
use crate::model::*;
use crate::sync::post_process;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResult {
    pub account_id: String,
    pub added: usize,
    pub skipped: usize,
}

struct Row {
    id_hint: String,
    date: NaiveDate,
    amount_cents: Cents,
    name: String,
}

fn fnv1a(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn last4(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.len() >= 4).then(|| digits[digits.len() - 4..].to_string())
}

fn manual_account(
    conn: &Connection,
    id: &str,
    institution: &str,
    name: &str,
    mask: Option<String>,
    kind: &str,
) -> Result<()> {
    if db::account(conn, id)?.is_none() {
        db::upsert_account(
            conn,
            &Account {
                id: id.to_string(),
                item_id: None,
                institution: institution.to_string(),
                name: name.to_string(),
                mask,
                kind: kind.to_string(),
                balance_cents: 0,
                available_cents: None,
                currency: "USD".into(),
                hidden: false,
                updated_at: Some(Utc::now().to_rfc3339()),
            },
        )?;
    }
    Ok(())
}

/// Imports an OFX/QFX/CSV file. With `target`, rows go into that account;
/// otherwise an OFX file is matched by account number, and anything else
/// goes into a manual account named after the file.
pub fn import_file(conn: &Connection, path: &Path, target: Option<&str>) -> Result<ImportResult> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported")
        .to_string();
    let (account_id, source, rows) = if ofx::looks_like_ofx(&text) {
        let st = ofx::parse(&text);
        let mask = st.acct_id.as_deref().and_then(last4);
        let account_id = match target {
            Some(t) => t.to_string(),
            None => {
                let existing = mask.as_ref().and_then(|m| {
                    db::accounts(conn)
                        .ok()?
                        .into_iter()
                        .find(|a| a.mask.as_deref() == Some(m.as_str()))
                        .map(|a| a.id)
                });
                match existing {
                    Some(id) => id,
                    None => {
                        let org = st.org.clone().unwrap_or_else(|| stem.clone());
                        let id = format!("manual:{}", fnv1a(&format!("{org}:{:?}", st.acct_id)));
                        let kind = if st.is_credit_card {
                            "credit"
                        } else {
                            "depository"
                        };
                        manual_account(conn, &id, &org, "Imported", mask.clone(), kind)?;
                        id
                    }
                }
            }
        };
        if let (Some((bal, _)), Some(acc)) = (st.balance, db::account(conn, &account_id)?)
            && acc.item_id.is_none()
        {
            conn.execute(
                "UPDATE accounts SET balance_cents = ?2 WHERE id = ?1",
                rusqlite::params![account_id, bal],
            )?;
            db::snapshot_balance(conn, &account_id, Utc::now().date_naive(), bal)?;
        }
        let rows = st
            .txns
            .into_iter()
            .map(|t| Row {
                id_hint: t.fitid,
                date: t.date,
                amount_cents: t.amount_cents,
                name: t.name,
            })
            .collect::<Vec<_>>();
        (account_id, "ofx", rows)
    } else {
        let parsed = csv::parse(&text)?;
        let account_id = match target {
            Some(t) => t.to_string(),
            None => {
                let id = format!("manual:{}", fnv1a(&stem));
                manual_account(conn, &id, &stem, "Imported", None, "depository")?;
                id
            }
        };
        let mut seen = std::collections::HashMap::<String, usize>::new();
        let rows = parsed
            .into_iter()
            .map(|t| {
                let key = format!("{}:{}:{}", t.date, t.amount_cents, t.name);
                let n = seen.entry(key.clone()).or_default();
                *n += 1;
                Row {
                    id_hint: fnv1a(&format!("{key}:{n}")),
                    date: t.date,
                    amount_cents: t.amount_cents,
                    name: t.name,
                }
            })
            .collect::<Vec<_>>();
        (account_id, "csv", rows)
    };
    if db::account(conn, &account_id)?.is_none() {
        bail!("account {account_id} does not exist");
    }
    if rows.is_empty() {
        bail!("no transactions found in {}", path.display());
    }

    let (min, max) = rows
        .iter()
        .fold((NaiveDate::MAX, NaiveDate::MIN), |(lo, hi), r| {
            (lo.min(r.date), hi.max(r.date))
        });
    let existing = db::txns_for_account_between(
        conn,
        &account_id,
        min - Duration::days(2),
        max + Duration::days(2),
    )?;
    let mut matched: HashSet<String> = HashSet::new();
    let tx = conn.unchecked_transaction()?;
    let mut result = ImportResult {
        account_id: account_id.clone(),
        added: 0,
        skipped: 0,
    };
    for r in rows {
        let id = format!("{source}:{account_id}:{}", r.id_hint);
        // Same row from an earlier import of this file, or the same
        // transaction already pulled by SimpleFIN (same amount within ±2 days).
        let dup = existing.iter().find(|e| {
            !matched.contains(&e.id)
                && (e.id == id
                    || (e.source != source
                        && e.amount_cents == r.amount_cents
                        && (e.date - r.date).num_days().abs() <= 2))
        });
        if let Some(e) = dup {
            matched.insert(e.id.clone());
            result.skipped += 1;
            continue;
        }
        db::upsert_txn(
            &tx,
            &Txn {
                id,
                account_id: account_id.clone(),
                date: r.date,
                name: r.name,
                merchant_name: None,
                amount_cents: r.amount_cents,
                pending: false,
                category_id: None,
                category_source: CategorySource::None,
                is_transfer: false,
                notes: None,
                source: source.into(),
            },
        )?;
        result.added += 1;
    }
    tx.commit()?;
    post_process(conn)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn ofx_matches_account_by_mask_and_reimport_is_idempotent() {
        let conn = db::open_in_memory().unwrap();
        let mut amex = db::sample_account("amex", "credit", -1);
        amex.mask = Some("1005".into());
        db::upsert_account(&conn, &amex).unwrap();
        let r = import_file(&conn, &fixture("sample.qfx"), None).unwrap();
        assert_eq!(
            r,
            ImportResult {
                account_id: "amex".into(),
                added: 3,
                skipped: 0
            }
        );
        let again = import_file(&conn, &fixture("sample.qfx"), None).unwrap();
        assert_eq!((again.added, again.skipped), (0, 3));
        let groceries = db::category_id(&conn, "Groceries").unwrap();
        let t = db::txn(&conn, "ofx:amex:320263190001").unwrap().unwrap();
        assert_eq!(t.category_id, groceries);
    }

    #[test]
    fn csv_dedupes_against_bank_sync() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("wf", "depository", 0)).unwrap();
        let mut synced = db::sample_txn("sfin_1", "wf", "2026-11-16", "TRADER JOE'S", -5421);
        synced.source = "simplefin".into();
        db::upsert_txn(&conn, &synced).unwrap();
        let r = import_file(&conn, &fixture("wellsfargo.csv"), Some("wf")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 1));
    }

    #[test]
    fn csv_without_target_creates_manual_account() {
        let conn = db::open_in_memory().unwrap();
        let r = import_file(&conn, &fixture("discover.csv"), None).unwrap();
        assert!(r.account_id.starts_with("manual:"));
        assert_eq!(r.added, 2);
        assert_eq!(
            db::account(&conn, &r.account_id)
                .unwrap()
                .unwrap()
                .institution,
            "discover"
        );
    }
}
