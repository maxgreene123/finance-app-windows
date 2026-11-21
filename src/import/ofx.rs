//! Tolerant OFX/QFX parser. Handles both SGML (OFX 1.x, unclosed tags) and
//! XML (OFX 2.x). Only statement transactions and the ledger balance are read.

use chrono::NaiveDate;
use regex::Regex;

use crate::model::{Cents, parse_money};

#[derive(Debug, Clone, PartialEq)]
pub struct OfxTxn {
    pub fitid: String,
    pub date: NaiveDate,
    pub amount_cents: Cents,
    pub name: String,
    pub memo: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OfxStatement {
    pub org: Option<String>,
    pub acct_id: Option<String>,
    pub is_credit_card: bool,
    pub balance: Option<(Cents, Option<NaiveDate>)>,
    pub txns: Vec<OfxTxn>,
}

pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let d = s.get(..8)?;
    NaiveDate::parse_from_str(d, "%Y%m%d").ok()
}

pub fn looks_like_ofx(text: &str) -> bool {
    let head = &text[..text.len().min(2000)].to_uppercase();
    head.contains("OFXHEADER") || head.contains("<OFX>")
}

#[derive(Default)]
struct Partial {
    fitid: Option<String>,
    date: Option<NaiveDate>,
    amount: Option<Cents>,
    name: Option<String>,
    memo: Option<String>,
}

pub fn parse(text: &str) -> OfxStatement {
    let tag = Regex::new(r"<(/?)([A-Za-z0-9.]+)>([^<]*)").unwrap();
    let mut st = OfxStatement::default();
    let mut cur: Option<Partial> = None;
    let mut in_ledger = false;
    let mut ledger_amt: Option<Cents> = None;
    let mut ledger_date: Option<NaiveDate> = None;

    for cap in tag.captures_iter(text) {
        let closing = &cap[1] == "/";
        let name = cap[2].to_uppercase();
        let value = cap[3].trim();
        let value = (!value.is_empty()).then(|| decode(value));
        match (closing, name.as_str()) {
            (false, "STMTTRN") => cur = Some(Partial::default()),
            (true, "STMTTRN") => {
                if let Some(Partial {
                    fitid,
                    date: Some(date),
                    amount: Some(amount),
                    name,
                    memo,
                }) = cur.take()
                {
                    let name = name.or_else(|| memo.clone()).unwrap_or_default();
                    let fitid = fitid.unwrap_or_else(|| format!("{date}:{amount}:{name}"));
                    st.txns.push(OfxTxn {
                        fitid,
                        date,
                        amount_cents: amount,
                        name,
                        memo,
                    });
                }
            }
            (false, "CCSTMTRS") => st.is_credit_card = true,
            (false, "LEDGERBAL") => in_ledger = true,
            (true, "LEDGERBAL") => in_ledger = false,
            (false, field) => {
                let Some(v) = value else { continue };
                if let Some(t) = cur.as_mut() {
                    match field {
                        "FITID" => t.fitid = Some(v),
                        "DTPOSTED" => t.date = parse_date(&v),
                        "TRNAMT" => t.amount = parse_money(&v),
                        "NAME" | "PAYEE" => t.name = Some(v),
                        "MEMO" => t.memo = Some(v),
                        _ => {}
                    }
                } else if in_ledger {
                    match field {
                        "BALAMT" => ledger_amt = parse_money(&v),
                        "DTASOF" => ledger_date = parse_date(&v),
                        _ => {}
                    }
                } else {
                    match field {
                        "ORG" => st.org = Some(v),
                        "ACCTID" => st.acct_id = Some(v),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(a) = ledger_amt {
        st.balance = Some((a, ledger_date));
    }
    st
}

fn decode(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sgml_qfx() {
        let st = parse(include_str!("../../tests/fixtures/sample.qfx"));
        assert_eq!(st.org.as_deref(), Some("AMEX"));
        assert_eq!(st.acct_id.as_deref(), Some("XXXXXXXXXXX1005"));
        assert!(st.is_credit_card);
        assert_eq!(
            st.balance,
            Some((-84210, NaiveDate::from_ymd_opt(2026, 11, 17)))
        );
        assert_eq!(st.txns.len(), 3);
        assert_eq!(
            st.txns[0],
            OfxTxn {
                fitid: "320263190001".into(),
                date: NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(),
                amount_cents: -5421,
                name: "TRADER JOE'S #552".into(),
                memo: Some("GROCERY".into()),
            }
        );
        assert_eq!(st.txns[1].name, "AT&T WIRELESS");
        assert_eq!(st.txns[2].amount_cents, 50000);
    }

    #[test]
    fn parses_xml_ofx() {
        let xml = r#"<?xml version="1.0"?><OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>
            <BANKACCTFROM><ACCTID>123456789</ACCTID></BANKACCTFROM>
            <BANKTRANLIST><STMTTRN><TRNTYPE>DEBIT</TRNTYPE><DTPOSTED>20261101120000[-5:EST]</DTPOSTED>
            <TRNAMT>-12.50</TRNAMT><FITID>A1</FITID><NAME>NETFLIX.COM</NAME></STMTTRN></BANKTRANLIST>
            </STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>"#;
        assert!(looks_like_ofx(xml));
        let st = parse(xml);
        assert_eq!(st.acct_id.as_deref(), Some("123456789"));
        assert!(!st.is_credit_card);
        assert_eq!(st.txns.len(), 1);
        assert_eq!(st.txns[0].amount_cents, -1250);
        assert_eq!(
            st.txns[0].date,
            NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
        );
    }
}
