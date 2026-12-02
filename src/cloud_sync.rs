//! Category edits shared between devices through files in a Nextcloud folder.
//! Each device writes only its own file. Merging keeps the newest value of each
//! key, so devices agree whatever order the files arrive in. Bank data isn't
//! shared: each device gets it from SimpleFIN. The file format is the same as
//! Finance for iPhone and Mac.
//!
//! Keys:
//!   category:<name>  custom category → kind
//!   icon:<name>      category → SF Symbol (set on iPhone and Mac; kept here as is)
//!   rule:<identity>  rule → category name
//!   txn:<id>         transaction → category picked by hand
//! Categories go by name because their ids differ between databases.
//! Transactions go by id, which comes from SimpleFIN.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::model::*;
use crate::nextcloud::NextcloudAccount;
use crate::{categorize, db};

/// One synced value. `None` means removed: a cleared choice or a deleted rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Seconds since 1970.
    pub time: f64,
    pub device: String,
}

impl Entry {
    /// Ties go to the higher device id, so every device picks the same winner.
    fn is_newer_than(&self, other: &Entry) -> bool {
        if self.time != other.time {
            self.time > other.time
        } else {
            self.device > other.device
        }
    }
}

/// What a device writes to the shared folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub version: i64,
    pub device: String,
    pub entries: BTreeMap<String, Entry>,
}

impl SyncFile {
    pub fn new(device: &str, entries: BTreeMap<String, Entry>) -> Self {
        SyncFile {
            platform: Some("Windows".into()),
            version: 1,
            device: device.to_string(),
            entries,
        }
    }
}

/// The file a device writes to the shared folder.
pub fn file_name(device: &str) -> String {
    format!("finance-sync-{device}.json")
}

/// Whether a file in the shared folder is another device's.
pub fn is_sync_file(name: &str, other_than: &str) -> bool {
    name.starts_with("finance-sync-") && name.ends_with(".json") && name != file_name(other_than)
}

/// What a device keeps between syncs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// The newest known value of every key, from any device.
    #[serde(default)]
    pub entries: BTreeMap<String, Entry>,
    /// This device's values after its last sync, to tell which ones changed since.
    #[serde(default)]
    pub observed: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    #[default]
    TwoWay,
    ChooseSource,
    DownloadAll,
    DownloadFrom(String),
}

/// Sync settings for one database, in `cloud-sync.json` next to `finance.db`
/// since the merge state describes that database. The app password is in
/// Credential Manager.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub mode: SyncMode,
    pub device: String,
    #[serde(default)]
    pub nextcloud: Option<NextcloudAccount>,
    /// RFC 3339.
    #[serde(default)]
    pub last_sync: Option<String>,
    #[serde(default)]
    pub state: State,
}

impl Default for Config {
    fn default() -> Self {
        Config::for_device(new_device_id())
    }
}

