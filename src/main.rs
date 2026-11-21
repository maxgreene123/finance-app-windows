// finance.exe. No console in release builds, so startup errors go to a
// message box; `finance-app.exe` is the console command.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gui;

fn main() {
    if let Err(e) = finance::cli::run(gui::run) {
        if std::env::args().len() > 1 {
            eprintln!("error: {e:#}");
        } else {
            rfd::MessageDialog::new()
                .set_title("Finance")
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("{e:#}"))
                .show();
        }
        std::process::exit(1);
    }
}
