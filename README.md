# Finance for Windows

Personal finance app in Rust for Windows 11. It shows balances and spending and categorizes transactions automatically. It has a Windows 11 design with Mica and follows light and dark mode.

Also available for [Linux](https://github.com/maxgreene123/finance-app) and [iPhone and Mac](https://github.com/maxgreene123/finance-app-osx). All versions use the same data.

## Setup

1. On [SimpleFIN Bridge](https://bridge.simplefin.org) ($1.50/month), add your banks and create an app connection. Copy the **setup token**.
2. Open Finance, paste the token, and select **Connect**.

The Bridge refreshes about once a day and keeps 90 days of history. For older history, import OFX, QFX, or CSV files in **Accounts**. When a bank needs a new sign-in, select **Fix**.

## Categories

The first match wins: your manual choice, your rules, transfers, then the built-in rules in `src/categorize/defaults.rs`. When you change a category by hand, Finance offers to make it a rule. Transfers don't count as spending.

## Data

Data is in `Documents\finance-data\finance.db`, an unencrypted SQLite file. Set `FINANCE_DATA_DIR` to use another folder. The SimpleFIN key is in Windows Credential Manager.

To move to another computer, export a backup in **Settings**. This saves a passphrase-encrypted `.finbak` file. Import it on the other computer. Importing replaces that computer's data, after saving a copy to `backups\`.

## Command line

The installer adds `finance-app` to your PATH. Run `finance-app help` for the commands, such as `sync`, `import`, and `export-backup`.

## Develop

```powershell
cargo run --release               # app
cargo run --bin finance-app help  # command line
cargo test
```

Needs Rust (MSVC) and Visual Studio Build Tools with C++ and a Windows SDK. The app is `src/main.rs`, `src/gui.rs`, and `ui/`. The command line, `src/bin/finance-app.rs`, leaves out the UI.

## Build

```powershell
powershell -ExecutionPolicy Bypass -File scripts\release.ps1   # dist\finance_<version>_x64-setup.exe
```

The installer is unsigned. On first run, click **More info**, then **Run anyway**.
