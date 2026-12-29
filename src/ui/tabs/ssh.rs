//! SSH tabs (doc 04): validate the row, show "Connecting…", get a shared
//! connection from the window's supervisor — directly or through the jump
//! host (doc 04 §Jump hosts) — while prompts run on the GTK thread and the
//! dial waits on a blocking-pool thread. Once connected, the page arms the
//! forward engine (doc 04 §Port forwarding) and attaches its SFTP sidebar
//! (doc 07) to the same connection.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use tokio::sync::mpsc;
use vte4::prelude::*;

use super::dial::{Dial, save_accepted_keys, spawn_dial};
use super::terminal::finish_connect;
use super::views::{show_connecting_view, show_disconnected, show_error_view, show_failure};
use super::{
    NO_HOST, NO_USERNAME, SessionTab, current_gen, filled, page_store, publish_status,
    settle_redial, state,
};
use crate::sftp::ShellCwdProbe;
use crate::store::model::{ForwardRule, SessionConfig};
#[cfg(feature = "backend-ghostty")]
use crate::terminal::ghostty::view::GhosttyView;
use crate::transport::connection::SshConnection;
use crate::transport::forward::{ForwardEngine, ForwardEvent};
use crate::transport::supervisor::ConnectionSupervisor;
use crate::transport::types::{TransportError, TransportState};
use crate::ui::dialogs::tunnels::EngineStatusBridge;
use crate::ui::main_window::SUPERVISOR_KEY;
use crate::ui::panels::sftp_sidebar::{self, DirectoryFollower, SftpSidebar};
use crate::ui::panels::side_dock;
use crate::ui::widgets::{data, data_or_default, window_of};

/// Page data key: the page's [`SshPageState`].
const SSH_PAGE_KEY: &str = "wayterm-ssh-page";
/// Engine event channel capacity: status snapshots, never blocking.
const FWD_EVENT_BUF: usize = 64;
/// After Enter, how long the terminal must stay quiet before the SFTP
/// sidebar asks where the shell is (doc 07 §Following the shell).
const PROBE_QUIET: Duration = Duration::from_millis(300);

/// What an SSH page keeps beside its [`PageState`](super::PageState); a
/// local-shell page keeps its sidebar here too. Main thread only.
#[derive(Default)]
struct SshPageState {
    /// The page's sidebar, and whether it holds the connection (or, on a
    /// local page, browses for a running shell).
    sidebar: RefCell<Option<SftpSidebar>>,
    sidebar_attached: Cell<bool>,
    /// The live forward status source, while the engine is armed.
    forward: RefCell<Option<Arc<EngineStatusBridge>>>,
}

/// `page`'s SSH state, created on first use.
fn ssh_state(page: &gtk4::Widget) -> Rc<SshPageState> {
    data_or_default(page, SSH_PAGE_KEY)
}

/// `page`'s SSH state, if it has any.
fn existing_ssh_state(page: &gtk4::Widget) -> Option<Rc<SshPageState>> {
    data(page, SSH_PAGE_KEY)
}

/// `page`'s sidebar, if it is an SSH or local-shell page.
pub(super) fn sidebar_of(page: &gtk4::Widget) -> Option<SftpSidebar> {
    existing_ssh_state(page)?.sidebar.borrow().clone()
}

/// [`SessionTab::set_sidebar_for_page`].
pub(super) fn set_sidebar(page: &gtk4::Widget, sidebar: SftpSidebar) {
    ssh_state(page).sidebar.replace(Some(sidebar));
}

/// `page`'s live forward status source, while its engine is armed.
pub(super) fn forward_source(page: &gtk4::Widget) -> Option<Arc<EngineStatusBridge>> {
    existing_ssh_state(page)?.forward.borrow().clone()
}

/// A new page's sidebar: an SSH page's hidden while `sftp_on_connect` is
/// off, a `local` page's until the SFTP panel first shows it.
pub(super) fn install_sidebar(page: &gtk4::Widget, local: bool) {
    let sidebar = if local {
        SftpSidebar::local(false)
    } else if sftp_sidebar::open_on_connect() {
        SftpSidebar::new()
    } else {
        SftpSidebar::hidden()
    };
    set_sidebar(page, sidebar);
}

