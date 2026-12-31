//! Terminal pages — SSH, local and serial — once their transport is ready:
//! measure the real grid, wire the [`TerminalTab`], and keep the page's
//! state channel, which feeds the registry, the status bar and the
//! disconnect alert and starts the reconnect driver on `ConnectionLost`
//! (doc 03 §Lifecycle).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk4::glib;
use gtk4::prelude::*;
use tokio::sync::mpsc::{self, Receiver, UnboundedReceiver, UnboundedSender, WeakUnboundedSender};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use vte4::prelude::*;

use super::views::{set_terminal_area, show_error_view};
use super::{
    RedialReply, SessionTab, TabType, bump_gen, close_tab, current_gen, current_page, filled,
    key_offer, local, publish_page_state, saved_session, set_endpoint, settle_redial, ssh,
    start_connect, state,
};
use crate::macros::InputTap;
use crate::store::model::SessionConfig;
#[cfg(feature = "backend-ghostty")]
use crate::terminal::ghostty::view::GhosttyView;
use crate::terminal::{BackendKind, TerminalBackend, backend_preference, create_terminal_for};
use crate::transport::connection::SshConnection;
use crate::transport::factory::create_transport;
use crate::transport::reconnect::{ConnectFn, ConnectFuture};
use crate::transport::types::{TransportError, TransportEvent, TransportState};
use crate::ui::appearance;
use crate::ui::panels::sftp_sidebar::DirectoryFollower;
use crate::ui::tabs::ended::{self, EndedChoice};
use crate::ui::tabs::resilience;
use crate::ui::tabs::terminal_tab::{Notification, TerminalTab};
use crate::ui::translucency;
use crate::ui::tray;
use crate::ui::widgets::{centered_label, data, data_or_default, window_of};

/// Page data key: the page's [`TerminalPageState`].
const TERMINAL_PAGE_KEY: &str = "wayterm-terminal-page";

/// An unallocated VTE reports 24×80, so measuring waits (≈2 s at most)
/// for the widget to get a size.
const ALLOC_WAIT_STEPS: u32 = 125;

/// Notifications waiting for the main thread; the pump sheds what does not
/// fit, so a flood costs neither memory nor the transport's time.
const NOTIFICATION_QUEUE: usize = 8;

/// What a terminal page keeps about its terminal, on the page widget
/// beside its [`PageState`](super::PageState). Main thread only.
#[derive(Default)]
pub(super) struct TerminalPageState {
    /// The page's state channel, once its drain runs ([`page_events`]).
    events: RefCell<Option<UnboundedSender<TransportEvent>>>,
    /// The live transport wiring.
    pub(super) terminal_tab: RefCell<Option<TerminalTab>>,
    /// The connected terminal.
    pub(super) terminal: RefCell<Option<Arc<dyn TerminalBackend>>>,
    /// The tap on the input of each terminal the page has, one after another
    /// (doc 12): a recording goes on into the next.
    pub(super) input_tap: RefCell<InputTap>,
    /// The terminal taken off the page ([`Self::retire_terminal`]), until the
    /// next one is stored.
    retired: RefCell<Option<Arc<dyn TerminalBackend>>>,
    /// What the connected terminal's shell reports; replaced with the
    /// terminal ([`keep_shell_directory`]).
    shell_directory: RefCell<Rc<ShellDirectory>>,
}

impl TerminalPageState {
    /// The terminal is leaving the page: take it out of reach, and the tap on
    /// its input with it. The backend itself outlives this, because dropping
    /// it while its widget is being removed raises a Gtk-CRITICAL.
    pub(super) fn retire_terminal(&self) {
        if let Some(terminal) = self.terminal.take() {
            self.retired.replace(Some(terminal));
        }
    }
}

/// The directory one terminal's shell last reported over OSC 7 (doc 02
/// §Reported directory). Both backends hand over the raw URI: the
/// [`DirectoryFollower`] decodes its path and, as for the SFTP sidebar,
/// drops what is not a `file://` URI for this session's host.
#[derive(Default)]
struct ShellDirectory {
    follower: RefCell<DirectoryFollower>,
    path: RefCell<Option<String>>,
}

