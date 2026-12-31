//! The Tunnels dialog (doc 04 §Tunnels dialog): one row per forward rule of an SSH
//! session — kind, bind, remote, ENABLED toggle, and a LIVE STATUS cell
//! driven by a [`ForwardStatusSource`].
//!
//! The dialog takes an `Option<Arc<dyn ForwardStatusSource>>`. With `None`
//! (not connected) it still opens for offline editing, every status cell
//! reads "no active connection", and engine controls stay insensitive. With
//! `Some`, the enable toggle applies live through
//! [`ForwardStatusSource::set_rule_enabled`] and status arrives on an
//! unbounded channel drained on the main context. Each row stands for the
//! running forward with its kind, bind and remote, one to one: the engine
//! runs the rules of the connect, which the stored ones may no longer match.
//! On OK, [`TunnelsDialog::run`] hands the validated rules to the caller to
//! save, and stays open if that fails. Once they are saved, it switches off
//! the running forwards that no row stands for.
//!
//! Remote/Dynamic rows carry the unsupported-kind note and never arm an
//! engine control (doc 04 §Limitations); only Local rows start listeners.

pub mod editor;
pub mod model;
pub mod status_source;

#[cfg(test)]
mod tests;

pub use status_source::{EngineStatusBridge, FakeStatusSource, ForwardStatusSource};

use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;

use crate::store::model::{ForwardRule, SessionConfig};
use crate::ui::widgets::{Modal, button_row, dim_label, error_label, set_margins};

use editor::{Live, RuleEditor};
use model::{ForwardRuleDraft, HELP_ENTRIES, V2_NOTE, drafts_from_rules};

/// The window action id, registered in `main_window.rs` like the other
/// `win.*` actions.
pub const TUNNELS_ACTION: &str = "tunnels";

/// The dialog. Build with [`Self::new`], then [`Self::run`] it.
pub struct TunnelsDialog {
    modal: Modal<()>,
    rules: RuleEditor,
    vbox: gtk4::Box,
    error: gtk4::Label,
    /// Goes with the dialog, whether or not it ran.
    _teardown: Teardown,
}

/// Lets go of the status source, which stands for the tab's connection, once
/// the dialog is gone.
struct Teardown {
    window: gtk4::ApplicationWindow,
    /// Paints status updates. It owns the editor, and so the source, which
    /// holds the sender it waits on: it never ends by itself.
    drain: glib::JoinHandle<()>,
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.drain.abort();
        // The rows' handlers hold the source too, and GTK keeps a window
        // that was never shown, rows and all.
        self.window.destroy();
    }
}

impl TunnelsDialog {
    /// `source == None` is the offline fallback: rules editable, live
    /// cells read "no active connection", engine controls insensitive.
    pub fn new(
        parent: &gtk4::Window,
        session: &SessionConfig,
        source: Option<Arc<dyn ForwardStatusSource>>,
    ) -> Self {
        let online = source.is_some();
        let modal = Modal::new(&format!("Tunnels — {}", session.name), Some(parent));
        modal.window.set_default_size(640, 420);

        let title = gtk4::Label::builder()
            .label(format!("Port forwards for “{}”", session.name))
            .halign(gtk4::Align::Start)
            .hexpand(true)
            .build();
        let help = help_button();
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        header.append(&title);
        header.append(&help);
        let offline = gtk4::Label::builder()
            .label("No active connection — editing rules only; live status unavailable.")
            .halign(gtk4::Align::Start)
            .wrap(true)
            .visible(!online)
            .build();
        let v2 = dim_label(V2_NOTE);

        let rules = RuleEditor::new(Some(Live {
            source: source.clone(),
        }));
        let scroll = gtk4::ScrolledWindow::builder()
            .child(rules.widget())
            .vexpand(true)
            .hexpand(true)
            .has_frame(true)
            .min_content_height(220)
            .build();

        // Subscribed before the rows are painted, so that no change falls
        // between the two.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        if let Some(source) = &source {
            source.subscribe(tx);
        }
        for draft in drafts_from_rules(session.forward_rules.as_ref()) {
            rules.add(&draft, None);
        }
        let error = error_label();

