// finance-app.exe: the console command. With no arguments it starts
// finance.exe from the same folder.
use std::process::Command;

fn main() {
    let open_app: finance::cli::OpenApp = |_, _, _| {
        let app = std::env::current_exe()?.with_file_name("finance.exe");
        Command::new(app).spawn()?;
        Ok(())
    };
    if let Err(e) = finance::cli::run(open_app) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