/// Dial `session` for attempt `generation` and finish connecting the page.
pub(super) fn start(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    generation: u64,
) {
    let Some(host) = filled(&session.host).map(str::to_string) else {
        return show_error_view(notebook, page, session, NO_HOST);
    };
    if filled(&session.username).is_none() {
        return show_error_view(notebook, page, session, NO_USERNAME);
    }
    let port = session.port.unwrap_or(22);
    let Some(window) = window_of(page) else {
        return;
    };
    let Some(supervisor) = data::<Arc<ConnectionSupervisor>>(&window, SUPERVISOR_KEY) else {
        return show_error_view(
            notebook,
            page,
            session,
            "Connection supervisor unavailable.",
        );
    };

    show_connecting_view(page, &host, port);
    publish_status(page, TransportState::Connecting, &host, port);

    let store = page_store(page);
    let dial = match Dial::new(session, store.as_deref()) {
        Ok(dial) => dial,
        Err(message) => return show_failure(notebook, page, session, &message, &host, port),
    };
    // What the user accepts at a changed-key prompt is saved back after the
    // dial, whatever its outcome (doc 04 §Host key verification).
    let trusted = dial.trusted();
    let auth = dial.auth();
    let attempt = state(page).attempt.borrow().clone();
    // Everything downstream is the same whether the dial jumps or not.
    let dialing = spawn_dial(attempt, &trusted, async move {
        dial.connect(&supervisor, &auth).await
    });

    let (notebook, page, session) = (notebook.clone(), page.clone(), session.clone());
    glib::MainContext::default().spawn_local(async move {
        let result = dialing.await;
        // Before anything else: a key accepted for a session stays
        // accepted even when the dial then failed, was cancelled or was
        // superseded.
        save_accepted_keys(page_store(&page).as_deref(), &trusted);
        // Superseded or cancelled: a connection made just before is
        // dropped, which releases it to the supervisor.
        if current_gen(&page) != generation {
            tracing::info!(host = %host, port, session = session.id, "connect attempt dropped");
            return;
        }
        let error = match result {
            Ok(Ok(conn)) => return finish_connect(&notebook, &session, &page, Some(conn)).await,
            // A cancelled prompt is a clean disconnect, not an error.
            Ok(Err(err @ (TransportError::Cancelled | TransportError::Disconnected))) => {
                settle_redial(&page, Err(err));
                return show_disconnected(&page, &host, port);
            }
            // A reconnect run waiting on this attempt gets the error as it
            // is, before the error view answers it with the text alone:
            // which error decides whether the run goes on.
            Ok(Err(err)) => {
                let message = err.to_string();
                settle_redial(&page, Err(err));
                message
            }
            Err(join_err) => format!("connect task failed: {join_err}"),
        };
        show_failure(&notebook, &page, &session, &error, &host, port);
    });
}

/// The connected half of the flow, after the terminal is wired: arm the
/// forward engine on every connect, so a redial re-establishes the same
/// rules on the fresh connection (doc 04 §Port forwarding), and attach the
/// sidebar to the same connection.
pub(super) fn on_connect(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    conn: Arc<SshConnection>,
    terminal: &gtk4::Widget,
) {
    state(page)
        .traffic
        .replace(Some(Arc::clone(conn.traffic())));
    state(page).host.replace(None);
    super::monitor::remember_connection(page, &conn);
    arm_forward_engine(page, session, &conn);

    let Some(sidebar) = sidebar_of(page) else {
        return;
    };
    if session.jump_session_id.is_some() {
        // No SFTP task runs over a jumped connection (doc 04
        // §Limitations): the sidebar says so instead of attaching.
        sidebar.show_jump_placeholder();
    } else {
        sidebar.follow_new_shell(ShellCwdProbe::new(&conn, session.tmux_remote_name()));
        sidebar.attach_on_connect(conn);
        mark_sidebar_attached(page);
        follow_terminal_directory(page, terminal);
        // Like the terminal's focus: only a connect the user started
        // brings the SFTP panel forward, never a reconnect.
        if sftp_sidebar::open_on_connect() && state(page).focus_on_connect.get() {
            side_dock::reveal_sftp(notebook, page);
        }
    }
}

/// The rules the forward engine arms on `finish_connect`: the session's
/// current set, so every redial re-enters with the same rules and a
/// reconnect re-establishes them with no separate hook (doc 04).
fn forward_rules_for(session: &SessionConfig) -> Vec<ForwardRule> {
    session.forward_rules.clone().unwrap_or_default()
}

/// Arm the caller-owned forward engine for a fresh connection (doc 04
/// §Port forwarding): start the session's rules — the engine spawns its
/// listeners and never blocks — and bridge the event stream into the
/// page's live status source for the Tunnels dialog. Replaces any engine
/// still on the page, so a redial never stacks listeners.
fn arm_forward_engine(page: &gtk4::Widget, session: &Rc<SessionConfig>, conn: &Arc<SshConnection>) {
    stop_forward_engine(page);
    let (tx, rx) = mpsc::channel::<ForwardEvent>(FWD_EVENT_BUF);
    let engine = ForwardEngine::new(conn.clone(), tx);
    let bridge = bridge_events(engine.clone(), rx);
    ssh_state(page).forward.replace(Some(bridge));
    engine.start(forward_rules_for(session));
}

