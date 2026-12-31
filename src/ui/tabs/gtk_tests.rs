//! Widget checks; they need a display and run from `ui::gtk_tests`.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gtk4::glib;
use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use tokio_util::sync::CancellationToken;

use super::page_sidebar::{follow_terminal_directory, mark_sidebar_attached};
use super::ssh::arm_fake_forwards;
use super::terminal::{
    focus_after_connect, focus_terminal, keep_shell_directory, page_events, show_session_ended,
    spawn_notification_drain, spawn_state_forward, terminal_state,
};
use super::terminal_tab::TerminalTab;
use super::*;
use crate::hotkeys::dispatch::focus_within;
use crate::macros::{Macro, MacroStep};
use crate::sftp::SftpClient;
use crate::store::model::{AuthMethod, HostKeyPolicy};
use crate::terminal::color_scheme::{Brightness, DARK, LIGHT, Rgb};
use crate::terminal::options::{DefaultColors, SelectionColors, VteBlink, VteCursor, VteOptions};
use crate::terminal::{TerminalDefaults, create_terminal, widget};
use crate::transport::reconnect::{ConnectFn, ConnectFuture};
use crate::transport::supervisor::ConnectionSupervisor;
use crate::transport::types::TransportEvent;
use crate::ui::main_window::SUPERVISOR_KEY;
use crate::ui::panels::macros_panel::MacrosPanel;
use crate::ui::translucency::gtk_tests::pixel_at;
use vte4::prelude::*;

/// A tab out of view posts through the drain, named by its session when
/// the program gave no title; a burst posts once; the drain ends with the
/// channel. The window here is never active, so every tab is out of view
/// (`tray::should_notify` covers the rest without a display).
pub(in crate::ui) fn terminal_notifications_reach_the_desktop_hook() {
    let notebook = gtk4::Notebook::new();
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    let session = SessionConfig {
        id: 1,
        name: "prod-web".into(),
        session_type: SessionType::LocalShell,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session.clone()));
    notebook.append_page(&page, None::<&gtk4::Widget>);

    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let posted: Rc<RefCell<Vec<crate::ui::tray::Alert>>> = Rc::default();
    let sink = posted.clone();
    spawn_notification_drain(&notebook, &page, &session, rx, move |alert| {
        sink.borrow_mut().push(alert.clone());
    });
    for body in ["done", "dropped by the limit"] {
        tx.try_send((String::new(), body.to_string())).unwrap();
    }
    drop(tx);
    let context = glib::MainContext::default();
    while context.iteration(false) {}

    let posted = posted.borrow();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].title, "prod-web");
    assert_eq!(posted[0].body, "done");
    window.close();
}

/// Focusing the current tab hands keyboard focus from the session tree
/// to its terminal; a tab in the background never takes it.
pub(in crate::ui) fn focusing_a_tab_moves_focus_to_its_terminal() {
    let notebook = gtk4::Notebook::new();
    // Stands in for the session tree, which holds focus after a
    // double-click.
    let tree = gtk4::Entry::new();
    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    root.append(&tree);
    root.append(&notebook);
    let window = gtk4::Window::new();
    window.set_child(Some(&root));

    let tabs: Vec<_> = (1..=2)
        .map(|id| {
            let session = SessionConfig {
                id,
                name: format!("local-{id}"),
                session_type: SessionType::LocalShell,
                ..Default::default()
            };
            let page = page_content(&Rc::new(session.clone()));
            let backend = create_terminal().backend;
            set_terminal_area(&page, &backend.widget());
            terminal_state(&page)
                .terminal
                .replace(Some(backend.clone()));
            notebook.append_page(&page, None::<&gtk4::Widget>);
            (session, page, backend.widget())
        })
        .collect();
    window.present();
    for _ in 0..10 {
        glib::MainContext::default().iteration(false);
    }

    let [(_, first_page, first_terminal), (_, _, second_terminal)] = &tabs[..] else {
        unreachable!();
    };
    notebook.set_current_page(Some(1));
    tree.grab_focus();
    focus_terminal(&notebook, first_page);
    assert!(focus_within(&tree), "a background tab took focus");

    notebook.set_current_page(Some(0));
    focus_terminal(&notebook, first_page);
    assert!(focus_within(first_terminal), "the opened tab's terminal");
    assert!(!focus_within(second_terminal));
    window.destroy();
}

/// A reconnect finishing on the current tab leaves focus where the user
/// put it; it takes focus only when nothing holds it, while a
/// user-started connect always does.
pub(in crate::ui) fn reconnect_does_not_steal_focus() {
    let notebook = gtk4::Notebook::new();
    let tree = gtk4::Entry::new();
    // Stands in for the SFTP sidebar's path entry, in the side dock.
    let sidebar_entry = gtk4::Entry::new();
    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    root.append(&tree);
    root.append(&sidebar_entry);
    root.append(&notebook);
    let window = gtk4::Window::new();
    window.set_child(Some(&root));

    let session = SessionConfig {
        id: 1,
        name: "local-1".into(),
        session_type: SessionType::LocalShell,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session));
    let backend = create_terminal().backend;
    let terminal = backend.widget();
    set_terminal_area(&page, &terminal);
    terminal_state(&page).terminal.replace(Some(backend));
    notebook.append_page(&page, None::<&gtk4::Widget>);
    window.present();
    for _ in 0..10 {
        glib::MainContext::default().iteration(false);
    }

    // Reconnect while typing in the sidebar, then in the tree.
    for holder in [
        sidebar_entry.upcast_ref::<gtk4::Widget>(),
        tree.upcast_ref(),
    ] {
        holder.grab_focus();
        state(&page).focus_on_connect.set(false);
        focus_after_connect(&notebook, &page);
        assert!(focus_within(holder), "a reconnect stole focus");
    }

    // Reconnect after the focused terminal went away with the connection.
    gtk4::prelude::GtkWindowExt::set_focus(&window, None::<&gtk4::Widget>);
    focus_after_connect(&notebook, &page);
    assert!(focus_within(&terminal), "an unclaimed focus is taken back");

    // A user-started connect takes focus from the tree.
    tree.grab_focus();
    state(&page).focus_on_connect.set(true);
    focus_after_connect(&notebook, &page);
    assert!(focus_within(&terminal), "a user-started connect");
    assert!(
        !state(&page).focus_on_connect.get(),
        "the request is one-shot"
    );
    window.destroy();
}

/// Closing the focused tab hands focus to the terminal of the tab left
/// current, not the notebook GTK leaves it on; closing a tab while the
/// tree holds focus leaves it there.
pub(in crate::ui) fn closing_a_tab_focuses_the_next_terminal() {
    let notebook = gtk4::Notebook::new();
    let tree = gtk4::Entry::new();
    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    root.append(&tree);
    root.append(&notebook);
    let window = gtk4::Window::new();
    window.set_child(Some(&root));

    let open_shell = |id| {
        let session = SessionConfig {
            id,
            name: format!("local-{id}"),
            session_type: SessionType::LocalShell,
            ..Default::default()
        };
        let page = page_content(&Rc::new(session));
        let backend = create_terminal().backend;
        set_terminal_area(&page, &backend.widget());
        terminal_state(&page)
            .terminal
            .replace(Some(backend.clone()));
        notebook.append_page(&page, None::<&gtk4::Widget>);
        backend.widget()
    };
    let terminals: Vec<_> = (1..=3).map(open_shell).collect();
    install_teardown_on_remove(&notebook);
    window.present();
    for _ in 0..10 {
        glib::MainContext::default().iteration(false);
    }

    notebook.set_current_page(Some(2));
    terminals[2].grab_focus();
    notebook.remove_page(Some(2));
    assert_eq!(notebook.current_page(), Some(1));
    assert!(focus_within(&terminals[1]), "the next tab's terminal");

    tree.grab_focus();
    notebook.remove_page(Some(1));
    assert!(focus_within(&tree), "a close stole focus from the tree");
    assert!(!focus_within(&terminals[0]));

    // A VNC tab left current gets it too, on its desktop.
    let desk = page_content(&Rc::new(SessionConfig {
        id: 4,
        name: "desk".into(),
        session_type: SessionType::VNC,
        ..Default::default()
    }));
    let pixels = Arc::new(std::sync::Mutex::new(crate::vnc::VncPixels::new(4, 2)));
    let view = vnc::View::new(pixels, Box::new(|_| true), false, false);
    let desktop = vnc::build_area(&view);
    set_terminal_area(&desk, &desktop);
    notebook.append_page(&desk, None::<&gtk4::Widget>);
    let shell = open_shell(5);
    for _ in 0..10 {
        glib::MainContext::default().iteration(false);
    }
    notebook.set_current_page(Some(2));
    shell.grab_focus();
    notebook.remove_page(Some(2));
    assert_eq!(notebook.current_page(), Some(1));
    assert!(focus_within(&desktop), "the VNC tab's desktop");
    window.destroy();
}

