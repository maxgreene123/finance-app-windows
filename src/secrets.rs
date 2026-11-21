//! Windows Credential Manager storage.
//! The SimpleFIN access URL never touches SQLite.
//!
//! Each value is read from Credential Manager at most once per process and then
//! kept in memory, so a locked keyring prompts at most once per launch.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};

const SERVICE: &str = "finance-app";

pub const SIMPLEFIN_ACCESS_URL: &str = "simplefin_access_url";

/// key → value as last read or written (`None` = known to be absent).
fn cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember(key: &str, value: Option<String>) {
    if let Ok(mut c) = cache().lock() {
        c.insert(key.to_string(), value);
    }
}

pub fn get(key: &str) -> Result<Option<String>> {
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(key).cloned()) {
        return Ok(hit);
    }
    let entry = keyring::Entry::new(SERVICE, key)?;
    let value = match entry.get_password() {
        Ok(v) => Some(v),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => return Err(e).with_context(|| format!("reading {key} from Windows Credential Manager")),
    };
    remember(key, value.clone());
    Ok(value)
}

pub fn set(key: &str, value: &str) -> Result<()> {
    keyring::Entry::new(SERVICE, key)?
        .set_password(value)
        .with_context(|| format!("saving {key} to Windows Credential Manager"))?;
    remember(key, Some(value.to_string()));
    Ok(())
}

pub fn delete(key: &str) -> Result<()> {
    match keyring::Entry::new(SERVICE, key)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {
            remember(key, None);
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
