slint::include_modules!();

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use rusqlite::Connection;
use slint::winit_030::{WinitWindowAccessor, winit};
use windows_sys::Win32::Foundation::HWND;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use finance::model::*;
use finance::simplefin::{self, Bridge};
use finance::{backup, categorize, db, import, secrets, sync};

const INTERVAL_HOURS: [i64; 5] = [0, 1, 6, 12, 24];
const DEFAULT_INTERVAL: usize = 2;
const META_INTERVAL: &str = "sync_interval_hours";

struct State {
    conn: Connection,
    data_dir: PathBuf,
    month: NaiveDate,
    txn_month: NaiveDate,
    categories: Vec<Category>,
    /// Account filter index → account id (0 = all).
    filter_accounts: Vec<Option<String>>,
    txn_model: Rc<VecModel<TxnRow>>,
    /// Rule offered after a manual categorization: (pattern, category id).
    learn: Option<(String, i64)>,
    pending_import: Option<PathBuf>,
}

/// Handle cloned into every UI callback.
#[derive(Clone)]
struct App {
    ui: slint::Weak<AppWindow>,
    st: Rc<RefCell<State>>,
    busy: Arc<AtomicBool>,
    db_path: Rc<PathBuf>,
}

/// `bind!(ui, app, on_x(args) => body, ...)` gives each callback its own `app` clone.
macro_rules! bind {
    ($ui:ident, $app:ident, $($on:ident($($arg:pat_param),*) => $body:expr),* $(,)?) => {$({
        let $app = $app.clone();
        $ui.$on(move |$($arg),*| $body);
    })*};
}

pub fn run(conn: Connection, db_path: PathBuf, data_dir: PathBuf) -> Result<()> {
    let ui = AppWindow::new()?;
    let this_month = first_of_month(Local::now().date_naive());
    let txn_model = Rc::new(VecModel::<TxnRow>::default());
    ui.set_txns(ModelRc::from(txn_model.clone()));
    let app = App {
        ui: ui.as_weak(),
        st: Rc::new(RefCell::new(State {
            conn,
            data_dir,
            month: this_month,
            txn_month: this_month,
            categories: Vec::new(),
            filter_accounts: vec![None],
            txn_model,
            learn: None,
            pending_import: None,
        })),
        busy: Arc::new(AtomicBool::new(false)),
        db_path: Rc::new(db_path),
    };
    // Open on a given panel (dash, accts, txns, rules, set); handy for screenshots.
    if let Ok(p) = std::env::var("FINANCE_START_PANEL") {
        ui.set_panel(s(p));
    }
    {
        let mut st = app.st.borrow_mut();
        st.load_settings(&ui);
        st.refresh_all(&ui);
        if db::accounts(&st.conn)?.is_empty() && !ui.get_sfin_connected() {
            ui.set_panel(s("welcome"));
        }
    }

    bind!(ui, app,
        on_theme_changed() => color_title_bar(&app.ui()),
        on_navigated(_) => app.refresh_all(),
        on_month_prev() => app.shift_month(-1),
        on_month_next() => app.shift_month(1),
        on_txn_month_prev() => app.shift_txn_month(-1),
        on_txn_month_next() => app.shift_txn_month(1),
        on_txn_filters_changed() => app.refresh_txns(),
        on_sync_now() => app.start_sync(),
        on_link_bank() => app.open_bridge("Add banks on SimpleFIN Bridge, then come back and select Sync now."),
        on_relink(_) => app.open_bridge("Fix the connection on SimpleFIN Bridge (usually a new sign-in), then select Sync now."),
        on_open_bridge() => app.open_bridge("Opened SimpleFIN Bridge in your browser."),
        on_toggle_hidden(id) => app.toggle_hidden(&id),
        on_import_file(target) => app.import_file(&target),
        on_set_category(id, index) => app.set_category(&id, index),
        on_learn_accept() => app.learn_accept(),
        on_learn_dismiss() => app.learn_dismiss(),
        on_add_rule() => app.add_rule(),
        on_delete_rule(id) => app.delete_rule(id.into()),
        on_reapply_rules() => app.reapply_rules(),
        on_add_category() => app.add_category(),
        on_rename_category() => app.rename_category(),
        on_save_settings() => app.save_settings(),
        on_connect_simplefin() => app.connect_simplefin(),
        on_disconnect_simplefin() => app.disconnect_simplefin(),
        on_export_backup() => app.export_backup(),
        on_import_backup() => app.import_backup(),
        on_cancel_import() => app.cancel_import(),
        on_confirm_import() => app.confirm_import(),
        on_reset_app() => app.reset_app(),
        on_open_data_folder() => app.open_data_folder(),
        on_export_csv() => app.export_csv(),
    );

    // Auto sync: at launch if due, then checked every minute.
    if sync_due(&app.st.borrow().conn, ui.get_interval_index()) {
        app.start_sync();
    }
    let timer = slint::Timer::default();
    {
        let app = app.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(60),
            move || app.tick(),
        );
    }

    ui.show()?;
    // The winit window only exists once the event loop runs.
    let weak = ui.as_weak();
    slint::spawn_local(async move {
        let Some(ui) = weak.upgrade() else { return };
        if let Ok(w) = ui.window().winit_window().await {
            if let Some(hwnd) = hwnd(&w)
                && enable_mica(hwnd)
            {
                ui.set_backdrop(true);
            } else {
                color_title_bar(&ui);
            }
        }
    })?;
    slint::run_event_loop()?;
    ui.hide()?;
    Ok(())
}