/// `next_tab`, `prev_tab` and `goto_tab_N` put the keyboard in the
/// terminal of the tab they show, on each backend: from the terminal of
/// the tab left, from the session tree, and from the tab bar when the tab
/// was current already. With no tab to show, focus stays put.
pub(in crate::ui) fn the_tab_actions_focus_the_terminal() {
    tab_actions_focus_the_terminal("vte");
    #[cfg(feature = "backend-ghostty")]
    {
        use crate::terminal::{BackendKind, install_backend_preference};
        install_backend_preference(BackendKind::Ghostty);
        tab_actions_focus_the_terminal("ghostty");
        install_backend_preference(BackendKind::Vte);
    }
}

fn tab_actions_focus_the_terminal(backend_name: &str) {
    let notebook = gtk4::Notebook::new();
    let tree = gtk4::Entry::new();
    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    root.append(&tree);
    root.append(&notebook);
    let window = gtk4::ApplicationWindow::builder().build();
    window.set_child(Some(&root));

    let home: gtk4::Widget = gtk4::Label::new(Some("Home")).upcast();
    notebook.append_page(&home, None::<&gtk4::Widget>);
    let terminals: Vec<_> = (1..=2)
        .map(|id| {
            let session = SessionConfig {
                id,
                name: format!("local-{id}"),
                session_type: SessionType::LocalShell,
                ..Default::default()
            };
            let page = page_content(&Rc::new(session));
            let backend = create_terminal().backend;
            assert_eq!(backend.name(), backend_name);
            set_terminal_area(&page, &backend.widget());
            terminal_state(&page)
                .terminal
                .replace(Some(backend.clone()));
            notebook.append_page(&page, None::<&gtk4::Widget>);
            backend.widget()
        })
        .collect();
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    actions::install(&window, &notebook, &home, &store);
    window.present();
    for _ in 0..10 {
        glib::MainContext::default().iteration(false);
    }
    let act = |id: &str| gtk4::gio::prelude::ActionGroupExt::activate_action(&window, id, None);

    notebook.set_current_page(Some(1));
    terminals[0].grab_focus();
    act("next_tab");
    assert_eq!(notebook.current_page(), Some(2));
    assert!(focus_within(&terminals[1]), "from the tab left");

    tree.grab_focus();
    act("prev_tab");
    assert_eq!(notebook.current_page(), Some(1));
    assert!(focus_within(&terminals[0]), "from the session tree");

    notebook.grab_focus();
    act("goto_tab_1");
    assert!(focus_within(&terminals[0]), "the tab was current already");

    tree.grab_focus();
    act("goto_tab_3");
    assert!(focus_within(&tree), "there is no third tab");
    window.destroy();
}

/// The shell's OSC 7 report moves the page's sidebar — through the real
/// VTE signal, and the Ghostty view's hook when built — while a report
/// from another host (a nested ssh) does not.
pub(in crate::ui) fn sftp_sidebar_follows_the_shell_directory() {
    sidebar_follows_the_shell_directory("vte");
    #[cfg(feature = "backend-ghostty")]
    {
        use crate::terminal::{BackendKind, install_backend_preference};
        install_backend_preference(BackendKind::Ghostty);
        sidebar_follows_the_shell_directory("ghostty");
        install_backend_preference(BackendKind::Vte);
    }
}

fn sidebar_follows_the_shell_directory(backend_name: &str) {
    let session = SessionConfig {
        id: 1,
        name: "ssh-1".into(),
        session_type: SessionType::SSH,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session));
    let backend = create_terminal().backend;
    assert_eq!(backend.name(), backend_name);
    let terminal = backend.widget();
    set_terminal_area(&page, &terminal);
    follow_terminal_directory(&page, &terminal);
    let sidebar = SessionTab::sidebar_for_page(&page).expect("an SSH page's sidebar");

    // VTE parses fed bytes on a timer, not inline.
    let pump = || {
        for _ in 0..100 {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let report = |uri: &str| {
        backend.write(format!("\x1b]7;{uri}\x07").as_bytes());
        pump();
    };
    report("file://box/srv/my%20site");
    assert_eq!(sidebar.path_text(), "/srv/my site");
    report("file://inner/tmp");
    assert_eq!(sidebar.path_text(), "/srv/my site", "another host");
    report("file://box/var/log");
    assert_eq!(sidebar.path_text(), "/var/log");

    // The sidebar probes for a shell that reports nothing: after input, as
    // if typed, and the output that follows it.
    let typed = Rc::new(RefCell::new(Vec::new()));
    let outputs = Rc::new(Cell::new(0));
    let (heard, seen) = (typed.clone(), outputs.clone());
    widget::connect_input(&terminal, move |data| {
        heard.borrow_mut().extend_from_slice(data)
    });
    widget::connect_output(&terminal, move || seen.set(seen.get() + 1));
    backend.send_input(b"ls\r");
    backend.write(b"done\r\n");
    pump();
    assert_eq!(*typed.borrow(), b"ls\r");
    assert!(outputs.get() > 0, "output went unheard");
}

/// A connected tab keeps the directory its shell reports, decoded, through
/// the real connect path on each backend.
pub(in crate::ui) fn a_terminal_tab_keeps_the_shell_directory() {
    tab_keeps_the_shell_directory("vte");
    #[cfg(feature = "backend-ghostty")]
    {
        use crate::terminal::{BackendKind, install_backend_preference};
        install_backend_preference(BackendKind::Ghostty);
        tab_keeps_the_shell_directory("ghostty");
        install_backend_preference(BackendKind::Vte);
    }
}

fn tab_keeps_the_shell_directory(backend_name: &str) {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let dir = tempfile::tempdir().expect("temp dir");
    let shell = dir.path().join("reporting-shell");
    std::fs::write(
        &shell,
        "#!/bin/sh\nprintf '\\033]7;file://box/srv/my%%20site\\007'\nexec sleep 30\n",
    )
    .expect("write the shell");
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let notebook = gtk4::Notebook::new();
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    window.present();
    let session = SessionConfig {
        id: 7_002,
        name: "local".into(),
        session_type: SessionType::LocalShell,
        local_shell: Some(shell.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));

    let page = SessionTab::open(&notebook, &session, &store);
    assert_eq!(SessionTab::shell_directory_for_page(&page), None);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while SessionTab::shell_directory_for_page(&page).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "{backend_name}: the tab never kept the report"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        SessionTab::active_terminal(&notebook).unwrap().name(),
        backend_name
    );
    assert_eq!(
        SessionTab::shell_directory_for_page(&page).as_deref(),
        Some("/srv/my site")
    );
    close_tab(&notebook, &page);
    window.destroy();
    for _ in 0..20 {
        glib::MainContext::default().iteration(false);
    }
}

/// A new terminal on the page starts with no directory, and a report the
/// one it replaced still had in flight does not land on it.
pub(in crate::ui) fn a_replaced_terminal_no_longer_reports_to_the_tab() {
    let session = SessionConfig {
        id: 1,
        name: "ssh-1".into(),
        session_type: SessionType::SSH,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session));
    let report = |backend: &Arc<dyn TerminalBackend>, uri: &str| {
        backend.write(format!("\x1b]7;{uri}\x07").as_bytes());
        // VTE parses fed bytes on a timer, not inline.
        for _ in 0..100 {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    let old = create_terminal().backend;
    set_terminal_area(&page, &old.widget());
    keep_shell_directory(&page, &old.widget());
    report(&old, "file://box/srv");
    assert_eq!(
        SessionTab::shell_directory_for_page(&page).as_deref(),
        Some("/srv")
    );

    let new = create_terminal().backend;
    set_terminal_area(&page, &new.widget());
    keep_shell_directory(&page, &new.widget());
    assert_eq!(SessionTab::shell_directory_for_page(&page), None);
    report(&old, "file://box/tmp");
    assert_eq!(SessionTab::shell_directory_for_page(&page), None);
    report(&new, "file://box/var/log");
    assert_eq!(
        SessionTab::shell_directory_for_page(&page).as_deref(),
        Some("/var/log")
    );
}

/// An SSH page as `on_connect` leaves it: a terminal with its transport
/// wired, an attached sidebar that does not follow the shell, and armed
/// forwards.
struct ConnectedPage {
    notebook: gtk4::Notebook,
    page: gtk4::Widget,
    /// Weak, so a check can tell the sidebar was let go.
    sidebar: glib::WeakRef<gtk4::Widget>,
    /// Fired when the transport's wiring closes.
    transport: CancellationToken,
    /// Fired when the sidebar's SFTP task is shut down.
    sftp: CancellationToken,
}

fn connected_ssh_page() -> ConnectedPage {
    let session = SessionConfig {
        id: 1,
        name: "ssh-1".into(),
        session_type: SessionType::SSH,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session));
    let backend = create_terminal().backend;
    set_terminal_area(&page, &backend.widget());
    let (wiring, transport) = TerminalTab::idle();
    let terminal = terminal_state(&page);
    terminal.terminal.replace(Some(backend));
    terminal.terminal_tab.replace(Some(wiring));
    let notebook = gtk4::Notebook::new();
    notebook.append_page(&page, None::<&gtk4::Widget>);
    let sidebar = SessionTab::sidebar_for_page(&page).expect("an SSH page's sidebar");
    sidebar.set_following(false);
    let sftp = CancellationToken::new();
    let (commands, _) = tokio::sync::mpsc::channel(1);
    sidebar.attach_client(SftpClient::from_parts(commands, sftp.clone()));
    mark_sidebar_attached(&page);
    arm_fake_forwards(&page);
    ConnectedPage {
        notebook,
        sidebar: sidebar.widget().downgrade(),
        page,
        transport,
        sftp,
    }
}

