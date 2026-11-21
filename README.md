# Finance for Windows

Personal finance app in Rust for Windows 11. It shows balances and spending and categorizes transactions automatically. The window uses the Windows 11 look: a Mica backdrop around the edge, a navigation pane, Fluent controls, and light or dark mode to match Windows. Mica follows the Transparency effects setting in Windows.

For Linux, use [Finance for Linux](https://github.com/maxgreene123/finance-app). For iPhone and Mac, use [Finance for iPhone and Mac](https://github.com/maxgreene123/finance-app-osx). They all read the same data.

## Setup

1. On [SimpleFIN Bridge](https://bridge.simplefin.org) ($1.50/month), add your banks and create an app connection. Copy the **setup token**.
2. Open Finance, paste the token, and select **Connect**.

The Bridge refreshes about once a day and returns at most 90 days of history. For older history, import OFX, QFX, or CSV files in **Accounts**. When a bank needs a new sign-in, select **Fix**.

## Categories

The first match wins: your manual choice, your rules, transfers, then the built-in merchant rules in `src/categorize/defaults.rs`. When you change a category by hand, Finance offers to make it a rule. Transfers don't count as spending.

## Data

Finance keeps everything in `Documents\finance-data\finance.db`, an unencrypted SQLite file. Set `FINANCE_DATA_DIR` to use a different folder. The SimpleFIN key is kept in Windows Credential Manager.

To move to another computer, open **Settings** and export a backup. This saves a passphrase-encrypted `.finbak` file. On the other computer, import it. Importing replaces that computer's data. Its old data is saved to `backups\` first.

## Command line

The installer adds a `finance-app` command to your PATH. Run `finance-app help` to list its commands: `sync`, `import`, `accounts`, `export-backup`, and more.

## Develop

```powershell
cargo run --release              # app
cargo run --bin finance-app help # command line
cargo test
```

Needs Rust (MSVC toolchain) and Visual Studio Build Tools with the C++ workload and a Windows SDK.

The app is `finance.exe` (`src/main.rs`, `src/gui.rs`, and the Slint UI in `ui/`). The command line is `finance-app.exe` (`src/bin/finance-app.rs`). It doesn't include the UI, so it stays small.

## Build

```powershell
powershell -ExecutionPolicy Bypass -File scripts\release.ps1
```

This builds `dist\finance_<version>_x64-setup.exe`. The installer is not code signed, so on first run click **More info**, then **Run anyway**.
