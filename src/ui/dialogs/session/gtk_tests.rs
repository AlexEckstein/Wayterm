use std::cell::RefCell;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use gtk4::glib;

use super::groups::VNC_UNENCRYPTED_NOTE;
use super::secret::Saved;
use super::*;
use crate::transport::credentials::CredentialError;

/// What the dialog asked its callbacks for, in order.
type Calls = Arc<Mutex<Vec<String>>>;

/// Edit session 7, "prod" on the key method, to its end: `step` drives
/// the widgets from inside the nested loop until it breaks, which must
/// have closed the dialog, or be about to. Stores are refused.
fn run_edit(
    is_saved: SecretSavedFn,
    step: impl Fn(&Widgets, &gtk4::ApplicationWindow) -> ControlFlow<()> + 'static,
) -> (Option<SessionConfig>, Vec<String>) {
    let stored = SessionConfig {
        id: 7,
        name: "prod".into(),
        auth_method: Some(crate::store::model::AuthMethod::Key),
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&gtk4::Window::new(), &stored, &[], &[]);
    let (widgets, window) = (dialog.widgets.clone(), dialog.modal.window.clone());
    let ticks = Cell::new(0);
    glib::timeout_add_local(Duration::from_millis(10), move || {
        ticks.set(ticks.get() + 1);
        assert!(ticks.get() < 1000, "the dialog never got there");
        match step(&widgets, &window) {
            ControlFlow::Continue(()) => glib::ControlFlow::Continue,
            ControlFlow::Break(()) => glib::ControlFlow::Break,
        }
    });
    let calls = Calls::default();
    let ui_thread = std::thread::current().id();
    let (for_save, for_store, for_forget) = (calls.clone(), calls.clone(), calls.clone());
    let answer = dialog.run(
        Box::new(move |config| {
            for_save
                .lock()
                .unwrap()
                .push(format!("save {}", config.name));
            Ok(config.id)
        }),
        SecretActions {
            is_saved,
            store: Arc::new(move |id, name, secret_type, secret| {
                assert_ne!(std::thread::current().id(), ui_thread);
                let secret = String::from_utf8_lossy(secret);
                let call = format!("store {id} {name} {secret_type} {secret}");
                for_store.lock().unwrap().push(call);
                Err(CredentialError::StoreError("locked".into()))
            }),
            forget: Arc::new(move |id, name, secret_type| {
                assert_ne!(std::thread::current().id(), ui_thread);
                let call = format!("forget {id} {name} {secret_type}");
                for_forget.lock().unwrap().push(call);
                Ok(())
            }),
        },
    );
    let calls = std::mem::take(&mut *calls.lock().unwrap());
    (answer, calls)
}

fn click_ok(window: &gtk4::ApplicationWindow) -> gtk4::Button {
    let ok = window.default_widget().and_downcast::<gtk4::Button>();
    let ok = ok.expect("OK is the default widget");
    ok.emit_clicked();
    ok
}

fn placeholder(rows: &SecretRows) -> String {
    rows.entry.placeholder_text().unwrap_or_default().into()
}

/// Run `dialog`, calling `act` once it is up and then closing whatever is
/// still open. `save` stands in for the store. Returns what `act` saw and
/// every config `save` was given. Assert on those afterwards: a panic in
/// `act` cannot unwind through GTK.
fn drive<T: 'static>(
    dialog: SessionDialog,
    save: impl Fn(&SessionConfig) -> Result<i64, String> + 'static,
    act: impl FnOnce(&Widgets, &gtk4::ApplicationWindow) -> T + 'static,
) -> (T, Vec<SessionConfig>) {
    let (widgets, window) = (dialog.widgets.clone(), dialog.modal.window.clone());
    let seen = Rc::new(RefCell::new(None));
    let for_act = seen.clone();
    glib::idle_add_local_once(move || {
        *for_act.borrow_mut() = Some(act(&widgets, &window));
        window.close();
    });
    let saved: Rc<RefCell<Vec<SessionConfig>>> = Rc::default();
    let for_save = saved.clone();
    dialog.run(
        Box::new(move |config| {
            for_save.borrow_mut().push(config.clone());
            save(config)
        }),
        SecretActions {
            is_saved: Arc::new(|_, _, _| false),
            store: Arc::new(|_, _, _, _| Ok(())),
            forget: Arc::new(|_, _, _| Ok(())),
        },
    );
    let seen = seen.borrow_mut().take().expect("the dialog was driven");
    (seen, saved.take())
}