        // Live updates (the tab.rs pattern): the source broadcasts into
        // this drain, which repaints the rows on the GTK thread.
        // `recv().await` never blocks the UI; dropping the dialog ends it.
        let for_status = rules.clone();
        let drain = glib::MainContext::default().spawn_local(async move {
            while rx.recv().await.is_some() {
                for_status.refresh();
            }
        });

        let add = gtk4::Button::with_label("Add rule");
        let for_add = rules.clone();
        add.connect_clicked(move |_| for_add.add(&ForwardRuleDraft::default(), None));

        let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        set_margins(&vbox, 12);
        vbox.append(&header);
        vbox.append(&offline);
        vbox.append(&v2);
        vbox.append(&scroll);
        vbox.append(&add);
        vbox.append(&error);
        modal.window.set_child(Some(&vbox));

        let _teardown = Teardown {
            window: modal.window.clone(),
            drain,
        };
        Self {
            modal,
            rules,
            vbox,
            error,
            _teardown,
        }
    }

    /// Run modally. OK hands the validated rules to `save` and, once they are
    /// saved, stops the forwards without a row and closes; a rejected row or a
    /// failed save keeps the dialog open on the reason, and stops nothing.
    pub fn run(self, save: impl Fn(Vec<ForwardRule>) -> Result<(), String> + 'static) {
        let ok = gtk4::Button::with_label("OK");
        let cancel = self.modal.button("Cancel", || None);
        {
            let (window, rules, error) = (
                self.modal.window.clone(),
                self.rules.clone(),
                self.error.clone(),
            );
            ok.connect_clicked(move |_| {
                let saved = rules.rules().and_then(|rules| {
                    save(rules).map_err(|reason| format!("Could not save the rules: {reason}"))
                });
                match saved {
                    Ok(()) => {
                        rules.switch_off_unlisted();
                        window.close();
                    }
                    Err(message) => error.set_text(&message),
                }
            });
            self.modal.window.set_default_widget(Some(&ok));
        }
        self.vbox.append(&button_row(&[&cancel, &ok]));
        self.modal.run();
    }
}