impl Config {
    /// Sync off, keeping the device id.
    pub fn for_device(device: String) -> Self {
        Config {
            mode: SyncMode::TwoWay,
            device,
            nextcloud: None,
            last_sync: None,
            state: State::default(),
        }
    }

    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("cloud-sync.json")
    }

    /// A missing or unreadable file means sync is off.
    pub fn load(data_dir: &Path) -> Config {
        std::fs::read(Config::path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Written to a temporary file first, so a crash never leaves half a file.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = Config::path(data_dir);
        std::fs::create_dir_all(data_dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(data_dir)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.persist(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

/// A random UUID in the form the other apps use.
fn new_device_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("system random number generator");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Icons picked for categories, by category name. Kept as JSON in `meta`, so
/// the categories table stays in the shared format.
pub fn category_icons(conn: &Connection) -> Result<BTreeMap<String, String>> {
    Ok(db::meta_get(conn, "category_icons")?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

pub(crate) fn set_category_icons(
    conn: &Connection,
    icons: &BTreeMap<String, String>,
) -> Result<()> {
    db::meta_set(conn, "category_icons", &serde_json::to_string(icons)?)
}

/// This device's synced values, read from the database.
pub fn snapshot(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let categories = db::categories(conn)?;
    let mut names: HashMap<i64, &str> = HashMap::new();
    for c in &categories {
        names.entry(c.id).or_insert(&c.name);
    }
    let built_in: HashSet<&str> = db::DEFAULT_CATEGORIES.iter().map(|(n, _)| *n).collect();
    let mut out = BTreeMap::new();
    for c in categories
        .iter()
        .filter(|c| !built_in.contains(c.name.as_str()))
    {
        out.insert(format!("category:{}", c.name), c.kind.as_str().to_string());
    }
    for (name, symbol) in category_icons(conn)? {
        out.insert(format!("icon:{name}"), symbol);
    }
    // Newest rule first, so it wins over an older one with the same identity.
    for r in db::rules(conn)? {
        if let Some(name) = names.get(&r.category_id) {
            out.entry(rule_key(&r)).or_insert_with(|| name.to_string());
        }
    }
    let mut stmt = conn.prepare(
        "SELECT t.id, c.name FROM transactions t JOIN categories c ON c.id = t.category_id
         WHERE t.category_source = 'user'",
    )?;
    let mut choices = stmt.query([])?;
    while let Some(row) = choices.next()? {
        out.insert(format!("txn:{}", row.get::<_, String>(0)?), row.get(1)?);
    }
    Ok(out)
}

/// The values this device's database must change to: key → new value.
pub type Changes = BTreeMap<String, Option<String>>;

/// Records this device's changes since the last sync, then takes the newest
/// value of each key from `remote`.
pub fn merge(
    state: &mut State,
    local: &BTreeMap<String, String>,
    remote: &[SyncFile],
    device: &str,
    now: f64,
) -> Changes {
    let keys: HashSet<&String> = local.keys().chain(state.observed.keys()).collect();
    for key in keys {
        if local.get(key) != state.observed.get(key) {
            let entry = Entry {
                value: local.get(key).cloned(),
                time: now,
                device: device.to_string(),
            };
            state.entries.insert(key.clone(), entry);
        }
    }
    for file in remote
        .iter()
        .filter(|f| f.version == 1 && f.device != device)
    {
        merge_entries(&mut state.entries, &file.entries);
    }
    differences(&state.entries, local)
}

fn merge_entries(entries: &mut BTreeMap<String, Entry>, incoming: &BTreeMap<String, Entry>) {
    for (key, entry) in incoming {
        if entries.get(key).is_none_or(|old| entry.is_newer_than(old)) {
            entries.insert(key.clone(), entry.clone());
        }
    }
}

fn differences(entries: &BTreeMap<String, Entry>, local: &BTreeMap<String, String>) -> Changes {
    entries
        .iter()
        .filter(|(key, entry)| entry.value.as_ref() != local.get(*key))
        .map(|(key, entry)| (key.clone(), entry.value.clone()))
        .collect()
}

/// Writes merged values into the database and re-runs categorization. A choice
/// for a transaction this device doesn't have yet waits until it arrives.
pub fn apply(conn: &Connection, changes: &Changes) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    let mut ids: HashMap<String, i64> = HashMap::new();
    for c in db::categories(&tx)? {
        ids.entry(c.name).or_insert(c.id);
    }
    for (key, value) in changes {
        if let (Some(name), Some(kind)) = (key.strip_prefix("category:"), value) {
            let kind = CategoryKind::parse(kind);
            if let Some(id) = ids.get(name) {
                tx.execute(
                    "UPDATE categories SET kind = ?1 WHERE id = ?2",
                    (kind.as_str(), id),
                )?;
            } else {
                ids.insert(name.to_string(), db::add_category(&tx, name, kind)?);
            }
        }
    }
    let mut category_id = |name: &str| -> Result<i64> {
        if let Some(id) = ids.get(name) {
            return Ok(*id);
        }
        let id = db::add_category(&tx, name, CategoryKind::Expense)?;
        ids.insert(name.to_string(), id);
        Ok(id)
    };
    let mut icons = category_icons(&tx)?;
    let mut rules_by_key: HashMap<String, Vec<i64>> = HashMap::new();
    for r in db::rules(&tx)? {
        rules_by_key.entry(rule_key(&r)).or_default().push(r.id);
    }
    for (key, value) in changes {
        if let Some(name) = key.strip_prefix("icon:") {
            match value {
                Some(symbol) => icons.insert(name.to_string(), symbol.clone()),
                None => icons.remove(name),
            };
        } else if let Some(mut rule) = parse_rule_key(key) {
            for id in rules_by_key.get(key).into_iter().flatten() {
                db::delete_rule(&tx, *id)?;
            }
            if let Some(name) = value {
                rule.category_id = category_id(name)?;
                db::add_rule(&tx, &rule)?;
            }
        } else if let Some(id) = key.strip_prefix("txn:")
            && db::txn(&tx, id)?.is_some()
        {
            match value {
                Some(name) => {
                    db::set_txn_category(&tx, id, Some(category_id(name)?), CategorySource::User)?
                }
                None => db::set_txn_category(&tx, id, None, CategorySource::None)?,
            }
        }
    }
    for (key, value) in changes {
        if let Some(name) = key.strip_prefix("category:")
            && value.is_none()
            && !db::DEFAULT_CATEGORIES
                .iter()
                .any(|(default, _)| *default == name)
        {
            tx.execute(
                "DELETE FROM categories WHERE name = ?1
                 AND NOT EXISTS (SELECT 1 FROM rules WHERE category_id = categories.id)
                 AND NOT EXISTS (SELECT 1 FROM transactions
                                 WHERE category_id = categories.id AND category_source = 'user')",
                [name],
            )?;
        }
    }
    set_category_icons(&tx, &icons)?;
    tx.commit()?;
    if changes.keys().any(|key| !key.starts_with("icon:")) {
        categorize::apply_all(conn)?;
    }
    Ok(())
}

/// One merge against the other devices' files: records local changes, applies
/// remote ones, and returns this device's file to upload and whether the
/// database changed. Clears observed transaction choices when there are no transactions,
/// since that means a new or erased database, not that every choice was
/// removed by hand.
pub fn sync_with(
    conn: &Connection,
    config: &mut Config,
    remote: &[SyncFile],
) -> Result<(Option<SyncFile>, bool)> {
    if config.mode != SyncMode::TwoWay {
        return Ok((None, download(conn, config, remote)?));
    }
    let mut state = config.state.clone();
    if !conn.query_row("SELECT EXISTS(SELECT 1 FROM transactions)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        state.observed.retain(|key, _| !key.starts_with("txn:"));
    }
    let local = snapshot(conn)?;
    let changes = merge(&mut state, &local, remote, &config.device, now_seconds());
    state.observed = if changes.is_empty() {
        local
    } else {
        apply(conn, &changes)?;
        snapshot(conn)?
    };
    config.state = state;
    let file = SyncFile::new(&config.device, config.state.entries.clone());
    Ok((Some(file), !changes.is_empty()))
}

fn download(conn: &Connection, config: &mut Config, remote: &[SyncFile]) -> Result<bool> {
    let files = remote
        .iter()
        .filter(|file| file.version == 1 && file.device != config.device);
    let mut entries = BTreeMap::new();
    match &config.mode {
        SyncMode::DownloadAll => {
            for file in files {
                merge_entries(&mut entries, &file.entries);
            }
        }
        SyncMode::DownloadFrom(id) => {
            let file = files
                .into_iter()
                .find(|f| &f.device == id)
                .context("Selected device has no sync file in this folder.")?;
            entries = file.entries.clone();
        }
        SyncMode::ChooseSource => return Ok(false),
        SyncMode::TwoWay => bail!("expected a download source"),
    }
    let local = snapshot(conn)?;
    let changes = differences(&entries, &local);
    apply(conn, &changes)?;
    let observed = if changes.is_empty() {
        local
    } else {
        snapshot(conn)?
    };
    // Only downloaded keys become observed. Local-only edits can still be shared when two-way sync resumes.
    for key in entries.keys() {
        if let Some(value) = observed.get(key) {
            config.state.observed.insert(key.clone(), value.clone());
        } else {
            config.state.observed.remove(key);
        }
    }
    merge_entries(&mut config.state.entries, &entries);
    Ok(!changes.is_empty())
}

/// After a backup replaced the database: takes its values as already seen, so
/// the next sync brings it up to date with the other devices instead of
/// sending the backup's older values out as new edits.
pub fn adopt_database(conn: &Connection, config: &mut Config, data_dir: &Path) -> Result<()> {
    if config.nextcloud.is_some() {
        config.state.observed = snapshot(conn)?;
        config.save(data_dir)?;
    }
    Ok(())
}

/// A rule's identity, without its category. The pattern goes last because it
/// may contain "|".
pub fn rule_key(r: &Rule) -> String {
    let opt = |c: Option<Cents>| c.map(|c| c.to_string()).unwrap_or_default();
    format!(
        "rule:{}|{}|{}|{}|{}|{}",
        r.field.as_str(),
        r.match_type.as_str(),
        r.account_id.as_deref().unwrap_or_default(),
        opt(r.min_cents),
        opt(r.max_cents),
        r.pattern
    )
}

fn parse_rule_key(key: &str) -> Option<Rule> {
    let p: Vec<&str> = key.strip_prefix("rule:")?.splitn(6, '|').collect();
    if p.len() != 6 || p[5].is_empty() {
        return None;
    }
    Some(Rule {
        id: 0,
        field: RuleField::parse(p[0]),
        match_type: MatchType::parse(p[1]),
        pattern: p[5].to_string(),
        account_id: (!p[2].is_empty()).then(|| p[2].to_string()),
        min_cents: p[3].parse().ok(),
        max_cents: p[4].parse().ok(),
        category_id: 0,
        priority: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    fn entry(value: Option<&str>, time: f64, device: &str) -> Entry {
        Entry {
            value: value.map(String::from),
            time,
            device: device.into(),
        }
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn local_edits_are_stamped_and_newest_remote_wins() {
        let mut state = State {
            observed: map(&[("txn:a", "Dining"), ("txn:b", "Gas")]),
            ..Default::default()
        };
        let local = map(&[("txn:a", "Groceries"), ("txn:b", "Gas")]);
        let remote = SyncFile::new(
            "OTHER",
            [
                ("txn:a".to_string(), entry(Some("Travel"), 50.0, "OTHER")),
                ("txn:b".to_string(), entry(Some("Pets"), 50.0, "OTHER")),
            ]
            .into(),
        );
        let changes = merge(&mut state, &local, &[remote], "ME", 100.0);
        // Ours is newer for txn:a; theirs fills txn:b.
        assert_eq!(state.entries["txn:a"].value.as_deref(), Some("Groceries"));
        assert_eq!(
            changes,
            [("txn:b".to_string(), Some("Pets".to_string()))].into()
        );
    }

    #[test]
    fn removal_syncs_and_ties_go_to_higher_device() {
        let mut state = State {
            observed: map(&[("rule:any|contains||||X", "Gas")]),
            ..Default::default()
        };
        let changes = merge(&mut state, &BTreeMap::new(), &[], "B", 10.0);
        assert!(changes.is_empty());
        assert_eq!(state.entries["rule:any|contains||||X"].value, None);

        let a = entry(Some("x"), 5.0, "A");
        let b = entry(Some("y"), 5.0, "B");
        assert!(b.is_newer_than(&a) && !a.is_newer_than(&b));
    }

    #[test]
    fn reads_the_mac_file_format() {
        // As Swift's JSONEncoder writes it: a cleared value has no "value" key.
        let json = r#"{"version":1,"device":"8F1C","entries":{
            "txn:sfin:1:2":{"value":"Dining","time":1764528911.123456,"device":"8F1C"},
            "rule:any|contains||||A\/B":{"time":1764528900,"device":"8F1C"}}}"#;
        let f: SyncFile = serde_json::from_str(json).unwrap();
        assert_eq!(f.entries["txn:sfin:1:2"].value.as_deref(), Some("Dining"));
        assert_eq!(f.entries["rule:any|contains||||A/B"].value, None);
        let out = serde_json::to_string(&f).unwrap();
        assert!(out.contains(r#""version":1"#) && !out.contains("null"));
    }

    #[test]
    fn rule_keys_round_trip() {
        let r = Rule {
            id: 7,
            field: RuleField::Merchant,
            match_type: MatchType::Regex,
            pattern: "A|B".into(),
            account_id: Some("sfin:1".into()),
            min_cents: Some(-500),
            max_cents: None,
            category_id: 3,
            priority: 2,
        };
        let key = rule_key(&r);
        assert_eq!(key, "rule:merchant|regex|sfin:1|-500||A|B");
        let back = parse_rule_key(&key).unwrap();
        assert_eq!(rule_key(&back), key);
    }

    #[test]
    fn icon_removal_syncs_before_bank_setup() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        set_category_icons(&conn, &map(&[("Dining", "fork.knife")])).unwrap();
        sync_with(&conn, &mut config, &[]).unwrap();
        set_category_icons(&conn, &BTreeMap::new()).unwrap();
        let (file, _) = sync_with(&conn, &mut config, &[]).unwrap();
        assert_eq!(file.unwrap().entries["icon:Dining"].value, None);
        assert!(category_icons(&conn).unwrap().is_empty());
    }

    #[test]
    fn download_modes_do_not_publish_or_stamp_local_edits() {
        let conn = db::open_in_memory().unwrap();
        let mut cfg = Config::for_device("LINUX".into());
        db::add_category(&conn, "Private", CategoryKind::Expense).unwrap();
        let file = |id, value, time| {
            SyncFile::new(
                id,
                [("icon:Dining".into(), entry(Some(value), time, id))].into(),
            )
        };
        let files = [file("WIN", "fork.knife", 1.0), file("MAC", "mug.fill", 2.0)];
        cfg.mode = SyncMode::ChooseSource;
        assert!(sync_with(&conn, &mut cfg, &files).unwrap().0.is_none());
        assert!(category_icons(&conn).unwrap().is_empty());
        cfg.mode = SyncMode::DownloadFrom("WIN".into());
        assert!(sync_with(&conn, &mut cfg, &files).unwrap().0.is_none());
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "fork.knife");
        assert!(sync_with(&conn, &mut cfg, &files[1..]).is_err());
        cfg.mode = SyncMode::DownloadAll;
        let (upload, _) = sync_with(&conn, &mut cfg, &files).unwrap();
        assert!(upload.is_none());
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "mug.fill");
        assert!(!cfg.state.entries.contains_key("category:Private"));
        cfg.mode = SyncMode::TwoWay;
        let upload = sync_with(&conn, &mut cfg, &files).unwrap().0.unwrap();
        assert_eq!(upload.entries["icon:Dining"].time, 2.0);
        assert_eq!(upload.entries["category:Private"].device, "LINUX");
    }

    #[test]
    fn newer_category_kind_preserves_local_id() {
        let conn = db::open_in_memory().unwrap();
        let id = db::add_category(&conn, "Shared", CategoryKind::Expense).unwrap();
        apply(
            &conn,
            &[("category:Shared".into(), Some("income".into()))].into(),
        )
        .unwrap();
        let category = db::categories(&conn)
            .unwrap()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap();
        assert_eq!(category.kind, CategoryKind::Income);
    }

    #[test]
    fn renamed_category_moves_icon_and_keeps_referenced_categories() {
        let a = db::open_in_memory().unwrap();
        let b = db::open_in_memory().unwrap();
        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let id = db::add_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        set_category_icons(&a, &map(&[("Coffee", "mug.fill")])).unwrap();
        let (file, _) = sync_with(&a, &mut ca, &[]).unwrap();
        sync_with(&b, &mut cb, &[file.unwrap()]).unwrap();

        db::rename_category(&a, id, "Cafe").unwrap();
        let (file, _) = sync_with(&a, &mut ca, &[]).unwrap();
        sync_with(&b, &mut cb, &[file.unwrap()]).unwrap();
        assert!(db::category_id(&b, "Coffee").unwrap().is_none());
        assert_eq!(snapshot(&a).unwrap(), snapshot(&b).unwrap());
        assert_eq!(category_icons(&b).unwrap(), map(&[("Cafe", "mug.fill")]));

        let cafe = db::category_id(&b, "Cafe").unwrap().unwrap();
        categorize::add_contains_rule(&b, "LATTE", cafe).unwrap();
        apply(&b, &[("category:Cafe".into(), None)].into()).unwrap();
        assert_eq!(db::category_id(&b, "Cafe").unwrap(), Some(cafe));
        assert_eq!(db::rules(&b).unwrap().len(), 1);
    }

    #[test]
    fn two_databases_converge() {
        let a = db::open_in_memory().unwrap();
        let b = db::open_in_memory().unwrap();
        for conn in [&a, &b] {
            db::upsert_account(conn, &sample_account("acc", "depository", 0)).unwrap();
            db::upsert_txn(
                conn,
                &sample_txn("t1", "acc", "2026-11-01", "CORNER CAFE", -900),
            )
            .unwrap();
        }
        let coffee = db::add_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        db::set_txn_category(&a, "t1", Some(coffee), CategorySource::User).unwrap();
        categorize::add_contains_rule(&a, "CAFE", coffee).unwrap();
        set_category_icons(&a, &map(&[("Coffee", "cup.and.saucer")])).unwrap();

        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let (fa, _) = sync_with(&a, &mut ca, &[]).unwrap();
        let (_, changed) = sync_with(&b, &mut cb, &[fa.unwrap()]).unwrap();
        assert!(changed);

        let coffee_b = db::category_id(&b, "Coffee").unwrap();
        assert!(coffee_b.is_some());
        let t = db::txn(&b, "t1").unwrap().unwrap();
        assert_eq!(
            (t.category_id, t.category_source),
            (coffee_b, CategorySource::User)
        );
        assert_eq!(db::rules(&b).unwrap().len(), 1);
        assert_eq!(category_icons(&b).unwrap()["Coffee"], "cup.and.saucer");
        assert_eq!(snapshot(&a).unwrap(), snapshot(&b).unwrap());

        // Clearing the choice on B clears it on A.
        db::set_txn_category(&b, "t1", None, CategorySource::None).unwrap();
        let (fb, _) = sync_with(&b, &mut cb, &[]).unwrap();
        sync_with(&a, &mut ca, &[fb.unwrap()]).unwrap();
        assert_ne!(
            db::txn(&a, "t1").unwrap().unwrap().category_source,
            CategorySource::User
        );
    }
}
