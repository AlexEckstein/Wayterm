//! The dialog clicked through against the test's own machine and server.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::passphrase::KEY_PASSPHRASE;
use super::tests::world::World;
use super::*;
use crate::store::model::{AuthMethod, SessionConfig};
use crate::transport::credentials::tests::FakeKeyring;
use crate::transport::keys::generate_passphrase;

fn spin_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A dialog on screen whose first page is filled in.
struct Shown {
    dialog: Rc<Dialog>,
    switches: Rc<Cell<u32>>,
}

impl Shown {
    fn new(world: &World, session: &SessionConfig) -> Self {
        let switches = Rc::new(Cell::new(0));
        let count = switches.clone();
        let switched = Rc::new(move || count.set(count.get() + 1));
        let dialog = Dialog::new(world.setup(session), None, switched);
        dialog.present();
        assert!(!dialog.choices.go_on.is_sensitive(), "still looking");
        spin_until("the first page", || {
            dialog.choices.existing.is_visible() || dialog.choices.new.is_mapped()
        });
        let shown = Self { dialog, switches };
        shown.until_fitted();
        shown
    }

    /// The window is as high as the page it shows.
    fn until_fitted(&self) -> i32 {
        let (window, stack) = (&self.dialog.window, &self.dialog.stack);
        let page = || stack.visible_child().unwrap();
        spin_until("the window fits its page", || {
            let (least, ..) = page().measure(gtk4::Orientation::Vertical, page().width());
            page().height() == least && window.height() == stack.height() + 36
        });
        window.height()
    }

    fn shows(&self, page: &gtk4::Box) -> bool {
        self.dialog.stack.visible_child().as_ref() == Some(page.upcast_ref())
    }

    fn until_reported(&self) {
        let report = &self.dialog.report.root;
        spin_until("the last page", || {
            self.shows(report) && report.is_sensitive()
        });
    }

    fn title(&self) -> String {
        self.dialog.report.title.text().into()
    }

    /// After the window closed: nothing holds the dialog or its secrets.
    fn assert_freed(self) {
        let entries = [
            &self.dialog.choices.existing_passphrase,
            &self.dialog.choices.first,
            &self.dialog.choices.second,
        ];
        assert!(entries.iter().all(|entry| entry.text().is_empty()));
        let entries = entries.map(|entry| entry.downgrade());
        let dialog = Rc::downgrade(&self.dialog);
        drop(self);
        spin_until("the dialog is freed", || dialog.strong_count() == 0);
        for entry in entries {
            assert!(entry.upgrade().is_none(), "an entry outlives the dialog");
        }
    }
}

/// Give `key` to the handlers on `widget`; whether one took it.
fn press(widget: &impl IsA<gtk4::Widget>, key: gtk4::gdk::Key) -> bool {
    use glib::translate::IntoGlib;
    let controllers = widget.observe_controllers();
    let handlers = controllers.iter::<glib::Object>().flatten();
    let mut handlers = handlers.filter_map(|c| c.downcast::<gtk4::EventControllerKey>().ok());
    handlers.any(|handler| {
        let none = gtk4::gdk::ModifierType::empty();
        handler.emit_by_name("key-pressed", &[&key.into_glib(), &0_u32, &none])
    })
}

/// The message over `window`.
fn message_over(window: &gtk4::ApplicationWindow) -> Option<gtk4::Window> {
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
        .find(|toplevel| {
            toplevel.is_visible() && toplevel.transient_for().as_ref() == Some(window.upcast_ref())
        })
}

