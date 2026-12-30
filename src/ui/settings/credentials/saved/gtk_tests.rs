//! Widget checks; they need a display and run from `ui::gtk_tests`.

use std::sync::Arc;
use std::time::Duration;

use super::tests::{save, store_with_session, stored};
use super::*;
use crate::transport::credentials::tests::{FakeKeyring, saved};
use crate::ui::settings::gtk_tests::{descendants, wait_for};

fn texts(widget: &impl IsA<gtk4::Widget>) -> Vec<String> {
    let mut labels: Vec<gtk4::Label> = Vec::new();
    descendants(widget.upcast_ref(), &mut labels);
    let visible = labels.iter().filter(|label| label.get_visible());
    visible.map(|label| label.text().to_string()).collect()
}

fn shows(widget: &impl IsA<gtk4::Widget>, text: &str) -> bool {
    texts(widget).iter().any(|shown| shown == text)
}

fn button(widget: &impl IsA<gtk4::Widget>, label: &str) -> gtk4::Button {
    let mut buttons: Vec<gtk4::Button> = Vec::new();
    descendants(widget.upcast_ref(), &mut buttons);
    buttons
        .into_iter()
        .find(|button| button.label().as_deref() == Some(label))
        .unwrap_or_else(|| panic!("no {label} button"))
}

/// Once the change dialog is up, type into its two fields, then `finish`.
fn in_change_dialog(new: [&'static str; 2], finish: impl Fn(&gtk4::Window) + 'static) {
    glib::timeout_add_local(Duration::from_millis(10), move || {
        let dialog = gtk4::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk4::Window>().ok())
            .find(|window| {
                window.title().as_deref() == Some("Change saved credential") && window.is_visible()
            });
        let Some(dialog) = dialog else {
            return glib::ControlFlow::Continue;
        };
        let mut entries: Vec<gtk4::PasswordEntry> = Vec::new();
        descendants(dialog.upcast_ref(), &mut entries);
        assert_eq!(entries.len(), 2);
        for (entry, text) in entries.iter().zip(new) {
            assert!(!entry.shows_peek_icon());
            entry.set_text(text);
        }
        finish(&dialog);
        glib::ControlFlow::Break
    });
}

pub(in crate::ui) fn the_table_changes_and_forgets() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let (store, id) = store_with_session();
    let fake = Arc::new(FakeKeyring::default());
    save(&fake, &id, "prod-db", "password");
    let section = section(Rc::new(store), saved(&fake));
    let window = gtk4::Window::builder().child(&section).build();
    assert!(!shows(&section, "prod-db"), "listed before it was in view");
    window.present();
    wait_for(|| shows(&section, "prod-db"));
    assert!(shows(&section, "SSH password"));
    assert!(!texts(&section).iter().any(|t| t.contains("test-secret")));

    in_change_dialog(["typed", "typed"], |dialog| {
        button(dialog, "OK").emit_clicked();
    });
    button(&section, "Change").emit_clicked();
    wait_for(|| shows(&section, "Changed the SSH password for prod-db."));
    assert_eq!(stored(&fake, &id, "password").unwrap(), b"typed");

    // Saved while another page is shown.
    section.set_visible(false);
    save(&fake, &id, "prod-db", "key_passphrase");
    section.set_visible(true);
    wait_for(|| shows(&section, "Key passphrase"));

    // Forgotten elsewhere since it was listed: said so, and the row goes.
    let entries = saved(&fake).list().unwrap();
    let password = entries.iter().find(|e| e.secret_type() == "password");
    saved(&fake).forget(password.unwrap()).unwrap();
    in_change_dialog(["late", "late"], |dialog| {
        button(dialog, "OK").emit_clicked();
    });
    button(&section, "Change").emit_clicked();
    let gone = "Could not change the SSH password for prod-db: it is no longer in the keyring";
    wait_for(|| shows(&section, gone) && !shows(&section, "SSH password"));
    assert_eq!(stored(&fake, &id, "password"), None);

    // What the Forget alert runs once it is accepted.
    let table = Rc::new(Table {
        store: Rc::new(SessionStore::in_memory().unwrap()),
        keyring: saved(&fake),
        list: boxed_list(),
        status: dim_label(""),
        error: error_label(),
    });
    let entries = saved(&fake).list().unwrap();
    table.forget(&rows(entries, &table.store)[0]);
    assert!(!table.list.is_sensitive(), "until the keyring answers");
    wait_for(|| shows(&table.list, NOTHING_SAVED));
    assert!(table.list.is_sensitive());
    assert_eq!(fake.len(), 0);

    let list = table.list.downgrade();
    drop(table);
    assert!(list.upgrade().is_none(), "the table outlives its section");
    let weak = section.downgrade();
    window.destroy();
    drop((section, window));
    while glib::MainContext::default().iteration(false) {}
    assert!(weak.upgrade().is_none(), "the section outlives its window");
}

/// A window closed before an outcome has been scrolled to takes the table's
/// widgets with it.
pub(in crate::ui) fn a_pending_scroll_goes_with_the_window() {
    let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
    let (store, _) = store_with_session();
    let table = Table {
        store: Rc::new(store),
        keyring: saved(&Arc::new(FakeKeyring::default())),
        list: boxed_list(),
        status: dim_label(""),
        error: error_label(),
    };
    let scrolled = gtk4::ScrolledWindow::builder().child(&table.status).build();
    let viewport = scrolled.child().unwrap().downgrade();
    let window = gtk4::Window::builder().child(&scrolled).build();
    window.present();
    while glib::MainContext::default().iteration(false) {}
    // Closed with no frame in between.
    table.report(Ok("Forgot it."));
    window.destroy();
    drop((table, scrolled, window));
    while glib::MainContext::default().iteration(false) {}
    assert!(viewport.upgrade().is_none(), "the report keeps the page");
}

pub(in crate::ui) fn a_change_needs_the_secret_typed_twice() {
    let (store, id) = store_with_session();
    let fake = Arc::new(FakeKeyring::default());
    save(&fake, &id, "prod-db", "password");
    let row = rows(saved(&fake).list().unwrap(), &store).remove(0);
    let ask = || change_dialog(None, &row).run();

    in_change_dialog(["typed", "typo"], |dialog| {
        assert!(!button(dialog, "OK").is_sensitive());
        assert!(shows(dialog, "The two do not match."));
        dialog.close();
    });
    assert!(ask().is_none());

    in_change_dialog(["typed", "typed"], |dialog| {
        assert!(button(dialog, "OK").is_sensitive());
        button(dialog, "Cancel").emit_clicked();
    });
    assert!(ask().is_none());

    let entry: Rc<std::cell::RefCell<Option<glib::WeakRef<gtk4::PasswordEntry>>>> = Rc::default();
    let for_dialog = entry.clone();
    in_change_dialog([" kept as typed ", " kept as typed "], move |dialog| {
        let mut entries: Vec<gtk4::PasswordEntry> = Vec::new();
        descendants(dialog.upcast_ref(), &mut entries);
        *for_dialog.borrow_mut() = Some(entries[0].downgrade());
        button(dialog, "OK").emit_clicked();
    });
    assert_eq!(ask().unwrap().as_slice(), b" kept as typed ");
    while glib::MainContext::default().iteration(false) {}
    let entry = entry.borrow_mut().take().unwrap();
    assert!(entry.upgrade().is_none(), "the secret outlives the dialog");
}
