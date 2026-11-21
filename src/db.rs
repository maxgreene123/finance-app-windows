//! SQLite storage. Every thread opens its own connection; WAL mode lets the
//! sync thread write while the UI thread reads.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::model::*;

pub const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_init.sql")];

pub const DEFAULT_CATEGORIES: &[(&str, CategoryKind)] = &[
    ("Income", CategoryKind::Income),
    ("Transfers", CategoryKind::Transfer),
    ("Groceries", CategoryKind::Expense),
    ("Dining", CategoryKind::Expense),
    ("Gas", CategoryKind::Expense),
    ("Auto & Transport", CategoryKind::Expense),
    ("Shopping", CategoryKind::Expense),
    ("Subscriptions", CategoryKind::Expense),
    ("Utilities", CategoryKind::Expense),
    ("Rent & Mortgage", CategoryKind::Expense),
    ("Insurance", CategoryKind::Expense),
    ("Healthcare", CategoryKind::Expense),
    ("Entertainment", CategoryKind::Expense),
    ("Travel", CategoryKind::Expense),
    ("Personal Care", CategoryKind::Expense),
    ("Education", CategoryKind::Expense),
    ("Gifts & Donations", CategoryKind::Expense),
    ("Fees & Interest", CategoryKind::Expense),
    ("Home", CategoryKind::Expense),
    ("Pets", CategoryKind::Expense),
    ("Taxes", CategoryKind::Expense),
    ("Cash & ATM", CategoryKind::Expense),
    ("Other", CategoryKind::Expense),
];

/// Data folder: `FINANCE_DATA_DIR` if set, otherwise `Documents\finance-data`.
pub fn data_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("FINANCE_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let docs = directories::UserDirs::new()
        .and_then(|u| u.document_dir().map(Path::to_path_buf))
        .context("could not find your Documents folder")?;
    Ok(docs.join("finance-data"))
}

/// Where versions before 0.1 kept data (the OS "application data" folder).
fn legacy_data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "finance").map(|d| d.data_dir().to_path_buf())
}

/// One-time move to the new data folder: if `dir` has no database yet but the
/// old location does, copy it (a consistent snapshot, including unsaved WAL
/// pages). The old copy is left in place. Returns the old folder if copied.
pub fn adopt_legacy_data(dir: &Path) -> Result<Option<PathBuf>> {
    if std::env::var_os("FINANCE_DATA_DIR").is_some() || db_path(dir).exists() {
        return Ok(None);
    }
    let Some(old_dir) = legacy_data_dir().filter(|d| d != dir) else {
        return Ok(None);
    };
    let old = db_path(&old_dir);
    if !old.exists() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    let src = Connection::open(&old).with_context(|| format!("opening {}", old.display()))?;
    src.execute("VACUUM INTO ?1", [db_path(dir).to_string_lossy().as_ref()])
        .with_context(|| format!("copying data to {}", dir.display()))?;
    restrict_permissions(&db_path(dir));
    Ok(Some(old_dir))
}

pub fn db_path(dir: &Path) -> PathBuf {
    dir.join("finance.db")
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    restrict_permissions(path);
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(())
}

/// Deletes everything Finance stored in `dir` (the database and its SQLite
/// side files, plus import safety copies in `backups/`) and, with
/// `include_legacy`, the database left at the pre-0.1 location. Other files in
/// those folders are left alone.
/// Close every connection to the database first. Returns what was removed.
pub fn wipe_files(dir: &Path, include_legacy: bool) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![dir.to_path_buf()];
    if include_legacy
        && std::env::var_os("FINANCE_DATA_DIR").is_none()
        && let Some(old) = legacy_data_dir().filter(|d| d != dir)
    {
        dirs.push(old);
    }
    let mut removed = Vec::new();
    for d in &dirs {
        for name in ["finance.db", "finance.db-wal", "finance.db-shm"] {
            let p = d.join(name);
            if p.exists() {
                std::fs::remove_file(&p).with_context(|| format!("deleting {}", p.display()))?;
                removed.push(p);
            }
        }
        let backups = d.join("backups");
        if backups.is_dir() {
            std::fs::remove_dir_all(&backups)
                .with_context(|| format!("deleting {}", backups.display()))?;
            removed.push(backups);
        }
    }
    // Drop the old folder entirely once nothing else is in it.
    if let Some(old) = dirs.get(1) {
        let _ = std::fs::remove_dir(old);
    }
    Ok(removed)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