impl ConnectedPage {
    /// Send `event` down the page's state channel and let it land.
    fn receive(&self, event: TransportEvent) {
        let session = state(&self.page).session().expect("a session tab");
        let events = page_events(&self.notebook, &self.page, &session, "box".into(), 22);
        events.send(event).unwrap();
        settle();
    }

    /// The page let go of everything holding its connection, and has an
    /// empty sidebar in the old one's place.
    fn assert_released(&self) {
        settle();
        assert!(
            ssh::forward_source(&self.page).is_none(),
            "the forwards run on"
        );
        assert!(self.transport.is_cancelled(), "the transport stays wired");
        assert!(self.sftp.is_cancelled(), "the SFTP task runs on");
        assert!(self.sidebar.upgrade().is_none(), "the old sidebar lives on");
        let new = SessionTab::sidebar_for_page(&self.page).expect("a sidebar after the end");
        assert!(!new.is_following(), "the follow setting carries over");
    }
}

/// Run the main context until it has nothing left to do.
fn settle() {
    let context = glib::MainContext::default();
    while context.iteration(false) {}
}

/// The shell exiting ends the forwards, the transport and the SFTP session.
pub(in crate::ui) fn the_connection_ends_with_the_shell() {
    let ssh = connected_ssh_page();
    show_session_ended(&ssh.notebook, &ssh.page);
    ssh.assert_released();
}

/// Disconnect ends them too, and the tab reads as disconnected.
pub(in crate::ui) fn disconnect_ends_the_connection() {
    let ssh = connected_ssh_page();
    let cancel = CancellationToken::new();
    let (_state_tx, state_rx) = tokio::sync::mpsc::unbounded_channel();
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_state_forward(
        &ssh.notebook,
        &ssh.page,
        current_gen(&ssh.page),
        cancel.clone(),
        state_rx,
        events,
    );
    cancel.cancel();
    ssh.assert_released();
    assert_eq!(
        state(&ssh.page).status.borrow().state,
        TransportState::Disconnected
    );
}

/// So does a lost connection, even when reconnecting waits for the user
/// (`reconnect_on_drop` off).
pub(in crate::ui) fn a_lost_connection_ends_it_without_auto_reconnect() {
    resilience::install_settings(true, false);
    let ssh = connected_ssh_page();
    ssh.receive(TransportEvent::ConnectionLost);
    resilience::reset_registry();
    ssh.assert_released();
}

/// With `reconnect_on_drop` off, a dropped connection asks there and then,
/// about the tab's own host, in a dialog over its window.
pub(in crate::ui) fn a_dropped_connection_asks_before_reconnecting() {
    resilience::install_settings(true, false);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    window.present();
    let session = SessionConfig {
        id: 7_020,
        name: "local".into(),
        session_type: SessionType::LocalShell,
        local_shell: Some("/bin/sh".into()),
        ..Default::default()
    };
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    let page = SessionTab::open(&notebook, &session, &store);
    wait_connected(&page);

    let session = Rc::new(session);
    page_events(&notebook, &page, &session, String::new(), 0)
        .send(TransportEvent::ConnectionLost)
        .expect("the tab's drain");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let dialog = loop {
        if let Some(dialog) = dialog_asking("Reconnect to") {
            break dialog;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "nothing was asked about the dropped connection"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    };
    let asked = texts(dialog.upcast_ref());
    assert!(
        asked.contains("Reconnect to /bin/sh? (attempt 1)"),
        "{asked}"
    );
    assert_eq!(dialog.transient_for().as_ref(), Some(&window));

    // The question comes unasked, maybe while the user types in the
    // terminal: neither Enter nor Space may accept it.
    let no = button(dialog.upcast_ref(), "No").expect("a No button");
    assert_eq!(
        dialog.default_widget().as_ref(),
        Some(no.upcast_ref()),
        "Enter's button"
    );
    assert_eq!(
        gtk4::prelude::GtkWindowExt::focus(&dialog).as_ref(),
        Some(no.upcast_ref()),
        "Space's button"
    );
    no.emit_clicked();
    settle();
    close_tab(&notebook, &page);
    window.destroy();
    resilience::install_settings(true, true);
}

/// The visible window whose text holds `question`.
fn dialog_asking(question: &str) -> Option<gtk4::Window> {
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
        .find(|window| window.is_visible() && texts(window.upcast_ref()).contains(question))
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

/// The button labelled `label` at or below `widget`.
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

/// A connect the user starts (Retry) ends the tab's reconnect run, so a run
/// waiting out its backoff never replaces that connection; the driver's own
/// redial leaves its run going.
pub(in crate::ui) fn a_user_connect_ends_the_reconnect_run() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let session = Rc::new(SessionConfig {
        id: 1,
        name: "db".into(),
        session_type: SessionType::SSH,
        host: Some("db.example".into()),
        username: Some("ops".into()),
        ..Default::default()
    });
    // Outside a window the SSH flow stops before it dials.
    let page = page_content(&session);
    notebook.append_page(&page, None::<&gtk4::Widget>);
    let tab_id = state(&page).tab_id.get();
    let never: ConnectFn = Arc::new(|| Box::pin(std::future::pending()) as ConnectFuture);
    let cancel = resilience::register_connected_tab(tab_id, never);
    assert!(resilience::activate_reconnect(Some(tab_id), None, None).started());

    let (reply, _verdict) = oneshot::channel();
    let next = current_gen(&page).wrapping_add(1);
    state(&page).redial.replace(Some((next, reply)));
    start_connect(&notebook, &page, &session);
    assert_eq!(
        resilience::activate_reconnect(Some(tab_id), None, None),
        resilience::ReconnectAction::AlreadyRunning { tab_id },
        "the driver's redial must not end its own run"
    );

    start_connect(&notebook, &page, &session);
    assert!(
        resilience::activate_reconnect(Some(tab_id), None, None).started(),
        "a user's connect must end the run"
    );
    assert!(!cancel.is_cancelled());
    resilience::teardown_tab(tab_id);
}

/// A connect the user starts ends the tab's reconnect run. When that connect
/// fails, or is cancelled, closing the tab asks nothing.
pub(in crate::ui) fn a_failed_or_cancelled_retry_leaves_nothing_to_warn_about() {
    resilience::install_settings(true, true);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    // One server turns the sign-in down, the other never answers.
    let (refusing, _) = runtime.block_on(refusing_server());
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let silent_port = silent.local_addr().expect("its address").port();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::ApplicationWindow::builder().build();
    window.set_child(Some(&notebook));
    set_data(
        &window,
        SUPERVISOR_KEY,
        Arc::new(ConnectionSupervisor::<SshConnection>::new()),
    );
    // A tab whose run waits for its next attempt, the last one having
    // failed.
    let between_attempts = |port| {
        let session = Rc::new(SessionConfig {
            id: 1,
            name: "db".into(),
            session_type: SessionType::SSH,
            host: Some("127.0.0.1".into()),
            port: Some(port),
            username: Some("ops".into()),
            auth_method: Some(AuthMethod::None),
            host_key_policy: Some(HostKeyPolicy::Off),
            ..Default::default()
        });
        let page = page_content(&session);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        let tab_id = state(&page).tab_id.get();
        let never: ConnectFn = Arc::new(|| Box::pin(std::future::pending()) as ConnectFuture);
        resilience::register_connected_tab(tab_id, never);
        assert!(resilience::activate_reconnect(Some(tab_id), None, None).started());
        resilience::set_tab_state(tab_id, TransportState::Reconnecting { attempt: 1 });
        (page, tab_id, session)
    };

    let (page, tab_id, session) = between_attempts(refusing);
    // As Retry does.
    start_connect(&notebook, &page, &session);
    wait_failed(&page);
    assert!(
        !resilience::should_show_close_warning(tab_id, None),
        "after a failed Retry"
    );
    resilience::teardown_tab(tab_id);

    let (page, tab_id, session) = between_attempts(silent_port);
    start_connect(&notebook, &page, &session);
    press(&page, "Cancel");
    assert_eq!(page_state(&page), Some(TransportState::Disconnected));
    assert!(
        !resilience::should_show_close_warning(tab_id, None),
        "after a cancelled Retry"
    );
    resilience::teardown_tab(tab_id);
    window.destroy();
}

/// A server on loopback that turns every sign-in down, counting the
/// connections it takes.
async fn refusing_server() -> (u16, Arc<AtomicUsize>) {
    struct Refusing;
    impl russh::server::Handler for Refusing {
        type Error = russh::Error;
    }
    let mut seed = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut seed))
        .expect("a host key seed");
    let mut config = russh::server::Config::default();
    config
        .keys
        .push(PrivateKey::from(Ed25519Keypair::from_seed(&seed)));
    config.auth_rejection_time = Duration::ZERO;
    let config = Arc::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let port = listener.local_addr().expect("its address").port();
    let dials = Arc::new(AtomicUsize::new(0));
    let taken = dials.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            taken.fetch_add(1, Ordering::SeqCst);
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(session) = russh::server::run_stream(config, stream, Refusing).await {
                    let _ = session.await;
                }
            });
        }
    });
    (port, dials)
}

