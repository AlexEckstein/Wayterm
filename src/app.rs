use std::cell::RefCell;
use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

use crate::hotkeys::HotkeyEngine;
use crate::store::SessionStore;
use crate::ui::{MainWindow, tray};

pub const APP_ID: &str = "com.alex-eckstein.wayterm";

pub fn run() -> glib::ExitCode {
    crate::logging::init();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Wayterm starting");
    install_tokio_runtime();
    let app = gtk4::Application::builder().application_id(APP_ID).build();
    // Local copies of files opened from an SFTP sidebar (doc 07 §Opening
    // files) do not outlive the run, nor a run that was killed.
    app.connect_startup(|_| crate::ui::panels::sftp_sidebar::discard_edit_copies());
    app.connect_shutdown(|_| crate::ui::panels::sftp_sidebar::discard_edit_copies());
    app.connect_activate(|app| build_ui(app, &default_db_path()));
    let code = app.run();
    tracing::info!("Wayterm shutting down");
    // Last, so the shutdown line and anything still buffered reach the
    // log file before the process exits.
    crate::logging::flush();
    code
}

/// Enter a process-wide multi-threaded tokio runtime on the GTK main
/// thread, so `tokio::spawn` works from GTK callbacks. Both the runtime and
/// its guard are leaked on purpose: they must outlive every connection.
fn install_tokio_runtime() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    std::mem::forget(runtime.enter());
    std::mem::forget(runtime);
}

/// `$XDG_DATA_HOME/wayterm` (default `~/.local/share/wayterm`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wayterm")
}

/// `$XDG_DATA_HOME/wayterm/wayterm.sqlite3`, in a directory made, and
/// kept, private to its owner.
pub fn default_db_path() -> PathBuf {
    let dir = data_dir();
    // Best effort: opening the store reports an unusable path.
    let _ = private_dir(&dir);
    dir.join("wayterm.sqlite3")
}

/// Create `dir` if it is missing and set it to mode 0700, one made by an
/// earlier version included: the store in it names hosts and users, and
/// its macros can hold typed passwords (doc 09 §Database).
fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, Permissions::from_mode(0o700))
}

/// Build the main window over the store at `db`. A second launch, or a
/// click on a notification, activates the running application again: that
/// shows the window it has.
fn build_ui(app: &gtk4::Application, db: &Path) {
    if tray::present_main_window(app) {
        return;
    }
    if let Some(display) = gtk4::gdk::Display::default() {
        crate::ui::icons::register_icons(&display);
    }
    // Every window's title bar (and the compositor's, via the toplevel
    // icon) shows the app icon; `register_icons` embeds it.
    gtk4::Window::set_default_icon_name(APP_ID);
    let store = Rc::new(SessionStore::open(db).expect("failed to open session store"));

    // Compiled-in defaults first, then the user's customized rows (doc 11).
    let mut hotkeys = HotkeyEngine::new();
    match hotkeys.load_from_db(&store) {
        Ok(report) if !report.applied.is_empty() || !report.skipped.is_empty() => {
            tracing::info!(
                applied = report.applied.len(),
                skipped = report.skipped.len(),
                displaced = %report.displaced.join(", "),
                "loaded custom hotkeys"
            )
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "failed to load custom hotkeys"),
    }

    let main_window = MainWindow::new(app, store.clone(), Rc::new(RefCell::new(hotkeys)));
    let window = main_window.window();
    let tray_available = match tray::init_tray(app) {
        Ok(handle) => {
            let available = handle.availability();
            // The handle keeps the D-Bus service alive with the window.
            crate::ui::widgets::set_data(window, "wayterm-tray-handle", handle);
            available
        }
        Err(err) => {
            // Headless: closing the window quits.
            tracing::info!(error = %err, "tray unavailable; close will quit");
            Rc::new(std::cell::Cell::new(false))
        }
    };
    tray::install_close_handler(window, tray_available, store);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_directory_is_private_new_or_not() {
        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        let home = tempfile::tempdir().unwrap();

        let fresh = home.path().join("share/wayterm");
        private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);

        let older = home.path().join("older");
        std::fs::create_dir(&older).unwrap();
        std::fs::set_permissions(&older, Permissions::from_mode(0o755)).unwrap();
        private_dir(&older).unwrap();
        assert_eq!(mode(&older), 0o700);
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(crate) mod gtk_tests {
    use gtk4::gio;

    use super::*;
    use crate::ui::settings::backup::IMPORT_OFFERED_KEY;

    /// A second launch, or a click on a notification, activates the running
    /// application. That brings back the one window, hidden in the tray with
    /// a dialog still open or not, and builds no other.
    pub(crate) fn a_second_activation_brings_back_the_window() {
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.activate-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        let data = tempfile::tempdir().expect("temp dir");
        let db = data.path().join("wayterm.sqlite3");
        // Or the first launch opens Settings with its offer to import.
        SessionStore::open(&db)
            .expect("store")
            .set_setting(IMPORT_OFFERED_KEY, "1")
            .unwrap();

        build_ui(&app, &db);
        let window = app.active_window().expect("the main window");
        build_ui(&app, &db);
        assert_eq!(
            app.windows(),
            std::slice::from_ref(&window),
            "a second window"
        );

        // Closed to the tray, with a dialog still open.
        let dialog = gtk4::Window::builder()
            .modal(true)
            .transient_for(&window)
            .build();
        dialog.present();
        window.set_visible(false);
        build_ui(&app, &db);
        assert_eq!(app.windows(), std::slice::from_ref(&window));
        assert!(window.is_visible(), "the window stayed hidden");
        assert!(dialog.is_visible(), "the dialog went away");

        dialog.destroy();
        window.destroy();
    }
}
