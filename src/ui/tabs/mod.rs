//! Session tabs (doc 03): the page core every tab type shares, and the
//! dispatch to each type's connect flow.
//!
//! A tab's page holds the session's area: a terminal for SSH, local and
//! serial (`terminal`), the remote desktop for VNC and RDP (`vnc`,
//! `rdp`). An SSH page also owns an SFTP sidebar (doc 07) — per tab,
//! since each browses its own connection — which the side dock's SFTP panel
//! shows while the tab is current (`side_dock`); a local-shell page owns
//! one browsing this machine's files. State a type needs beyond
//! the core lives in that type's own struct on the page (`ssh`, `terminal`).
//!
//! Connecting: `start_connect` bumps a per-page generation, so a
//! cancelled or superseded attempt discards its result, reads the session's
//! row again, and hands the page to its `TabType`'s flow: `ssh` dials
//! through the window's supervisor, `local` starts the terminal directly,
//! and both finish in `terminal`.
//!
//! Reconnecting (doc 03 §Lifecycle): every streaming tab registers as a
//! [`LiveTab`](resilience::LiveTab) whose connect closure redials
//! through the same machinery. One state drain per page feeds the registry,
//! the status bar and the disconnect alert; on `ConnectionLost` it starts
//! the reconnect driver per policy. `SessionEnded` (the shell exited) never
//! reconnects by itself: the terminal shows the `ended` prompt.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use gtk4::prelude::*;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::macros::InputTap;
use crate::store::SessionStore;
use crate::store::model::{SessionConfig, SessionType};
use crate::terminal::TerminalBackend;
use crate::transport::connection::SshConnection;
use crate::transport::host_stats::Wanted;
use crate::transport::traffic::Traffic;
use crate::transport::types::{TransportError, TransportState};
use crate::ui::dialogs::tunnels::ForwardStatusSource;
use crate::ui::main_window::route_status;
use crate::ui::panels::sftp_sidebar::SftpSidebar;
use crate::ui::status_bar::{ConnectedSince, HostFigures, LiveStatus, SessionInfo};
use crate::ui::widgets::{centered_label, data, data_or_default, set_data, window_of};

pub mod actions;
pub mod bar;
mod credentials;
pub(crate) mod dial;
pub(crate) mod duplicate;
pub mod ended;
pub(crate) mod key_offer;
pub mod label;
mod local;
mod monitor;
mod page_sidebar;
pub mod rdp;
pub mod resilience;
pub mod restore;
mod ssh;
pub mod state;
mod terminal;
pub mod terminal_actions;
pub mod terminal_tab;
mod views;
pub mod vnc;

pub(crate) use monitor::HostMonitor;

pub(crate) use credentials::credential_manager;
pub(crate) use duplicate::TMUX_NOTICE_SETTING;
use terminal::close_terminal;
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) use views::{
    connecting_view, notice_view, set_terminal_area, show_connecting_view, show_disconnected,
    show_failure,
};

/// Page data key: the tab's [`PageState`].
const PAGE_KEY: &str = "wayterm-session-page";
// Notebook data key.
const TEARDOWN_HOOK_KEY: &str = "wayterm-teardown-hook";
/// The next page's tab id ([`PageState::tab_id`]).
static NEXT_TAB_ID: AtomicI64 = AtomicI64::new(1);

/// The last state a page published, replayed into the status bar when the
/// page becomes current.
#[derive(Clone, Debug)]
pub(crate) struct PageStatus {
    pub(crate) state: TransportState,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Set while Connected, so the time connected survives tab switches.
    pub(crate) since: Option<ConnectedSince>,
}

impl Default for PageStatus {
    fn default() -> Self {
        Self {
            state: TransportState::Disconnected,
            host: String::new(),
            port: 0,
            since: None,
        }
    }
}

/// Which connect flow a page runs ([`start_connect`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabType {
    Ssh,
    /// Local shell and serial: a terminal with nothing to dial (`local`).
    Local,
    Vnc,
    Rdp,
}

impl TabType {
    fn of(session_type: &SessionType) -> Self {
        match session_type {
            SessionType::SSH => Self::Ssh,
            SessionType::LocalShell | SessionType::Serial => Self::Local,
            SessionType::VNC => Self::Vnc,
            SessionType::RDP => Self::Rdp,
        }
    }
}

/// A driver-driven redial waiting for its attempt's verdict.
type RedialReply = oneshot::Sender<Result<(), TransportError>>;