impl ShellDirectory {
    fn reported(&self, uri: &str) {
        let path = self.follower.borrow_mut().report(uri);
        if path.is_some() {
            self.path.replace(path);
        }
    }

    fn path(&self) -> Option<String> {
        self.path.borrow().clone()
    }
}

impl SessionTab {
    /// The directory `page`'s shell last reported, decoded. `None` before
    /// its terminal's first report, and on pages without a terminal; a
    /// shell that has gone keeps its last one until the next terminal.
    pub fn shell_directory_for_page(page: &gtk4::Widget) -> Option<String> {
        let state = existing_terminal_state(page)?;
        let shell = state.shell_directory.borrow().clone();
        shell.path()
    }
}

/// `page`'s terminal state, created on first use.
pub(super) fn terminal_state(page: &gtk4::Widget) -> Rc<TerminalPageState> {
    data_or_default(page, TERMINAL_PAGE_KEY)
}

/// `page`'s terminal state, if it has any (not a VNC or RDP page, say).
pub(super) fn existing_terminal_state(page: &gtk4::Widget) -> Option<Rc<TerminalPageState>> {
    data(page, TERMINAL_PAGE_KEY)
}

/// Embed the terminal, measure its real grid, wire the transport, and hand
/// an SSH connection to the page's SSH half (local and serial pass none;
/// a local shell's sidebar starts in `local`).
pub(super) async fn finish_connect(
    notebook: &gtk4::Notebook,
    session: &Rc<SessionConfig>,
    page: &gtk4::Widget,
    conn: Option<Arc<SshConnection>>,
) {
    let generation = current_gen(page);
    let kind = BackendKind::for_session(session.preferred_backend.as_deref(), backend_preference());
    let handle = create_terminal_for(kind);
    let backend = handle.backend.clone();
    appearance::apply_to(&*backend, session);
    let widget = backend.widget();
    translucency::follow(&widget);
    let area = key_offer::terminal_area(notebook, page, session, &widget);
    set_terminal_area(page, &area);
    for _ in 0..ALLOC_WAIT_STEPS {
        if widget.width() > 0 && widget.height() > 0 {
            break;
        }
        glib::timeout_future(Duration::from_millis(16)).await;
    }
    let (rows, cols) = match widget.downcast_ref::<vte4::Terminal>() {
        Some(vte) => (
            vte.row_count().max(1) as u32,
            vte.column_count().max(1) as u32,
        ),
        #[cfg(feature = "backend-ghostty")]
        None => widget
            .downcast_ref::<GhosttyView>()
            .map_or((24, 80), GhosttyView::grid),
        #[cfg(not(feature = "backend-ghostty"))]
        None => (24, 80),
    };
    // The wait yields: a cancel, a retry or a close may have overtaken us.
    if current_gen(page) != generation || notebook.page_num(page).is_none() {
        return;
    }

    let main_ctx = glib::MainContext::default();
    // Macro recording listens between the terminal and the pump (doc 12).
    let input_tap = terminal_state(page).input_tap.borrow().clone();
    let handle = input_tap.attach(handle, &main_ctx);
    let (notify_tx, notify_rx) = mpsc::channel(NOTIFICATION_QUEUE);
    let wired = TerminalTab::new(
        session,
        conn.clone(),
        handle,
        notify_tx,
        &main_ctx,
        rows,
        cols,
    );
    let (terminal_tab, state_rx) = match wired {
        Ok(wired) => wired,
        Err(err) => return show_error_view(notebook, page, session, &err.to_string()),
    };
    let (host, port) = status_endpoint(session, terminal_tab.description());
    terminal_state(page)
        .terminal_tab
        .replace(Some(terminal_tab));
    SessionTab::set_terminal_for_page(page, backend, input_tap);
    terminal_state(page).retired.replace(None);
    let tab_id = state(page).tab_id.get();
    let cancel = resilience::register_connected_tab(tab_id, redial_fn(notebook, page, tab_id));
    let asks_about = reconnect_target(page, host.clone());
    let prompt = resilience::reconnect_prompt(asks_about, window_of(page).as_ref());
    resilience::set_reconnect_prompt(tab_id, prompt);
    let events = page_events(notebook, page, session, host, port);
    resilience::set_state_channel(tab_id, &events);
    spawn_state_forward(notebook, page, generation, cancel, state_rx, events);
    let app = window_of(page).and_then(|window| window.application());
    spawn_notification_drain(notebook, page, session, notify_rx, move |alert| {
        if let Some(app) = &app {
            tray::send_alert(app, alert);
        }
    });

    // Only the SSH dial passes a connection: its forward engine and
    // sidebar. A local shell's sidebar needs none.
    match conn {
        Some(conn) => ssh::on_connect(notebook, page, session, conn, &widget),
        None => local::on_connect(page, session, &widget),
    }
    keep_shell_directory(page, &widget);
    focus_after_connect(notebook, page);
}

