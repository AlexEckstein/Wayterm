use std::cell::RefCell;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{DirBuilder, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gio, glib};

use crate::hotkeys::HotkeyEngine;
use crate::store::SessionStore;
use crate::ui::{MainWindow, tray};

pub const APP_ID: &str = "com.alex-eckstein.wayterm";

/// The argument that marks a relaunched instance (doc 08 §Wayland).
const RELAUNCHED: &str = "--relaunched";

/// What a relaunched instance writes once its display is open.
const READY: &[u8] = b"ready\n";

/// How long a relaunched instance waits for the bus to drop the name of the
/// one before it, whose process is gone by then.
const NAME_WAIT: Duration = Duration::from_secs(5);

pub fn run() -> glib::ExitCode {
    crate::logging::init();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Wayterm starting");
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if take_relaunched(&mut args)
        && let Err(err) = take_over()
    {
        tracing::error!(error = %err, "cannot take over from the running Wayterm");
        crate::logging::flush();
        return glib::ExitCode::FAILURE;
    }
    install_tokio_runtime();
    let app = gtk4::Application::builder().application_id(APP_ID).build();
    // Local copies of files opened from an SFTP sidebar (doc 07 §Opening
    // files) do not outlive the run, nor a run that was killed.
    app.connect_startup(|_| crate::ui::panels::sftp_sidebar::discard_edit_copies());
    app.connect_shutdown(|_| crate::ui::panels::sftp_sidebar::discard_edit_copies());
    app.connect_activate(|app| build_ui(app, &default_db_path()));
    let code = app.run_with_args_os(&args);
    tracing::info!("Wayterm shutting down");
    // Last, so the shutdown line and anything still buffered reach the
    // log file before the process exits.
    crate::logging::flush();
    code
}

/// Start `program` as the instance that takes over from this one, under
/// `GDK_BACKEND=x11`, and block until it has opened its display. Keep the
/// returned end of the hand-over open until this process exits: the new
/// instance waits for that. On an error nothing is left running.
pub(crate) fn start_successor(
    program: &Path,
    args: &[OsString],
    ready_within: Duration,
) -> Result<UnixStream, String> {
    let (ours, theirs) =
        UnixStream::pair().map_err(|err| format!("no channel to the new instance: {err}"))?;
    let mut successor = Command::new(program)
        .args(args.iter().filter(|arg| *arg != RELAUNCHED))
        .arg(RELAUNCHED)
        .env("GDK_BACKEND", "x11")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .spawn()
        .map_err(|err| format!("{} could not be started: {err}", program.display()))?;
    let mut said = [0; READY.len()];
    let heard = ours
        .set_read_timeout(Some(ready_within))
        .and_then(|()| (&ours).read_exact(&mut said));
    if heard.is_ok() && said == READY {
        return Ok(ours);
    }
    // One still starting would otherwise appear later, unasked.
    let _ = successor.kill();
    let status = successor.wait();
    Err(match (heard, status) {
        (Err(err), _) if err.kind() == io::ErrorKind::WouldBlock => {
            format!("the new instance did not open its display within {ready_within:?}")
        }
        (_, Ok(status)) => {
            format!("the new instance stopped before it could open its display ({status})")
        }
        (_, Err(err)) => format!("the new instance was lost: {err}"),
    })
}

/// Whether these are a relaunched instance's arguments. The mark is taken
/// out: nothing else knows it.
fn take_relaunched(args: &mut Vec<OsString>) -> bool {
    let count = args.len();
    args.retain(|arg| arg != RELAUNCHED);
    args.len() < count
}

/// The new instance's half of [`start_successor`], over the stdin it was
/// given. It fails if the display cannot be opened, which leaves the old
/// instance running.
fn take_over() -> Result<(), Box<dyn Error>> {
    gtk4::init()?;
    let channel = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    // Without a session bus no instance holds the name.
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok();
    wait_for_predecessor(&channel, bus.as_ref(), APP_ID)?;
    Ok(())
}