/// What every session tab keeps about itself, held once on its page widget
/// ([`state`]). Main thread only.
#[derive(Default)]
struct PageState {
    /// The session the tab shows, as its latest connect read it
    /// ([`start_connect`]).
    session: RefCell<Option<Rc<SessionConfig>>>,
    /// Another tab of the session held tmux when this one was opened, so
    /// this one runs without it.
    tmux_dropped: Cell<bool>,
    /// Unique per page, unlike the session id: one session can have
    /// several tabs open. The resilience registry's key.
    tab_id: Cell<i64>,
    /// Where the connect flow resolves the jump host and the credential
    /// settings ([`SessionTab::open`]).
    store: OnceCell<Rc<SessionStore>>,
    /// Bumped by every attempt, so a superseded one drops its result.
    generation: Cell<u64>,
    /// The current attempt's token, fired when the generation moves on.
    attempt: RefCell<CancellationToken>,
    /// A driver-driven redial awaiting the verdict of the attempt tagged.
    redial: RefCell<Option<(u64, RedialReply)>>,
    /// The next connect was asked for by the user, so it takes focus.
    focus_on_connect: Cell<bool>,
    /// The user opened the tab and it has not connected yet; never set on a
    /// restored one. Its first connect may offer key login ([`key_offer`]).
    newly_opened: Cell<bool>,
    status: RefCell<PageStatus>,
    /// The SSH connection's counters, from its last connect.
    traffic: RefCell<Option<Arc<Traffic>>>,
    /// The SSH connection from the last connect, for the host monitor.
    connection: RefCell<std::sync::Weak<SshConnection>>,
    /// The host monitor's last figures: the SSH server's for the last
    /// connection (doc 04 §Server figures), or this machine's for a local
    /// shell (doc 06 §Local shell). Only the uptime outlives the monitor.
    host: RefCell<Option<HostFigures>>,
}

impl PageState {
    fn session(&self) -> Option<Rc<SessionConfig>> {
        self.session.borrow().clone()
    }
}

/// `page`'s state, created on first use.
fn state(page: &gtk4::Widget) -> Rc<PageState> {
    data_or_default(page, PAGE_KEY)
}

/// `page`'s state, if it has any (not the home tab, say).
fn existing_state(page: &gtk4::Widget) -> Option<Rc<PageState>> {
    data(page, PAGE_KEY)
}

/// Opening and querying session tabs.
pub struct SessionTab;

impl SessionTab {
    /// Open a new tab for `session`, even when one is already open, and
    /// start connecting. While another tab of the session runs tmux, the new
    /// one drops it (doc 04 §Tmux session persistence) and tells the user so,
    /// unless they opted out. Returns the page widget. `store` is kept on the
    /// page so the connect flow can resolve the session's jump host at dial
    /// time (doc 04 §Jump hosts).
    pub fn open(
        notebook: &gtk4::Notebook,
        session: &SessionConfig,
        store: &Rc<SessionStore>,
    ) -> gtk4::Widget {
        let (page, dropped_tmux) = Self::open_page(notebook, session, store);
        state(&page).newly_opened.set(true);
        if dropped_tmux && duplicate::notice_enabled(store) {
            duplicate::show_tmux_notice(window_of(notebook).as_ref(), store);
        }
        page
    }

    /// [`open`](Self::open) without the notice and the key login offer, for
    /// tabs restored at startup.
    pub fn restore(
        notebook: &gtk4::Notebook,
        session: &SessionConfig,
        store: &Rc<SessionStore>,
    ) -> gtk4::Widget {
        Self::open_page(notebook, session, store).0
    }

    /// Open the page; `true` when it dropped tmux.
    fn open_page(
        notebook: &gtk4::Notebook,
        session: &SessionConfig,
        store: &Rc<SessionStore>,
    ) -> (gtk4::Widget, bool) {
        let held = tmux_held(notebook, session.id, None);
        let (session, dropped_tmux) = duplicate::tab_config(session, held);
        let session = Rc::new(session);
        let page = page_content(&session);
        let tab_label = build_tab_label(notebook, &page, &session);
        let page_num = notebook.append_page(&page, Some(&tab_label));
        notebook.set_current_page(Some(page_num));
        let state = state(&page);
        state.tmux_dropped.set(dropped_tmux);
        let _ = state.store.set(store.clone());
        install_teardown_on_remove(notebook);
        start_connect(notebook, &page, &session);
        (page, dropped_tmux)
    }
    pub fn sidebar_for_page(page: &gtk4::Widget) -> Option<SftpSidebar> {
        page_sidebar::sidebar_of(page)
    }