/// A user-started connect takes focus (from the session tree, say); a
/// reconnect only takes it back if nothing holds it — the old terminal was
/// torn down with the connection — so it never pulls focus out of the SFTP
/// sidebar or the session tree while the user is typing there.
pub(super) fn focus_after_connect(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    let requested = state(page).focus_on_connect.replace(false);
    if requested || focus_unclaimed(page) {
        focus_terminal(notebook, page);
    }
}

/// No widget has focus, or only a container of `page` (GTK may hand focus
/// to an ancestor when the focused terminal is removed).
fn focus_unclaimed(page: &gtk4::Widget) -> bool {
    match page.root().and_then(|root| root.focus()) {
        None => true,
        Some(focus) => focus == *page || page.is_ancestor(&focus),
    }
}

/// After a page closes, the current page's terminal takes focus if the
/// closed page took it along: GTK leaves it on the notebook itself, where
/// typing goes nowhere. Focus elsewhere (the tree, a sidebar entry) stays.
pub(super) fn focus_after_close(notebook: &gtk4::Notebook) {
    let unclaimed = match notebook.root().and_then(|root| root.focus()) {
        None => true,
        Some(focus) => focus == *notebook.upcast_ref::<gtk4::Widget>(),
    };
    if let (true, Some(page)) = (unclaimed, current_page(notebook)) {
        focus_terminal(notebook, &page);
    }
}

/// Give the page's terminal keyboard focus, so typing reaches the shell
/// instead of whatever opened the tab (the session tree, whose type-ahead
/// search would take the keys); on a VNC page, its desktop. Only on the
/// current page: a background tab's connect or redial must not take focus
/// from the tab in use.
pub(super) fn focus_terminal(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    if current_page(notebook).as_ref() != Some(page) {
        return;
    }
    let terminal = existing_terminal_state(page).and_then(|t| t.terminal.borrow().clone());
    if let Some(backend) = terminal {
        backend.widget().grab_focus();
    } else if let Some(desktop) = page.first_child().and_downcast::<gtk4::DrawingArea>() {
        // A VNC page holds its framebuffer directly (doc 08 §VNC).
        desktop.grab_focus();
    }
}

/// What the status bar shows for a tab: `host:port` for SSH, the
/// transport's description (no port, `0`) for local and serial.
fn status_endpoint(session: &SessionConfig, description: &str) -> (String, u16) {
    match TabType::of(&session.session_type) {
        TabType::Local => (description.to_string(), 0),
        _ => (
            filled(&session.host).unwrap_or_default().to_string(),
            session.port.unwrap_or(22),
        ),
    }
}

/// The host the reconnect question names, read when it is asked: the
/// session's as saved then, else `connected`, the one last connected to.
fn reconnect_target(
    page: &gtk4::Widget,
    connected: String,
) -> impl Fn() -> String + Send + Sync + 'static {
    let page = glib::SendWeakRef::from(page.downgrade());
    move || {
        let saved = page.upgrade().and_then(|page| saved_host(&page));
        saved.unwrap_or_else(|| connected.clone())
    }
}

/// [`status_endpoint`]'s host for a connect of `page` made now.
fn saved_host(page: &gtk4::Widget) -> Option<String> {
    let session = saved_session(page, &*state(page).session()?)?;
    let description = match TabType::of(&session.session_type) {
        // A local shell's and a serial line's names are their transports'.
        TabType::Local => create_transport(&session, None, mpsc::channel(1).0, 24, 80)
            .ok()?
            .description(),
        _ => String::new(),
    };
    Some(status_endpoint(&session, &description).0)
}