/// Wrap `engine` in a status bridge fed from `rx`. The feed holds the
/// bridge weakly: the bridge owns the engine, whose sender keeps `rx` open,
/// so a strong hold would keep the engine and its connection forever.
fn bridge_events(
    engine: ForwardEngine,
    mut rx: mpsc::Receiver<ForwardEvent>,
) -> Arc<EngineStatusBridge> {
    let bridge = Arc::new(EngineStatusBridge::new(engine));
    let weak = Arc::downgrade(&bridge);
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let Some(bridge) = weak.upgrade() else { break };
            bridge.handle_event(event);
        }
    });
    bridge
}

/// Stop the page's forward engine, if any: listeners close and terminal
/// `Stopped` snapshots emit deterministically (a dropped engine would
/// abort its tasks anyway). Stopping clears the page key, so a
/// disconnected tab falls back to the dialog's offline state until the
/// next `finish_connect` arms a fresh engine.
pub(super) fn stop_forward_engine(page: &gtk4::Widget) {
    if let Some(bridge) = existing_ssh_state(page).and_then(|ssh| ssh.forward.take()) {
        bridge.engine().stop();
    }
}

/// End the sidebar's SFTP task, cancelling its transfers (or drop the
/// connection it keeps for its first show), and swap in a fresh sidebar
/// that keeps the old one's shown and following state, and the files it
/// has open in editors (doc 07 §Opening files).
pub(super) fn release_sidebar(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    let Some(ssh) = existing_ssh_state(page) else {
        return;
    };
    if !ssh.sidebar_attached.replace(false) {
        return;
    }
    let Some(old) = sidebar_of(page) else {
        return;
    };
    let sidebar = if old.is_local() {
        SftpSidebar::local(old.is_shown())
    } else if old.is_shown() {
        SftpSidebar::new()
    } else {
        SftpSidebar::hidden()
    };
    sidebar.adopt_open_files(&old);
    old.detach();
    sidebar.set_following(old.is_following());
    SessionTab::set_sidebar_for_page(page, sidebar);
    side_dock::sidebar_replaced(notebook);
}

/// The page is closing: end its sidebar's SFTP task now, as a transfer
/// still running would otherwise keep it, and its connection, going.
pub(super) fn detach_sidebar(page: &gtk4::Widget) {
    if let Some(sidebar) = sidebar_of(page) {
        sidebar.detach();
    }
}

/// `page`'s sidebar now browses for the connected session, until
/// [`release_sidebar`] lets it go.
pub(super) fn mark_sidebar_attached(page: &gtk4::Widget) {
    ssh_state(page).sidebar_attached.set(true);
}

/// Arm `page` with a forward engine whose opener never dials, as
/// [`on_connect`] arms a real one.
#[cfg(test)]
pub(super) fn arm_fake_forwards(page: &gtk4::Widget) {
    let opener: crate::transport::forward::ChannelOpener =
        Arc::new(|_, _| Box::pin(async { Err(TransportError::Cancelled) }));
    let (tx, _) = mpsc::channel(FWD_EVENT_BUF);
    let engine = ForwardEngine::with_opener(opener, tx);
    let bridge = Arc::new(EngineStatusBridge::new(engine));
    ssh_state(page).forward.replace(Some(bridge));
}

/// Keep the page's SFTP sidebar on the shell's working directory (doc 07
/// §Following the shell): the terminal's OSC 7 reports, and after each
/// command — Enter, then [`PROBE_QUIET`] without output — a probe. The tab
/// connects to the widget directly: VTE's signals, or the Ghostty view's
/// matching hooks. The sidebar is looked up each time, since a redial
/// replaces it. A local page takes reports from this machine only.
pub(super) fn follow_terminal_directory(page: &gtk4::Widget, terminal: &gtk4::Widget) {
    let (for_report, for_command) = (page.downgrade(), page.downgrade());
    let follower = if sidebar_of(page).is_some_and(|sidebar| sidebar.is_local()) {
        DirectoryFollower::local(&glib::host_name())
    } else {
        DirectoryFollower::default()
    };
    let shell = Rc::new(ShellWatch::new(
        PROBE_QUIET,
        follower,
        move |path| {
            if let Some(sidebar) = for_report.upgrade().and_then(|page| sidebar_of(&page)) {
                sidebar.follow_shell(path);
            }
        },
        move || {
            if let Some(sidebar) = for_command.upgrade().and_then(|page| sidebar_of(&page)) {
                sidebar.probe_shell();
            }
        },
    ));
    if let Some(vte) = terminal.downcast_ref::<vte4::Terminal>() {
        let (reports, inputs, outputs) = (shell.clone(), shell.clone(), shell.clone());
        vte.connect_current_directory_uri_changed(move |term| {
            if let Some(uri) = term.current_directory_uri() {
                reports.reported(&uri);
            }
        });
        vte.connect_commit(move |_, text, _| inputs.input(text.as_bytes()));
        vte.connect_contents_changed(move |_| outputs.output());
    }
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        let (reports, inputs, outputs) = (shell.clone(), shell.clone(), shell.clone());
        view.connect_directory(move |uri| reports.reported(uri));
        view.connect_input(move |data| inputs.input(data));
        view.connect_output(move || outputs.output());
    }
}