    /// Give `page` its sidebar; the side dock hosts it while the page is
    /// current.
    pub(in crate::ui) fn set_sidebar_for_page(page: &gtk4::Widget, sidebar: SftpSidebar) {
        page_sidebar::set_sidebar(page, sidebar);
    }

    /// The last state `page` published, if it is a session tab.
    pub(crate) fn page_status(page: &gtk4::Widget) -> Option<PageStatus> {
        Some(existing_state(page)?.status.borrow().clone())
    }

    /// What compression saves on `page`'s SSH connection once measured
    /// (doc 04 §Compression savings) and its host monitor's last figures.
    pub(crate) fn live_status(page: &gtk4::Widget) -> LiveStatus {
        let Some(state) = existing_state(page) else {
            return LiveStatus::default();
        };
        LiveStatus {
            savings: state.traffic.borrow().as_ref().and_then(|t| t.savings()),
            host: state.host.borrow().clone(),
        }
    }

    /// Start sampling `page`'s host for the `wanted` figures: an SSH tab's
    /// server, a local shell's machine; other tabs have none, and with
    /// none wanted nothing is sampled.
    pub(crate) fn start_monitor(page: &gtk4::Widget, wanted: Wanted) -> Option<HostMonitor> {
        if !wanted.any() {
            return None;
        }
        let state = existing_state(page)?;
        match state.session()?.session_type {
            SessionType::SSH => {
                let connection = state.connection.borrow().clone();
                Some(HostMonitor::server(page, connection, wanted))
            }
            SessionType::LocalShell => Some(HostMonitor::local(page, wanted)),
            _ => None,
        }
    }

    /// The session `page` shows, for the status bar's endpoint tooltip.
    pub(crate) fn status_session(page: &gtk4::Widget) -> Option<SessionInfo> {
        let state = existing_state(page)?;
        let session = state.session()?;
        let jump = session
            .jump_session_id
            .filter(|_| TabType::of(&session.session_type) == TabType::Ssh)
            .and_then(|id| state.store.get()?.get_session(id).ok())
            .map(|jump| jump.name);
        Some(SessionInfo {
            name: session.name.clone(),
            kind: session.session_type.clone(),
            user: session.username.clone().filter(|user| !user.is_empty()),
            jump,
        })
    }

    /// The current tab's live forward status source, while its engine is
    /// armed. An SSH tab without one (offline, never connected) gets the
    /// Tunnels dialog's offline fallback instead.
    pub(crate) fn current_forward_source(
        notebook: &gtk4::Notebook,
    ) -> Option<Arc<dyn ForwardStatusSource>> {
        let bridge = ssh::forward_source(&current_page(notebook)?)?;
        Some(bridge)
    }

    /// Give the current tab the keyboard, as moving to it does: its terminal,
    /// or a VNC tab's desktop.
    pub(in crate::ui) fn focus_current(notebook: &gtk4::Notebook) {
        if let Some(page) = current_page(notebook) {
            terminal::focus_terminal(notebook, &page);
        }
    }

    /// The current tab's terminal, once connected (the terminal actions'
    /// target).
    pub fn active_terminal(notebook: &gtk4::Notebook) -> Option<Arc<dyn TerminalBackend>> {
        terminal::existing_terminal_state(&current_page(notebook)?)?
            .terminal
            .borrow()
            .clone()
    }

    /// The current tab's input tap, once connected (the macro recorder's
    /// target, doc 12).
    pub fn active_input_tap(notebook: &gtk4::Notebook) -> Option<InputTap> {
        let state = terminal::existing_terminal_state(&current_page(notebook)?)?;
        // The tap outlasts the page's terminals: without one, none is typed
        // into.
        state.terminal.borrow().as_ref()?;
        Some(state.input_tap.borrow().clone())
    }

    /// Whether the current tab's terminal is connected. One whose connection
    /// has ended stays on screen for its scrollback, and what is typed into
    /// it goes nowhere.
    pub fn has_live_terminal(notebook: &gtk4::Notebook) -> bool {
        current_page(notebook).is_some_and(|page| Self::page_has_live_terminal(&page))
    }

    /// [`Self::has_live_terminal`] for `page`, in view or not.
    pub(in crate::ui) fn page_has_live_terminal(page: &gtk4::Widget) -> bool {
        terminal::existing_terminal_state(page)
            .is_some_and(|state| state.terminal_tab.borrow().is_some())
    }

