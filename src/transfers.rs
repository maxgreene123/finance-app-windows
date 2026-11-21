//! Marks money moving between the user's own accounts (card payments,
//! transfers) so it is not counted as spending or income.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::Connection;

use crate::db;
use crate::model::*;

const PAIR_WINDOW_DAYS: i64 = 5;
const PAYMENT_WORDS: &[&str] = &[
    "PAYMENT",
    "PMT",
    "PYMT",
    "TRANSFER",
    "XFER",
    "AUTOPAY",
    "ACH",
    "EPAY",
    "E-PAYMENT",
];

fn looks_like_payment(t: &Txn) -> bool {
    let name = t.name.to_uppercase();
    PAYMENT_WORDS.iter().any(|w| name.contains(w))
}

/// Recomputes `is_transfer` for all transactions. Returns how many are transfers.
pub fn detect(conn: &Connection) -> Result<usize> {
    let kinds: HashMap<String, String> = db::accounts(conn)?
        .into_iter()
        .map(|a| (a.id, a.kind))
        .collect();
    let txns = db::all_txns(conn)?;
    let mut transfer: HashSet<usize> = HashSet::new();

    // Pair opposite amounts across different accounts within the window. At
    // least one side must be a credit/loan account or read like a payment,
    // so a $50 purchase and an unrelated $50 refund do not pair.
    let mut by_amount: HashMap<Cents, Vec<usize>> = HashMap::new();
    for (i, t) in txns.iter().enumerate() {
        if !t.pending && t.amount_cents > 0 {
            by_amount.entry(t.amount_cents).or_default().push(i);
        }
    }
    let mut paired: HashSet<usize> = HashSet::new();
    for (i, out) in txns.iter().enumerate() {
        if out.pending || out.amount_cents >= 0 {
            continue;
        }
        let Some(candidates) = by_amount.get(&-out.amount_cents) else {
            continue;
        };
        let best = candidates
            .iter()
            .copied()
            .filter(|j| !paired.contains(j))
            .filter(|j| txns[*j].account_id != out.account_id)
            .filter(|j| (txns[*j].date - out.date).num_days().abs() <= PAIR_WINDOW_DAYS)
            .filter(|j| {
                let inn = &txns[*j];
                let liability = |id: &str| kinds.get(id).is_some_and(|k| is_liability_type(k));
                liability(&inn.account_id)
                    || liability(&out.account_id)
                    || looks_like_payment(inn)
                    || looks_like_payment(out)
            })
            .min_by_key(|j| (txns[*j].date - out.date).num_days().abs());
        if let Some(j) = best {
            paired.insert(j);
            paired.insert(i);
        }
    }
    transfer.extend(paired);

    let tx = conn.unchecked_transaction()?;
    for (i, t) in txns.iter().enumerate() {
        let now = transfer.contains(&i);
        if now != t.is_transfer {
            db::set_txn_transfer(&tx, &t.id, now)?;
        }
    }
    tx.commit()?;
    Ok(transfer.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    #[test]
    fn pairs_card_payment_and_ignores_unrelated() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("chk", "depository", 100000)).unwrap();
        db::upsert_account(&conn, &sample_account("amex", "credit", -50000)).unwrap();
        db::upsert_account(&conn, &sample_account("sav", "depository", 100000)).unwrap();
        let rows = [
            (
                "pay-out",
                "chk",
                "2026-11-03",
                "AMEX EPAYMENT ACH PMT",
                -84210,
            ),
            (
                "pay-in",
                "amex",
                "2026-11-05",
                "ONLINE PAYMENT - THANK YOU",
                84210,
            ),
            ("grocery", "chk", "2026-11-04", "KROGER", -5000),
            ("refund", "sav", "2026-11-04", "SOME REFUND", 5000),
            ("far", "amex", "2026-11-20", "PAYMENT", 1234),
            ("far-out", "chk", "2026-11-01", "CHECK 101", -1234),
        ];
        for (id, acc, date, name, amt) in rows {
            db::upsert_txn(&conn, &sample_txn(id, acc, date, name, amt)).unwrap();
        }

        assert_eq!(detect(&conn).unwrap(), 2);
        let is = |id: &str| db::txn(&conn, id).unwrap().unwrap().is_transfer;
        assert!(is("pay-out") && is("pay-in"));
        assert!(!is("grocery") && !is("refund") && !is("far") && !is("far-out"));
    }
}