/// A redial the server turns down reaches its reconnect run as a refused
/// sign-in, not as a failed connection.
pub(in crate::ui) fn a_refused_redial_reaches_its_run_as_a_refusal() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::ApplicationWindow::builder().build();
    window.set_child(Some(&notebook));
    set_data(
        &window,
        SUPERVISOR_KEY,
        Arc::new(ConnectionSupervisor::<SshConnection>::new()),
    );
    let session = Rc::new(SessionConfig {
        id: 1,
        name: "db".into(),
        session_type: SessionType::SSH,
        host: Some("127.0.0.1".into()),
        port: Some(runtime.block_on(refusing_server()).0),
        username: Some("ops".into()),
        auth_method: Some(AuthMethod::None),
        host_key_policy: Some(HostKeyPolicy::Off),
        ..Default::default()
    });
    let page = page_content(&session);
    notebook.append_page(&page, None::<&gtk4::Widget>);

    // As the run's redial does.
    let (reply, mut verdict) = oneshot::channel();
    let next = current_gen(&page).wrapping_add(1);
    state(&page).redial.replace(Some((next, reply)));
    start_connect(&notebook, &page, &session);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let verdict = loop {
        if let Ok(verdict) = verdict.try_recv() {
            break verdict;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the attempt never ended"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        matches!(verdict, Err(TransportError::AuthFailed(_))),
        "the run was told {verdict:?}"
    );
    window.destroy();
}

/// While a reconnect run's attempt is under way the tab reads as
/// reconnecting; a connect the user starts reads as connecting.
pub(in crate::ui) fn a_reconnect_attempt_reads_as_reconnecting() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    // Its connections are never answered, so a dial stays under way.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = silent.local_addr().expect("its address").port();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::ApplicationWindow::builder().build();
    window.set_child(Some(&notebook));
    set_data(
        &window,
        SUPERVISOR_KEY,
        Arc::new(ConnectionSupervisor::<SshConnection>::new()),
    );
    let session = Rc::new(SessionConfig {
        id: 1,
        name: "db".into(),
        session_type: SessionType::SSH,
        host: Some("127.0.0.1".into()),
        port: Some(port),
        username: Some("ops".into()),
        auth_method: Some(AuthMethod::None),
        host_key_policy: Some(HostKeyPolicy::Off),
        ..Default::default()
    });
    let page = page_content(&session);
    notebook.append_page(&page, None::<&gtk4::Widget>);
    let events = page_events(&notebook, &page, &session, "127.0.0.1".into(), port);
    let announce = |state| {
        let event = TransportEvent::StateChanged(state);
        events.send(event).expect("the tab's drain");
        settle();
    };

    // What a run does for an attempt: announce it, then redial.
    let second = TransportState::Reconnecting { attempt: 2 };
    announce(second.clone());
    let (reply, _verdict) = oneshot::channel();
    let next = current_gen(&page).wrapping_add(1);
    state(&page).redial.replace(Some((next, reply)));
    start_connect(&notebook, &page, &session);
    assert_eq!(page_state(&page), Some(second.clone()), "while it dials");
    // A local shell's and a serial line's transports announce this
    // themselves.
    announce(TransportState::Connecting);
    assert_eq!(page_state(&page), Some(second), "as a transport connects");

    start_connect(&notebook, &page, &session);
    assert_eq!(
        page_state(&page),
        Some(TransportState::Connecting),
        "the user's own connect"
    );
    close_tab(&notebook, &page);
    window.destroy();
}

/// `config` saved in `store`, as read back.
fn stored(store: &SessionStore, config: SessionConfig) -> SessionConfig {
    let id = store.insert_session(&config).expect("insert");
    store.get_session(id).expect("the row")
}

/// Run the main loop until `done`, or fail with `what`.
fn run_until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn page_state(page: &gtk4::Widget) -> Option<TransportState> {
    SessionTab::page_status(page).map(|status| status.state)
}

fn wait_failed(page: &gtk4::Widget) {
    run_until("the connect never failed", || {
        matches!(page_state(page), Some(TransportState::Error(_)))
    });
}

/// The user name the tab of `page` goes by.
fn user_of(page: &gtk4::Widget) -> Option<String> {
    SessionTab::status_session(page)?.user
}

fn press(page: &gtk4::Widget, label: &str) {
    button(page, label)
        .unwrap_or_else(|| panic!("no {label} button"))
        .emit_clicked();
}

/// Retry dials the session as it is saved now, and the tab goes by that
/// copy from then on, also once the row is gone.
pub(in crate::ui) fn retry_dials_the_session_as_saved_now() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::ApplicationWindow::builder().build();
    window.set_child(Some(&notebook));
    set_data(
        &window,
        SUPERVISOR_KEY,
        Arc::new(ConnectionSupervisor::<SshConnection>::new()),
    );
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    // Nothing listens on a port that was just let go.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a loopback port")
        .port();
    let mut session = stored(
        &store,
        SessionConfig {
            name: "db".into(),
            host: Some("127.0.0.1".into()),
            port: Some(closed),
            username: Some("ops".into()),
            auth_method: Some(AuthMethod::None),
            host_key_policy: Some(HostKeyPolicy::Off),
            ..Default::default()
        },
    );
    let page = SessionTab::open(&notebook, &session, &store);
    wait_failed(&page);

    let (port, dials) = runtime.block_on(refusing_server());
    session.port = Some(port);
    session.username = Some("admin".into());
    store.update_session(&session).expect("the edit");
    press(&page, "Retry");
    wait_failed(&page);
    assert_eq!(dials.load(Ordering::SeqCst), 1, "dials of the new port");
    assert_eq!(SessionTab::page_status(&page).unwrap().port, port);
    assert_eq!(user_of(&page).as_deref(), Some("admin"));

    store.delete_session(session.id).expect("delete");
    press(&page, "Retry");
    wait_failed(&page);
    assert_eq!(dials.load(Ordering::SeqCst), 2, "the copy the tab has");
    assert_eq!(user_of(&page).as_deref(), Some("admin"));

    close_tab(&notebook, &page);
    window.destroy();
}

/// A new connect reads the row again, but tmux stays with one tab of the
/// session: a tab opened without it stays without, and one that finds it
/// switched on takes it only while no other tab runs it.
pub(in crate::ui) fn a_reconnect_leaves_tmux_to_one_tab() {
    let notebook = gtk4::Notebook::new();
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    store.set_setting(TMUX_NOTICE_SETTING, "0").expect("save");
    let uses_tmux = |page: &gtk4::Widget| state(page).session().unwrap().tmux_enabled;
    // No host, so nothing is dialled and every tab offers Retry.
    let mut session = stored(
        &store,
        SessionConfig {
            name: "box".into(),
            tmux_enabled: true,
            ..Default::default()
        },
    );
    let holder = SessionTab::open(&notebook, &session, &store);
    let plain = SessionTab::open(&notebook, &session, &store);

    session.username = Some("ops".into());
    store.update_session(&session).expect("the edit");
    press(&plain, "Retry");
    assert_eq!(user_of(&plain).as_deref(), Some("ops"), "the edit");
    assert!(!uses_tmux(&plain), "the other tab holds tmux");
    press(&holder, "Retry");
    assert!(uses_tmux(&holder));
    close_tab(&notebook, &holder);
    press(&plain, "Retry");
    assert!(!uses_tmux(&plain), "a tab opened without tmux stays so");
    close_tab(&notebook, &plain);

    session.tmux_enabled = false;
    store.update_session(&session).expect("the edit");
    let first = SessionTab::open(&notebook, &session, &store);
    let second = SessionTab::open(&notebook, &session, &store);
    session.tmux_enabled = true;
    store.update_session(&session).expect("the edit");
    press(&first, "Retry");
    assert!(uses_tmux(&first), "switched on since the tab opened");
    press(&second, "Retry");
    assert!(!uses_tmux(&second), "the first tab holds tmux now");
    close_tab(&notebook, &first);
    close_tab(&notebook, &second);
}

/// A tab is built for its session's type: after a change of type it does
/// not connect, says to open the session again, and ends a reconnect run.
pub(in crate::ui) fn a_changed_session_type_is_not_connected() {
    let notebook = gtk4::Notebook::new();
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    // No host, so nothing is dialled.
    let mut session = stored(&store, SessionConfig::default());
    let opened_as = Rc::new(session.clone());
    let page = SessionTab::open(&notebook, &session, &store);

    session.session_type = SessionType::VNC;
    store.update_session(&session).expect("the edit");
    press(&page, "Retry");
    let shown = texts(&page);
    assert!(shown.contains("Open the session again"), "{shown}");

    // As the run's redial does.
    let (reply, mut verdict) = oneshot::channel();
    let next = current_gen(&page).wrapping_add(1);
    state(&page).redial.replace(Some((next, reply)));
    start_connect(&notebook, &page, &opened_as);
    let verdict = verdict.try_recv();
    assert!(
        matches!(verdict, Ok(Err(TransportError::Cancelled))),
        "the run was told {verdict:?}"
    );
    close_tab(&notebook, &page);

    refusals_before_dialing_publish_their_error();
}