fn hwnd(w: &winit::window::Window) -> Option<HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
        _ => None,
    }
}

/// Puts the Windows 11 Mica backdrop behind the whole window. The window
/// background is transparent with `backdrop`, so Mica shows in the title bar,
/// the navigation pane, and around the content. Returns false before
/// Windows 11 22H2, which has no system backdrops.
fn enable_mica(hwnd: HWND) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMSBT_MAINWINDOW, DWMWA_CAPTION_COLOR, DWMWA_COLOR_NONE, DWMWA_SYSTEMBACKDROP_TYPE,
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::Controls::MARGINS;

    let kind = DWMSBT_MAINWINDOW;
    // No caption fill, so the title bar shows Mica like the rest of the frame.
    let caption = DWMWA_COLOR_NONE;
    // -1 margins: DWM draws the backdrop behind the entire client area.
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    // SAFETY: a live HWND owned by this window, 4-byte values, and a MARGINS struct.
    unsafe {
        let ok = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&raw const kind).cast(),
            size_of_val(&kind) as u32,
        ) == 0
            && DwmExtendFrameIntoClientArea(hwnd, &margins) == 0;
        if ok {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR as u32,
                (&raw const caption).cast(),
                size_of_val(&caption) as u32,
            );
        }
        ok
    }
}