fn button(widget: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    let own = widget.downcast_ref::<gtk4::Button>();
    if let Some(button) = own.filter(|button| button.label().as_deref() == Some(label)) {
        return Some(button.clone());
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        if let Some(found) = button(&node, label) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().expect("runtime")
}

pub(in crate::ui) fn a_session_is_switched_and_its_password_forgotten() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let session = world.session("web", |_| {});
    world.save(&session, "password", &generate_passphrase());

    let shown = Shown::new(&world, &session);
    let choices = &shown.dialog.choices;
    assert!(!choices.existing.is_visible(), "there is no key yet");
    assert!(choices.generated.is_active() && !choices.warning.is_visible());
    choices.unprotected.set_active(true);
    assert!(choices.warning.is_visible());
    choices.typed.set_active(true);
    assert!(!choices.warning.is_visible() && choices.first.is_visible());
    assert!(!choices.go_on.is_sensitive());
    let typed = generate_passphrase();
    choices.first.set_text(&typed);
    choices.second.set_text("x");
    assert!(!choices.go_on.is_sensitive() && choices.error.is_visible());
    choices.second.set_text(&typed);
    assert!(choices.go_on.is_sensitive() && !choices.error.is_visible());

    choices.go_on.emit_clicked();
    assert!(!choices.go_on.is_sensitive(), "once is enough");
    shown.until_reported();
    let report = &shown.dialog.report;
    assert_eq!(shown.title(), "“web” now signs in with a key");
    assert_eq!(shown.switches.get(), 1);
    assert_eq!(world.row(session.id).auth_method, Some(AuthMethod::Key));
    assert_eq!(world.saved(&session), Some(typed));
    assert!(!report.verify.is_visible() && !report.key_rows.is_visible());
    assert!(report.forget.is_visible() && !report.reason.is_visible());
    world.keyring.refuse_writes(Some("it is locked"));
    report.forget.emit_clicked();
    assert!(!report.forget.is_sensitive(), "once is enough");
    shown.until_reported();
    assert!(report.reason.text().contains("it is locked"));
    assert!(report.forget.is_visible(), "it can be tried again");
    assert_eq!(world.keyring.len(), 2);
    world.keyring.refuse_writes(None);
    report.forget.emit_clicked();
    shown.until_reported();
    assert_eq!(world.keyring.len(), 1, "the passphrase is left");
    assert!(!report.reason.is_visible() && !report.forget.is_visible());
    assert!(report.hint.text().contains("was removed"));
    shown.until_fitted();
    shown.dialog.window.close();
    shown.assert_freed();

    // Closing removes nothing by itself.
    let session = world.session("db", |s| s.username = Some("db".into()));
    world.save(&session, "password", &generate_passphrase());
    let shown = Shown::new(&world, &session);
    shown.dialog.choices.go_on.emit_clicked();
    shown.until_reported();
    assert!(shown.dialog.report.forget.is_visible());
    shown.dialog.report.close.emit_clicked();
    assert!(!shown.dialog.window.is_visible());
    assert_eq!(world.keyring.len(), 3);
    shown.assert_freed();
}

pub(in crate::ui) fn without_a_keyring_the_choices_say_so() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let mut world = runtime.block_on(World::new(FakeKeyring::default()));
    world.keyring = FakeKeyring::broken("no service");
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    let choices = &shown.dialog.choices;
    assert!(!choices.generated.is_sensitive() && choices.typed.is_active());
    assert!(!choices.save_typed.is_sensitive() && !choices.save_typed.is_active());
    shown.dialog.window.close();
    shown.assert_freed();
    assert_eq!(world.key_files(), [""; 0]);
}

pub(in crate::ui) fn a_key_to_add_by_hand_is_shown_until_it_signs_in() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    shown.dialog.choices.by_hand.set_active(true);
    shown.dialog.choices.go_on.emit_clicked();
    shown.until_reported();
    let report = &shown.dialog.report;
    assert!(report.key_rows.is_visible() && report.trust.is_visible());
    assert!(!report.reason.is_visible() && !report.retry.is_visible());
    let line = report.key.text();
    assert!(line.starts_with("ssh-ed25519 "), "{line}");
    assert!(report.key.is_selectable() && !report.key_note.is_visible());
    assert_eq!(world.dials(), 0);

    report.verify.emit_clicked();
    shown.until_reported();
    assert_eq!(report.verify.label().as_deref(), Some("Verify Again"));
    assert!(report.reason.is_visible() && report.hint.is_visible());
    assert_eq!(report.key.text(), line, "it is still there to copy");
    assert_eq!(shown.switches.get(), 0);

    let dir = world.server_home.path().join(".ssh");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("authorized_keys"), format!("{line}\n")).unwrap();
    report.verify.emit_clicked();
    shown.until_reported();
    assert_eq!(shown.switches.get(), 1);
    assert!(!report.forget.is_visible(), "no password is saved");
    shown.dialog.window.close();
    shown.assert_freed();
}

