//! Command line for both binaries. No arguments opens the app.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::model::format_money;
use crate::simplefin::Bridge;
use crate::{backup, cloud_sync, db, import, sync};

/// Opens the app: (database, database path, data folder).
pub type OpenApp = fn(Connection, PathBuf, PathBuf) -> Result<()>;

pub fn run(open_app: OpenApp) -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // "connect" and "--connect" both work.
    let cmd = args.first().map_or("", |a| a.trim_start_matches("--"));
    let arg = |usage: &str| args.get(1).context(format!("usage: finance-app {usage}"));
    let data_dir = db::data_dir()?;
    if let Some(old) = db::adopt_legacy_data(&data_dir)? {
        eprintln!(
            "Moved your data to {}. The old copy in {} can be deleted.",
            data_dir.display(),
            old.display()
        );
    }
    let db_path = db::db_path(&data_dir);
    match cmd {
        "" => open_app(db::open(&db_path)?, db_path, data_dir),
        "sync" => {
            let conn = db::open(&db_path)?;
            println!(
                "{}",
                sync::sync_all(&conn, &Bridge::connected()?)?.summary()
            );
            Ok(())
        }
        "connect" => {
            let token = arg("connect <simplefin-setup-token>")?;
            println!("{}", sync::connect(&db::open(&db_path)?, token)?);
            Ok(())
        }
        "import" => {
            let path = arg("import <file> [account-id]")?;
            let conn = db::open(&db_path)?;
            let r = import::import_file(&conn, Path::new(path), args.get(2).map(String::as_str))?;
            println!(
                "{}: {} added, {} already present",
                r.account_id, r.added, r.skipped
            );
            Ok(())
        }
        "export-backup" => {
            let out = arg("export-backup <file.finbak> [--no-connection]")?;
            let conn = db::open(&db_path)?;
            let include = !args.iter().any(|a| a == "--no-connection");
            let summary =
                backup::export(&conn, &data_dir, Path::new(out), &passphrase()?, include)?;
            println!("exported {} to {out}", summary.describe());
            Ok(())
        }
        "import-backup" => {
            let file = arg("import-backup <file.finbak>")?;
            let mut conn = db::open(&db_path)?;
            let (summary, safety) =
                backup::import(&mut conn, &data_dir, Path::new(file), &passphrase()?)?;
            cloud_sync::adopt_database(&conn, &mut cloud_sync::Config::load(&data_dir), &data_dir)?;
            println!(
                "imported {}; previous data saved to {}",
                summary.describe(),
                safety.display()
            );
            Ok(())
        }
        "recategorize" => {
            sync::post_process(&db::open(&db_path)?)?;
            println!("re-applied transfer detection and rules");
            Ok(())
        }
        "accounts" => {
            for a in db::accounts(&db::open(&db_path)?)? {
                let balance = format_money(a.balance_cents);
                println!("{}\t{} {}\t{balance}", a.id, a.institution, a.name);
            }
            Ok(())
        }
        _ => {
            println!(
                "finance-app                              open the app\n\
                 finance-app connect <token>              connect SimpleFIN Bridge\n\
                 finance-app sync                         sync all banks\n\
                 finance-app import <file> [account-id]   import OFX/QFX/CSV\n\
                 finance-app accounts                     list account ids\n\
                 finance-app recategorize                 re-run rules on all transactions\n\
                 finance-app export-backup <file> [--no-connection]\n\
                 finance-app import-backup <file>         replace all data with a backup\n\
                 \n\
                 Backup passphrase: FINANCE_BACKUP_PASSPHRASE, or typed when asked.\n\
                 Data folder: {} (override with FINANCE_DATA_DIR)",
                data_dir.display()
            );
            Ok(())
        }
    }
}

/// From FINANCE_BACKUP_PASSPHRASE, else one line from stdin.
fn passphrase() -> Result<String> {
    if let Ok(p) = std::env::var("FINANCE_BACKUP_PASSPHRASE") {
        return Ok(p);
    }
    eprint!("Backup passphrase: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}