/// A jump host that has since become invalid keeps the dialog open until
/// another one, or none, is picked: saving over it would drop the jump.
pub(in crate::ui) fn ok_waits_for_a_usable_jump_host() {
    let ssh = |id, name: &str, jump| SessionConfig {
        id,
        name: name.into(),
        jump_session_id: jump,
        ..Default::default()
    };
    // "bastion" has been given a jump host of its own since "web" chose it.
    let peers = [
        ssh(1, "gate", None),
        ssh(2, "bastion", Some(1)),
        ssh(3, "web", Some(2)),
    ];
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::edit(&parent, &peers[2], &[], &peers);
    let (stayed, saved) = drive(
        dialog,
        |config| Ok(config.id),
        |w, window| {
            click_ok(window);
            let stayed = window.is_visible();
            if stayed {
                w.jump.dropdown.set_selected(0);
                click_ok(window);
            }
            stayed
        },
    );
    assert!(stayed, "saved as {saved:?}");
    let jumps: Vec<_> = saved.iter().map(|c| c.jump_session_id).collect();
    assert_eq!(jumps, [None], "only once None (direct) is picked");
}

/// A session that another jumps through stays SSH: OK waits, or the one
/// behind it could not connect any more.
pub(in crate::ui) fn ok_keeps_a_jump_host_ssh() {
    let ssh = |id, name: &str, jump| SessionConfig {
        id,
        name: name.into(),
        jump_session_id: jump,
        ..Default::default()
    };
    let peers = [ssh(1, "bastion", None), ssh(2, "web", Some(1))];
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::edit(&parent, &peers[0], &[], &peers);
    let ((stayed, told), saved) = drive(
        dialog,
        |config| Ok(config.id),
        |w, window| {
            w.session_type.set_selected(TYPE_INDEX_SERIAL);
            click_ok(window);
            let stayed = window.is_visible();
            let message = &w.type_message;
            let told = message.is_visible() && message.text().contains("“web”");
            if stayed {
                w.session_type.set_selected(TYPE_INDEX_SSH);
                click_ok(window);
            }
            (stayed, told)
        },
    );
    assert!(stayed, "saved as {saved:?}");
    assert!(told, "the refusal names the session behind it");
    let types: Vec<_> = saved.iter().map(|c| c.session_type.clone()).collect();
    assert_eq!(types, [SessionType::SSH]);
}