/// The page's state channel, created with its drain on first use: every
/// attempt's forwarder feeds it, and so does the reconnect driver
/// (`Reconnecting { attempt }`), so it outlives any one attempt. `host` and
/// `port` are the endpoint of the attempt asking, which the status bar names.
pub(super) fn page_events(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    host: String,
    port: u16,
) -> UnboundedSender<TransportEvent> {
    set_endpoint(page, host, port);
    let state = terminal_state(page);
    if let Some(events) = state.events.borrow().clone() {
        return events;
    }
    let (events, rx) = mpsc::unbounded_channel();
    // The page holds the only lasting sender: the drain ends with the page.
    state.events.replace(Some(events.clone()));
    let downgraded = events.downgrade();
    spawn_state_drain(notebook, page, session, downgraded, rx);
    events
}

/// Forward one attempt's state channel to the page's until its terminal
/// closes or a newer attempt takes over. The tab's token firing
/// (Disconnect) ends the attempt and lets go of its connection.
pub(super) fn spawn_state_forward(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    generation: u64,
    cancel: CancellationToken,
    mut rx: UnboundedReceiver<TransportEvent>,
    events: UnboundedSender<TransportEvent>,
) {
    let (notebook, page) = (notebook.clone(), page.clone());
    glib::MainContext::default().spawn_local(async move {
        loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    if current_gen(&page) == generation {
                        bump_gen(&page);
                        release_connection(&notebook, &page);
                        publish_page_state(&page, TransportState::Disconnected);
                    }
                    return;
                }
                event = rx.recv() => event,
            };
            match event {
                Some(event) if current_gen(&page) == generation => {
                    if events.send(event).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    });
}

/// Replay the page's transport events into the registry, its status and
/// views, and the disconnect alert; on `ConnectionLost`, start the reconnect
/// driver per policy (doc 03 §Lifecycle). `SessionEnded` neither alerts nor
/// reconnects.
fn spawn_state_drain(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    events: WeakUnboundedSender<TransportEvent>,
    mut rx: UnboundedReceiver<TransportEvent>,
) {
    let app = window_of(page).and_then(|window| window.application());
    let tab_id = state(page).tab_id.get();
    let (notebook, first, page) = (notebook.clone(), session.clone(), page.downgrade());
    glib::MainContext::default().spawn_local(async move {
        while let Some(event) = rx.recv().await {
            let Some(page) = page.upgrade() else { break };
            // A later connect may have read the session anew.
            let session = super::state(&page)
                .session()
                .unwrap_or_else(|| first.clone());
            match event {
                TransportEvent::StateChanged(state) => {
                    if state == TransportState::Connected {
                        settle_redial(&page, Ok(()));
                        super::state(&page).newly_opened.set(false);
                    }
                    resilience::set_tab_state(tab_id, state.clone());
                    publish_page_state(&page, state);
                }
                TransportEvent::Error(message) => {
                    let state = TransportState::Error(message.clone());
                    resilience::set_tab_state(tab_id, state.clone());
                    // The page was wired before its transport failed.
                    release_connection(&notebook, &page);
                    show_error_view(&notebook, &page, &session, &message);
                    publish_page_state(&page, state);
                }
                TransportEvent::ConnectionLost => {
                    publish_page_state(&page, TransportState::Disconnected);
                    if let Some(app) = &app {
                        tray::send_disconnect_notification(app, &session.name);
                    }
                    let Some(events) = events.upgrade() else {
                        break;
                    };
                    resilience::on_connection_lost(tab_id, events);
                    // Free the dead session now: a reconnect dials fresh.
                    release_connection(&notebook, &page);
                }
                TransportEvent::SessionEnded => {
                    resilience::set_tab_state(tab_id, TransportState::Disconnected);
                    publish_page_state(&page, TransportState::Disconnected);
                    show_session_ended(&notebook, &page);
                }
                TransportEvent::DataReceived(_) => {}
            }
        }
    });
}

/// Whether the user is looking at `page`: the current page of an active
/// window.
fn tab_in_view(notebook: &gtk4::Notebook, page: &gtk4::Widget) -> (bool, bool) {
    let window_active = window_of(page).is_some_and(|window| window.is_active());
    (window_active, current_page(notebook).as_ref() == Some(page))
}