    /// `page`'s connected terminal and its session, if it has a terminal
    /// (the appearance push's targets).
    pub(in crate::ui) fn terminal_and_session(
        page: &gtk4::Widget,
    ) -> Option<(Arc<dyn TerminalBackend>, Rc<SessionConfig>)> {
        let terminal = terminal::existing_terminal_state(page)?
            .terminal
            .borrow()
            .clone()?;
        let session = existing_state(page)?.session()?;
        Some((terminal, session))
    }

    /// Give `page` its connected terminal and the tap on its input.
    pub(in crate::ui) fn set_terminal_for_page(
        page: &gtk4::Widget,
        backend: Arc<dyn TerminalBackend>,
        tap: InputTap,
    ) {
        let state = terminal::terminal_state(page);
        state.terminal.replace(Some(backend));
        state.input_tap.replace(tap);
    }

    /// [`Self::set_terminal_for_page`] on a check's page, wired as a
    /// connected tab is, with no transport behind it.
    #[cfg(test)]
    pub(in crate::ui) fn set_live_terminal_for_page(
        page: &gtk4::Widget,
        backend: Arc<dyn TerminalBackend>,
        tap: InputTap,
    ) {
        let (wiring, _) = terminal_tab::TerminalTab::idle();
        terminal::terminal_state(page)
            .terminal_tab
            .replace(Some(wiring));
        Self::set_terminal_for_page(page, backend, tap);
    }
}

pub(crate) fn current_page(notebook: &gtk4::Notebook) -> Option<gtk4::Widget> {
    notebook.nth_page(Some(notebook.current_page()?))
}

/// The session id of the current page, if it is a session tab.
pub(crate) fn current_session_id(notebook: &gtk4::Notebook) -> Option<i64> {
    session_id_of(&current_page(notebook)?)
}

/// The id of the session `page` shows, if it is a session tab (read back
/// by tab persistence).
pub(crate) fn session_id_of(page: &gtk4::Widget) -> Option<i64> {
    Some(existing_state(page)?.session()?.id)
}

/// The current page's tab id, if it is a session tab (the `reconnect` and
/// `disconnect` actions' target).
pub(crate) fn current_tab_id(notebook: &gtk4::Notebook) -> Option<i64> {
    tab_id_of(&current_page(notebook)?)
}

/// `page`'s tab id ([`PageState::tab_id`]), if it is a session tab.
fn tab_id_of(page: &gtk4::Widget) -> Option<i64> {
    let state = existing_state(page)?;
    state.session()?;
    Some(state.tab_id.get())
}

// ---------------------------------------------------------------------------
// Connect flow
// ---------------------------------------------------------------------------

/// Start (or retry) connecting `page`, invalidating any attempt in flight.
/// The attempt goes by the session as saved now ([`saved_session`]), and the
/// page keeps that copy; `session` is for a page that has none yet.
fn start_connect(notebook: &gtk4::Notebook, page: &gtk4::Widget, session: &Rc<SessionConfig>) {
    let generation = bump_gen(page);
    // Only a driver's redial leaves a verdict waiting on the new generation.
    // Any other caller is the user, whose connect ends the tab's reconnect
    // run: one waiting out its backoff would otherwise replace this
    // connection on its next attempt.
    if state(page).redial.borrow().is_none() {
        resilience::stop_reconnect(state(page).tab_id.get());
    }
    ssh::stop_forward_engine(page);
    close_terminal(page);
    let state = state(page);
    // Every caller but the reconnect driver is the user asking for this
    // tab; `redial` clears it again.
    state.focus_on_connect.set(true);

    let held = state.session().unwrap_or_else(|| session.clone());
    let Some(saved) = saved_session(page, &held) else {
        return refuse_changed_type(notebook, page, &held);
    };
    // A tab opened without tmux stays so, and no two tabs of a session run
    // it (doc 04 §Tmux session persistence).
    let without_tmux = state.tmux_dropped.get() || tmux_held(notebook, saved.id, Some(page));
    let session = Rc::new(duplicate::tab_config(&saved, without_tmux).0);
    state.session.replace(Some(session.clone()));

    match TabType::of(&session.session_type) {
        TabType::Ssh => ssh::start(notebook, page, &session, generation),
        TabType::Local => local::start(notebook, page, &session, generation),
        // VNC has no byte stream: its own dial (with the password prompt)
        // and engine, no supervisor or terminal (doc 08 §VNC).
        TabType::Vnc => vnc::start(notebook, page, &session, generation),
        // RDP likewise owns its subprocess dial (doc 08 §RDP).
        TabType::Rdp => rdp::start(notebook, page, &session, generation),
    }
}