/// A connect refused before it dials (no host) puts its error on the
/// page's status for the status bar, and still answers a waiting run.
fn refusals_before_dialing_publish_their_error() {
    let notebook = gtk4::Notebook::new();
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    for session_type in [SessionType::SSH, SessionType::VNC, SessionType::RDP] {
        let session = stored(
            &store,
            SessionConfig {
                name: "no-host".into(),
                session_type: session_type.clone(),
                port: Some(1234),
                host: None,
                ..Default::default()
            },
        );
        let page = SessionTab::open(&notebook, &session, &store);
        publish_status(&page, TransportState::Disconnected, "last.example", 22);
        let (reply, mut verdict) = oneshot::channel();
        let next = current_gen(&page).wrapping_add(1);
        state(&page).redial.replace(Some((next, reply)));
        start_connect(&notebook, &page, &Rc::new(session.clone()));
        let verdict = verdict.try_recv();
        assert!(
            matches!(
                verdict,
                Ok(Err(TransportError::ConnectionFailed(ref message))) if message == NO_HOST
            ),
            "{session_type:?}: the run was told {verdict:?}"
        );
        let status = SessionTab::page_status(&page).expect("a session page");
        assert!(
            matches!(&status.state, TransportState::Error(message) if message == NO_HOST),
            "{session_type:?}: {:?}",
            status.state
        );
        assert_eq!(
            (status.host.as_str(), status.port),
            ("", 1234),
            "{session_type:?}"
        );
        assert!(texts(&page).contains(NO_HOST), "{session_type:?}");
        close_tab(&notebook, &page);
    }
}

/// A tab of a saved local shell, connected, in a window of its own.
struct ShellTab {
    window: gtk4::Window,
    notebook: gtk4::Notebook,
    store: Rc<SessionStore>,
    /// The row as the tab was opened.
    session: SessionConfig,
    page: gtk4::Widget,
    /// Holds [`other_shell`](Self::other_shell).
    _scripts: tempfile::TempDir,
    /// A second shell to point the row at.
    other_shell: String,
}

impl ShellTab {
    fn open() -> Self {
        let notebook = gtk4::Notebook::new();
        let window = gtk4::Window::new();
        window.set_child(Some(&notebook));
        window.present();
        let scripts = tempfile::tempdir().expect("temp dir");
        let script = scripts.path().join("other-shell");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write the shell");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        let session = stored(
            &store,
            SessionConfig {
                name: "local".into(),
                session_type: SessionType::LocalShell,
                local_shell: Some("/bin/sh".into()),
                ..Default::default()
            },
        );
        let page = SessionTab::open(&notebook, &session, &store);
        wait_connected(&page);
        Self {
            window,
            notebook,
            store,
            session,
            page,
            other_shell: script.to_string_lossy().into_owned(),
            _scripts: scripts,
        }
    }

    /// Point the row at the other shell, then drop the connection.
    fn edit_and_drop(&self) {
        let edited = SessionConfig {
            name: "renamed".into(),
            local_shell: Some(self.other_shell.clone()),
            ..self.session.clone()
        };
        self.store.update_session(&edited).expect("the edit");
        let opened_as = Rc::new(self.session.clone());
        page_events(&self.notebook, &self.page, &opened_as, "/bin/sh".into(), 0)
            .send(TransportEvent::ConnectionLost)
            .expect("the tab's drain");
    }

    fn close(self) {
        close_tab(&self.notebook, &self.page);
        self.window.destroy();
    }
}

/// A reconnect run connects the session as it is saved now, and the status
/// bar names what it connected to. The tab keeps its label.
pub(in crate::ui) fn a_reconnect_run_connects_the_session_as_saved_now() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    resilience::install_settings(true, true);
    let tab = ShellTab::open();
    let label = || texts(&tab.notebook.tab_label(&tab.page).expect("a label"));
    let labelled = label();

    tab.edit_and_drop();
    run_until("the drop never landed", || {
        page_state(&tab.page) != Some(TransportState::Connected)
    });
    wait_connected(&tab.page);
    let status = SessionTab::page_status(&tab.page).unwrap();
    assert_eq!(status.host, tab.other_shell);
    assert_eq!(
        SessionTab::status_session(&tab.page).unwrap().name,
        "renamed"
    );
    assert_eq!(label(), labelled);
    tab.close();
}

/// A recording goes on through a reconnect: what is typed into the tab's new
/// terminal is part of it too.
pub(in crate::ui) fn a_recording_follows_its_tab_across_a_reconnect() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let tab = ShellTab::open();
    let panel = MacrosPanel::new(tab.store.clone(), &tab.notebook);
    let terminal = || SessionTab::active_terminal(&tab.notebook).expect("a terminal");

    assert!(panel.start_recording(), "a connected tab");
    terminal().send_input(b"a");
    settle();
    let old = terminal().widget();
    // As `r` and Retry do.
    start_connect(&tab.notebook, &tab.page, &Rc::new(tab.session.clone()));
    run_until("the new terminal never came", || {
        SessionTab::active_terminal(&tab.notebook).is_some_and(|new| new.widget() != old)
    });
    terminal().send_input(b"b");
    settle();

    let steps = panel.stop_recording().expect("was recording");
    let keys: Vec<u8> = steps.iter().flat_map(|step| step.keys.clone()).collect();
    assert_eq!(keys.escape_ascii().to_string(), "ab");
    tab.close();
}

/// The reconnect question names where an attempt goes: the session as it
/// is saved when the question is asked.
pub(in crate::ui) fn the_reconnect_question_names_the_saved_session() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    resilience::install_settings(true, false);
    let tab = ShellTab::open();

    tab.edit_and_drop();
    run_until("nothing was asked about the dropped connection", || {
        dialog_asking("Reconnect to").is_some()
    });
    let dialog = dialog_asking("Reconnect to").expect("just found");
    let asked = texts(dialog.upcast_ref());
    button(dialog.upcast_ref(), "No")
        .expect("a No button")
        .emit_clicked();
    settle();
    let question = format!("Reconnect to {}? (attempt 1)", tab.other_shell);
    assert!(asked.contains(&question), "{asked}");
    tab.close();
    resilience::install_settings(true, true);
}

/// Cancel, a new attempt and closing the tab each cancel the attempt in
/// flight, so its dial ends there and then.
pub(in crate::ui) fn a_superseded_attempt_is_cancelled() {
    let notebook = gtk4::Notebook::new();
    let session = Rc::new(SessionConfig {
        id: 1,
        name: "db".into(),
        session_type: SessionType::SSH,
        host: Some("db.example".into()),
        username: Some("ops".into()),
        ..Default::default()
    });
    // Outside a window the SSH flow stops before it dials.
    let page = page_content(&session);
    notebook.append_page(&page, None::<&gtk4::Widget>);
    install_teardown_on_remove(&notebook);
    let attempt = || state(&page).attempt.borrow().clone();

    start_connect(&notebook, &page, &session);
    let first = attempt();
    assert!(!first.is_cancelled());
    start_connect(&notebook, &page, &session);
    assert!(first.is_cancelled(), "Retry left the old attempt dialing");

    let second = attempt();
    assert!(!second.is_cancelled());
    views::show_connecting_view(&page, "db.example", 22);
    let cancel = page
        .first_child()
        .and_then(|view| view.last_child())
        .and_downcast::<gtk4::Button>()
        .expect("the Cancel button");
    cancel.emit_clicked();
    assert!(second.is_cancelled(), "Cancel left the attempt dialing");

    start_connect(&notebook, &page, &session);
    let third = attempt();
    notebook.remove_page(notebook.page_num(&page));
    assert!(third.is_cancelled(), "closing left the attempt dialing");
}

/// So does a transport that fails to connect after the page was wired:
/// the error view must not sit over live forwards and a live sidebar.
pub(in crate::ui) fn a_failed_transport_ends_the_connection() {
    let ssh = connected_ssh_page();
    ssh.receive(TransportEvent::Error("channel refused".into()));
    ssh.assert_released();
    assert_eq!(
        state(&ssh.page).status.borrow().state,
        TransportState::Error("channel refused".into())
    );
}