pub(in crate::ui) fn a_long_key_is_shortened_but_copied_whole() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    let width = shown.dialog.window.width();
    let choices = &shown.dialog.choices;
    let longest = form::KINDS
        .iter()
        .position(|(kind, _)| *kind == crate::transport::keys::KeyKind::MlDsa87P384);
    choices.kind.set_selected(longest.unwrap() as u32);
    choices.by_hand.set_active(true);
    shown.until_fitted();
    assert_eq!(shown.dialog.window.width(), width, "the type's name fits");
    choices.go_on.emit_clicked();
    shown.until_reported();
    assert!(shown.until_fitted() < 600);
    let report = &shown.dialog.report;
    let (line, _) = shown.dialog.setup.key().unwrap();
    assert!(line.len() > 3000);
    assert!(report.key.text().len() < 200 && !report.key.is_selectable());
    assert!(report.key_note.is_visible());

    report.copy.emit_clicked();
    let copied = Rc::new(RefCell::new(None));
    let slot = copied.clone();
    shown
        .dialog
        .window
        .clipboard()
        .read_text_async(gio::Cancellable::NONE, move |text| {
            slot.replace(text.ok().flatten());
        });
    spin_until("the clipboard", || copied.borrow().is_some());
    assert_eq!(copied.borrow().as_deref(), Some(line.as_str()));
    shown.dialog.window.close();
    shown.assert_freed();
}

pub(in crate::ui) fn a_failed_try_can_be_repeated() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    world.server.no_shell.store(true, Ordering::SeqCst);
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    shown.dialog.choices.go_on.emit_clicked();
    shown.until_reported();
    let report = &shown.dialog.report;
    assert_eq!(shown.title(), "The key setup is not finished");
    assert!(report.key_rows.is_visible() && report.reason.is_visible());
    assert!(report.retry.is_visible() && !report.trust.is_visible());
    report.verify.emit_clicked();
    shown.until_reported();
    assert!(report.retry.is_visible(), "a verify does not end that");

    world.server.no_shell.store(false, Ordering::SeqCst);
    report.retry.emit_clicked();
    shown.until_reported();
    assert_eq!(shown.switches.get(), 1);
    assert!(!report.retry.is_visible() && !report.key_rows.is_visible());
    shown.dialog.window.close();
    shown.assert_freed();
}

/// Enter on a choice goes on, the user's word switches the session only once
/// confirmed, and Escape closes.
pub(in crate::ui) fn a_key_may_be_taken_on_trust_and_keys_work_the_pages() {
    use gtk4::gdk::Key;
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let session = world.session("web", |_| {});
    world.save(&session, "password", &generate_passphrase());
    let shown = Shown::new(&world, &session);
    let (window, choices) = (&shown.dialog.window, &shown.dialog.choices);
    choices.by_hand.set_active(true);
    choices.typed.set_active(true);
    choices.typed.grab_focus();
    assert!(press(&choices.root, Key::Return));
    assert!(
        choices.go_on.parent().unwrap().is_sensitive(),
        "no passphrase yet"
    );
    choices.first.grab_focus();
    assert!(!press(&choices.root, Key::Return), "an entry has its own");
    choices.unprotected.set_active(true);
    choices.unprotected.grab_focus();
    assert!(!press(&choices.root, Key::space));
    assert!(press(&choices.root, Key::Return));
    shown.until_reported();

    for (answer, switches) in [("Cancel", 0), ("Switch", 1)] {
        shown.dialog.report.trust.emit_clicked();
        spin_until("the question", || message_over(window).is_some());
        let message = message_over(window).unwrap();
        assert!(texts(message.upcast_ref()).contains("Switch without verifying?"));
        button(message.upcast_ref(), answer).unwrap().emit_clicked();
        spin_until("the answer", || message_over(window).is_none());
        spin_until("the switch", || shown.switches.get() == switches);
        let key = (switches == 1).then_some(AuthMethod::Key);
        assert_eq!(world.row(session.id).auth_method, key);
    }
    spin_until("the last page", || {
        shown.title().contains("is set to sign in")
    });
    let forget = &shown.dialog.report.forget;
    assert!(!forget.is_visible(), "the password may be needed yet");
    assert_eq!(world.dials(), 0);
    assert!(!press(window, Key::a) && window.is_visible());
    assert!(press(window, Key::Escape) && !window.is_visible());
    shown.assert_freed();
}