/// One terminal's shell, watched for the sidebar: reports go through a
/// [`DirectoryFollower`] to `report`, and each command, Enter and then
/// `quiet` without output, calls `command`.
struct ShellWatch {
    quiet: Duration,
    follower: RefCell<DirectoryFollower>,
    report: Box<dyn Fn(String)>,
    command: Box<dyn Fn()>,
    /// Enter was typed; the output after it starts the quiet wait.
    armed: Cell<bool>,
    pending: RefCell<Option<glib::SourceId>>,
}

impl ShellWatch {
    fn new(
        quiet: Duration,
        follower: DirectoryFollower,
        report: impl Fn(String) + 'static,
        command: impl Fn() + 'static,
    ) -> Self {
        Self {
            quiet,
            follower: RefCell::new(follower),
            report: Box::new(report),
            command: Box::new(command),
            armed: Cell::new(false),
            pending: RefCell::default(),
        }
    }

    fn reported(&self, uri: &str) {
        let path = self.follower.borrow_mut().report(uri);
        if let Some(path) = path {
            (self.report)(path);
        }
    }

    fn input(&self, data: &[u8]) {
        if data.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            self.armed.set(true);
        }
    }

    fn output(self: &Rc<Self>) {
        if !self.armed.get() {
            return;
        }
        if let Some(pending) = self.pending.take() {
            pending.remove();
        }
        let watch = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(self.quiet, move || {
            let Some(watch) = watch.upgrade() else {
                return;
            };
            // A fired source must not be removed again.
            watch.pending.take();
            watch.armed.set(false);
            (watch.command)();
        });
        *self.pending.borrow_mut() = Some(source);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::store::model::ForwardKind;
    use crate::ui::dialogs::auth::tests::acquire_default_ctx;

    #[test]
    fn a_command_is_probed_once_its_output_goes_quiet() {
        let _owned = acquire_default_ctx();
        let ctx = glib::MainContext::default();
        let quiet = Duration::from_millis(10);
        let spin = |until: &dyn Fn() -> bool, limit: Duration| {
            let end = Instant::now() + limit;
            while !until() && Instant::now() < end {
                ctx.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let probes = Rc::new(Cell::new(0));
        let count = Rc::clone(&probes);
        let shell = Rc::new(ShellWatch::new(
            quiet,
            DirectoryFollower::default(),
            |_| {},
            move || count.set(count.get() + 1),
        ));

        shell.input(b"cd /tmp");
        shell.output();
        spin(&|| false, quiet * 5);
        assert_eq!(probes.get(), 0, "no Enter, no command");

        shell.input(b"\r");
        shell.output();
        shell.output();
        spin(&|| probes.get() > 0, Duration::from_secs(2));
        assert_eq!(probes.get(), 1);

        shell.output();
        spin(&|| false, quiet * 5);
        assert_eq!(probes.get(), 1, "output after the probe is no new command");
    }

    #[test]
    fn forward_engine_arms_the_sessions_current_rules() {
        assert!(
            forward_rules_for(&SessionConfig::default()).is_empty(),
            "no stored rules is an empty engine set, not a missing one"
        );
        let rules = vec![ForwardRule {
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".to_string(),
            bind_port: 8080,
            remote_host: "web1.lan".to_string(),
            remote_port: 80,
            enabled: true,
        }];
        let session = SessionConfig {
            forward_rules: Some(rules.clone()),
            ..Default::default()
        };
        assert_eq!(forward_rules_for(&session), rules);
    }

    #[tokio::test]
    async fn a_dropped_bridge_lets_its_engine_go() {
        let held = Arc::new(());
        let probe = Arc::downgrade(&held);
        let opener: crate::transport::forward::ChannelOpener = Arc::new(move |_, _| {
            let _held = &held;
            Box::pin(async { Err(TransportError::Cancelled) })
        });
        let (tx, rx) = mpsc::channel(FWD_EVENT_BUF);
        let bridge = bridge_events(ForwardEngine::with_opener(opener, tx), rx);
        tokio::task::yield_now().await;
        assert!(probe.upgrade().is_some());

        drop(bridge);
        tokio::task::yield_now().await;
        assert!(probe.upgrade().is_none(), "the engine outlived its bridge");
    }
}