/// Run the main loop for `time`, long enough for a layout or a reveal.
fn settle_for(time: Duration) {
    let until = std::time::Instant::now() + time;
    while std::time::Instant::now() < until {
        while glib::MainContext::default().iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether all of `label` is in the part of the scrolled fields that shows.
fn in_view(label: &gtk4::Label) -> bool {
    let scroller = label.ancestor(gtk4::ScrolledWindow::static_type());
    let scroller = scroller.expect("the label is one of the fields");
    label.compute_bounds(&scroller).is_some_and(|at| {
        at.height() > 0.0 && at.y() >= 0.0 && at.y() + at.height() <= scroller.height() as f32
    })
}

/// A refusal shows: the fields scroll to it, up or down.
pub(in crate::ui) fn a_refusal_scrolls_into_view() {
    let ssh = |id, name: &str, jump| SessionConfig {
        id,
        name: name.into(),
        jump_session_id: jump,
        ..Default::default()
    };
    let peers = [ssh(1, "bastion", None), ssh(2, "web", Some(1))];
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::edit(&parent, &peers[0], &[], &peers);
    dialog.modal.window.set_default_size(560, 240);
    let (shown, saved) = drive(
        dialog,
        |config| Ok(config.id),
        |w, window| {
            let wait = Duration::from_millis(500);
            // A forward rule with nothing in it, its message far down.
            w.forward_rules.add(&ForwardRuleDraft::default());
            settle_for(wait);
            let before = in_view(&w.forward_error);
            click_ok(window);
            settle_for(wait);
            let below = in_view(&w.forward_error);

            // The type's message is near the top: start from the bottom.
            w.session_type.set_selected(TYPE_INDEX_SERIAL);
            settle_for(wait);
            let scroller = w.name.ancestor(gtk4::ScrolledWindow::static_type());
            let scroller = scroller.and_downcast::<gtk4::ScrolledWindow>();
            let adjustment = scroller.expect("the fields scroll").vadjustment();
            adjustment.set_value(adjustment.upper());
            settle_for(wait);
            click_ok(window);
            settle_for(wait);
            (before, below, in_view(&w.type_message))
        },
    );
    assert_eq!(shown, (false, true, true), "saved as {saved:?}");
}

/// A resolution that cannot be read keeps the dialog open: saving would
/// put 1024×768 in place of the stored one.
pub(in crate::ui) fn ok_waits_for_a_readable_resolution() {
    let stored = SessionConfig {
        id: 4,
        session_type: SessionType::RDP,
        rdp_width: Some(2560),
        rdp_height: Some(1440),
        ..Default::default()
    };
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
    let ((stayed, told), saved) = drive(
        dialog,
        |config| Ok(config.id),
        |w, window| {
            let (mut stayed, mut told) = (Vec::new(), Vec::new());
            for typed in ["1920*1080", "1920×1080", "1920x1080"] {
                w.rdp.resolution.set_text(typed);
                click_ok(window);
                stayed.push(window.is_visible());
                if !window.is_visible() {
                    break;
                }
                let message = &w.rdp.resolution_message;
                told.push(message.is_visible() && message.text().contains("WIDTHxHEIGHT"));
            }
            (stayed, told)
        },
    );
    assert_eq!(stayed, [true, true, false], "saved as {saved:?}");
    assert_eq!(told, [true, true]);
    let sizes: Vec<_> = saved.iter().map(|c| (c.rdp_width, c.rdp_height)).collect();
    assert_eq!(sizes, [(Some(1920), Some(1080))]);
}

/// Forward rows belong to the SSH group: once another type is picked they
/// are neither stored nor in the way of OK.
pub(in crate::ui) fn hidden_forward_rows_do_not_hold_ok() {
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let (stayed, saved) = drive(
        dialog,
        |_| Ok(1),
        |w, window| {
            w.forward_rules.add(&ForwardRuleDraft::default());
            click_ok(window);
            let as_ssh = window.is_visible();
            w.session_type.set_selected(TYPE_INDEX_SERIAL);
            click_ok(window);
            (as_ssh, window.is_visible())
        },
    );
    assert_eq!(stayed, (true, false), "open as SSH only");
    let kinds: Vec<_> = saved
        .iter()
        .map(|c| (&c.session_type, &c.forward_rules))
        .collect();
    assert_eq!(kinds, [(&SessionType::Serial, &None)]);
}

/// Whether a label on show under `widget` contains `text`.
fn shows(widget: &gtk4::Widget, text: &str) -> bool {
    widget.is_visible()
        && (widget
            .downcast_ref::<gtk4::Label>()
            .is_some_and(|label| label.text().contains(text))
            || std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .any(|child| shows(&child, text)))
}

/// A save that fails keeps the dialog, and what was typed, open with the
/// reason; OK tries again.
pub(in crate::ui) fn a_failed_save_keeps_the_dialog_open() {
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let full = Rc::new(Cell::new(true));
    let disk = full.clone();
    let (seen, saved) = drive(
        dialog,
        move |_| match disk.get() {
            true => Err("database or disk is full".into()),
            false => Ok(1),
        },
        move |w, window| {
            w.name.set_text("web");
            click_ok(window);
            let stayed = window.is_visible();
            let reason = shows(window.upcast_ref(), "database or disk is full");
            full.set(false);
            click_ok(window);
            (stayed, reason, window.is_visible())
        },
    );
    assert_eq!(seen, (true, true, false), "stayed, reason shown, then open");
    let names: Vec<_> = saved.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["web", "web"]);
}

/// An error OK showed goes once the field is fixed, also when the dialog
/// stays open because the save failed.
pub(in crate::ui) fn a_fixed_field_drops_its_error() {
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let (shown, _) = drive(
        dialog,
        |_| Err("database or disk is full".into()),
        |w, window| {
            w.session_type.set_selected(TYPE_INDEX_RDP);
            ["800*600", "800x600"].map(|typed| {
                w.rdp.resolution.set_text(typed);
                click_ok(window);
                w.rdp.resolution_message.is_visible()
            })
        },
    );
    assert_eq!(shown, [true, false]);
}

/// 0 in the Port box means the type's default (doc 09), so the box takes
/// it.
pub(in crate::ui) fn the_port_box_takes_zero() {
    let dialog = SessionDialog::new_session(&gtk4::Window::new(), &[], &[]);
    let port = &dialog.widgets.port;
    port.set_text("0");
    port.update();
    assert_eq!(port.value(), 0.0);
}

/// Auth Method shows and hides with the SSH group.
pub(in crate::ui) fn the_auth_method_is_in_the_ssh_group() {
    let dialog = SessionDialog::new_session(&gtk4::Window::new(), &[], &[]);
    let ssh = &dialog.groups.per_type[TYPE_INDEX_SSH as usize];
    assert!(dialog.widgets.auth.is_ancestor(ssh));
}

pub(in crate::ui) fn a_saved_secret_shows_and_is_forgotten_on_ok_only() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let ui_thread = std::thread::current().id();
    for confirm in [false, true] {
        let entries: Rc<RefCell<Vec<glib::WeakRef<gtk4::PasswordEntry>>>> = Rc::default();
        let for_step = entries.clone();
        let is_saved: SecretSavedFn = Arc::new(move |id, name, secret_type| {
            assert_ne!(std::thread::current().id(), ui_thread);
            // The keyring's oo7 backend needs it on the calling thread.
            tokio::runtime::Handle::current();
            (id, name, secret_type) == (7, "prod", "key_passphrase")
        });
        let (answer, calls) = run_edit(is_saved, move |w, window| {
            let [password, passphrase] = &w.secrets;
            assert!(!password.rows.get_visible());
            assert!(passphrase.rows.get_visible());
            if !passphrase.forget.get_visible() {
                return ControlFlow::Continue(());
            }
            assert_eq!(placeholder(passphrase), SshSecret::placeholder(Saved::Yes));
            assert!(!password.forget.get_visible());
            w.name.set_text("renamed");
            passphrase.entry.set_text("typed, not saved");
            *for_step.borrow_mut() = w.secrets.iter().map(|s| s.entry.downgrade()).collect();
            for (label, saved) in [
                ("Keep", Saved::ForgetOnOk),
                ("Forget", Saved::Yes),
                ("Keep", Saved::ForgetOnOk),
            ] {
                passphrase.forget.emit_clicked();
                assert_eq!(passphrase.forget.label().as_deref(), Some(label));
                assert_eq!(placeholder(passphrase), SshSecret::placeholder(saved));
            }
            if confirm {
                click_ok(window);
            } else {
                window.close();
            }
            ControlFlow::Break(())
        });
        assert_eq!(answer.is_some(), confirm);
        let expected: &[&str] = if confirm {
            &["save renamed", "forget 7 prod key_passphrase"]
        } else {
            &[]
        };
        assert_eq!(calls, expected);
        while glib::MainContext::default().iteration(false) {}
        assert_eq!(entries.borrow().len(), 2);
        for entry in entries.borrow().iter() {
            assert!(
                entry.upgrade().is_none(),
                "the typed secret outlives the dialog"
            );
        }
    }
}

