slint::include_modules!();

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use rusqlite::Connection;
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use windows_sys::Win32::Foundation::HWND;

use finance::cloud_sync::{self, SyncFile, SyncMode};
use finance::model::*;
use finance::nextcloud::{self, Nextcloud, NextcloudAccount};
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
    /// Account filter index → id; 0 is all.
    filter_accounts: Vec<Option<String>>,
    txn_model: Rc<VecModel<TxnRow>>,
    /// Rule offered after a manual pick: (pattern, category id).
    learn: Option<(String, i64)>,
    pending_import: Option<PathBuf>,
    /// Transaction the category picker is open for.
    picker_txn: Option<String>,
    /// Category sync through Nextcloud.
    cloud: cloud_sync::Config,
    peers: BTreeMap<String, String>,
    cloud_busy: bool,
    /// Something changed during a category sync: sync again after it.
    cloud_again: bool,
    cloud_error: Option<String>,
    /// Set to stop a Nextcloud sign-in that waits in the browser.
    login_cancel: Option<Arc<AtomicBool>>,
    /// Minutes since launch, for the periodic category sync.
    ticks: u32,
}

/// Minutes between category syncs while the app is open.
const CLOUD_SYNC_MINUTES: u32 = 5;

/// Handle cloned into every UI callback.
#[derive(Clone)]
struct App {
    ui: slint::Weak<AppWindow>,
    st: Rc<RefCell<State>>,
    busy: Arc<AtomicBool>,
    db_path: Rc<PathBuf>,
    /// Waits a moment after an edit, so a run of edits syncs once.
    cloud_timer: Rc<slint::Timer>,
}

/// `bind!(ui, app, on_x(args) => body, ...)`: one `app` clone per callback.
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
            cloud: cloud_sync::Config::load(&data_dir),
            data_dir,
            month: this_month,
            txn_month: this_month,
            categories: Vec::new(),
            filter_accounts: vec![None],
            txn_model,
            learn: None,
            pending_import: None,
            picker_txn: None,
            peers: BTreeMap::new(),
            cloud_busy: false,
            cloud_again: false,
            cloud_error: None,
            login_cancel: None,
            ticks: 0,
        })),
        busy: Arc::new(AtomicBool::new(false)),
        db_path: Rc::new(db_path),
        cloud_timer: Rc::new(slint::Timer::default()),
    };
    // Start panel (dash, accts, txns, rules, set), for screenshots.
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
        on_pick_category(id) => app.open_picker(&id),
        on_picker_query_changed() => app.refresh_picker(),
        on_picker_choose(index) => app.picker_choose(index),
        on_picker_accept() => app.picker_accept(),
        on_picker_create() => app.picker_create(),
        on_connect_nextcloud() => app.open_nextcloud(),
        on_nextcloud_sign_in() => app.nextcloud_sign_in(),
        on_nextcloud_cancel() => app.nextcloud_cancel(),
        on_change_sync_mode(index) => app.change_sync_mode(index),
        on_cloud_sync_now() => app.cloud_sync(),
        on_change_cloud_folder() => app.open_cloud_folder(),
        on_save_cloud_folder() => app.set_cloud_folder(),
        on_stop_cloud_sync() => app.stop_cloud_sync(),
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

    // Auto sync at launch if due, then checked every minute.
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
    app.cloud_sync();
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

/// Mica behind the whole window; the transparent background shows it outside
/// the content layer. False before Windows 11 22H2.
fn enable_mica(hwnd: HWND) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMSBT_MAINWINDOW, DWMWA_CAPTION_COLOR, DWMWA_COLOR_NONE, DWMWA_SYSTEMBACKDROP_TYPE,
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::Controls::MARGINS;

    let kind = DWMSBT_MAINWINDOW;
    // No caption fill: Mica in the title bar too.
    let caption = DWMWA_COLOR_NONE;
    // -1: backdrop behind the whole client area.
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