/// Say over `channel` that this instance is ready, then wait until the old
/// one is gone. It saves the open tabs as it shuts down, so they can only be
/// read after that; and while it holds `name`, starting would only raise its
/// window and exit.
fn wait_for_predecessor(
    mut channel: &UnixStream,
    bus: Option<&gio::DBusConnection>,
    name: &str,
) -> io::Result<()> {
    channel.write_all(READY)?;
    // The other end closes with its process.
    io::copy(&mut channel, &mut io::sink())?;
    // The bus drops the name only once it has seen that process go.
    if let Some(bus) = bus {
        let deadline = Instant::now() + NAME_WAIT;
        while is_owned(bus, name) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

fn is_owned(bus: &gio::DBusConnection, name: &str) -> bool {
    bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&(name,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
    )
    .ok()
    .and_then(|reply| reply.get::<(bool,)>())
    .is_some_and(|(owned,)| owned)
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
    data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// [`data_dir`] from the two variables. An empty or relative
/// `XDG_DATA_HOME` counts as unset, as the XDG Base Directory Specification
/// says: it would put the sessions under whatever directory Wayterm was
/// started in.
fn data_dir_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    xdg_data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home.map(|home| PathBuf::from(home).join(".local/share")))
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
        // The database is in the data directory, and imported icons are too.
        let data = db.parent().unwrap_or(db);
        crate::ui::icons::register_icons(&display, data);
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
    use std::io::{BufRead, BufReader};
    use std::process::Child;

    use super::*;

    /// A `dbus-daemon` of the test's own; `None` where there is none.
    struct PrivateBus {
        daemon: Child,
        address: String,
    }

    impl PrivateBus {
        fn start() -> Option<Self> {
            let spawned = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut daemon = spawned
                .inspect_err(|err| eprintln!("skipping: no dbus-daemon ({err})"))
                .ok()?;
            let mut address = String::new();
            BufReader::new(daemon.stdout.take()?)
                .read_line(&mut address)
                .ok()?;
            Some(Self {
                daemon,
                address: address.trim().to_string(),
            })
        }

        fn connect(&self) -> gio::DBusConnection {
            gio::DBusConnection::for_address_sync(
                &self.address,
                gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                gio::Cancellable::NONE,
            )
            .expect("connect to the private bus")
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// An exiting instance leaves two traces, its end of the hand-over and
    /// its name on the bus, which the bus may drop before or after the other.
    #[test]
    fn a_relaunched_instance_waits_for_the_one_before_it() {
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        for channel_closes_first in [true, false] {
            let (old, new) = (bus.connect(), bus.connect());
            old.call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(APP_ID, 4u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
            )
            .expect("the old instance's name");
            let (mut old_end, new_end) = UnixStream::pair().unwrap();
            let successor =
                thread::spawn(move || wait_for_predecessor(&new_end, Some(&new), APP_ID));

            let mut said = [0; 6];
            old_end
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            old_end.read_exact(&mut said).expect("a word from it");
            assert_eq!(&said, b"ready\n");
            let still_waiting = |why: &str| {
                thread::sleep(Duration::from_millis(300));
                assert!(!successor.is_finished(), "{why}");
            };
            still_waiting("went ahead beside the running instance");
            if channel_closes_first {
                drop(old_end);
                still_waiting("went ahead while the name was still taken");
                old.close_sync(gio::Cancellable::NONE).unwrap();
            } else {
                old.close_sync(gio::Cancellable::NONE).unwrap();
                still_waiting("went ahead while the old process was still there");
                drop(old_end);
            }
            successor.join().unwrap().expect("the hand-over");
        }
    }

    #[test]
    fn an_instance_that_never_gets_ready_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ >'{}'; exec sleep 30", pid_file.display());
        let args = ["-c".into(), script.into()];
        let started = Instant::now();
        let error = start_successor(Path::new("/bin/sh"), &args, Duration::from_secs(2))
            .expect_err("it never said it was ready");
        assert!(error.contains("did not open its display"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let process = Path::new("/proc").join(pid.trim());
        assert!(!process.exists(), "left running");
    }

    #[test]
    fn the_relaunch_mark_is_kept_from_the_application() {
        let mut args: Vec<OsString> = ["wayterm", "--relaunched"].map(Into::into).into();
        assert!(take_relaunched(&mut args));
        assert_eq!(args, ["wayterm"]);
        assert!(!take_relaunched(&mut args));
    }

    #[test]
    fn an_empty_or_relative_xdg_data_home_counts_as_unset() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            data_dir_from(xdg.map(Into::into), home.map(Into::into))
        };
        let home = Some("/home/u");
        assert_eq!(dir(Some("/data"), home), Path::new("/data/wayterm"));
        for unset in [None, Some(""), Some("share"), Some("./share")] {
            assert_eq!(
                dir(unset, home),
                Path::new("/home/u/.local/share/wayterm"),
                "{unset:?}"
            );
        }
        assert_eq!(dir(Some(""), None), Path::new("./wayterm"));
    }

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
        // The imported icons are those beside this database, not those of
        // whoever runs the test.
        let display = gtk4::gdk::Display::default().expect("display");
        let icons = gtk4::IconTheme::for_display(&display).search_path();
        let account = crate::ui::icons::custom_icon_dir();
        assert!(!icons.contains(&account), "the account's icons are on it");
        assert!(icons.contains(&data.path().join("icons")));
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
