use std::sync::mpsc;
use std::time::Instant;

use super::*;
use crate::store::model::{AuthMethod, SessionConfig};
use crate::transport::keys::{Account, KeyKind, generate, write};
use crate::ui::dialogs::session::{SessionDialog, auth_index_for, config_from_fields};

/// Run the main loop until `done`.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn run_loop_for(time: Duration) {
    let end = Instant::now() + time;
    wait_until("the time passes", || Instant::now() >= end);
}

/// A home directory with one unencrypted key, and the key's path.
fn home_with_key() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let account = Account {
        user: "deploy".into(),
        host: "web".into(),
        port: 22,
        jump: None,
    };
    let key = generate(KeyKind::Ed25519, None, "").unwrap();
    let path = write(&home.path().join(".ssh"), &account, &key).unwrap();
    (home, path)
}

pub(in crate::ui) fn the_line_follows_the_path() {
    let (home, path) = home_with_key();
    let field = KeyFileField::with_home(Some(home.path().into()));
    assert_eq!(field.check.status.text(), "No key file chosen.");
    assert!(!field.check.status.has_css_class("error"));

    assert!(tokio::runtime::Handle::try_current().is_err());
    field.set_path("/typed/without/a/runtime");
    assert_eq!(field.check.status.text(), "");

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let shown = collapse_tilde(&path, Some(home.path()));
    assert!(shown.starts_with("~/.ssh/"), "{shown}");
    field.set_path(&format!(" {shown} "));
    assert_eq!(field.path(), shown);
    let says = |text: &str| field.check.status.text() == text;
    wait_until("the key shows", || {
        says("Ed25519 key without a passphrase.")
    });
    assert!(!field.check.status.has_css_class("error"));

    field.set_path("~/.ssh/missing");
    assert!(says(""), "no answer for another path stays");
    wait_until("the file is missing", || says("There is no such file."));
    assert!(field.check.status.has_css_class("error"));
    field.set_path("");
    wait_until("no file is chosen", || says("No key file chosen."));

    field.set_path(&shown);
    let entry = field.entry.downgrade();
    drop(field);
    assert!(entry.upgrade().is_none(), "a waiting check keeps the field");
}

pub(in crate::ui) fn a_stale_answer_is_dropped() {
    let (home, path) = home_with_key();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    let _guard = runtime.enter();
    let field = KeyFileField::with_home(Some(home.path().into()));
    let answers: Rc<RefCell<Vec<Option<bool>>>> = Rc::default();
    let seen = Rc::clone(&answers);
    field.connect_checked(move |file| {
        let is_key = file.map(|file| matches!(file, KeyFile::Key { .. }));
        seen.borrow_mut().push(is_key);
    });

    // Every look waits behind this one.
    let (release, gate) = mpsc::channel::<()>();
    let blocker = runtime.spawn_blocking(move || gate.recv());
    field.set_path("~/.ssh/missing");
    run_loop_for(SETTLE * 2);
    field.set_path(path.to_str().unwrap());
    run_loop_for(SETTLE * 2);
    assert!(answers.borrow().iter().all(Option::is_none));
    answers.borrow_mut().clear();
    drop(release);
    wait_until("the answer arrives", || !answers.borrow().is_empty());
    run_loop_for(SETTLE);
    assert_eq!(*answers.borrow(), [Some(true)]);
    assert!(blocker.is_finished());
}

pub(in crate::ui) fn the_dialog_shows_and_keeps_the_key_file() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let (_home, path) = home_with_key();
    let path = path.to_str().unwrap();
    let stored = SessionConfig {
        id: 7,
        auth_method: Some(AuthMethod::Password),
        key_path: Some(path.into()),
        ..Default::default()
    };
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
    let w = &dialog.widgets;
    let saved = || config_from_fields(&w.fields(&dialog.base), &[], &[]).key_path;
    assert!(!w.key_file.widget().get_visible());
    assert_eq!(w.key_file.path(), path);
    assert_eq!(saved().as_deref(), Some(path));

    w.auth.set_selected(auth_index_for(Some(&AuthMethod::Key)));
    assert!(w.key_file.widget().get_visible());
    let passphrase = &w.secrets[1].entry;
    assert!(passphrase.is_sensitive());
    wait_until("no passphrase is needed", || !passphrase.is_sensitive());
    w.key_file.set_path("/nonexistent-wayterm-key");
    assert!(passphrase.is_sensitive(), "one may be needed");
    assert_eq!(saved().as_deref(), Some("/nonexistent-wayterm-key"));

    passphrase.set_text("typed");
    w.key_file.set_path(path);
    let status = &w.key_file.check.status;
    wait_until("the key shows", || !status.text().is_empty());
    assert!(passphrase.is_sensitive(), "what was typed stays editable");
    w.key_file.set_path("");
    assert_eq!(saved(), None);
    dialog.modal.window.close();
}