pub(in crate::ui) fn a_refused_passphrase_store_keeps_the_dialog_open() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let clicked: RefCell<Option<gtk4::Button>> = RefCell::default();
    let (answer, calls) = run_edit(Arc::new(|_, _, _| false), move |w, window| {
        if let Some(ok) = clicked.borrow().as_ref() {
            assert!(window.is_visible(), "the reason stays on screen");
            if !ok.is_sensitive() {
                return ControlFlow::Continue(());
            }
            assert_eq!(ok.label().as_deref(), Some("Close"));
            ok.emit_clicked();
            return ControlFlow::Break(());
        }
        let passphrase = &w.secrets[1];
        assert!(!passphrase.save.is_sensitive());
        passphrase.entry.set_text("test-secret");
        assert!(passphrase.save.is_sensitive());
        passphrase.save.set_active(true);
        let ok = click_ok(window);
        assert!(!ok.is_sensitive(), "until the keyring answers");
        *clicked.borrow_mut() = Some(ok);
        ControlFlow::Continue(())
    });
    assert!(answer.is_some(), "the session stays saved");
    assert_eq!(
        calls,
        ["save prod", "store 7 prod key_passphrase test-secret"]
    );
}

/// Closed before the keyring answers, and run without a tokio runtime
/// to ask on.
pub(in crate::ui) fn the_keyring_check_may_never_answer() {
    let shows_nothing_saved = |w: &Widgets| {
        for rows in &w.secrets {
            assert_eq!(placeholder(rows), SshSecret::placeholder(Saved::Unknown));
            assert!(!rows.forget.get_visible());
        }
    };
    let close = move |w: &Widgets, window: &gtk4::ApplicationWindow| {
        shows_nothing_saved(w);
        window.close();
        ControlFlow::Break(())
    };
    assert!(tokio::runtime::Handle::try_current().is_err());
    let unasked: SecretSavedFn = Arc::new(|_, _, _| panic!("asked without a runtime"));
    assert_eq!(run_edit(unasked, close).1, [""; 0]);

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = runtime.enter();
    let (release, gate) = mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    let blocked: SecretSavedFn = Arc::new(move |_, _, _| {
        let _ = gate.lock().unwrap().recv();
        true
    });
    let closed: Rc<RefCell<Option<Widgets>>> = Rc::default();
    let keep = closed.clone();
    run_edit(blocked, move |w, window| {
        *keep.borrow_mut() = Some(w.clone());
        close(w, window)
    });
    drop(release);
    drop(_guard);
    drop(runtime);
    while glib::MainContext::default().iteration(false) {}
    shows_nothing_saved(closed.borrow().as_ref().expect("the step ran"));
}