/// The top-right help icon: a popover explaining each row control
/// ([`HELP_ENTRIES`]).
fn help_button() -> gtk4::MenuButton {
    let grid = gtk4::Grid::builder()
        .row_spacing(8)
        .column_spacing(12)
        .build();
    set_margins(&grid, 6);
    for (row, (term, explanation)) in (0..).zip(HELP_ENTRIES) {
        let term = gtk4::Label::builder()
            .label(term)
            .halign(gtk4::Align::Start)
            .valign(gtk4::Align::Start)
            .build();
        term.add_css_class("heading");
        let explanation = gtk4::Label::builder()
            .label(explanation)
            .halign(gtk4::Align::Start)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(60)
            .build();
        grid.attach(&term, 0, row, 1, 1);
        grid.attach(&explanation, 1, row, 1, 1);
    }
    let popover = gtk4::Popover::builder().child(&grid).build();
    let button = gtk4::MenuButton::builder()
        .icon_name("dialog-question-symbolic")
        .tooltip_text("What do these options mean?")
        .popover(&popover)
        .valign(gtk4::Align::Center)
        .build();
    button.add_css_class("flat");
    button
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use gtk4::gio;

    use super::*;
    use crate::hotkeys::HotkeyEngine;
    use crate::store::SessionStore;
    use crate::store::model::{ForwardKind, SessionType};
    use crate::transport::forward::{ChannelOpener, ForwardEngine};
    use crate::transport::types::TransportError;
    use crate::ui::dialogs::host_picker::local_shell_session;
    use crate::ui::main_window::MainWindow;
    use crate::ui::settings;
    use crate::ui::tabs::SessionTab;
    use model::KIND_INDEX_REMOTE;
    use status_source::{ForwardEvent, ForwardState};

    fn session_with_rules() -> SessionConfig {
        SessionConfig {
            id: 1,
            name: "web".to_string(),
            forward_rules: Some(vec![
                ForwardRule {
                    kind: ForwardKind::Local,
                    bind_addr: "127.0.0.1".to_string(),
                    bind_port: 8080,
                    remote_host: "web1.lan".to_string(),
                    remote_port: 80,
                    enabled: true,
                },
                ForwardRule {
                    kind: ForwardKind::Remote,
                    bind_addr: "0.0.0.0".to_string(),
                    bind_port: 2222,
                    remote_host: "db.lan".to_string(),
                    remote_port: 22,
                    enabled: false,
                },
            ]),
            ..Default::default()
        }
    }

    /// The status source stands for the SSH connection behind it, so nothing
    /// of a dialog that is gone may keep it.
    pub(in crate::ui) fn a_gone_dialog_lets_its_status_source_go() {
        let session = session_with_rules();
        let build = |parent: &gtk4::Window| {
            let source = Arc::new(FakeStatusSource::new(vec![]));
            let dialog = TunnelsDialog::new(parent, &session, Some(source.clone()));
            assert!(Arc::strong_count(&source) > 1, "the open dialog holds it");
            (source, dialog)
        };
        let held = |source: &Arc<FakeStatusSource>| {
            while glib::MainContext::default().iteration(false) {}
            Arc::strong_count(source) - 1
        };
        let parent = gtk4::Window::new();

        // Closed by the user.
        let (source, dialog) = build(&parent);
        let window = dialog.modal.window.clone();
        glib::idle_add_local_once(move || window.close());
        dialog.run(|_| Ok(()));
        assert_eq!(held(&source), 0, "closed");

        // Taken down with its parent.
        let doomed = gtk4::Window::new();
        let (source, dialog) = build(&doomed);
        glib::idle_add_local_once(move || doomed.destroy());
        dialog.run(|_| Ok(()));
        assert_eq!(held(&source), 0, "destroyed with its parent");

        // Never run.
        let (source, dialog) = build(&parent);
        drop(dialog);
        assert_eq!(held(&source), 0, "never run");
        parent.destroy();
    }

    /// A free loopback port. The socket never listens, so a copy held by a
    /// forked child cannot keep the port.
    fn free_port() -> u16 {
        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket.set_reuseaddr(true).expect("reuseaddr");
        let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        socket.bind(loopback).expect("bind");
        socket.local_addr().expect("its address").port()
    }

    /// An engine serving `rules` whose channels never open, the bridge that
    /// has seen it come up, and the events it sends from then on.
    fn serving(
        rules: Vec<ForwardRule>,
    ) -> (
        ForwardEngine,
        Arc<EngineStatusBridge>,
        tokio::sync::mpsc::Receiver<ForwardEvent>,
    ) {
        let opener: ChannelOpener =
            Arc::new(|_, _| Box::pin(async { Err(TransportError::Cancelled) }));
        let (tx, mut events) = tokio::sync::mpsc::channel(64);
        let engine = ForwardEngine::with_opener(opener, tx);
        let bridge = Arc::new(EngineStatusBridge::new(engine.clone()));
        let count = rules.len();
        engine.start(rules);
        for _ in 0..count {
            bridge.handle_event(events.blocking_recv().expect("a first state"));
        }
        (engine, bridge, events)
    }

    /// The tab's engine runs the rules it was started with, while the dialog
    /// shows the stored ones, which may have changed since: each row stands
    /// for the forward it describes, and no other.
    pub(in crate::ui) fn a_row_controls_only_the_forward_it_describes() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let rule = |bind_port| ForwardRule {
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".to_string(),
            bind_port,
            remote_host: "db.lan".to_string(),
            remote_port: 5432,
            enabled: true,
        };
        let (removed, kept) = (free_port(), free_port());
        let (engine, bridge, mut events) = serving(vec![rule(removed), rule(kept)]);
        bridge.handle_event(ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 3 },
        });
        let open = |port| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();

        // The first rule was removed from the session since the connect.
        let session = SessionConfig {
            forward_rules: Some(vec![rule(kept)]),
            ..session_with_rules()
        };
        let parent = gtk4::Window::new();
        let dialog = TunnelsDialog::new(&parent, &session, Some(bridge.clone()));
        let status = |index: usize| {
            let rows = dialog.rules.rows();
            let status = rows[index].status.as_ref().expect("a live row").text();
            status.to_string()
        };
        let set = |index: usize, on| dialog.rules.rows()[index].enabled.set_active(on);

        let shown = status(0);
        set(0, false);
        bridge.handle_event(events.blocking_recv().expect("the toggle's echo"));
        assert_eq!(
            (shown.as_str(), open(removed), open(kept)),
            ("Listening", true, false),
            "(status shown, removed rule's port open, row's port open)"
        );

        // Edited, the row no longer describes what runs, and drives nothing;
        // edited back, it does again.
        let edit = |port: u16| dialog.rules.rows()[0].bind_port.set_text(&port.to_string());
        edit(1);
        assert_eq!(status(0), "Not running");
        set(0, true);
        assert!(!engine.rules()[1].enabled, "it drove its former forward");
        edit(kept);
        assert_eq!(status(0), "Stopped");

        // A row added here stands for nothing that runs; its box is still
        // there for the rule to be saved.
        dialog.rules.add(&ForwardRuleDraft::default(), None);
        assert_eq!(status(1), "Not running");
        assert!(dialog.rules.rows()[1].enabled.is_sensitive());
        set(1, false);
        assert!(engine.rules()[0].enabled && open(removed));
        assert!(!dialog.rules.drafts()[1].enabled);
        engine.stop();
        dialog.modal.window.close();

        ok_stops_the_forwards_no_saved_row_stands_for();
    }

    /// A removed or edited rule leaves its forward without a row, so nothing
    /// could stop it: OK does, once the rules are saved. A save that fails
    /// stops nothing. Needs a tokio runtime entered.
    fn ok_stops_the_forwards_no_saved_row_stands_for() {
        let rule = |bind_port| ForwardRule {
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".to_string(),
            bind_port,
            remote_host: "db.lan".to_string(),
            remote_port: 5432,
            enabled: true,
        };
        let open = |port| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
        for save_fails in [true, false] {
            let (removed, edited, kept) = (free_port(), free_port(), free_port());
            let rules = vec![rule(removed), rule(edited), rule(kept)];
            let (engine, bridge, _events) = serving(rules.clone());
            let session = SessionConfig {
                forward_rules: Some(rules),
                ..session_with_rules()
            };
            let parent = gtk4::Window::new();
            let dialog = TunnelsDialog::new(&parent, &session, Some(bridge));

            // Remove is the last widget of a row.
            let list_row = dialog.rules.widget().row_at_index(0).expect("first row");
            let remove = list_row
                .child()
                .and_then(|hbox| hbox.last_child())
                .and_downcast::<gtk4::Button>()
                .expect("its Remove button");
            remove.emit_clicked();
            let new_port = free_port().to_string();
            dialog.rules.rows()[1].bind_port.set_text(&new_port);

            let window = dialog.modal.window.clone();
            glib::idle_add_local_once(move || {
                if let Some(ok) = window.default_widget().and_downcast::<gtk4::Button>() {
                    ok.emit_clicked();
                }
                window.close();
            });
            dialog.run(move |_| match save_fails {
                true => Err("database or disk is full".to_string()),
                false => Ok(()),
            });
            assert_eq!(
                (open(removed), open(edited), open(kept)),
                (save_fails, save_fails, true),
                "(removed, edited, kept) ports open after OK; save fails: {save_fails}"
            );
            engine.stop();
            parent.destroy();
        }
    }

    /// A toggle applies at once and Cancel does not take it back, so a row's
    /// box shows what its running forward does, not the stored flag.
    pub(in crate::ui) fn the_box_shows_the_running_forward() {
        let session = session_with_rules();
        let parent = gtk4::Window::new();
        let source = Arc::new(
            FakeStatusSource::new(vec![ForwardState::Listening, ForwardState::Stopped])
                .running(session.forward_rules.clone().unwrap()),
        );
        let build = || TunnelsDialog::new(&parent, &session, Some(source.clone()));

        // Switched off, then left without saving: the forward stays off.
        let dialog = build();
        dialog.rules.rows()[0].enabled.set_active(false);
        drop(dialog);

        let dialog = build();
        let shown = || dialog.rules.rows()[0].enabled.is_active();
        let saved = || dialog.rules.drafts()[0].enabled;
        assert_eq!((shown(), saved()), (false, true), "(box, what OK saves)");
        // One click starts it again, and the two agree.
        dialog.rules.rows()[0].enabled.set_active(true);
        while glib::MainContext::default().iteration(false) {}
        assert_eq!((shown(), saved()), (true, true));
        assert_eq!(source.toggles(), vec![(0, false), (0, true)]);
        dialog.modal.window.close();
    }

    /// Stored rules the dialogs would not let anyone type — a kind that never
    /// starts, an empty bind address — do not keep their session from being
    /// saved. Both dialogs read their rows back through this editor.
    pub(in crate::ui) fn untouched_rules_are_saved_as_they_were() {
        let mut rules = session_with_rules().forward_rules.unwrap();
        rules[0].bind_addr = String::new();
        let editor = RuleEditor::new(None);
        for draft in drafts_from_rules(Some(&rules)) {
            editor.add(&draft, None);
        }
        assert_eq!(editor.rules(), Ok(rules.clone()));
        // Switching a rule on or off leaves the rest of it as stored.
        editor.rows()[1].enabled.set_active(true);
        rules[1].enabled = true;
        assert_eq!(editor.rules(), Ok(rules));
    }

    /// A save that fails keeps the dialog, and the edit, open with the
    /// reason; OK tries again.
    pub(in crate::ui) fn a_failed_save_keeps_the_dialog_open() {
        let parent = gtk4::Window::new();
        let dialog = TunnelsDialog::new(&parent, &session_with_rules(), None);
        let (window, error) = (dialog.modal.window.clone(), dialog.error.clone());
        // Collected inside the dialog's loop, asserted outside: a panic in
        // there cannot unwind through GTK.
        let seen = Rc::new(RefCell::new(Vec::new()));
        let for_idle = seen.clone();
        glib::idle_add_local_once(move || {
            let ok = window.default_widget().and_downcast::<gtk4::Button>();
            for _ in 0..2 {
                if let (Some(ok), true) = (&ok, window.is_visible()) {
                    ok.emit_clicked();
                    let state = (window.is_visible(), error.text().to_string());
                    for_idle.borrow_mut().push(state);
                }
            }
            window.close();
        });
        let attempts = Cell::new(0);
        dialog.run(move |rules| {
            attempts.set(attempts.get() + 1);
            match (attempts.get(), rules.len()) {
                (1, _) => Err("database or disk is full".to_string()),
                (_, 2) => Ok(()),
                (_, count) => Err(format!("{count} rules to save")),
            }
        });
        let seen = seen.take();
        assert_eq!(
            seen.first()
                .map(|(open, message)| (*open, message.as_str())),
            Some((true, "Could not save the rules: database or disk is full")),
            "(still open, message) after the failure"
        );
        assert_eq!(seen.get(1).map(|(open, _)| *open), Some(false), "retried");
    }

    /// The first notebook at or below `widget`: the main window's tabs.
    fn notebook_in(widget: &gtk4::Widget) -> Option<gtk4::Notebook> {
        widget.clone().downcast().ok().or_else(|| {
            std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .find_map(|child| notebook_in(&child))
        })
    }

    /// Forward rules only ever start on an SSH session, so the action, and
    /// the header button with it, is off on every other tab.
    pub(in crate::ui) fn the_action_is_on_only_for_a_stored_ssh_tab() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.tunnels-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        store
            .set_setting(settings::backup::IMPORT_OFFERED_KEY, "1")
            .expect("setting");
        let hotkeys = Rc::new(RefCell::new(HotkeyEngine::new()));
        let main = MainWindow::new(&app, store.clone(), hotkeys);
        let window = main.window().clone();
        let notebook = notebook_in(window.upcast_ref()).expect("the tabs");
        let on = || window.is_action_enabled(TUNNELS_ACTION);
        // Neither has a host, so nothing is dialled.
        let open = |name: &str, session_type| {
            let config = SessionConfig {
                name: name.into(),
                session_type,
                ..Default::default()
            };
            let id = store.insert_session(&config).expect("insert");
            let config = store.get_session(id).expect("the row");
            SessionTab::open(&notebook, &config, &store);
            (id, on())
        };

        let on_home = on();
        let (web, on_ssh) = open("web", SessionType::SSH);
        let (_, on_vnc) = open("desk", SessionType::VNC);
        SessionTab::open(&notebook, &local_shell_session(), &store);
        assert_eq!(
            (on_home, on_ssh, on_vnc, on()),
            (false, true, false, false),
            "(Home, SSH tab, VNC tab, unsaved shell tab)"
        );
        notebook.set_current_page(Some(1));
        assert!(on(), "back on the SSH tab");
        // Its session gone, a click opens nothing and greys the button.
        store.delete_session(web).expect("delete");
        gio::prelude::ActionGroupExt::activate_action(&window, TUNNELS_ACTION, None);
        assert!(!on());

        while notebook.n_pages() > 1 {
            notebook.remove_page(Some(1));
        }
        assert!(!on(), "no tab left");
        window.destroy();
    }

    pub(in crate::ui) fn rows_status_and_toggle() {
        let parent = gtk4::Window::new();
        let session = session_with_rules();

        // Offline: every status cell is the fallback and engine controls
        // are insensitive, but the rules still render.
        let dialog = TunnelsDialog::new(&parent, &session, None);
        assert_eq!(dialog.rules.rows().len(), 2);
        // The help icon carries a popover explaining every row control.
        let help = dialog
            .vbox
            .first_child()
            .and_then(|header| header.last_child())
            .and_downcast::<gtk4::MenuButton>()
            .expect("help button ends the header row")
            .popover()
            .expect("help popover");
        let grid = help.child().and_downcast::<gtk4::Grid>().expect("grid");
        let first = grid.child_at(0, 0).and_downcast::<gtk4::Label>();
        assert_eq!(first.map(|l| l.text()).as_deref(), Some("Kind"));
        for row in dialog.rules.rows().iter() {
            assert_eq!(row.status.as_ref().unwrap().text(), model::OFFLINE_STATUS);
            assert!(!row.enabled.is_sensitive(), "offline: no engine control");
        }
        assert!(!dialog.rules.rows()[0].kind.is_sensitive());
        dialog.modal.window.close();

        // Online through the fake: the snapshot paints, the toggle reaches
        // the source, and a broadcast repaints the cell.
        let source = Arc::new(
            FakeStatusSource::new(vec![ForwardState::Listening, ForwardState::Stopped])
                .running(session.forward_rules.clone().unwrap()),
        );
        let dialog = TunnelsDialog::new(&parent, &session, Some(source.clone()));
        assert_eq!(
            dialog.rules.rows()[0].status.as_ref().unwrap().text(),
            "Listening"
        );
        assert_eq!(
            dialog.rules.rows()[1].status.as_ref().unwrap().text(),
            "Stopped"
        );
        // The Remote row never arms an engine control, even online; its
        // kind still reads Remote. The Local row does arm one.
        assert!(!dialog.rules.rows()[1].enabled.is_sensitive());
        assert_eq!(dialog.rules.rows()[1].kind.selected(), KIND_INDEX_REMOTE);
        assert!(dialog.rules.rows()[0].enabled.is_sensitive());

        dialog.rules.rows()[0].enabled.set_active(false);
        assert_eq!(source.toggles(), vec![(0, false)]);
        // The toggle's echo arrives on the drain; spin the main loop once.
        while glib::MainContext::default().iteration(false) {}
        assert_eq!(
            dialog.rules.rows()[0].status.as_ref().unwrap().text(),
            "Stopped"
        );

        source.emit(ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 2 },
        });
        while glib::MainContext::default().iteration(false) {}
        assert_eq!(
            dialog.rules.rows()[0].status.as_ref().unwrap().text(),
            "2 connections"
        );
        dialog.modal.window.close();
    }
}