/// Hand the terminal's notifications to `post` while the tab is out of view
/// (§Tray, Desktop notifications). Ends with the attempt's pump.
pub(super) fn spawn_notification_drain(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &SessionConfig,
    mut rx: Receiver<Notification>,
    post: impl Fn(&tray::Alert) + 'static,
) {
    let tab_id = state(page).tab_id.get();
    let (notebook, name, page) = (notebook.clone(), session.name.clone(), page.downgrade());
    glib::MainContext::default().spawn_local(async move {
        let mut limit = tray::NotificationLimit::default();
        while let Some((title, body)) = rx.recv().await {
            let Some(page) = page.upgrade() else { break };
            let (window_active, tab_current) = tab_in_view(&notebook, &page);
            if !tray::should_notify(window_active, tab_current) {
                continue;
            }
            let alert = tray::terminal_alert(tab_id, &name, &title, &body);
            if let Some(alert) = alert.filter(|_| limit.allow(Instant::now())) {
                post(&alert);
            }
        }
    });
}

/// The registered tab's connect closure (doc 03: every attempt is a fresh
/// connect through the supervisor, so tmux reattaches). It runs on the
/// driver's tokio task, so it only hops to the main context, where the page
/// is rewired through [`start_connect`] with a new generation, and awaits
/// that attempt's verdict. Weak refs only: the registry must not keep a
/// closed page alive.
fn redial_fn(notebook: &gtk4::Notebook, page: &gtk4::Widget, tab_id: i64) -> ConnectFn {
    // Shared, never cloned off the main thread: cloning a weak ref upgrades it.
    let notebook = Arc::new(glib::SendWeakRef::from(notebook.downgrade()));
    let page = Arc::new(glib::SendWeakRef::from(page.downgrade()));
    Arc::new(move || {
        let (reply, verdict) = oneshot::channel();
        let (for_redial, for_page) = (notebook.clone(), page.clone());
        glib::MainContext::default().invoke(move || {
            if let (Some(notebook), Some(page)) = (for_redial.upgrade(), for_page.upgrade()) {
                redial(&notebook, &page, reply);
            }
        });
        let cancel = resilience::live_tab(tab_id).map(|tab| tab.cancel);
        let (notebook, page) = (notebook.clone(), page.clone());
        Box::pin(async move {
            let Some(cancel) = cancel else {
                return Err(TransportError::Cancelled);
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    glib::MainContext::default().invoke(move || {
                        if let (Some(notebook), Some(page)) = (notebook.upgrade(), page.upgrade()) {
                            abandon_attempt(&notebook, &page);
                        }
                    });
                    Err(TransportError::Cancelled)
                }
                // A dropped reply means the page went away.
                verdict = verdict => verdict.unwrap_or(Err(TransportError::Cancelled)),
            }
        }) as ConnectFuture
    })
}

/// Main thread: rewire `page` for a driver attempt; `reply` gets the verdict.
fn redial(notebook: &gtk4::Notebook, page: &gtk4::Widget, reply: RedialReply) {
    let state = state(page);
    let Some(session) = state.session() else {
        return;
    };
    if notebook.page_num(page).is_none() {
        return;
    }
    release_connection(notebook, page);
    // `start_connect` takes the next generation first thing.
    state
        .redial
        .replace(Some((state.generation.get().wrapping_add(1), reply)));
    start_connect(notebook, page, &session);
    state.focus_on_connect.set(false);
}

/// Let go of the page's hold on its connection — the forwards, the
/// transport and the sidebar's SFTP task (or the connection it keeps for
/// its first show) — so the supervisor can evict a dead session and the
/// next attempt dials fresh; a live shared one is simply handed out again.
/// The key login offer ends with the connection it was made on.
fn release_connection(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    key_offer::hide(page);
    ssh::stop_forward_engine(page);
    close_terminal(page);
    ssh::release_sidebar(notebook, page);
}

/// Disconnect landed while a redial was in flight: drop the attempt.
fn abandon_attempt(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    bump_gen(page);
    release_connection(notebook, page);
    set_terminal_area(page, &centered_label("Disconnected"));
    publish_page_state(page, TransportState::Disconnected);
}