/// Whether a page of `notebook`, `except` aside, runs session `id` with tmux.
fn tmux_held(notebook: &gtk4::Notebook, id: i64, except: Option<&gtk4::Widget>) -> bool {
    // A tab that itself connects without tmux holds nothing.
    (0..notebook.n_pages())
        .filter_map(|page_num| notebook.nth_page(Some(page_num)))
        .filter(|page| Some(page) != except)
        .filter_map(|page| existing_state(&page)?.session())
        .any(|open| open.id == id && open.tmux_enabled)
}

/// What the next connect of `page` goes by (doc 03 §Connect flow): the row of
/// `held`, the page's copy, as saved now; `held` itself when the row is gone
/// or cannot be read (the "+" shell has none). `None` when the row's type
/// changed: the page was built for the other one.
fn saved_session(page: &gtk4::Widget, held: &SessionConfig) -> Option<SessionConfig> {
    let row = match page_store(page).map(|store| store.get_session(held.id)) {
        Some(Ok(row)) => row,
        None | Some(Err(rusqlite::Error::QueryReturnedNoRows)) => return Some(held.clone()),
        Some(Err(err)) => {
            tracing::warn!(session = held.id, error = %err, "failed to load session");
            return Some(held.clone());
        }
    };
    (row.session_type == held.session_type).then_some(row)
}

/// In place of connecting a session whose type changed: say so.
fn refuse_changed_type(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
) {
    // Ends a reconnect run: no later attempt could connect either.
    settle_redial(page, Err(TransportError::Cancelled));
    let PageStatus { host, port, .. } = state(page).status.borrow().clone();
    show_failure(notebook, page, session, TYPE_CHANGED, &host, port);
}

const TYPE_CHANGED: &str =
    "This session's type has changed since the tab was opened. Open the session again to connect.";

/// The error views for a row missing what its dial needs.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) const NO_HOST: &str = "This session has no host configured.";
pub(crate) const NO_USERNAME: &str = "This session has no username configured.";

/// A row's text field, trimmed; `None` when blank.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn filled(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The page's store, kept by [`SessionTab::open`] for jump resolution and
/// the credential settings.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn page_store(page: &gtk4::Widget) -> Option<Rc<SessionStore>> {
    state(page).store.get().cloned()
}

// ---------------------------------------------------------------------------
// Page bookkeeping
// ---------------------------------------------------------------------------

/// Closing a page by any path tears its registry entry down, so no
/// reconnect loop outlives its tab (doc 03 §Lifecycle), and the tab left
/// current gets the keyboard focus the closed one held. Once per notebook.
fn install_teardown_on_remove(notebook: &gtk4::Notebook) {
    if data::<bool>(notebook, TEARDOWN_HOOK_KEY).is_some() {
        return;
    }
    set_data(notebook, TEARDOWN_HOOK_KEY, true);
    notebook.connect_page_removed(|notebook, page, _| {
        if let Some(tab_id) = tab_id_of(page) {
            bump_gen(page);
            // Closing by any path stops the engine and the SFTP task
            // deterministically (`close_tab` removes the page, so it
            // lands here too).
            ssh::stop_forward_engine(page);
            page_sidebar::detach_sidebar(page);
            resilience::teardown_tab(tab_id);
        }
        terminal::focus_after_close(notebook);
    });
}

/// Remove the page without asking: its session failed or is over.
fn close_tab(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    bump_gen(page);
    if let Some(page_num) = notebook.page_num(page) {
        // Dropping the page cancels its terminal tasks.
        notebook.remove_page(Some(page_num));
    }
}