/// Work that is done in a moment changes the page once, and the window grows
/// and shrinks with what it shows.
pub(in crate::ui) fn the_window_fits_its_page() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    let dialog = &shown.dialog;
    let height = shown.until_fitted();
    for _ in 0..3 {
        dialog.choices.typed.set_active(true);
        assert!(shown.until_fitted() > height);
        dialog.choices.generated.set_active(true);
        assert_eq!(shown.until_fitted(), height);
    }
    // There and back before a frame is drawn.
    dialog.choices.generated.set_active(true);
    dialog.choices.typed.set_active(true);
    assert!(shown.until_fitted() > height);
    dialog.choices.unprotected.set_active(true);
    dialog.choices.by_hand.set_active(true);
    let pages = Rc::new(RefCell::new(Vec::new()));
    let seen = pages.clone();
    dialog.stack.connect_visible_child_notify(move |stack| {
        seen.borrow_mut().push(stack.visible_child());
    });
    dialog.choices.go_on.emit_clicked();
    shown.until_reported();
    assert_eq!(*pages.borrow(), [Some(dialog.report.root.clone().upcast())]);
    shown.until_fitted();
    dialog.show_progress(proof_steps().into());
    spin_until("the steps", || shown.shows(&dialog.progress.root));
    assert!(shown.until_fitted() < height);
    dialog.end_progress();
    dialog.stack.set_visible_child(&dialog.report.root);
    shown.until_fitted();
    dialog.window.close();
    shown.assert_freed();
}

/// A cancelled password prompt leads back, with the key just made on offer;
/// closing the window ends a proof that the server never answers.
pub(in crate::ui) fn cancelling_goes_back_and_closing_ends_the_setup() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let password = world.password.lock().unwrap().take();
    let session = world.session("web", |_| {});
    let shown = Shown::new(&world, &session);
    let choices = &shown.dialog.choices;
    choices.go_on.emit_clicked();
    spin_until("the choices again", || {
        choices.existing.is_visible() && choices.go_on.is_sensitive()
    });
    assert!(shown.shows(&choices.root));
    assert!(choices.existing.is_active() && choices.go_on.is_sensitive());
    choices.new.set_active(true);
    assert!(choices.at_stake.is_visible(), "its passphrase is saved");
    choices.existing.set_active(true);

    *world.password.lock().unwrap() = password;
    world.server.silent.store(true, Ordering::SeqCst);
    choices.go_on.emit_clicked();
    spin_until("the proof", || {
        world.server.offers.load(Ordering::SeqCst) > 0
    });
    spin_until("the steps", || shown.shows(&shown.dialog.progress.root));
    shown.dialog.progress.cancel.emit_clicked();
    assert!(!shown.dialog.window.is_visible());
    let switches = shown.switches.clone();
    shown.assert_freed();
    assert_eq!(switches.get(), 0);
    assert_eq!(world.row(session.id).auth_method, None);
}

pub(in crate::ui) fn the_action_explains_a_refusal() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let world = runtime.block_on(World::new(FakeKeyring::default()));
    let key = world.home.path().join("key").display().to_string();
    let made =
        crate::transport::keys::generate(crate::transport::keys::KeyKind::Ed25519, None, "test");
    let written = crate::transport::keys::write(
        &world.ssh_dir(),
        &world.account(&world.session("other", |_| {})),
        &made.unwrap(),
    );
    std::fs::rename(written.unwrap(), &key).unwrap();
    let ready = world.session("ready", |s| {
        s.auth_method = Some(AuthMethod::Key);
        s.key_path = Some(key);
    });
    let nameless = world.session("nameless", |s| s.username = None);
    world.save(&ready, KEY_PASSPHRASE, &generate_passphrase());

    let window = gtk4::ApplicationWindow::builder().build();
    crate::ui::widgets::set_data(
        &window,
        SUPERVISOR_KEY,
        Arc::new(ConnectionSupervisor::<
            crate::transport::connection::SshConnection,
        >::new()),
    );
    install_action(&window, &world.store, || panic!("nothing is switched"));
    window.present();
    for (session, told) in [(&ready, "already"), (&nameless, "username")] {
        let before = gtk4::Window::list_toplevels().len();
        gtk4::prelude::WidgetExt::activate_action(
            &window,
            &format!("win.{KEY_SETUP_ACTION}"),
            Some(&session.id.to_variant()),
        )
        .unwrap();
        spin_until("the message", || {
            gtk4::Window::list_toplevels().len() > before
        });
        let message = message_over(&window).expect("a message over the window");
        assert!(texts(message.upcast_ref()).contains(told), "{told}");
        message.destroy();
    }
    window.destroy();
}

/// The text of every label at or below `widget`.
fn texts(widget: &gtk4::Widget) -> String {
    let mut text = widget
        .downcast_ref::<gtk4::Label>()
        .map(|label| label.text().to_string())
        .unwrap_or_default();
    let mut child = widget.first_child();
    while let Some(node) = child {
        text.push('\n');
        text.push_str(&texts(&node));
        child = node.next_sibling();
    }
    text
}