/// Keep what `terminal`'s shell reports on `page`, in place of what the
/// previous terminal's did. Connected to the widget directly, as the SFTP
/// sidebar is (doc 07 §Following the shell). The hooks hold it weakly: a
/// late report from a replaced terminal goes nowhere.
pub(super) fn keep_shell_directory(page: &gtk4::Widget, terminal: &gtk4::Widget) {
    let shell = Rc::new(ShellDirectory::default());
    let watch = Rc::downgrade(&shell);
    terminal_state(page).shell_directory.replace(shell);
    if let Some(vte) = terminal.downcast_ref::<vte4::Terminal>() {
        let watch = watch.clone();
        vte.connect_current_directory_uri_changed(move |term| {
            if let (Some(shell), Some(uri)) = (watch.upgrade(), term.current_directory_uri()) {
                shell.reported(&uri);
            }
        });
    }
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        view.connect_directory(move |uri| {
            if let Some(shell) = watch.upgrade() {
                shell.reported(uri);
            }
        });
    }
}

/// The shell exited on its own: stop the forwards and the sidebar's SFTP
/// task, keep the terminal and its scrollback, add the notice, and let `r`
/// reconnect (as Retry does) or `q` close the tab.
pub(super) fn show_session_ended(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    release_connection(notebook, page);
    let Some(backend) = existing_terminal_state(page).and_then(|t| t.terminal.borrow().clone())
    else {
        return;
    };
    backend.write(ended::NOTICE.as_bytes());
    // Weak: the controller lives on the terminal, inside the page.
    let (notebook, page) = (notebook.downgrade(), page.downgrade());
    ended::install(&backend.widget(), move |choice| {
        let (Some(notebook), Some(page)) = (notebook.upgrade(), page.upgrade()) else {
            return;
        };
        match choice {
            EndedChoice::Reconnect => {
                if let Some(session) = state(&page).session() {
                    start_connect(&notebook, &page, &session);
                }
            }
            EndedChoice::CloseTab => close_tab(&notebook, &page),
        }
    });
}

/// Tear down the page's terminal, if any, in the background.
pub(super) fn close_terminal(page: &gtk4::Widget) {
    let tab = existing_terminal_state(page).and_then(|t| t.terminal_tab.take());
    if let Some(mut tab) = tab {
        glib::MainContext::default().spawn_local(async move { tab.close().await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::model::SessionType;

    #[test]
    fn the_kept_directory_is_the_last_report_decoded() {
        let shell = ShellDirectory::default();
        assert_eq!(shell.path(), None);
        shell.reported("file://box/srv/my%20site");
        assert_eq!(shell.path().as_deref(), Some("/srv/my site"));
        shell.reported("file://box/tmp");
        assert_eq!(shell.path().as_deref(), Some("/tmp"));
    }

    #[test]
    fn the_kept_directory_ignores_nested_hosts_and_other_reports() {
        let shell = ShellDirectory::default();
        shell.reported("file://box/srv");
        shell.reported("file://inner/tmp");
        shell.reported("kitty-shell-cwd://box/tmp");
        shell.reported("/tmp");
        assert_eq!(shell.path().as_deref(), Some("/srv"));
    }

    #[test]
    fn status_endpoint_shows_the_host_as_it_is_dialed() {
        let ssh = SessionConfig {
            host: Some("  db.example ".into()),
            ..Default::default()
        };
        assert_eq!(status_endpoint(&ssh, "ignored"), ("db.example".into(), 22));
    }

    #[test]
    fn status_endpoint_uses_the_description_only_without_a_host() {
        let ssh = SessionConfig {
            host: Some("db".into()),
            port: Some(2222),
            ..Default::default()
        };
        assert_eq!(status_endpoint(&ssh, "ignored"), ("db".into(), 2222));
        for session_type in [SessionType::LocalShell, SessionType::Serial] {
            let config = SessionConfig {
                session_type,
                ..Default::default()
            };
            assert_eq!(
                status_endpoint(&config, "/dev/ttyUSB0@115200"),
                ("/dev/ttyUSB0@115200".into(), 0)
            );
        }
    }
}
