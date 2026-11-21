//! Finance for Windows. The UI lives in the `finance` binary so the
//! `finance-app` console command stays small.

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