/// A page whose terminal gave way to a status view has none for the terminal
/// shortcuts or the macro recorder to act on. Scrollback that is still on
/// screen stays in reach.
pub(in crate::ui) fn a_status_view_leaves_no_terminal_to_act_on() {
    let ssh = connected_ssh_page();
    let wire = || {
        let handle = create_terminal();
        let backend = handle.backend.clone();
        let (_, tap) = InputTap::wrap(handle, &glib::MainContext::default());
        set_terminal_area(&ssh.page, &backend.widget());
        SessionTab::set_terminal_for_page(&ssh.page, backend, tap);
    };
    let in_reach = || {
        (
            SessionTab::active_terminal(&ssh.notebook).is_some(),
            SessionTab::active_input_tap(&ssh.notebook).is_some(),
        )
    };

    wire();
    ssh.receive(TransportEvent::ConnectionLost);
    assert_eq!(
        in_reach(),
        (true, true),
        "a dropped connection's scrollback"
    );

    ssh.receive(TransportEvent::Error("channel refused".into()));
    assert_eq!(in_reach(), (false, false), "under the error view");

    wire();
    views::show_connecting_view(&ssh.page, "box", 22);
    assert_eq!(in_reach(), (false, false), "under the connecting view");

    wire();
    views::show_disconnected(&ssh.page, "box", 22);
    assert_eq!(in_reach(), (false, false), "under the disconnected view");
}

/// A tab whose connection has ended keeps its scrollback on screen, and what
/// is typed there goes nowhere: Record and Play explain instead of acting.
pub(in crate::ui) fn record_and_play_need_a_live_connection() {
    let ssh = connected_ssh_page();
    let handle = create_terminal();
    let backend = handle.backend.clone();
    let (_pump_end, tap) = InputTap::wrap(handle, &glib::MainContext::default());
    set_terminal_area(&ssh.page, &backend.widget());
    SessionTab::set_terminal_for_page(&ssh.page, backend, tap);
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    let slow = MacroStep {
        delay_ms: 60_000,
        keys: b"uptime\r".to_vec(),
    };
    let id = store
        .insert_macro(&Macro {
            id: 0,
            name: "uptime".into(),
            steps: vec![slow],
        })
        .expect("insert");
    let panel = MacrosPanel::new(store, &ssh.notebook);
    panel.refresh(Some(id));
    assert!(panel.start_recording(), "a connected tab");
    panel.stop_recording();

    show_session_ended(&ssh.notebook, &ssh.page);
    settle();
    assert!(
        SessionTab::active_terminal(&ssh.notebook).is_some(),
        "the scrollback stays in reach"
    );
    panel.toggle_play();
    let playing = texts(panel.widget()).contains("Playing");
    let recording = panel.start_recording();
    assert_eq!(
        (playing, recording),
        (false, false),
        "(playing, recording) after the shell exited"
    );
    let shown = texts(panel.widget());
    assert!(shown.contains("Open a connected terminal tab"), "{shown}");
}

/// A macro plays on while the tab it was started on is connected, in view or
/// not, and ends before its next step once that connection has ended.
pub(in crate::ui) fn a_playback_ends_with_its_tabs_connection() {
    let ssh = connected_ssh_page();
    let handle = create_terminal();
    let backend = handle.backend.clone();
    let (pump_end, tap) = InputTap::wrap(handle, &glib::MainContext::default());
    set_terminal_area(&ssh.page, &backend.widget());
    SessionTab::set_terminal_for_page(&ssh.page, backend, tap);
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    let step = |delay_ms, keys: &[u8]| MacroStep {
        delay_ms,
        keys: keys.to_vec(),
    };
    let id = store
        .insert_macro(&Macro {
            id: 0,
            name: "uptime".into(),
            steps: vec![
                step(0, b"a"),
                step(200, b"b"),
                step(500, b"c"),
                step(60_000, b"d"),
            ],
        })
        .expect("insert");
    let panel = MacrosPanel::new(store, &ssh.notebook);
    panel.refresh(Some(id));
    let pump_end = std::cell::RefCell::new(pump_end);
    let typed = std::cell::RefCell::new(Vec::new());
    let collect = || {
        while let Ok(event) = pump_end.borrow_mut().events.try_recv() {
            if let crate::terminal::TerminalEvent::DataOut(bytes) = event {
                typed.borrow_mut().extend(bytes);
            }
        }
    };
    let playing = || texts(panel.widget()).contains("Playing");

    panel.toggle_play();
    assert!(playing(), "a connected tab");
    // Another tab comes to the front, one with no terminal yet.
    let other = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    ssh.notebook.append_page(&other, None::<&gtk4::Widget>);
    ssh.notebook.set_current_page(Some(1));
    assert!(SessionTab::active_terminal(&ssh.notebook).is_none());
    run_until("the macro stopped with its tab out of view", || {
        collect();
        typed.borrow().as_slice() == b"ab"
    });

    // Now the tab in view is connected and the one played into is not.
    let handle = create_terminal();
    let backend = handle.backend.clone();
    let (_other_end, tap) = InputTap::wrap(handle, &glib::MainContext::default());
    SessionTab::set_live_terminal_for_page(other.upcast_ref(), backend, tap);
    assert!(SessionTab::has_live_terminal(&ssh.notebook));
    show_session_ended(&ssh.notebook, &ssh.page);
    run_until("the macro played on after the shell exited", || !playing());
    settle();
    collect();
    assert_eq!(typed.borrow().escape_ascii().to_string(), "ab");
    let shown = texts(panel.widget());
    assert!(
        shown.contains("Playback ended: the terminal closed."),
        "{shown}"
    );
}

/// A notice's buttons stand side by side where there is room and below each
/// other where there is none, so none is cut off in a narrow tab. Each is one
/// stop for Tab, and one parent holds them.
pub(in crate::ui) fn a_narrow_notice_stacks_its_buttons() {
    let buttons =
        ["Relaunch under GDK_BACKEND=x11", "Open window instead"].map(gtk4::Button::with_label);
    let view = notice_view("RDP embedding needs X11", "Pick one.", &buttons);
    let window = gtk4::Window::new();
    window.set_child(Some(&view));
    window.set_default_size(700, 500);
    window.present();
    run_until("the notice", || buttons[1].width() > 0);
    settle();

    let narrowest = |widget: &gtk4::Widget| widget.measure(gtk4::Orientation::Horizontal, -1).0;
    let bounds = |button: &gtk4::Button| button.compute_bounds(&view).expect("bounds");
    let [first, second] = &buttons;
    assert_eq!(
        bounds(first).y(),
        bounds(second).y(),
        "one row at 700 pixels"
    );
    assert_eq!(first.parent(), second.parent());

    // Room for the wider button and the view's margins is enough.
    let wider = narrowest(first.upcast_ref()).max(narrowest(second.upcast_ref()));
    let needs = narrowest(&view);
    assert!(
        needs <= wider + 48,
        "the notice needs {needs} pixels for a button of {wider}"
    );

    window.set_default_size(needs, 500);
    run_until("the buttons below each other", || {
        view.width() <= needs && bounds(second).y() >= bounds(first).y() + bounds(first).height()
    });
    for button in &buttons {
        let bounds = bounds(button);
        assert!(
            bounds.x() >= 0.0 && bounds.x() + bounds.width() <= view.width() as f32,
            "{:?} is cut off: {bounds:?}",
            button.label()
        );
    }

    first.grab_focus();
    window.child_focus(gtk4::DirectionType::TabForward);
    assert_eq!(
        gtk4::prelude::GtkWindowExt::focus(&window).as_ref(),
        Some(second.upcast_ref())
    );
    window.destroy();
}

/// Closing the tab ends its forwards and its SFTP task at once: neither
/// waits for the page to be freed, which a running transfer would delay.
pub(in crate::ui) fn closing_a_tab_ends_its_forwards_and_sftp() {
    let ssh = connected_ssh_page();
    install_teardown_on_remove(&ssh.notebook);
    ssh.notebook.remove_page(ssh.notebook.page_num(&ssh.page));
    assert!(
        ssh::forward_source(&ssh.page).is_none(),
        "the forwards run on"
    );
    assert!(ssh.sftp.is_cancelled(), "the SFTP task runs on");
}

/// Run the main loop until `page` reports Connected.
fn wait_connected(page: &gtk4::Widget) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while SessionTab::page_status(page).map(|status| status.state)
        != Some(TransportState::Connected)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the local shell never connected"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A local-shell tab's sidebar browses this machine's files: unseen until