pub fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
    if count == 0 {
        for (name, kind) in DEFAULT_CATEGORIES {
            conn.execute(
                "INSERT INTO categories (name, kind) VALUES (?1, ?2)",
                params![name, kind.as_str()],
            )?;
        }
    }
    Ok(())
}

// ---------- meta ----------

pub fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

pub fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// ---------- categories ----------

pub fn categories(conn: &Connection) -> Result<Vec<Category>> {
    let mut stmt = conn.prepare("SELECT id, name, kind FROM categories ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok(Category {
            id: r.get(0)?,
            name: r.get(1)?,
            kind: CategoryKind::parse(&r.get::<_, String>(2)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn category_id(conn: &Connection, name: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT id FROM categories WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn add_category(conn: &Connection, name: &str, kind: CategoryKind) -> Result<i64> {
    conn.execute(
        "INSERT INTO categories (name, kind) VALUES (?1, ?2)",
        params![name.trim(), kind.as_str()],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn rename_category(conn: &Connection, id: i64, name: &str) -> Result<()> {
    conn.execute(
        "UPDATE categories SET name = ?1 WHERE id = ?2",
        params![name.trim(), id],
    )?;
    Ok(())
}

// ---------- items ----------

pub fn upsert_item(
    conn: &Connection,
    item_id: &str,
    institution_id: Option<&str>,
    name: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO items (item_id, institution_id, institution_name) VALUES (?1, ?2, ?3)
         ON CONFLICT(item_id) DO UPDATE SET institution_id = excluded.institution_id,
                                            institution_name = excluded.institution_name",
        params![item_id, institution_id, name],
    )?;
    Ok(())
}

pub fn items(conn: &Connection) -> Result<Vec<Item>> {
    let mut stmt = conn.prepare(
        "SELECT item_id, institution_name, last_sync, status, error FROM items ORDER BY institution_name",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Item {
            item_id: r.get(0)?,
            institution_name: r.get(1)?,
            last_sync: r.get(2)?,
            status: r.get(3)?,
            error: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---------- accounts ----------

pub fn upsert_account(conn: &Connection, a: &Account) -> Result<()> {
    conn.execute(
        "INSERT INTO accounts (id, item_id, institution, name, mask, type, balance_cents,
                               available_cents, currency, hidden, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET item_id = excluded.item_id, institution = excluded.institution,
             name = excluded.name, mask = excluded.mask, type = excluded.type,
             balance_cents = excluded.balance_cents, available_cents = excluded.available_cents,
             currency = excluded.currency, updated_at = excluded.updated_at",
        params![
            a.id, a.item_id, a.institution, a.name, a.mask, a.kind, a.balance_cents,
            a.available_cents, a.currency, a.hidden, a.updated_at
        ],
    )?;
    Ok(())
}

fn account_from_row(r: &Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        item_id: r.get(1)?,
        institution: r.get(2)?,
        name: r.get(3)?,
        mask: r.get(4)?,
        kind: r.get(5)?,
        balance_cents: r.get(6)?,
        available_cents: r.get(7)?,
        currency: r.get(8)?,
        hidden: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

const ACCOUNT_COLS: &str = "id, item_id, institution, name, mask, type, balance_cents,
                            available_cents, currency, hidden, updated_at";

pub fn accounts(conn: &Connection) -> Result<Vec<Account>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ACCOUNT_COLS} FROM accounts ORDER BY institution, type, name"
    ))?;
    let rows = stmt.query_map([], account_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn account(conn: &Connection, id: &str) -> Result<Option<Account>> {
    Ok(conn
        .query_row(
            &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"),
            [id],
            account_from_row,
        )
        .optional()?)
}

pub fn set_account_hidden(conn: &Connection, id: &str, hidden: bool) -> Result<()> {
    conn.execute(
        "UPDATE accounts SET hidden = ?2 WHERE id = ?1",
        params![id, hidden],
    )?;
    Ok(())
}

pub fn snapshot_balance(
    conn: &Connection,
    account_id: &str,
    date: NaiveDate,
    balance: Cents,
) -> Result<()> {
    conn.execute(
        "INSERT INTO balance_history (account_id, date, balance_cents) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, date) DO UPDATE SET balance_cents = excluded.balance_cents",
        params![account_id, date.to_string(), balance],
    )?;
    Ok(())
}

/// Net worth of visible accounts.
pub fn net_worth(conn: &Connection) -> Result<Cents> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(balance_cents), 0) FROM accounts WHERE hidden = 0",
        [],
        |r| r.get(0),
    )?)
}

// ---------- transactions ----------

const TXN_COLS: &str =
    "t.id, t.account_id, t.date, t.name, t.merchant_name, t.amount_cents, t.pending,
                        t.category_id, t.category_source, t.is_transfer, t.notes, t.source";
const TXN_COL_COUNT: usize = 12;

fn txn_from_row(r: &Row) -> rusqlite::Result<Txn> {
    let date: String = r.get(2)?;
    Ok(Txn {
        id: r.get(0)?,
        account_id: r.get(1)?,
        date: NaiveDate::parse_from_str(&date, "%Y-%m-%d").unwrap_or_default(),
        name: r.get(3)?,
        merchant_name: r.get(4)?,
        amount_cents: r.get(5)?,
        pending: r.get(6)?,
        category_id: r.get(7)?,
        category_source: CategorySource::parse(&r.get::<_, String>(8)?),
        is_transfer: r.get(9)?,
        notes: r.get(10)?,
        source: r.get(11)?,
    })
}

/// Inserts or updates a transaction from a data source. User-owned fields
/// (category when set by the user, notes) are preserved on update.
pub fn upsert_txn(conn: &Connection, t: &Txn) -> Result<()> {
    conn.execute(
        "INSERT INTO transactions (id, account_id, date, name, merchant_name, amount_cents, pending,
                                   category_id, category_source, is_transfer, notes, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET account_id = excluded.account_id, date = excluded.date,
             name = excluded.name, merchant_name = excluded.merchant_name,
             amount_cents = excluded.amount_cents, pending = excluded.pending",
        params![
            t.id,
            t.account_id,
            t.date.to_string(),
            t.name,
            t.merchant_name,
            t.amount_cents,
            t.pending,
            t.category_id,
            t.category_source.as_str(),
            t.is_transfer,
            t.notes,
            t.source
        ],
    )?;
    Ok(())
}

pub fn txn(conn: &Connection, id: &str) -> Result<Option<Txn>> {
    Ok(conn
        .query_row(
            &format!("SELECT {TXN_COLS} FROM transactions t WHERE t.id = ?1"),
            [id],
            txn_from_row,
        )
        .optional()?)
}

pub fn delete_txn(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM transactions WHERE id = ?1", [id])?;
    Ok(())
}

pub fn all_txns(conn: &Connection) -> Result<Vec<Txn>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TXN_COLS} FROM transactions t ORDER BY t.date"
    ))?;
    let rows = stmt.query_map([], txn_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn txns_for_account_between(
    conn: &Connection,
    account_id: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<Txn>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TXN_COLS} FROM transactions t WHERE t.account_id = ?1 AND t.date BETWEEN ?2 AND ?3"
    ))?;
    let rows = stmt.query_map(
        params![account_id, from.to_string(), to.to_string()],
        txn_from_row,
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn set_txn_category(
    conn: &Connection,
    id: &str,
    category_id: Option<i64>,
    source: CategorySource,
) -> Result<()> {
    conn.execute(
        "UPDATE transactions SET category_id = ?2, category_source = ?3 WHERE id = ?1",
        params![id, category_id, source.as_str()],
    )?;
    Ok(())
}

pub fn set_txn_transfer(conn: &Connection, id: &str, is_transfer: bool) -> Result<()> {
    conn.execute(
        "UPDATE transactions SET is_transfer = ?2 WHERE id = ?1",
        params![id, is_transfer],
    )?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct TxnFilter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub account_id: Option<String>,
    /// `Some(None)` filters to uncategorized.
    pub category_id: Option<Option<i64>>,
    pub search: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct TxnListRow {
    pub txn: Txn,
    pub account_label: String,
    pub category_name: Option<String>,
}

pub fn list_txns(conn: &Connection, f: &TxnFilter) -> Result<Vec<TxnListRow>> {
    let mut sql = format!(
        "SELECT {TXN_COLS}, a.institution, a.name, a.mask, c.name
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0"
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(from) = f.from {
        args.push(Box::new(from.to_string()));
        sql += &format!(" AND t.date >= ?{}", args.len());
    }
    if let Some(to) = f.to {
        args.push(Box::new(to.to_string()));
        sql += &format!(" AND t.date <= ?{}", args.len());
    }
    if let Some(acc) = &f.account_id {
        args.push(Box::new(acc.clone()));
        sql += &format!(" AND t.account_id = ?{}", args.len());
    }
    match f.category_id {
        Some(Some(cid)) => {
            args.push(Box::new(cid));
            sql += &format!(" AND t.category_id = ?{}", args.len());
        }
        Some(None) => sql += " AND t.category_id IS NULL",
        None => {}
    }
    if let Some(q) = f.search.as_ref().filter(|q| !q.trim().is_empty()) {
        args.push(Box::new(format!("%{}%", q.trim())));
        let n = args.len();
        sql += &format!(
            " AND (t.name LIKE ?{n} OR t.merchant_name LIKE ?{n} OR c.name LIKE ?{n} OR t.notes LIKE ?{n})"
        );
    }
    sql += " ORDER BY t.date DESC, t.pending DESC, t.id";
    if let Some(limit) = f.limit {
        sql += &format!(" LIMIT {limit}");
    }
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        let txn = txn_from_row(r)?;
        let institution: String = r.get(TXN_COL_COUNT)?;
        let name: String = r.get(TXN_COL_COUNT + 1)?;
        let mask: Option<String> = r.get(TXN_COL_COUNT + 2)?;
        let account_label = match mask {
            Some(m) if !m.is_empty() => format!("{} •{m}", short_institution(&institution)),
            _ => format!("{} {name}", short_institution(&institution)),
        };
        Ok(TxnListRow {
            txn,
            account_label,
            category_name: r.get(TXN_COL_COUNT + 3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CategoryTotal {
    pub category_id: Option<i64>,
    pub name: String,
    pub spent_cents: Cents,
}

/// Spending per expense category between two dates (inclusive). Refunds in a
/// category reduce its total. Uncategorized outflows are reported separately.
/// Transfers, income, and hidden accounts are excluded.
pub fn spending_by_category(
    conn: &Connection,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<CategoryTotal>> {
    let mut stmt = conn.prepare(
        "SELECT t.category_id, COALESCE(c.name, 'Uncategorized'),
                -SUM(t.amount_cents) AS spent
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0 AND t.is_transfer = 0 AND t.date BETWEEN ?1 AND ?2
           AND ((c.kind = 'expense') OR (t.category_id IS NULL AND t.amount_cents < 0))
         GROUP BY t.category_id
         HAVING spent > 0
         ORDER BY spent DESC",
    )?;
    let rows = stmt.query_map(params![from.to_string(), to.to_string()], |r| {
        Ok(CategoryTotal {
            category_id: r.get(0)?,
            name: r.get(1)?,
            spent_cents: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cashflow {
    pub income: Cents,
    pub spending: Cents,
}

pub fn cashflow(conn: &Connection, from: NaiveDate, to: NaiveDate) -> Result<Cashflow> {
    let spending: Cents = spending_by_category(conn, from, to)?
        .iter()
        .map(|c| c.spent_cents)
        .sum();
    let income: Cents = conn.query_row(
        "SELECT COALESCE(SUM(t.amount_cents), 0)
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0 AND t.is_transfer = 0 AND t.date BETWEEN ?1 AND ?2
           AND ((c.kind = 'income') OR (t.category_id IS NULL AND t.amount_cents > 0))",
        params![from.to_string(), to.to_string()],
        |r| r.get(0),
    )?;
    Ok(Cashflow { income, spending })
}

// ---------- rules ----------

pub fn rules(conn: &Connection) -> Result<Vec<Rule>> {
    let mut stmt = conn.prepare(
        "SELECT id, field, match_type, pattern, account_id, min_cents, max_cents, category_id, priority
         FROM rules ORDER BY priority DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Rule {
            id: r.get(0)?,
            field: RuleField::parse(&r.get::<_, String>(1)?),
            match_type: MatchType::parse(&r.get::<_, String>(2)?),
            pattern: r.get(3)?,
            account_id: r.get(4)?,
            min_cents: r.get(5)?,
            max_cents: r.get(6)?,
            category_id: r.get(7)?,
            priority: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn add_rule(conn: &Connection, r: &Rule) -> Result<i64> {
    conn.execute(
        "INSERT INTO rules (field, match_type, pattern, account_id, min_cents, max_cents, category_id, priority)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            r.field.as_str(),
            r.match_type.as_str(),
            r.pattern,
            r.account_id,
            r.min_cents,
            r.max_cents,
            r.category_id,
            r.priority
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn delete_rule(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM rules WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
pub use tests::{sample_account, sample_txn};

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample_account(id: &str, kind: &str, balance: Cents) -> Account {
        Account {
            id: id.into(),
            item_id: None,
            institution: "Test Bank".into(),
            name: format!("{kind} account"),
            mask: Some("1234".into()),
            kind: kind.into(),
            balance_cents: balance,
            available_cents: None,
            currency: "USD".into(),
            hidden: false,
            updated_at: None,
        }
    }

    pub fn sample_txn(id: &str, account: &str, date: &str, name: &str, amount: Cents) -> Txn {
        Txn {
            id: id.into(),
            account_id: account.into(),
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            name: name.into(),
            merchant_name: None,
            amount_cents: amount,
            pending: false,
            category_id: None,
            category_source: CategorySource::None,
            is_transfer: false,
            notes: None,
            source: "test".into(),
        }
    }

    #[test]
    fn wipe_removes_only_finance_files() {
        let dir = std::env::temp_dir().join(format!("finance-wipe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let conn = open(&db_path(&dir)).unwrap();
            upsert_account(&conn, &sample_account("a1", "depository", 1)).unwrap();
        }
        std::fs::create_dir_all(dir.join("backups")).unwrap();
        std::fs::write(dir.join("backups/before-import.db"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"keep me").unwrap();
        let removed = wipe_files(&dir, false).unwrap();
        assert!(removed.iter().any(|p| p.ends_with("finance.db")));
        assert!(!db_path(&dir).exists() && !dir.join("backups").exists());
        assert!(dir.join("notes.txt").exists());
        let fresh = open(&db_path(&dir)).unwrap();
        assert!(accounts(&fresh).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_and_seeds_categories() {
        let conn = open_in_memory().unwrap();
        let cats = categories(&conn).unwrap();
        assert_eq!(cats.len(), DEFAULT_CATEGORIES.len());
        assert!(category_id(&conn, "Groceries").unwrap().is_some());
        // Re-running migrations is a no-op.
        migrate(&conn).unwrap();
        assert_eq!(categories(&conn).unwrap().len(), DEFAULT_CATEGORIES.len());
    }

    #[test]
    fn upsert_preserves_user_category() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 1000)).unwrap();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "TRADER JOE S", -5421);
        upsert_txn(&conn, &t).unwrap();
        let groceries = category_id(&conn, "Groceries").unwrap();
        set_txn_category(&conn, "t1", groceries, CategorySource::User).unwrap();
        t.name = "TRADER JOE'S #123".into();
        upsert_txn(&conn, &t).unwrap();
        let back = txn(&conn, "t1").unwrap().unwrap();
        assert_eq!(back.name, "TRADER JOE'S #123");
        assert_eq!(back.category_id, groceries);
        assert_eq!(back.category_source, CategorySource::User);
    }

    #[test]
    fn spending_excludes_transfers_income_and_hidden() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 1000)).unwrap();
        let mut hidden = sample_account("a2", "depository", 50);
        hidden.hidden = true;
        upsert_account(&conn, &hidden).unwrap();
        let groceries = category_id(&conn, "Groceries").unwrap();
        let income = category_id(&conn, "Income").unwrap();
        let transfers = category_id(&conn, "Transfers").unwrap();
        let rows = [
            ("t1", "a1", -5000, groceries),
            ("t2", "a1", 1000, groceries), // refund
            ("t3", "a1", 300000, income),
            ("t4", "a1", -20000, transfers),
            ("t5", "a2", -9999, groceries), // hidden account
            ("t6", "a1", -700, None),
        ];
        for (id, acc, amt, cat) in rows {
            let mut t = sample_txn(id, acc, "2026-11-05", "X", amt);
            t.category_id = cat;
            upsert_txn(&conn, &t).unwrap();
        }
        let from = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let spend = spending_by_category(&conn, from, to).unwrap();
        assert_eq!(spend.len(), 2);
        assert_eq!(spend[0].name, "Groceries");
        assert_eq!(spend[0].spent_cents, 4000);
        assert_eq!(spend[1].name, "Uncategorized");
        assert_eq!(spend[1].spent_cents, 700);
        let cf = cashflow(&conn, from, to).unwrap();
        assert_eq!(
            cf,
            Cashflow {
                income: 300000,
                spending: 4700
            }
        );
        assert_eq!(net_worth(&conn).unwrap(), 1000);
    }

    #[test]
    fn filters_transactions() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        upsert_txn(
            &conn,
            &sample_txn("t1", "a1", "2026-10-31", "NETFLIX", -1599),
        )
        .unwrap();
        upsert_txn(
            &conn,
            &sample_txn("t2", "a1", "2026-11-02", "SHELL OIL", -4000),
        )
        .unwrap();
        let f = TxnFilter {
            search: Some("shell".into()),
            ..Default::default()
        };
        let rows = list_txns(&conn, &f).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account_label, "Test Bank •1234");
        let f = TxnFilter {
            from: NaiveDate::from_ymd_opt(2026, 11, 1),
            category_id: Some(None),
            ..Default::default()
        };
        assert_eq!(list_txns(&conn, &f).unwrap().len(), 1);
    }
}
