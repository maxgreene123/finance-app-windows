//! Finance for Windows: balances, spending, and automatic categorization.
//! The app window lives in the `finance` binary (src/main.rs) so the
//! `finance-app` console command doesn't carry the UI.

pub mod backup;
pub mod categorize;
pub mod cli;
pub mod db;
pub mod import;
pub mod model;
pub mod secrets;
pub mod simplefin;
pub mod sync;
pub mod transfers;