/// Without Mica, match the title bar to the window. Re-run on theme change.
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
        let (due, cloud_due) = {
            let mut st = self.st.borrow_mut();
            let _ = st.refresh_bar(&ui);
            st.show_cloud(&ui);
            st.ticks += 1;
            (
                sync_due(&st.conn, ui.get_interval_index()),
                st.ticks.is_multiple_of(CLOUD_SYNC_MINUTES),
            )
        };
        // A bank sync runs a category sync when it finishes.
        if due && !self.syncing() {
            self.start_sync();
        } else if cloud_due {
            self.cloud_sync();
        }
    }

    /// Runs `job` on a thread with its own connection; reports on the UI thread.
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
        let db_path = self.db_path.to_path_buf();
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let result = background(move || db::open(&db_path).and_then(|conn| job(&conn))).await;
            app.busy.store(false, Ordering::SeqCst);
            let ui = app.ui();
            ui.set_busy(false);
            report(&ui, result);
            ui.invoke_navigated(ui.get_panel());
            // Category choices from other devices can be for transactions that just arrived.
            app.cloud_sync();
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
        // Dialog before borrowing state: the timer can fire while it is open.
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
        self.schedule_cloud_sync();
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
        self.schedule_cloud_sync();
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
        self.schedule_cloud_sync();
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
        self.schedule_cloud_sync();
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
        self.schedule_cloud_sync();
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
        self.schedule_cloud_sync();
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

    /// From the Export dialog: check passphrase, then pick a file.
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
            .map_or_default(|n| n.to_string_lossy().to_string());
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
                    let st = &mut *st;
                    if let Err(e) = cloud_sync::adopt_database(&st.conn, &mut st.cloud, &data_dir) {
                        st.cloud_error = Some(format!("{e:#}"));
                    }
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
        self.schedule_cloud_sync();
    }

    fn reset_app(&self) {
        let ui = self.ui();
        if self.syncing() {
            show_error(&ui, "Wait for the sync to finish, then try again.");
            return;
        }
        let mut st = self.st.borrow_mut();
        // Stop syncing first, so the other devices' categories don't come back.
        self.cloud_timer.stop();
        st.stop_cloud_sync();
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
        st.picker_txn = None;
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

    // Category picker

    fn open_picker(&self, txn_id: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let txn = match db::txn(&st.conn, txn_id) {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => return show_error(&ui, e),
        };
        st.picker_txn = Some(txn.id.clone());
        ui.set_picker_title(s(format!(
            "Category for {}",
            categorize::display_name(&txn)
        )));
        ui.set_picker_query(s(""));
        st.refresh_picker(&ui);
        ui.set_dialog(s("category"));
    }

    fn refresh_picker(&self) {
        self.st.borrow().refresh_picker(&self.ui());
    }

    /// `index`: 0 is Uncategorized, else the category's place in the list plus one.
    fn picker_choose(&self, index: i32) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            let Some(txn_id) = st.picker_txn.take() else {
                return;
            };
            close_dialog(&ui);
            if let Err(e) = st.set_category(&ui, &txn_id, index) {
                show_error(&ui, e);
            }
        }
        self.schedule_cloud_sync();
    }

    /// Enter in the search box: the first match, else a new category.
    fn picker_accept(&self) {
        let ui = self.ui();
        match ui.get_picker_rows().iter().find(|r| !r.header) {
            Some(row) => self.picker_choose(row.index),
            None if ui.get_picker_can_create() => self.picker_create(),
            None => {}
        }
    }

    /// Adds a spending category named like the search, and picks it.
    fn picker_create(&self) {
        let ui = self.ui();
        let name = ui.get_picker_query().trim().to_string();
        if name.is_empty() {
            return;
        }
        let index = {
            let mut st = self.st.borrow_mut();
            if let Err(e) = db::add_category(&st.conn, &name, CategoryKind::Expense) {
                close_dialog(&ui);
                st.picker_txn = None;
                return show_error(&ui, e);
            }
            st.refresh_all(&ui);
            st.categories
                .iter()
                .position(|c| c.name == name)
                .map_or(0, |p| p as i32 + 1)
        };
        self.picker_choose(index);
    }

    // Sync between devices

    /// Syncs a moment after an edit, so a run of edits syncs once.
    fn schedule_cloud_sync(&self) {
        let app = self.clone();
        self.cloud_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_secs(2),
            move || app.cloud_sync(),
        );
    }

    /// Shares category edits with the other devices: reads their files, merges
    /// on the UI thread, then uploads this PC's file. Does nothing when sync is off.
    fn cloud_sync(&self) {
        let ui = self.ui();
        let (client, device, two_way) = {
            let mut st = self.st.borrow_mut();
            let Some(account) = st.cloud.nextcloud.clone() else {
                return;
            };
            if st.cloud_busy {
                st.cloud_again = true;
                return;
            }
            match nextcloud_client(account) {
                Ok(client) => {
                    st.cloud_busy = true;
                    st.show_cloud(&ui);
                    (
                        client,
                        st.cloud.device.clone(),
                        st.cloud.mode == SyncMode::TwoWay,
                    )
                }
                Err(e) => {
                    st.cloud_error = Some(format!("{e:#}"));
                    return st.show_cloud(&ui);
                }
            }
        };
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let account = client.account.clone();
            let reader = client.clone();
            let result = match background(move || reader.read(&device, two_way)).await {
                Ok(remote) => match app.merge_cloud(&account, &remote) {
                    Ok(Some(file)) => background(move || client.write(&file)).await,
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            app.finish_cloud_sync(&account, result);
        });
    }

    /// On the UI thread, so no edit lands between reading and applying.
    fn merge_cloud(
        &self,
        account: &NextcloudAccount,
        remote: &[SyncFile],
    ) -> Result<Option<SyncFile>> {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        if st.cloud.nextcloud.as_ref() != Some(account) {
            bail!("sync settings changed");
        }
        st.peers = remote
            .iter()
            .map(|f| {
                (
                    f.device.clone(),
                    f.platform.clone().unwrap_or_else(|| "Device".into()),
                )
            })
            .collect();
        let (file, changed) = cloud_sync::sync_with(&st.conn, &mut st.cloud, remote)?;
        st.cloud.save(&st.data_dir)?;
        if changed {
            st.refresh_all(&ui);
        }
        Ok(file)
    }

    fn finish_cloud_sync(&self, account: &NextcloudAccount, result: Result<()>) {
        let ui = self.ui();
        let again = {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            st.cloud_busy = false;
            if st.cloud.nextcloud.as_ref() == Some(account) {
                st.cloud_error = result
                    .and_then(|()| {
                        if st.cloud.mode != SyncMode::ChooseSource {
                            st.cloud.last_sync = Some(Utc::now().to_rfc3339());
                            st.cloud.save(&st.data_dir)?;
                        }
                        Ok::<(), anyhow::Error>(())
                    })
                    .err()
                    .map(|e| format!("{e:#}"));
            }
            st.show_cloud(&ui);
            std::mem::take(&mut st.cloud_again)
        };
        if again {
            self.cloud_sync();
        }
    }

    fn change_sync_mode(&self, index: i32) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            let Some((mode, _)) = st.sync_options().into_iter().nth(index as usize) else {
                return;
            };
            if st.cloud_busy || mode == st.cloud.mode {
                return st.show_cloud(&ui);
            }
            let old = std::mem::replace(&mut st.cloud.mode, mode);
            let last = st.cloud.last_sync.take();
            if let Err(err) = st.cloud.save(&st.data_dir) {
                st.cloud.mode = old;
                st.cloud.last_sync = last;
                st.show_cloud(&ui);
                return show_error(&ui, err);
            }
            st.cloud_error = None;
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn open_nextcloud(&self) {
        let ui = self.ui();
        ui.set_nc_server(s(""));
        ui.set_nc_folder(s("Finance"));
        ui.set_nc_waiting(false);
        ui.set_dialog_error(s(""));
        ui.set_dialog(s("nextcloud"));
    }

    /// Opens Nextcloud's sign-in page in the browser and waits for approval.
    fn nextcloud_sign_in(&self) {
        let ui = self.ui();
        if ui.get_nc_waiting() {
            return;
        }
        let server = match nextcloud::server_url(&ui.get_nc_server()) {
            Ok(url) => url,
            Err(e) => return ui.set_dialog_error(s(format!("{e:#}"))),
        };
        let folder = ui.get_nc_folder().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        self.st.borrow_mut().login_cancel = Some(cancel.clone());
        ui.set_dialog_error(s(""));
        ui.set_nc_waiting(true);
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let waiting = cancel.clone();
            let result = async move {
                let flow = background(move || nextcloud::start_login(&server)).await?;
                if waiting.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                webbrowser::open(&flow.login).context("could not open the browser")?;
                background(move || nextcloud::finish_login(&flow, &folder, &waiting)).await
            }
            .await;
            if cancel.load(Ordering::SeqCst) {
                // Approved after Cancel: don't leave the app password behind.
                if let Ok(Some((account, password))) = result
                    && let Ok(server) = Nextcloud::new(account, password)
                {
                    std::thread::spawn(move || server.revoke());
                }
                return;
            }
            app.st.borrow_mut().login_cancel = None;
            let ui = app.ui();
            ui.set_nc_waiting(false);
            match result {
                Ok(Some((account, password))) => {
                    close_dialog(&ui);
                    app.set_nextcloud(account, password);
                }
                Ok(None) => {}
                Err(e) => ui.set_dialog_error(s(format!("{e:#}"))),
            }
        });
    }

    fn nextcloud_cancel(&self) {
        if let Some(cancel) = self.st.borrow_mut().login_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        let ui = self.ui();
        ui.set_nc_waiting(false);
        close_dialog(&ui);
    }

    /// Starts syncing through a Nextcloud folder, signed in with an app password for this PC.
    fn set_nextcloud(&self, account: NextcloudAccount, password: String) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let folder = account.folder.clone();
            let saved = secrets::set(nextcloud::PASSWORD_KEY, &password).and_then(|()| {
                st.cloud.nextcloud = Some(account);
                st.cloud.save(&st.data_dir)
            });
            st.cloud_error = None;
            match saved {
                Ok(()) => show_info(
                    &ui,
                    format!(
                        "Connected to Nextcloud. Categories and rules sync through the {folder} folder."
                    ),
                ),
                Err(e) => {
                    st.cloud.nextcloud = None;
                    show_error(&ui, e.context("could not save the Nextcloud sign-in"));
                }
            }
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn open_cloud_folder(&self) {
        let ui = self.ui();
        let Some(account) = &self.st.borrow().cloud.nextcloud else {
            return;
        };
        ui.set_nc_folder(s(&account.folder));
        ui.set_dialog_error(s(""));
        ui.set_dialog(s("cloud-folder"));
    }

    /// Moves sync to another folder in the same account. The merge state stays:
    /// it holds values with their times, which merge with whatever the new
    /// folder has the same way they would in the old one.
    fn set_cloud_folder(&self) {
        let ui = self.ui();
        let folder = nextcloud::folder_path(&ui.get_nc_folder());
        {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let Some(account) = st.cloud.nextcloud.as_mut() else {
                return close_dialog(&ui);
            };
            if account.folder == folder {
                return close_dialog(&ui);
            }
            let old = std::mem::replace(&mut account.folder, folder.clone());
            let last_sync = st.cloud.last_sync.take();
            if let Err(e) = st.cloud.save(&st.data_dir) {
                if let Some(account) = st.cloud.nextcloud.as_mut() {
                    account.folder = old;
                }
                st.cloud.last_sync = last_sync;
                return ui.set_dialog_error(s(format!("could not save the folder: {e:#}")));
            }
            st.peers.clear();
            st.cloud_error = None;
            close_dialog(&ui);
            show_info(
                &ui,
                format!("Categories and rules now sync through the {folder} folder."),
            );
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn stop_cloud_sync(&self) {
        self.cloud_timer.stop();
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        st.stop_cloud_sync();
        st.show_cloud(&ui);
        show_info(&ui, "Stopped syncing with Nextcloud.");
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
        ui.set_category_filter_names(strings(
            ["All categories".to_string(), "Uncategorized".to_string()]
                .into_iter()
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

        // Per group: a subtotal header, then its accounts.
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
        self.show_cloud(ui);
    }

    /// Category picker rows for the search text: Uncategorized, then matches by kind.
    fn refresh_picker(&self, ui: &AppWindow) {
        let query = ui.get_picker_query().trim().to_lowercase();
        let current = self
            .picker_txn
            .as_deref()
            .and_then(|id| db::txn(&self.conn, id).ok().flatten())
            .and_then(|t| t.category_id);
        let mut rows = Vec::new();
        if query.is_empty() {
            rows.push(PickRow {
                index: 0,
                label: s("Uncategorized"),
                header: false,
                selected: current.is_none(),
            });
        }
        let sections = [
            (CategoryKind::Expense, "Spending"),
            (CategoryKind::Income, "Income"),
            (CategoryKind::Transfer, "Transfers"),
        ];
        for (kind, title) in sections {
            let matches: Vec<PickRow> = (self.categories.iter().enumerate())
                .filter(|(_, c)| c.kind == kind && c.name.to_lowercase().contains(&query))
                .map(|(i, c)| PickRow {
                    index: i as i32 + 1,
                    label: s(&c.name),
                    header: false,
                    selected: current == Some(c.id),
                })
                .collect();
            if !matches.is_empty() {
                rows.push(PickRow {
                    label: s(title),
                    header: true,
                    ..Default::default()
                });
                rows.extend(matches);
            }
        }
        let exists = self
            .categories
            .iter()
            .any(|c| c.name.to_lowercase() == query);
        ui.set_picker_can_create(!query.is_empty() && !exists);
        ui.set_picker_rows(model(rows));
    }

    fn sync_options(&self) -> Vec<(SyncMode, String)> {
        let mut options = vec![
            (SyncMode::TwoWay, "Two-way · all devices".into()),
            (SyncMode::DownloadAll, "Download only · all devices".into()),
            (
                SyncMode::ChooseSource,
                "Download only · choose a device…".into(),
            ),
        ];
        let mut peers = self.peers.clone();
        if let SyncMode::DownloadFrom(id) = &self.cloud.mode {
            peers.entry(id.clone()).or_insert_with(|| "Device".into());
        }
        options.extend(peers.into_iter().map(|(id, platform)| {
            let label = format!(
                "Download from {platform} · {}",
                id.split('-').next().unwrap_or(&id)
            );
            (SyncMode::DownloadFrom(id), label)
        }));
        options
    }

    fn show_cloud(&self, ui: &AppWindow) {
        let options = self.sync_options();
        let index = options
            .iter()
            .position(|(mode, _)| mode == &self.cloud.mode)
            .unwrap_or(0);
        ui.set_sync_modes(strings(options.into_iter().map(|(_, label)| label)));
        ui.set_sync_mode_index(index as i32);
        ui.set_this_device(s(format!(
            "Windows · {}",
            self.cloud
                .device
                .split('-')
                .next()
                .unwrap_or(&self.cloud.device)
        )));
        let Some(account) = &self.cloud.nextcloud else {
            ui.set_cloud_on(false);
            ui.set_cloud_syncing(false);
            return;
        };
        let status = if self.cloud_busy {
            "Syncing…".to_string()
        } else if let Some(e) = &self.cloud_error {
            e.clone()
        } else if self.cloud.mode == SyncMode::ChooseSource {
            if self.peers.is_empty() {
                "No other devices found".into()
            } else {
                "Choose a device in Sync mode".into()
            }
        } else {
            match self.cloud.last_sync.as_deref().and_then(age_label) {
                Some((l, _)) if l == "now" => "Synced just now".to_string(),
                Some((l, _)) => format!("Synced {l} ago"),
                None => "Not synced yet".to_string(),
            }
        };
        ui.set_cloud_on(true);
        ui.set_cloud_account(s(format!("{} on {}", account.login_name, account.host())));
        ui.set_cloud_status(s(format!("Folder {} · {status}", account.folder)));
        ui.set_cloud_error(self.cloud_error.is_some() && !self.cloud_busy);
        ui.set_cloud_syncing(self.cloud_busy);
    }

    /// Signs this PC out of Nextcloud, deleting its app password there and
    /// here. Joining again later starts over, with this PC's values as the newest.
    fn stop_cloud_sync(&mut self) {
        if let Some(account) = self.cloud.nextcloud.take() {
            if let Ok(server) = nextcloud_client(account) {
                std::thread::spawn(move || server.revoke());
            }
            let _ = secrets::delete(nextcloud::PASSWORD_KEY);
        }
        self.peers.clear();
        self.cloud = cloud_sync::Config::for_device(self.cloud.device.clone());
        if self.cloud.save(&self.data_dir).is_err() {
            // Without the file, sync is off too.
            let _ = std::fs::remove_file(cloud_sync::Config::path(&self.data_dir));
        }
        self.cloud_error = None;
        self.cloud_again = false;
    }

    /// Manual category; offers it as a rule.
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
                ui.set_learn_text(s(format!("Always put \"{pattern}\" in {}?", c.name)));
                ui.set_learn_visible(true);
                self.learn = Some((pattern, c.id));
            }
        }
        // In place, so the list keeps its scroll position.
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
        // Combo index: 0 is Uncategorized.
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

fn nextcloud_client(account: NextcloudAccount) -> Result<Nextcloud> {
    let password = secrets::get(nextcloud::PASSWORD_KEY)?.context(nextcloud::SIGNED_OUT)?;
    Nextcloud::new(account, password)
}

async fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, receiver) = futures_channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver
        .await
        .context("the background task stopped unexpectedly")?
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

/// Age of an RFC 3339 timestamp: ("5m", 5), ("3h", 180), ("2d", 2880).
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

/// SimpleFIN account type for display.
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

/// "Amex Blue Cash •1005"; no repeated bank ("Discover it Card •3321").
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

/// Opens the data folder with finance.db selected.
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