/// Without Mica: gives the title bar the window's background color so it
/// blends in. Also re-run after a light/dark switch; Mica follows by itself.
fn color_title_bar(ui: &AppWindow) {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DwmSetWindowAttribute};

    if ui.get_backdrop() {
        return;
    }
    let c = ui.get_title_bar_color();
    // COLORREF is 0x00BBGGRR.
    let color = u32::from(c.blue()) << 16 | u32::from(c.green()) << 8 | u32::from(c.red());
    if let Some(Some(hwnd)) = ui.window().with_winit_window(hwnd) {
        // SAFETY: a live HWND owned by this window and a 4-byte COLORREF.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR as u32,
                (&raw const color).cast(),
                size_of::<u32>() as u32,
            );
        }
    }
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.unwrap()
    }

    fn syncing(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn refresh_all(&self) {
        self.st.borrow_mut().refresh_all(&self.ui());
    }

    fn refresh_txns(&self) {
        let ui = self.ui();
        if let Err(e) = self.st.borrow().refresh_txns(&ui) {
            show_error(&ui, e);
        }
    }

    fn shift_month(&self, n: i32) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        st.month = add_months(st.month, n);
        if let Err(e) = st.refresh_dashboard(&ui) {
            show_error(&ui, e);
        }
    }

    fn shift_txn_month(&self, n: i32) {
        {
            let mut st = self.st.borrow_mut();
            st.txn_month = add_months(st.txn_month, n);
        }
        self.refresh_txns();
    }

    fn tick(&self) {
        let ui = self.ui();
        let due = {
            let st = self.st.borrow();
            let _ = st.refresh_bar(&ui);
            sync_due(&st.conn, ui.get_interval_index())
        };
        if due && !self.syncing() {
            self.start_sync();
        }
    }

    /// Runs network work on a thread with its own connection, then reports
    /// and refreshes on the UI thread.
    fn spawn_job<F>(&self, label: &str, job: F)
    where
        F: FnOnce(&Connection) -> Result<String> + Send + 'static,
    {
        let ui = self.ui();
        if self.busy.swap(true, Ordering::SeqCst) {
            show_info(&ui, "Already syncing…");
            return;
        }
        ui.set_busy(true);
        show_info(&ui, label);
        let weak = self.ui.clone();
        let busy = self.busy.clone();
        let db_path = self.db_path.to_path_buf();
        std::thread::spawn(move || {
            let result = db::open(&db_path).and_then(|conn| job(&conn));
            busy.store(false, Ordering::SeqCst);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_busy(false);
                report(&ui, result);
                ui.invoke_navigated(ui.get_panel());
            });
        });
    }

    fn start_sync(&self) {
        self.spawn_job("Syncing with SimpleFIN…", |conn| {
            let report = sync::sync_all(conn, &Bridge::connected()?)?;
            Ok(format!("Sync done · {}", report.summary()))
        });
    }

    fn open_bridge(&self, msg: &str) {
        let ui = self.ui();
        match webbrowser::open(simplefin::BRIDGE_URL) {
            Ok(()) => show_info(&ui, msg),
            Err(e) => show_error(
                &ui,
                format!("could not open {}: {e}", simplefin::BRIDGE_URL),
            ),
        }
    }

    fn toggle_hidden(&self, id: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let result = db::account(&st.conn, id)
            .and_then(|a| a.context("account not found"))
            .and_then(|a| db::set_account_hidden(&st.conn, &a.id, !a.hidden));
        if let Err(e) = result {
            show_error(&ui, e);
        }
        st.refresh_all(&ui);
    }

    fn import_file(&self, target: &str) {
        let ui = self.ui();
        // File dialogs run before borrowing state: the timer may fire while they are open.
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import transactions")
            .add_filter("Bank files", &["ofx", "qfx", "qbo", "csv"])
            .pick_file()
        else {
            return;
        };
        let mut st = self.st.borrow_mut();
        let target = (!target.is_empty()).then_some(target);
        report(
            &ui,
            import::import_file(&st.conn, &path, target).map(|r| {
                format!(
                    "Imported {}: {} added, {} already present.",
                    path.display(),
                    r.added,
                    r.skipped
                )
            }),
        );
        st.refresh_all(&ui);
    }

    fn set_category(&self, txn_id: &str, index: i32) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        if let Err(e) = st.set_category(&ui, txn_id, index) {
            show_error(&ui, e);
        }
    }

    fn learn_accept(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        if let Some((pattern, category_id)) = st.learn.take() {
            report(
                &ui,
                categorize::add_contains_rule(&st.conn, &pattern, category_id).map(|n| {
                    format!("Rule added for \"{pattern}\" · {n} other transactions updated.")
                }),
            );
        }
        ui.set_learn_visible(false);
        st.refresh_all(&ui);
    }

    fn learn_dismiss(&self) {
        self.st.borrow_mut().learn = None;
        self.ui().set_learn_visible(false);
    }

    fn add_rule(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let pattern = ui.get_rule_pattern().trim().to_string();
        let Some(cat) = st.categories.get(ui.get_rule_category() as usize).cloned() else {
            return;
        };
        if pattern.is_empty() {
            show_error(&ui, "Enter text the description should contain.");
            return;
        }
        match categorize::add_contains_rule(&st.conn, &pattern, cat.id) {
            Ok(n) => {
                show_info(&ui, format!("Rule added · {n} transactions updated."));
                ui.set_rule_pattern(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
    }

    fn delete_rule(&self, id: i64) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let result = db::delete_rule(&st.conn, id).and_then(|_| categorize::apply_all(&st.conn));
        report(
            &ui,
            result.map(|n| format!("Rule deleted · {n} transactions updated.")),
        );
        st.refresh_all(&ui);
    }

    fn reapply_rules(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        report(
            &ui,
            sync::post_process(&st.conn)
                .map(|_| "Rules re-applied. Categories you set by hand were kept."),
        );
        st.refresh_all(&ui);
    }

    fn add_category(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let name = ui.get_category_name().trim().to_string();
        if name.is_empty() {
            return;
        }
        let kind = [
            CategoryKind::Expense,
            CategoryKind::Income,
            CategoryKind::Transfer,
        ][ui.get_category_kind().clamp(0, 2) as usize];
        match db::add_category(&st.conn, &name, kind) {
            Ok(_) => {
                show_info(&ui, format!("Category \"{name}\" added."));
                ui.set_category_name(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
    }

    fn rename_category(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let name = ui.get_category_name().trim().to_string();
        let Some(cat) = st.categories.get(ui.get_category_pick() as usize).cloned() else {
            return;
        };
        if name.is_empty() {
            show_error(&ui, "Type the new name in the Category name field first.");
            return;
        }
        match db::rename_category(&st.conn, cat.id, &name) {
            Ok(()) => {
                show_info(&ui, format!("Renamed \"{}\" to \"{name}\".", cat.name));
                ui.set_category_name(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
    }

    fn save_settings(&self) {
        let ui = self.ui();
        let hours = INTERVAL_HOURS
            .get(ui.get_interval_index() as usize)
            .unwrap_or(&INTERVAL_HOURS[DEFAULT_INTERVAL]);
        let result = db::meta_set(&self.st.borrow().conn, META_INTERVAL, &hours.to_string());
        report(&ui, result.map(|_| "Automatic sync updated."));
    }

    fn connect_simplefin(&self) {
        let ui = self.ui();
        let token = ui.get_setup_token().trim().to_string();
        if token.is_empty() {
            show_error(&ui, "Paste the setup token from SimpleFIN Bridge first.");
            return;
        }
        ui.set_setup_token(s(""));
        ui.set_sfin_connected(false);
        let weak = self.ui.clone();
        self.spawn_job("Connecting to SimpleFIN…", move |conn| {
            let msg = sync::connect(conn, &token)?;
            let _ = weak.upgrade_in_event_loop(|ui| {
                ui.set_sfin_connected(true);
                if ui.get_panel() == "welcome" {
                    ui.set_panel(s("dash"));
                }
            });
            Ok(msg)
        });
    }

    /// Confirmed in the Disconnect dialog.
    fn disconnect_simplefin(&self) {
        let ui = self.ui();
        match secrets::delete(secrets::SIMPLEFIN_ACCESS_URL) {
            Ok(()) => {
                ui.set_sfin_connected(false);
                show_info(
                    &ui,
                    "Disconnected. To reconnect, create a new setup token on SimpleFIN Bridge.",
                );
            }
            Err(e) => show_error(&ui, e),
        }
    }

    /// From the Export backup dialog: checks the passphrase, then asks where to save.
    fn export_backup(&self) {
        let ui = self.ui();
        let pass = ui.get_dialog_passphrase().to_string();
        if pass.chars().count() < backup::MIN_PASSPHRASE {
            ui.set_dialog_error(s(format!(
                "Enter a passphrase of at least {} characters.",
                backup::MIN_PASSPHRASE
            )));
            return;
        }
        let name = format!(
            "finance-backup-{}.{}",
            Local::now().format("%Y-%m-%d"),
            backup::EXTENSION
        );
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export backup")
            .set_file_name(&name)
            .add_filter("Finance backup", &[backup::EXTENSION])
            .save_file()
        else {
            return;
        };
        close_dialog(&ui);
        let st = self.st.borrow();
        let result = backup::export(
            &st.conn,
            &st.data_dir,
            &path,
            &pass,
            ui.get_include_connection(),
        );
        report(
            &ui,
            result.map(|summary| {
                format!(
                    "Exported {} to {}. Keep the file and passphrase private: together they unlock your bank data.",
                    summary.describe(),
                    path.display()
                )
            }),
        );
    }

    fn import_backup(&self) {
        let ui = self.ui();
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import backup")
            .add_filter("Finance backup", &[backup::EXTENSION])
            .pick_file()
        else {
            return;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.st.borrow_mut().pending_import = Some(path);
        ui.set_import_pending(s(name));
        ui.set_dialog_passphrase(s(""));
        ui.set_dialog_error(s(""));
        ui.set_dialog(s("import"));
    }

    fn cancel_import(&self) {
        self.st.borrow_mut().pending_import = None;
        let ui = self.ui();
        ui.set_import_pending(s(""));
        close_dialog(&ui);
    }

    fn confirm_import(&self) {
        let ui = self.ui();
        if self.syncing() {
            ui.set_dialog_error(s("Wait for the sync to finish, then try again."));
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            let Some(path) = st.pending_import.clone() else {
                return;
            };
            let pass = ui.get_dialog_passphrase().to_string();
            let data_dir = st.data_dir.clone();
            match backup::import(&mut st.conn, &data_dir, &path, &pass) {
                Ok((summary, safety)) => {
                    st.pending_import = None;
                    ui.set_import_pending(s(""));
                    close_dialog(&ui);
                    if ui.get_panel() == "welcome" {
                        ui.set_panel(s("dash"));
                    }
                    show_info(
                        &ui,
                        format!(
                            "Imported {}. Your previous data was saved to {}.",
                            summary.describe(),
                            safety.display()
                        ),
                    );
                }
                Err(e) => {
                    ui.set_dialog_error(s(format!("{e:#}")));
                    return;
                }
            }
        }
        if let Ok(v) = secrets::get(secrets::SIMPLEFIN_ACCESS_URL) {
            ui.set_sfin_connected(v.is_some());
        }
        ui.invoke_navigated(ui.get_panel());
    }

    /// Confirmed in the Delete all data dialog.
    fn reset_app(&self) {
        let ui = self.ui();
        if self.syncing() {
            show_error(&ui, "Wait for the sync to finish, then try again.");
            return;
        }
        let mut st = self.st.borrow_mut();
        let result = (|| -> Result<()> {
            // Close the database before deleting it.
            st.conn = db::open_in_memory()?;
            db::wipe_files(&st.data_dir, true)?;
            secrets::delete(secrets::SIMPLEFIN_ACCESS_URL)?;
            st.conn = db::open(&self.db_path)?;
            Ok(())
        })();
        let this_month = first_of_month(Local::now().date_naive());
        st.month = this_month;
        st.txn_month = this_month;
        st.learn = None;
        st.pending_import = None;
        ui.set_setup_token(s(""));
        ui.set_import_pending(s(""));
        ui.set_search(s(""));
        ui.set_account_filter(0);
        ui.set_category_filter(0);
        ui.set_learn_visible(false);
        st.load_settings(&ui);
        st.refresh_all(&ui);
        match result {
            Ok(()) => {
                ui.set_panel(s("welcome"));
                show_info(
                    &ui,
                    "All data was deleted. Finance is back to its first-run state.",
                );
            }
            Err(e) => show_error(&ui, e),
        }
    }

    fn open_data_folder(&self) {
        let ui = self.ui();
        let dir = self.st.borrow().data_dir.clone();
        report(
            &ui,
            reveal_in_file_manager(&dir).map(|_| format!("Opened {}", dir.display())),
        );
    }

    fn export_csv(&self) {
        let ui = self.ui();
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("transactions.csv")
            .save_file()
        else {
            return;
        };
        let result = export_csv(&self.st.borrow().conn, &path);
        report(
            &ui,
            result.map(|n| format!("Exported {n} transactions to {}.", path.display())),
        );
    }
}

impl State {
    fn refresh_all(&mut self, ui: &AppWindow) {
        if let Err(e) = self.try_refresh_all(ui) {
            show_error(ui, e);
        }
    }

    fn try_refresh_all(&mut self, ui: &AppWindow) -> Result<()> {
        self.categories = db::categories(&self.conn)?;
        let names = || self.categories.iter().map(|c| c.name.clone());
        let uncategorized = || std::iter::once("Uncategorized".to_string());
        ui.set_category_names(strings(uncategorized().chain(names())));
        ui.set_category_filter_names(strings(
            std::iter::once("All categories".to_string())
                .chain(uncategorized())
                .chain(names()),
        ));
        ui.set_rule_category_names(strings(names()));
        self.refresh_bar(ui)?;
        self.refresh_dashboard(ui)?;
        self.refresh_accounts(ui)?;
        self.refresh_txns(ui)?;
        self.refresh_rules(ui)
    }

    fn refresh_bar(&self, ui: &AppWindow) -> Result<()> {
        let net = db::net_worth(&self.conn)?;
        ui.set_net_label(s(format_money_short(net)));
        ui.set_net_negative(net < 0);
        let items = db::items(&self.conn)?;
        let (label, warn) = if items.iter().any(|i| i.status != "ok") {
            ("A bank needs attention".to_string(), true)
        } else {
            match db::meta_get(&self.conn, "last_sync")?.and_then(|t| age_label(&t)) {
                Some((l, _)) if l == "now" => ("Updated just now".to_string(), false),
                Some((l, mins)) => (
                    format!("Updated {l} ago"),
                    mins > 24 * 60 && !items.is_empty(),
                ),
                None if items.is_empty() => ("Not connected".to_string(), false),
                None => ("Never synced".to_string(), false),
            }
        };
        ui.set_sync_label(s(label));
        ui.set_sync_warning(warn);
        Ok(())
    }

    fn refresh_dashboard(&self, ui: &AppWindow) -> Result<()> {
        let (from, to) = (self.month, month_end(self.month));
        ui.set_month_label(s(self.month.format("%B %Y").to_string()));
        let spend = db::spending_by_category(&self.conn, from, to)?;
        let max = spend.first().map_or(1, |c| c.spent_cents.max(1));
        ui.set_spending(model(
            spend
                .iter()
                .take(12)
                .map(|c| SpendRow {
                    category: s(&c.name),
                    amount: s(format_money(c.spent_cents)),
                    fraction: c.spent_cents as f32 / max as f32,
                })
                .collect(),
        ));
        let cf = db::cashflow(&self.conn, from, to)?;
        ui.set_income(s(format_money(cf.income)));
        ui.set_outflow(s(format_money(cf.spending)));
        ui.set_net(s(format_money(cf.income - cf.spending)));
        ui.set_cashflow_negative(cf.income < cf.spending);

        // Each group: a header row with its subtotal, then its accounts.
        let accounts: Vec<Account> = db::accounts(&self.conn)?
            .into_iter()
            .filter(|a| !a.hidden)
            .collect();
        let mut rows = Vec::new();
        for group in AccountGroup::ALL {
            let members: Vec<&Account> = accounts
                .iter()
                .filter(|a| AccountGroup::of(a) == group)
                .collect();
            if members.is_empty() {
                continue;
            }
            let total: Cents = members.iter().map(|a| a.balance_cents).sum();
            rows.push(AccountRow {
                is_header: true,
                label: s(group.label()),
                balance: s(format_money(total)),
                negative: total < 0,
                ..Default::default()
            });
            rows.extend(members.iter().map(|a| AccountRow {
                id: s(&a.id),
                label: s(institution_and_account(a)),
                balance: s(format_money(a.balance_cents)),
                negative: a.balance_cents < 0,
                ..Default::default()
            }));
        }
        ui.set_dash_accounts(model(rows));
        ui.set_net_worth(s(format_money(db::net_worth(&self.conn)?)));
        let recent = db::list_txns(
            &self.conn,
            &db::TxnFilter {
                limit: Some(10),
                ..Default::default()
            },
        )?;
        ui.set_recent(model(
            recent.iter().map(|r| self.txn_row(r, true)).collect(),
        ));
        Ok(())
    }

    fn refresh_accounts(&mut self, ui: &AppWindow) -> Result<()> {
        let items: HashMap<String, Item> = db::items(&self.conn)?
            .into_iter()
            .map(|i| (i.item_id.clone(), i))
            .collect();
        let accounts = db::accounts(&self.conn)?;
        let mut rows = Vec::new();
        let mut last_group = None;
        for a in &accounts {
            let group = (&a.institution, &a.item_id);
            if last_group != Some(group) {
                let (status, detail) = match a.item_id.as_ref().and_then(|id| items.get(id)) {
                    Some(i) => {
                        let detail = match (&i.error, i.status.as_str()) {
                            (Some(e), status) if status != "ok" => e.clone(),
                            _ => i
                                .last_sync
                                .as_deref()
                                .and_then(age_label)
                                .map_or("never synced".to_string(), |(l, _)| {
                                    format!("synced {l} ago")
                                }),
                        };
                        (i.status.clone(), detail)
                    }
                    None => ("file".to_string(), "imported from files".to_string()),
                };
                rows.push(AccountRow {
                    is_header: true,
                    item_id: s(a.item_id.as_deref().unwrap_or_default()),
                    label: s(&a.institution),
                    detail: s(detail),
                    status: s(status),
                    ..Default::default()
                });
                last_group = Some(group);
            }
            rows.push(AccountRow {
                id: s(&a.id),
                label: s(account_label(a)),
                detail: s(kind_label(&a.kind)),
                balance: s(format_money(a.balance_cents)),
                negative: a.balance_cents < 0,
                hidden: a.hidden,
                ..Default::default()
            });
        }
        // Connections whose accounts haven't arrived yet.
        for i in items.values() {
            if !accounts
                .iter()
                .any(|a| a.item_id.as_deref() == Some(&i.item_id))
            {
                rows.push(AccountRow {
                    is_header: true,
                    item_id: s(&i.item_id),
                    label: s(&i.institution_name),
                    detail: s(i.error.as_deref().unwrap_or("waiting for first sync")),
                    status: s(&i.status),
                    ..Default::default()
                });
            }
        }
        ui.set_account_rows(model(rows));
        self.filter_accounts = std::iter::once(None)
            .chain(accounts.iter().map(|a| Some(a.id.clone())))
            .collect();
        ui.set_account_names(strings(
            std::iter::once("All accounts".to_string())
                .chain(accounts.iter().map(institution_and_account)),
        ));
        if ui.get_account_filter() as usize >= self.filter_accounts.len() {
            ui.set_account_filter(0);
        }
        Ok(())
    }

    fn refresh_txns(&self, ui: &AppWindow) -> Result<()> {
        let search = ui.get_search().to_string();
        // A search covers all dates.
        let all_time = !search.trim().is_empty();
        let category_id = match ui.get_category_filter() {
            0 => None,
            1 => Some(None),
            n => self.categories.get(n as usize - 2).map(|c| Some(c.id)),
        };
        let filter = db::TxnFilter {
            from: (!all_time).then_some(self.txn_month),
            to: (!all_time).then(|| month_end(self.txn_month)),
            account_id: self
                .filter_accounts
                .get(ui.get_account_filter() as usize)
                .cloned()
                .flatten(),
            category_id,
            search: all_time.then_some(search),
            limit: None,
        };
        let rows = db::list_txns(&self.conn, &filter)?;
        let (mut income, mut spending) = (0, 0);
        for t in rows.iter().map(|r| &r.txn).filter(|t| !t.is_transfer) {
            if t.amount_cents > 0 {
                income += t.amount_cents;
            } else {
                spending -= t.amount_cents;
            }
        }
        let uncategorized = rows.iter().filter(|r| r.txn.category_id.is_none()).count();
        ui.set_txn_month_label(s(if all_time {
            "all dates".to_string()
        } else {
            self.txn_month.format("%B %Y").to_string()
        }));
        ui.set_txn_footer(s(format!(
            "{} transactions · income {} · spending {} · {uncategorized} uncategorized · transfers aren't counted",
            rows.len(),
            format_money(income),
            format_money(spending),
        )));
        self.txn_model.set_vec(
            rows.iter()
                .map(|r| self.txn_row(r, false))
                .collect::<Vec<_>>(),
        );
        Ok(())
    }

    fn refresh_rules(&self, ui: &AppWindow) -> Result<()> {
        let names: HashMap<i64, &str> = self
            .categories
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();
        let rows = db::rules(&self.conn)?
            .iter()
            .map(|r| {
                let mut d = format!("{} \"{}\"", r.match_type.as_str(), r.pattern);
                if r.field != RuleField::Any {
                    d = format!("{} {d}", r.field.as_str());
                }
                if let Some(acc) = &r.account_id {
                    d += &format!(" in {acc}");
                }
                RuleRow {
                    id: r.id as i32,
                    description: s(d),
                    category: s(names.get(&r.category_id).copied().unwrap_or_default()),
                }
            })
            .collect();
        ui.set_rules(model(rows));
        Ok(())
    }

    fn load_settings(&self, ui: &AppWindow) {
        ui.set_data_dir(s(self.data_dir.display().to_string()));
        let hours: Option<i64> = db::meta_get(&self.conn, META_INTERVAL)
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok());
        let index = INTERVAL_HOURS
            .iter()
            .position(|h| Some(*h) == hours)
            .unwrap_or(DEFAULT_INTERVAL);
        ui.set_interval_index(index as i32);
        match secrets::get(secrets::SIMPLEFIN_ACCESS_URL) {
            Ok(v) => ui.set_sfin_connected(v.is_some()),
            Err(e) => show_error(ui, e),
        }
    }

    /// Sets a transaction's category by hand and offers to make it a rule.
    fn set_category(&mut self, ui: &AppWindow, txn_id: &str, index: i32) -> Result<()> {
        let cat = (index > 0)
            .then(|| self.categories.get(index as usize - 1).cloned())
            .flatten();
        db::set_txn_category(
            &self.conn,
            txn_id,
            cat.as_ref().map(|c| c.id),
            CategorySource::User,
        )?;
        let t = db::txn(&self.conn, txn_id)?.context("transaction not found")?;
        self.learn = None;
        ui.set_learn_visible(false);
        if let Some(c) = &cat {
            let pattern = categorize::learn_pattern(&t);
            if !pattern.is_empty() {
                ui.set_learn_text(s(format!(
                    "Always put \"{pattern}\" in {}?",
                    c.name
                )));
                ui.set_learn_visible(true);
                self.learn = Some((pattern, c.id));
            }
        }
        // Update the row in place so the list keeps its scroll position.
        for i in 0..self.txn_model.row_count() {
            if let Some(mut row) = self.txn_model.row_data(i)
                && row.id == txn_id
            {
                row.category_index = index;
                row.category = s(cat.as_ref().map_or("Uncategorized", |c| c.name.as_str()));
                self.txn_model.set_row_data(i, row);
            }
        }
        self.refresh_dashboard(ui)
    }

    fn txn_row(&self, r: &db::TxnListRow, short_date: bool) -> TxnRow {
        let t = &r.txn;
        // Combo index: 0 = Uncategorized, then categories in order.
        let category_index = t
            .category_id
            .and_then(|id| self.categories.iter().position(|c| c.id == id))
            .map_or(0, |p| p as i32 + 1);
        TxnRow {
            id: s(&t.id),
            date: s(t
                .date
                .format(if short_date { "%m/%d" } else { "%m/%d/%y" })
                .to_string()),
            name: s(categorize::display_name(t)),
            account: s(&r.account_label),
            category: s(r.category_name.as_deref().unwrap_or("Uncategorized")),
            category_index,
            amount: s(format_money(t.amount_cents)),
            inflow: t.amount_cents > 0,
            pending: t.pending,
            transfer: t.is_transfer,
        }
    }
}

fn sync_due(conn: &Connection, interval_index: i32) -> bool {
    let hours = INTERVAL_HOURS
        .get(interval_index as usize)
        .copied()
        .unwrap_or(0);
    if hours == 0 || db::items(conn).map_or(true, |i| i.is_empty()) {
        return false;
    }
    match db::meta_get(conn, "last_sync")
        .ok()
        .flatten()
        .and_then(|t| age_label(&t))
    {
        Some((_, mins)) => mins >= hours * 60,
        None => true,
    }
}

fn first_of_month(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap()
}

fn add_months(d: NaiveDate, n: i32) -> NaiveDate {
    let total = d.year() * 12 + d.month0() as i32 + n;
    NaiveDate::from_ymd_opt(total.div_euclid(12), total.rem_euclid(12) as u32 + 1, 1).unwrap()
}

fn month_end(d: NaiveDate) -> NaiveDate {
    add_months(d, 1) - Duration::days(1)
}

/// Time since an RFC 3339 timestamp: ("5m", 5), ("3h", 180), ("2d", 2880).
fn age_label(ts: &str) -> Option<(String, i64)> {
    let t = DateTime::parse_from_rfc3339(ts).ok()?.with_timezone(&Utc);
    let mins = (Utc::now() - t).num_minutes().max(0);
    let label = match mins {
        0 => "now".to_string(),
        m if m < 60 => format!("{m}m"),
        m if m < 60 * 24 => format!("{}h", m / 60),
        m => format!("{}d", m / (60 * 24)),
    };
    Some((label, mins))
}

fn s(v: impl AsRef<str>) -> SharedString {
    SharedString::from(v.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    model(v.into_iter().map(SharedString::from).collect())
}

/// SimpleFIN account type as shown under the account name.
fn kind_label(kind: &str) -> String {
    match kind {
        "depository" => "Bank account".to_string(),
        "credit" => "Credit card".to_string(),
        "investment" => "Investment".to_string(),
        "loan" => "Loan".to_string(),
        k => {
            let mut c = k.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        }
    }
}

fn account_label(a: &Account) -> String {
    match &a.mask {
        Some(m) if !m.is_empty() => format!("{} •{m}", a.name),
        _ => a.name.clone(),
    }
}

/// "Amex Blue Cash •1005", without repeating the bank ("Discover it Card •3321").
fn institution_and_account(a: &Account) -> String {
    let inst = short_institution(&a.institution);
    let label = account_label(a);
    if label.to_lowercase().starts_with(&inst.to_lowercase()) {
        label
    } else {
        format!("{inst} {label}")
    }
}

fn show_error(ui: &AppWindow, e: impl Display) {
    ui.set_message(s(format!("{e:#}")));
    ui.set_message_error(true);
}

fn show_info(ui: &AppWindow, msg: impl AsRef<str>) {
    ui.set_message(s(msg));
    ui.set_message_error(false);
}

fn close_dialog(ui: &AppWindow) {
    ui.set_dialog(s(""));
    ui.set_dialog_passphrase(s(""));
    ui.set_dialog_error(s(""));
}

fn report(ui: &AppWindow, result: Result<impl AsRef<str>>) {
    match result {
        Ok(msg) => show_info(ui, msg),
        Err(e) => show_error(ui, e),
    }
}

/// Opens the data folder in File Explorer with finance.db selected.
fn reveal_in_file_manager(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let db = db::db_path(dir);
    let mut cmd = Command::new("explorer");
    if db.exists() {
        cmd.arg(format!("/select,{}", db.display()));
    } else {
        cmd.arg(dir);
    }
    cmd.spawn()
        .with_context(|| format!("opening {} in the file manager", dir.display()))?;
    Ok(())
}

fn export_csv(conn: &Connection, path: &Path) -> Result<usize> {
    let rows = db::list_txns(conn, &db::TxnFilter::default())?;
    let mut w = csv::Writer::from_path(path)?;
    w.write_record([
        "date",
        "account",
        "description",
        "merchant",
        "category",
        "amount",
        "pending",
        "transfer",
        "notes",
    ])?;
    for r in &rows {
        let t = &r.txn;
        w.write_record([
            t.date.to_string(),
            r.account_label.clone(),
            t.name.clone(),
            t.merchant_name.clone().unwrap_or_default(),
            r.category_name.clone().unwrap_or_default(),
            format!("{:.2}", t.amount_cents as f64 / 100.0),
            t.pending.to_string(),
            t.is_transfer.to_string(),
            t.notes.clone().unwrap_or_default(),
        ])?;
    }
    w.flush()?;
    Ok(rows.len())
}