pub(in crate::ui) fn tmux_group_entry_follows_name_until_user_edits() {
    let revealed = |g: &gtk4::Revealer| g.reveals_child();

    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let w = &dialog.widgets;
    assert_eq!(w.tmux_name.text(), "wayterm-");
    assert!(!w.tmux.is_active());
    assert!(!w.compression.is_active());
    w.name.set_text("prod");
    assert_eq!(w.tmux_name.text(), "wayterm-prod");
    w.tmux_name.set_text("wayterm-custom");
    w.name.set_text("other");
    assert_eq!(w.tmux_name.text(), "wayterm-custom", "a user edit wins");
    dialog.groups.apply(TYPE_INDEX_SSH);
    assert!(revealed(&dialog.groups.per_type[TYPE_INDEX_SSH as usize]));
    dialog.groups.apply(TYPE_INDEX_SERIAL);
    assert!(!revealed(&dialog.groups.per_type[TYPE_INDEX_SSH as usize]));

    // Edit mode: a stored name is shown in full and survives renames.
    let stored = SessionConfig {
        id: 7,
        name: "prod".into(),
        port: Some(2222),
        tmux_enabled: true,
        tmux_session_name: Some("shared".into()),
        ssh_options: Some(crate::store::model::SshOptions {
            compression: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
    assert_eq!(dialog.widgets.icon.icon(), None);
    assert!(dialog.widgets.tmux.is_active());
    assert!(dialog.widgets.compression.is_active());
    assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-shared");
    assert_eq!(dialog.widgets.port.value(), 2222.0);
    dialog.widgets.name.set_text("renamed");
    assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-shared");
    dialog.widgets.session_type.set_selected(TYPE_INDEX_LOCAL);
    assert_eq!(
        dialog.widgets.icon.shown_icon().as_deref(),
        Some("wayterm-terminal-symbolic"),
        "the default icon follows the type"
    );

    // Without a stored name, the derived one keeps following.
    let derived = SessionConfig {
        id: 8,
        name: "prod".into(),
        tmux_enabled: true,
        icon: Some("wayterm-homelab".into()),
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &derived, &[], &[]);
    assert_eq!(
        dialog.widgets.icon.icon().as_deref(),
        Some("wayterm-homelab")
    );
    assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-prod");
    dialog.widgets.name.set_text("renamed");
    assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-renamed");
}

/// The fields scroll, the buttons stay outside the scroller, and the
/// spins leave the wheel to it.
pub(in crate::ui) fn fields_scroll_and_spins_leave_the_wheel() {
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let w = &dialog.widgets;
    let scrolled = |widget: &gtk4::Widget| {
        widget
            .ancestor(gtk4::ScrolledWindow::static_type())
            .is_some()
    };
    assert!(scrolled(w.name.upcast_ref()));
    assert!(scrolled(dialog.groups.terminal.upcast_ref()));
    for spin in [&w.port, &w.serial.baud] {
        let wheels = spin
            .observe_controllers()
            .iter::<gtk4::glib::Object>()
            .flatten()
            .filter(|c| c.is::<gtk4::EventControllerScroll>())
            .count();
        assert_eq!(wheels, 0);
    }
    dialog.modal.window.close();
}

/// The warning shows for VNC only, whether the session is new or edited.
pub(in crate::ui) fn vnc_says_it_is_not_encrypted() {
    fn says_so(widget: &gtk4::Widget) -> bool {
        if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
            return label.text() == VNC_UNENCRYPTED_NOTE;
        }
        std::iter::successors(widget.first_child(), |child| child.next_sibling())
            .any(|child| says_so(&child))
    }
    let shown = |dialog: &SessionDialog| {
        dialog
            .groups
            .per_type
            .iter()
            .any(|group| group.reveals_child() && says_so(group.upcast_ref()))
    };
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    for (type_index, expected) in [
        (TYPE_INDEX_RDP, false),
        (TYPE_INDEX_VNC, true),
        (TYPE_INDEX_SSH, false),
    ] {
        dialog.widgets.session_type.set_selected(type_index);
        assert_eq!(shown(&dialog), expected, "type {type_index}");
    }
    dialog.modal.window.close();

    let vnc = SessionConfig {
        id: 6,
        session_type: SessionType::VNC,
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &vnc, &[], &[]);
    assert!(shown(&dialog));
    dialog.modal.window.close();
}

/// The Terminal group shows for terminal types only, prefills the
/// stored overrides, and hands the picked ones to the fields.
pub(in crate::ui) fn terminal_overrides_prefill_and_follow_the_type() {
    let parent = gtk4::Window::new();
    let dialog = SessionDialog::new_session(&parent, &[], &[]);
    let w = &dialog.widgets;
    assert!(dialog.groups.terminal.reveals_child(), "SSH has a terminal");
    assert_eq!(w.terminal.backend.selected(), 0);
    assert_eq!(w.terminal.color_scheme.selected(), 0);
    let fields = w.fields(&dialog.base);
    assert_eq!(fields.terminal_backend, None);
    assert_eq!(fields.color_scheme, None);
    w.session_type.set_selected(TYPE_INDEX_RDP);
    assert!(!dialog.groups.terminal.reveals_child());
    w.session_type.set_selected(TYPE_INDEX_SERIAL);
    assert!(dialog.groups.terminal.reveals_child());
    dialog.modal.window.close();

    let stored = SessionConfig {
        id: 4,
        name: "box".into(),
        preferred_backend: Some("ghostty".into()),
        color_scheme: Some("Solarized".into()),
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
    let w = &dialog.widgets;
    assert_eq!(w.terminal.backend.selected(), 2);
    let fields = w.fields(&dialog.base);
    assert_eq!(fields.terminal_backend.as_deref(), Some("ghostty"));
    assert_eq!(
        fields.color_scheme.as_deref(),
        Some("Solarized"),
        "an unknown scheme survives an untouched save"
    );
    w.terminal.backend.set_selected(0);
    w.terminal.color_scheme.set_selected(2);
    let fields = w.fields(&dialog.base);
    assert_eq!(fields.terminal_backend, None);
    assert_eq!(fields.color_scheme.as_deref(), Some("Light"));
    dialog.modal.window.close();

    let rdp = SessionConfig {
        id: 5,
        session_type: SessionType::RDP,
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &rdp, &[], &[]);
    assert!(!dialog.groups.terminal.reveals_child());
    dialog.modal.window.close();

    stored_serial_rdp_and_local_rows_read_back();
}

/// What fills the serial, RDP and local widgets reads back as the stored
/// row, so none of them can take or hand back another's column. Each row
/// has every column of its type, none at its default.
fn stored_serial_rdp_and_local_rows_read_back() {
    use crate::store::model::RdpOptions;

    let row = |session_type, name: &str| SessionConfig {
        id: 11,
        name: name.into(),
        session_type,
        tmux_enabled: true,
        tmux_session_name: Some(format!("{name}-tmux")),
        ..Default::default()
    };
    let serial = SessionConfig {
        serial_device: Some("/dev/ttyS7".into()),
        serial_baud_rate: Some(9600),
        serial_data_bits: Some(5),
        serial_parity: Some("mark".into()),
        serial_stop_bits: Some(2),
        serial_flow_control: Some("software".into()),
        preferred_backend: Some("ghostty".into()),
        color_scheme: Some("Dark".into()),
        ..row(SessionType::Serial, "console")
    };
    let rdp = SessionConfig {
        host: Some("desk.lan".into()),
        port: Some(3390),
        username: Some("admin".into()),
        rdp_domain: Some("CORP".into()),
        rdp_width: Some(1920),
        rdp_height: Some(1200),
        rdp_color_depth: Some(16),
        rdp_compression: false,
        rdp_options: Some(RdpOptions {
            audio: true,
            clipboard: false,
            fonts: true,
            printer: false,
        }),
        ..row(SessionType::RDP, "desk")
    };
    let local = SessionConfig {
        local_shell: Some("/bin/zsh".into()),
        local_working_dir: Some("/srv".into()),
        preferred_backend: Some("vte".into()),
        color_scheme: Some("Light".into()),
        ..row(SessionType::LocalShell, "shell")
    };
    let parent = gtk4::Window::new();
    for stored in [serial, rdp, local] {
        let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
        let read = config_from_fields(&dialog.widgets.fields(&dialog.base), &[], &[]);
        assert_eq!(
            serde_json::to_value(&read).expect("json"),
            serde_json::to_value(&stored).expect("json")
        );
        dialog.modal.window.close();
    }
}

/// The jump picker lists SSH peers only, refuses depth>1 with a message
/// and a revert, shows the missing entry for a stale id, and the
/// forward editor adds rows that round-trip into drafts.
pub(in crate::ui) fn jump_picker_and_forward_editor() {
    use crate::store::model::{ForwardKind, ForwardRule};

    let ssh = |id: i64, name: &str, jump: Option<i64>| SessionConfig {
        id,
        name: name.to_string(),
        session_type: crate::store::model::SessionType::SSH,
        jump_session_id: jump,
        ..Default::default()
    };
    let peers = vec![
        ssh(1, "bastion", None),
        ssh(2, "via-bastion", Some(1)),
        SessionConfig {
            id: 3,
            name: "win".to_string(),
            session_type: crate::store::model::SessionType::RDP,
            ..Default::default()
        },
    ];
    let parent = gtk4::Window::new();

    // New session: direct + SSH peers only (no self yet, no RDP).
    let dialog = SessionDialog::new_session(&parent, &[], &peers);
    assert_eq!(dialog.widgets.jump.ids, vec![None, Some(1), Some(2)]);
    assert_eq!(dialog.widgets.jump.dropdown.selected(), 0);

    // Picking the depth>1 peer is refused: the selection reverts to
    // direct (the message text itself is covered display-free).
    dialog.widgets.jump.dropdown.set_selected(2);
    assert_eq!(
        dialog.widgets.jump.dropdown.selected(),
        0,
        "depth>1 reverts"
    );
    let fields = dialog.widgets.fields(&dialog.base);
    assert_eq!(fields.jump_session_id, None);

    // Picking the clean bastion sticks.
    dialog.widgets.jump.dropdown.set_selected(1);
    assert_eq!(dialog.widgets.jump.dropdown.selected(), 1);
    let fields = dialog.widgets.fields(&dialog.base);
    assert_eq!(fields.jump_session_id, Some(1));
    dialog.modal.window.close();

    // Edit with a stale id: the missing entry renders and is selected.
    let stale = SessionConfig {
        id: 9,
        name: "web".to_string(),
        session_type: crate::store::model::SessionType::SSH,
        jump_session_id: Some(77),
        forward_rules: Some(vec![ForwardRule {
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".to_string(),
            bind_port: 8080,
            remote_host: "web1.lan".to_string(),
            remote_port: 80,
            enabled: true,
        }]),
        ..Default::default()
    };
    let dialog = SessionDialog::edit(&parent, &stale, &[], &peers);
    let selected = dialog.widgets.jump.dropdown.selected() as usize;
    assert_eq!(dialog.widgets.jump.ids[selected], Some(77));
    let fields = dialog.widgets.fields(&dialog.base);
    assert_eq!(
        fields.jump_session_id,
        Some(77),
        "the raw picker value survives"
    );
    assert_eq!(
        config_from_fields(&fields, &[], &peers).jump_session_id,
        None,
        "saving a stale id clears it instead of violating the FK"
    );
    assert_eq!(dialog.widgets.forward_rules.rows().len(), 1);
    let fields = dialog.widgets.fields(&dialog.base);
    assert_eq!(
        fields.forward_drafts.len(),
        1,
        "stored rules load into the editor"
    );
    assert_eq!(fields.forward_drafts[0].bind_port, "8080");
    dialog.modal.window.close();
}