/// the SFTP panel shows it, it starts where the shell does, follows this
/// machine's OSC 7 reports and no nested host's, and an empty local one
/// takes its place when the shell ends. A serial tab has none.
pub(in crate::ui) fn a_local_shell_tabs_sidebar_follows_its_shell() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    window.present();
    let start = tempfile::tempdir().unwrap();
    let start_dir = start.path().to_string_lossy().into_owned();
    let session = SessionConfig {
        id: 7_010,
        name: "local".into(),
        session_type: SessionType::LocalShell,
        local_shell: Some("/bin/sh".into()),
        local_working_dir: Some(start_dir.clone()),
        ..Default::default()
    };
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));

    let page = SessionTab::open(&notebook, &session, &store);
    wait_connected(&page);
    let sidebar = SessionTab::sidebar_for_page(&page).expect("a local page's sidebar");
    assert!(sidebar.is_local());
    assert!(!sidebar.is_shown(), "shown before the SFTP panel asked");
    assert_eq!(sidebar.path_text(), start_dir);

    let backend = SessionTab::active_terminal(&notebook).expect("a terminal");
    let report = |uri: &str| {
        backend.write(format!("\x1b]7;{uri}\x07").as_bytes());
        for _ in 0..100 {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    report("file://elsewhere/srv");
    assert_eq!(sidebar.path_text(), start_dir, "a nested ssh's report");
    report("file:///var/log");
    assert_eq!(sidebar.path_text(), "/var/log");

    let old = sidebar.widget().downgrade();
    drop(sidebar);
    show_session_ended(&notebook, &page);
    settle();
    assert!(old.upgrade().is_none(), "the old sidebar lives on");
    let new = SessionTab::sidebar_for_page(&page).expect("a sidebar after the end");
    assert!(new.is_local() && !new.is_shown());
    close_tab(&notebook, &page);

    let serial = SessionConfig {
        session_type: SessionType::Serial,
        ..session
    };
    let page = page_content(&Rc::new(serial));
    assert!(SessionTab::sidebar_for_page(&page).is_none());
    window.destroy();
}

/// The connect flow end to end on a local shell: opening the tab wires
/// a terminal and its input tap, the page reports Connected, and
/// closing the tab lets the page go. The terminal opens in its session's
/// color scheme.
pub(in crate::ui) fn a_local_shell_tab_connects_and_closes() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let notebook = gtk4::Notebook::new();
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    window.present();
    let session = SessionConfig {
        id: 7_001,
        name: "local".into(),
        session_type: SessionType::LocalShell,
        local_shell: Some("/bin/sh".into()),
        color_scheme: Some("Light".into()),
        font_size: Some(15.0),
        ..Default::default()
    };
    let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
    crate::ui::appearance::install_default_scheme(Some("Dark".into()));

    let page = SessionTab::open(&notebook, &session, &store);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    wait_connected(&page);
    assert_eq!(current_session_id(&notebook), Some(7_001));
    assert!(SessionTab::active_terminal(&notebook).is_some());
    assert!(SessionTab::active_input_tap(&notebook).is_some());
    let terminal = SessionTab::active_terminal(&notebook).unwrap().widget();
    let vte = terminal.downcast_ref::<vte4::Terminal>().unwrap();
    assert_eq!(
        vte.font().map(|font| font.to_string()).as_deref(),
        Some("Monospace 15")
    );
    assert_eq!(vte.scrollback_lines(), 10_000);
    assert_eq!(
        background(&terminal),
        rgb(LIGHT.background),
        "the session's override, applied on open"
    );
    let duplicate = SessionTab::open(&notebook, &session, &store);
    assert_ne!(duplicate, page, "a second open adds a tab");
    assert_eq!(notebook.n_pages(), 2);
    assert_ne!(tab_id_of(&duplicate), tab_id_of(&page));
    close_tab(&notebook, &duplicate);
    drop(duplicate);

    let gone = page.downgrade();
    close_tab(&notebook, &page);
    drop(page);
    for _ in 0..20 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(notebook.n_pages(), 0);
    assert!(gone.upgrade().is_none(), "a closed tab's page is freed");

    // A failed connect shows the error view, whose buttons hold the
    // page weakly: closing that tab frees its page too.
    let broken = SessionConfig {
        id: 7_002,
        name: "broken".into(),
        local_shell: Some("/nonexistent/wayterm-shell".into()),
        ..session
    };
    let page = SessionTab::open(&notebook, &broken, &store);
    let shows_error = |page: &gtk4::Widget| {
        page.first_child()
            .and_then(|view| view.first_child())
            .and_downcast::<gtk4::Label>()
            .is_some_and(|heading| heading.text() == "Connection failed")
    };
    while !shows_error(&page) {
        assert!(
            std::time::Instant::now() < deadline,
            "the missing shell never failed"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..50 {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        matches!(
            SessionTab::page_status(&page).map(|status| status.state),
            Some(TransportState::Error(ref message)) if message.contains("shell not found")
        ),
        "the status ends on the error, not on the transport's Disconnected"
    );
    let gone = page.downgrade();
    close_tab(&notebook, &page);
    drop(page);
    for _ in 0..20 {
        glib::MainContext::default().iteration(false);
    }
    assert!(
        gone.upgrade().is_none(),
        "a tab closed on its error is freed"
    );
    tabs_honor_the_session_backend(&notebook, &store);
    window.destroy();
}

/// A session's `preferred_backend` picks its tab's terminal; an empty or
/// unknown value follows the installed row. Ghostty is VTE in a build
/// without it, so only a `backend-ghostty` run tells the two apart.
fn tabs_honor_the_session_backend(notebook: &gtk4::Notebook, store: &Rc<SessionStore>) {
    use crate::terminal::{BackendKind, install_backend_preference};
    use BackendKind::{Ghostty, Vte};

    let ghostty = Ghostty.effective().as_setting();
    for (global, preferred, expected) in [
        (Vte, Some("ghostty"), ghostty),
        (Ghostty, Some("vte"), "vte"),
        (Vte, None, "vte"),
        (Ghostty, None, ghostty),
        (Ghostty, Some(""), ghostty),
        (Vte, Some("alacritty"), "vte"),
        (Ghostty, Some("alacritty"), ghostty),
    ] {
        install_backend_preference(global);
        let session = SessionConfig {
            id: 7_003,
            name: "backend".into(),
            session_type: SessionType::LocalShell,
            local_shell: Some("/bin/sh".into()),
            preferred_backend: preferred.map(str::to_string),
            ..Default::default()
        };
        let page = SessionTab::open(notebook, &session, store);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while SessionTab::page_status(&page).map(|status| status.state)
            != Some(TransportState::Connected)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the local shell never connected"
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        let terminal = SessionTab::active_terminal(notebook).expect("a connected terminal");
        assert_eq!(
            terminal.name(),
            expected,
            "session {preferred:?} over global {global:?}"
        );
        drop(terminal);
        close_tab(notebook, &page);
    }
    install_backend_preference(Vte);
}

/// The background VTE paints, as 8-bit RGB.
fn background(terminal: &gtk4::Widget) -> (u8, u8, u8) {
    let color = terminal
        .downcast_ref::<vte4::Terminal>()
        .expect("a VTE terminal")
        .color_background_for_draw();
    let channel = |c: f32| (c * 255.0).round() as u8;
    (
        channel(color.red()),
        channel(color.green()),
        channel(color.blue()),
    )
}

fn rgb(Rgb(r, g, b): Rgb) -> (u8, u8, u8) {
    (r, g, b)
}

/// Changing a global row re-applies it to every open terminal, under a
/// session's overrides; an unchanged row leaves terminals alone.
pub(in crate::ui) fn terminals_follow_the_font_opacity_and_scrollback_rows() {
    let notebook = gtk4::Notebook::new();
    let tab = |id, font_size| {
        let session = SessionConfig {
            id,
            name: format!("local-{id}"),
            session_type: SessionType::LocalShell,
            font_size,
            ..Default::default()
        };
        let page = page_content(&Rc::new(session));
        let backend = create_terminal().backend;
        let terminal = backend.widget().downcast::<vte4::Terminal>().unwrap();
        set_terminal_area(&page, &terminal);
        terminal_state(&page).terminal.replace(Some(backend));
        notebook.append_page(&page, None::<&gtk4::Widget>);
        terminal
    };
    let follows = tab(1, None);
    let pinned = tab(2, Some(9.0));
    crate::ui::appearance::track(&notebook);
    let font = |terminal: &vte4::Terminal| terminal.font().map(|font| font.to_string());

    let rows = TerminalDefaults {
        font_family: "Monospace".into(),
        font_size: 20.0,
        opacity: 0.5,
        scrollback_lines: 321,
        ..Default::default()
    };
    crate::ui::appearance::install_terminal_defaults(rows.clone());
    assert_eq!(font(&follows).as_deref(), Some("Monospace 20"));
    assert_eq!(font(&pinned).as_deref(), Some("Monospace 9"));
    assert_eq!(follows.scrollback_lines(), 321);
    assert_eq!(pinned.scrollback_lines(), 321);
    assert!(follows.has_css_class(crate::terminal::TRANSLUCENT_CLASS));

    follows.set_scrollback_lines(7);
    crate::ui::appearance::install_terminal_defaults(rows.clone());
    assert_eq!(follows.scrollback_lines(), 7, "nothing changed");

    let vte = VteOptions {
        cursor_shape: VteCursor::IBeam,
        cursor_blink: VteBlink::Off,
        audible_bell: false,
        line_height: 1.5,
        bold_is_bright: true,
        hide_mouse: true,
        ..Default::default()
    };
    crate::ui::appearance::install_terminal_defaults(TerminalDefaults {
        vte,
        ..rows.clone()
    });
    let new_tab = create_terminal().backend.widget();
    for terminal in [&follows, new_tab.downcast_ref().unwrap()] {
        let terminal: &vte4::Terminal = terminal;
        assert_eq!(terminal.cursor_shape(), vte4::CursorShape::Ibeam);
        assert_eq!(terminal.cursor_blink_mode(), vte4::CursorBlinkMode::Off);
        assert!(!terminal.is_audible_bell());
        assert_eq!(terminal.cell_height_scale(), 1.5);
        assert!(terminal.is_bold_is_bright());
        assert!(terminal.is_mouse_autohide());
    }
    assert_eq!(follows.scrollback_lines(), 7, "a VTE option alone");

    crate::ui::appearance::install_terminal_defaults(TerminalDefaults::default());
    assert_eq!(follows.cursor_shape(), vte4::CursorShape::Block);
    assert!(follows.is_audible_bell());
    assert_eq!(font(&follows).as_deref(), Some("Monospace 12"));
    assert_eq!(follows.scrollback_lines(), 10_000);
    assert!(!follows.has_css_class(crate::terminal::TRANSLUCENT_CLASS));
}

/// A palette clears VTE's selection colors, so setting one puts the
/// installed colors back. VTE has no getter for them: the pixels tell.
pub(in crate::ui) fn a_scheme_change_keeps_the_selection_color() {
    let selection = SelectionColors {
        fg: None,
        bg: Some([10, 200, 30]),
    };
    crate::ui::appearance::install_terminal_defaults(TerminalDefaults {
        vte: VteOptions {
            selection,
            ..Default::default()
        },
        ..Default::default()
    });
    let backend = create_terminal().backend;
    let widget = backend.widget();
    let window = gtk4::Window::new();
    window.set_child(Some(&widget));
    window.present();
    let context = glib::MainContext::default();
    let settle = || {
        for _ in 0..50 {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    backend.set_color_scheme("Dark");
    backend.write(b"xxxxxxxx");
    settle();
    backend.select_all();
    settle();
    assert!(
        backend
            .selected_text()
            .is_some_and(|text| text.contains('x'))
    );
    let lit = [30, 200, 10, 255];
    assert_eq!(pixel_at(&widget, 2, 2), lit);

    backend.set_color_scheme("Light");
    settle();
    assert_eq!(pixel_at(&widget, 2, 2), lit, "a new palette keeps it");

    crate::ui::appearance::install_terminal_defaults(TerminalDefaults::default());
    settle();
    assert_ne!(pixel_at(&widget, 2, 2), lit, "the default gives it back");
    window.destroy();
}

/// Custom colors reach an open tab and a new one, hold through a scheme
/// change and over a session's scheme, keep the opacity, and go at a reset.
pub(in crate::ui) fn custom_colors_replace_the_schemes() {
    let notebook = gtk4::Notebook::new();
    let session = SessionConfig {
        id: 1,
        name: "local-1".into(),
        session_type: SessionType::LocalShell,
        ..Default::default()
    };
    let page = page_content(&Rc::new(session));
    let backend = create_terminal().backend;
    let widget = backend.widget();
    set_terminal_area(&page, &widget);
    terminal_state(&page)
        .terminal
        .replace(Some(backend.clone()));
    notebook.append_page(&page, None::<&gtk4::Widget>);
    crate::ui::appearance::track(&notebook);
    let window = gtk4::Window::new();
    window.set_child(Some(&notebook));
    window.present();
    let context = glib::MainContext::default();
    let settle = || {
        for _ in 0..50 {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    };

    crate::ui::appearance::install_default_scheme(Some("Dark".into()));
    backend.write("\u{2588}\u{2588}".as_bytes());
    settle();
    let text = pixel_at(&widget, 2, 2);
    assert_eq!(background(&widget), rgb(DARK.background));

    let colors = DefaultColors {
        fg: Some([10, 200, 30]),
        bg: Some([40, 50, 60]),
    };
    let custom = TerminalDefaults {
        opacity: 0.5,
        vte: VteOptions {
            colors,
            ..Default::default()
        },
        ..Default::default()
    };
    crate::ui::appearance::install_terminal_defaults(custom.clone());
    settle();
    assert_eq!(background(&widget), (40, 50, 60), "an open tab");
    assert_eq!(pixel_at(&widget, 2, 2), [30, 200, 10, 255]);
    let alpha = widget
        .downcast_ref::<vte4::Terminal>()
        .unwrap()
        .color_background_for_draw()
        .alpha();
    assert_eq!(alpha, 0.5, "the opacity stays");

    backend.set_color_scheme("Light");
    assert_eq!(background(&widget), (40, 50, 60), "over any scheme");
    let new_tab = create_terminal().backend;
    new_tab.set_color_scheme("Light");
    assert_eq!(background(&new_tab.widget()), (40, 50, 60), "a new tab");

    crate::ui::appearance::install_terminal_defaults(TerminalDefaults {
        vte: VteOptions {
            colors: DefaultColors { bg: None, ..colors },
            ..Default::default()
        },
        ..custom
    });
    assert_eq!(background(&widget), rgb(DARK.background), "one reset alone");
    settle();
    assert_eq!(pixel_at(&widget, 2, 2), [30, 200, 10, 255]);

    crate::ui::appearance::install_terminal_defaults(TerminalDefaults::default());
    settle();
    assert_eq!(pixel_at(&widget, 2, 2), text);
    crate::ui::appearance::install_default_scheme(None);
    window.destroy();
}

/// Every open terminal follows the global scheme and, under System, the
/// desktop theme; a session override holds; an unknown name changes
/// nothing.
pub(in crate::ui) fn terminals_follow_the_color_scheme_and_system_theme() {
    let backend = create_terminal().backend;
    let widget = backend.widget();
    backend.set_color_scheme("Light");
    assert_eq!(background(&widget), rgb(LIGHT.background));
    backend.set_color_scheme("Dark");
    assert_eq!(background(&widget), rgb(DARK.background));
    backend.set_color_scheme("Solarized");
    assert_eq!(background(&widget), rgb(DARK.background), "unknown: no-op");

    let notebook = gtk4::Notebook::new();
    let tab = |id, color_scheme: Option<&str>| {
        let session = SessionConfig {
            id,
            name: format!("local-{id}"),
            session_type: SessionType::LocalShell,
            color_scheme: color_scheme.map(str::to_string),
            ..Default::default()
        };
        let page = page_content(&Rc::new(session));
        let backend = create_terminal().backend;
        set_terminal_area(&page, &backend.widget());
        terminal_state(&page)
            .terminal
            .replace(Some(backend.clone()));
        notebook.append_page(&page, None::<&gtk4::Widget>);
        backend.widget()
    };
    let follows = tab(1, None);
    let pinned = tab(2, Some("Dark"));
    crate::ui::appearance::track(&notebook);

    crate::ui::appearance::install_default_scheme(Some("Light".into()));
    assert_eq!(background(&follows), rgb(LIGHT.background));
    assert_eq!(background(&pinned), rgb(DARK.background));

    let settings = gtk4::Settings::default().expect("GTK settings");
    let (dark_before, theme_before) = (
        settings.is_gtk_application_prefer_dark_theme(),
        settings.gtk_theme_name(),
    );
    settings.set_gtk_theme_name(Some("Adwaita"));
    settings.set_gtk_application_prefer_dark_theme(false);
    crate::ui::appearance::install_default_scheme(Some("System".into()));
    assert_eq!(background(&follows), rgb(LIGHT.background), "light desktop");

    // The theme switch alone re-colors open terminals.
    settings.set_gtk_application_prefer_dark_theme(true);
    assert_eq!(
        background(&follows),
        rgb(DARK.background),
        "dark preference"
    );
    settings.set_gtk_application_prefer_dark_theme(false);
    assert_eq!(background(&follows), rgb(LIGHT.background));
    settings.set_gtk_theme_name(Some("Adwaita-dark"));
    assert_eq!(
        background(&follows),
        rgb(DARK.background),
        "dark theme name"
    );
    assert_eq!(background(&pinned), rgb(DARK.background));

    // The portal's preference beats GTK's (KDE keeps `Breeze` in dark
    // mode, with a stale dark flag from `settings.ini`), and the chrome's
    // theme variant moves with it.
    use crate::ui::appearance::{chrome_preference, set_desktop_preference};
    settings.set_gtk_theme_name(Some("Breeze"));
    settings.set_gtk_application_prefer_dark_theme(true);
    set_desktop_preference(Some(Brightness::Light));
    assert_eq!(
        background(&follows),
        rgb(LIGHT.background),
        "portal light over the dark flag"
    );
    assert_ne!(chrome_preference(), Some(Brightness::Dark), "chrome light");
    set_desktop_preference(Some(Brightness::Dark));
    assert_eq!(
        background(&follows),
        rgb(DARK.background),
        "portal dark over a light theme name"
    );
    assert_eq!(chrome_preference(), Some(Brightness::Dark), "chrome dark");
    assert_eq!(background(&pinned), rgb(DARK.background));
    // Withdrawn, the GTK settings decide again.
    set_desktop_preference(None);
    settings.set_gtk_application_prefer_dark_theme(false);
    assert_eq!(background(&follows), rgb(LIGHT.background), "back to GTK");

    settings.set_gtk_theme_name(theme_before.as_deref());
    settings.set_gtk_application_prefer_dark_theme(dark_before);
    crate::ui::appearance::install_default_scheme(None);
}