/// Record `state` on the page and show it if the page is current. A page
/// reading `Reconnecting` goes on doing so through the steps of its run's
/// attempt.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn publish_status(page: &gtk4::Widget, state: TransportState, host: &str, port: u16) {
    let page_state = self::state(page);
    let cell = &page_state.status;
    let connecting = matches!(
        state,
        TransportState::Connecting
            | TransportState::VerifyingHostKey
            | TransportState::Authenticating
    );
    // A redial waiting for its verdict makes the attempt under way a run's.
    let state = match &cell.borrow().state {
        run @ TransportState::Reconnecting { .. }
            if connecting && page_state.redial.borrow().is_some() =>
        {
            run.clone()
        }
        _ => state,
    };
    let since = (state == TransportState::Connected).then(|| {
        let last = cell.borrow();
        match (&last.state, &last.since) {
            (TransportState::Connected, Some(since)) => since.clone(),
            _ => ConnectedSince::now(),
        }
    });
    let status = PageStatus {
        state,
        host: host.to_string(),
        port,
        since,
    };
    cell.replace(status.clone());
    if let Some(window) = window_of(page).and_then(|w| w.downcast().ok()) {
        route_status(&window, page, status);
    }
}

/// [`publish_status`] with the endpoint the page last published, or was last
/// given ([`set_endpoint`]).
fn publish_page_state(page: &gtk4::Widget, state: TransportState) {
    let PageStatus { host, port, .. } = self::state(page).status.borrow().clone();
    publish_status(page, state, &host, port);
}

/// Name `host` and `port` in the page's status from the next publish on.
fn set_endpoint(page: &gtk4::Widget, host: String, port: u16) {
    let state = self::state(page);
    let mut status = state.status.borrow_mut();
    status.host = host;
    status.port = port;
}

/// Invalidate and cancel any attempt in flight; returns the new generation.
/// A redial waiting on an older attempt was superseded (Cancel, Retry,
/// close) and ends the driver's run.
fn bump_gen(page: &gtk4::Widget) -> u64 {
    let state = state(page);
    let generation = state.generation.get().wrapping_add(1);
    state.generation.set(generation);
    state.attempt.take().cancel();
    let stale = state.redial.borrow_mut().take_if(|(g, _)| *g != generation);
    if let Some((_, reply)) = stale {
        let _ = reply.send(Err(TransportError::Cancelled));
    }
    generation
}

/// Answer a redial waiting on the current attempt, if any.
fn settle_redial(page: &gtk4::Widget, result: Result<(), TransportError>) {
    let state = state(page);
    let generation = state.generation.get();
    let pending = state.redial.borrow_mut().take_if(|(g, _)| *g == generation);
    if let Some((_, reply)) = pending {
        let _ = reply.send(result);
    }
}

// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn current_gen(page: &gtk4::Widget) -> u64 {
    state(page).generation.get()
}

/// The page for `session`: a box holding the session's area, and its
/// [`PageState`]. SSH and local-shell pages carry their sidebar for the
/// side dock (an SSH page's hidden while `sftp_on_connect` is off, a local
/// page's until it is first looked at).
fn page_content(session: &Rc<SessionConfig>) -> gtk4::Widget {
    let page = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    page.set_vexpand(true);
    page.set_hexpand(true);
    let page: gtk4::Widget = page.upcast();
    set_terminal_area(
        &page,
        &centered_label(&format!("{}\nnot connected", session.name)),
    );
    let state = state(&page);
    state.session.replace(Some(session.clone()));
    state
        .tab_id
        .set(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed));
    if session.session_type.has_file_sidebar() {
        page_sidebar::install_sidebar(&page, session.session_type == SessionType::LocalShell);
    }
    page
}

/// The tab label; closing asks first when the transport is live (doc 03
/// §Lifecycle, `confirm_close`).
fn build_tab_label(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &SessionConfig,
) -> gtk4::Widget {
    let notebook = notebook.clone();
    // Weak: the label belongs to the notebook, which owns the page.
    let page = page.downgrade();
    let (label, _) = label::build_tab_label(&session.name, move || {
        if let Some(page) = page.upgrade() {
            request_close_page(&notebook, &page);
        }
    });
    label
}

/// Close `page` as its close button does: a session tab asks first while
/// its transport is live (doc 03 §Lifecycle, `confirm_close`); any other
/// page goes at once. The `close_tab` action's path too.
pub(crate) fn request_close_page(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    let Some(tab_id) = tab_id_of(page) else {
        if let Some(page_num) = notebook.page_num(page) {
            notebook.remove_page(Some(page_num));
        }
        return;
    };
    let (notebook, weak) = (notebook.clone(), page.downgrade());
    let parent = window_of(&notebook);
    let store = page_store(page);
    crate::ui::tabs::resilience::request_close(tab_id, parent.as_ref(), store, move || {
        if let Some(page_num) = weak.upgrade().and_then(|page| notebook.page_num(&page)) {
            notebook.remove_page(Some(page_num));
        }
    });
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) mod gtk_tests;
