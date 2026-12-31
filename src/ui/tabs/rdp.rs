//! The RDP tab page (doc 08 §RDP): an X11-backed `DrawingArea` that
//! xfreerdp reparents into, and the TOFU connect flow.
//!
//! - **Connect** mirrors `vnc::start`: validate the row, resolve the
//!   password and the server certificate (`rdp_trust`, a probe run on first
//!   contact), then spawn. Everything that blocks runs on the blocking pool
//!   in `dial`; the GTK thread builds widgets and pumps the runner's events.
//! - **Embedding:** poll for the area's XID, make a window of the attempt's
//!   own in the toplevel ([`open_container`]) and spawn with it as
//!   `/parent-window:`, then track the window xfreerdp opens in it, whenever
//!   that is, and keep both on the area.
//! - **Keyboard:** X input focus follows GTK's focus widget both ways
//!   ([`Maintainer::sync_focus`]); GTK itself knows nothing of the child.
//! - **Teardown:** `EngineSlot` owns the process and its runner; close,
//!   retry or a superseded attempt terminates only our own process group.
//! - **Trust store:** read through a second [`SessionStore`] handle on the
//!   blocking thread (WAL makes it safe); the credential chain carries
//!   secrets only.
//! - **Wayland:** without an X11 surface the page offers a relaunch under
//!   `GDK_BACKEND=x11` or a separate xfreerdp window, never a silent one.
//! - **Version:** probed once (`cached_probe`); 2.x is refused, below
//!   3.20 the connecting overlay warns ([`warn_below`]).
//!
//! [`SessionStore`]: crate::store::SessionStore

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use x11rb::rust_connection::RustConnection;
use zeroize::Zeroizing;

use crate::app::{default_db_path, start_successor};
use crate::rdp::cert::{PROBE_FINGERPRINT, parse_seen_fingerprint};
use crate::rdp::{
    CERT_ARG_PREFIX, CertDecision, RdpProcess, RdpProcessEvent, RdpSpec, cert_arg, decide,
};
use crate::store::model::SessionConfig;
use crate::transport::credentials::CredentialManager;
use crate::transport::types::TransportState;
use crate::ui::dialogs::auth::run_on_gtk_main_thread;
use crate::ui::tabs::{
    NO_HOST, NO_USERNAME, connecting_view, credential_manager, current_gen, current_page, filled,
    notice_view, page_store, publish_status, set_terminal_area, show_disconnected, show_error_view,
    show_failure, start_connect, state,
};
use crate::ui::widgets::{centered_label, data_or_default, set_data};

mod preflight;
mod x11;

pub use preflight::*;
use x11::*;

/// The RDP default port (display `:0`-style: 3389).
pub const DEFAULT_PORT: u16 = 3389;
/// Password secret type in the credential chain (doc 05).
const PASSWORD_SECRET: &str = "rdp_password";
/// Page data key for the process slot.
const ENGINE_KEY: &str = "wayterm-rdp-engine";
/// Page data key: the connect being started is for a window of its own.
const SEPARATE_WINDOW_KEY: &str = "wayterm-rdp-separate-window";
/// Page data key for our own attempt generation (the tab-level generation
/// cannot be bumped from here, and the overlay Cancel button must still
/// invalidate a dial in flight).
const RDP_GEN_KEY: &str = "wayterm-rdp-generation";
/// How long the acquisition probe may run before it is terminated.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// XID poll interval while waiting for the area to map.
const XID_POLL: Duration = Duration::from_millis(50);
/// Give up waiting for a map after ~10 s.
const XID_POLLS_MAX: u32 = 200;
/// Child discovery, and the `ConfigureWindow` fallback.
const CONFIGURE_POLL: Duration = Duration::from_millis(250);
/// How long the instance a relaunch starts may take to open its display.
const READY_WITHIN: Duration = Duration::from_secs(30);
/// X input-focus poll.
const FOCUS_POLL: Duration = Duration::from_millis(150);

// ---------------------------------------------------------------------------
// Connect flow
// ---------------------------------------------------------------------------

type Proc = Arc<tokio::sync::Mutex<RdpProcess>>;

/// Everything one attempt needs on the GTK thread.
#[derive(Clone)]
struct Attempt {
    notebook: gtk4::Notebook,
    /// Weak: every timer and task of the attempt holds one, and a strong
    /// ref would keep a closed page alive — with its [`EngineSlot`], so our
    /// xfreerdp would outlive the tab (doc 03 §Lifecycle).
    page: glib::WeakRef<gtk4::Widget>,
    session: Rc<SessionConfig>,
    /// Trimmed, as the dial uses it.
    host: Rc<str>,
    port: u16,
    tab_gen: u64,
    our_gen: u64,
    /// Fired when the attempt is cancelled, for its dial on the blocking
    /// pool, which cannot look at the page.
    cancel: CancellationToken,
}

impl Attempt {
    /// Attempt `our_gen` of tab generation `tab_gen` on `page`; closing or
    /// reconnecting the tab cancels it.
    fn new(
        notebook: &gtk4::Notebook,
        page: &gtk4::Widget,
        session: &Rc<SessionConfig>,
        host: &str,
        tab_gen: u64,
        our_gen: u64,
    ) -> Self {
        Self {
            notebook: notebook.clone(),
            page: page.downgrade(),
            session: session.clone(),
            host: host.into(),
            port: session.port.unwrap_or(DEFAULT_PORT),
            tab_gen,
            our_gen,
            cancel: state(page).attempt.borrow().child_token(),
        }
    }

    /// The page, while it exists and this is still its newest attempt.
    fn page(&self) -> Option<gtk4::Widget> {
        self.page
            .upgrade()
            .filter(|page| current_gen(page) == self.tab_gen && rdp_gen_value(page) == self.our_gen)
    }

    fn live(&self) -> bool {
        self.page().is_some()
    }

    fn publish(&self, page: &gtk4::Widget, state: TransportState) {
        publish_status(page, state, &self.host, self.port);
    }

    fn fail(&self, page: &gtk4::Widget, message: String) {
        show_failure(
            &self.notebook,
            page,
            &self.session,
            &message,
            &self.host,
            self.port,
        );
    }

    fn disconnected(&self, page: &gtk4::Widget) {
        show_disconnected(page, &self.host, self.port);
    }
}

fn rdp_gen_slot(page: &gtk4::Widget) -> Rc<Cell<u64>> {
    data_or_default(page, RDP_GEN_KEY)
}

fn rdp_gen_value(page: &gtk4::Widget) -> u64 {
    rdp_gen_slot(page).get()
}

/// Invalidate our in-flight attempt (overlay Cancel, retry).
fn bump_rdp_gen(page: &gtk4::Widget) -> u64 {
    let slot = rdp_gen_slot(page);
    slot.set(slot.get().wrapping_add(1));
    slot.get()
}

/// Whether the connect being started is for a window of its own, not the
/// page ([`show_wayland_choice`]).
fn separate_window(page: &gtk4::Widget) -> Rc<Cell<bool>> {
    data_or_default(page, SEPARATE_WINDOW_KEY)
}

/// Owns the page's process and its runner task; dropping it (page
/// finalized, replaced by a retry, or superseded) aborts the runner and
/// terminates our own child (SIGTERM pgroup → grace → SIGKILL).
struct EngineSlot(RefCell<Option<SlotState>>);

struct SlotState {
    proc: Proc,
    runner: tokio::task::JoinHandle<io::Result<()>>,
}

impl EngineSlot {
    fn with_runner(proc: Proc, runner: tokio::task::JoinHandle<io::Result<()>>) -> Self {
        Self(RefCell::new(Some(SlotState { proc, runner })))
    }
}

impl Drop for EngineSlot {
    fn drop(&mut self) {
        if let Some(state) = self.0.borrow_mut().take() {
            dispose_process(state.proc, state.runner);
        }
    }
}

/// Cancel the page's current process, if any.
fn retire_slot(page: &gtk4::Widget) {
    set_data(page, ENGINE_KEY, Rc::new(EngineSlot(RefCell::new(None))));
}

/// Abort the runner and terminate our own child. The runner holds the
/// process lock for the whole session, so it is aborted first (see
/// `RdpProcess`). When no runtime handle is reachable (off-thread drop in
/// tests), the child's `kill_on_drop` is the backstop: dropping the last
/// `Arc` reaps it.
fn dispose_process(proc: Proc, runner: tokio::task::JoinHandle<io::Result<()>>) {
    runner.abort();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            proc.lock().await.terminate().await;
        });
    }
}

enum Dial {
    /// The password prompt was cancelled, or the user rejected a TOFU
    /// prompt: a clean disconnect, not an error.
    Cancelled,
    Failed(String),
    Ready(ReadyDial),
}

struct ReadyDial {
    proc: Proc,
    runner: tokio::task::JoinHandle<io::Result<()>>,
    events: mpsc::Receiver<RdpProcessEvent>,
    /// The fingerprint the spawn was pinned to (for the changed-cert check
    /// on pre-connect failures).
    pinned: String,
}

/// What a dial takes from outside the attempt besides the password, so tests
/// can stand in for each.
struct DialEnv {
    /// The FreeRDP to run, or why none can.
    freerdp: Result<String, String>,
    /// The database holding the certificate pins.
    db: PathBuf,
    /// Ask about an unknown certificate, unless the attempt was cancelled.
    ask: AskCert,
}

type AskCert = Box<dyn Fn(&str, u16, &str, &CancellationToken) -> Option<AcceptRecord> + Send>;

impl DialEnv {
    fn new() -> Self {
        Self {
            freerdp: usable_freerdp().map(|(binary, _)| binary.clone()),
            db: default_db_path(),
            ask: Box::new(ask_unknown_cert),
        }
    }
}

/// [`unknown_cert_decision`] on the GTK thread. `cancel` is looked at there,
/// where tabs are closed, so that none closes between the look and the dialog.
fn ask_unknown_cert(
    host: &str,
    port: u16,
    seen: &str,
    cancel: &CancellationToken,
) -> Option<AcceptRecord> {
    let (host, seen, cancel) = (host.to_string(), seen.to_string(), cancel.clone());
    let ask = move || {
        let decision = (!cancel.is_cancelled()).then(|| unknown_cert_decision(&host, port, &seen));
        decision.flatten()
    };
    run_on_gtk_main_thread(ask).flatten()
}

/// Resolve the password, then the certificate, then spawn. Blocks on the
/// prompts and the probe, so it runs on the blocking pool. `base` is the
/// session's spec without a certificate token. Once `cancel` fires, nothing
/// more is asked or started.
fn dial(
    env: &DialEnv,
    base: RdpSpec,
    parent_xid: Option<u32>,
    creds: &CredentialManager,
    cancel: &CancellationToken,
) -> Dial {
    let saved = creds
        .lookup_saved(PASSWORD_SECRET)
        .map(|saved| saved.secret);
    let Some(password) = saved.or_else(|| {
        let answer = (!cancel.is_cancelled()).then(|| creds.ask(PASSWORD_SECRET));
        answer.flatten()
    }) else {
        return Dial::Cancelled;
    };
    let binary = match &env.freerdp {
        Ok(binary) => binary,
        Err(message) => return Dial::Failed(message.clone()),
    };
    // Fail closed: an unreadable store is not first contact. Treating it as
    // one would re-prompt for — and let the user re-pin — a host whose
    // stored pin we merely failed to read.
    let stored = match rdp_trust_lookup(&env.db, &base.host, base.port) {
        Ok(stored) => stored,
        Err(err) => return Dial::Failed(format!("RDP trust store unreadable: {err}")),
    };
    let pinned = match stored {
        // Known host: pass-through spawn, xfreerdp enforces the pin.
        Some(fingerprint) => fingerprint,
        None => match first_contact(env, binary, &base, parent_xid, cancel) {
            Ok(fingerprint) => fingerprint,
            Err(dial) => return dial,
        },
    };
    let spec = RdpSpec {
        cert_arg: cert_arg(&CertDecision::PassStored {
            fingerprint: pinned.clone(),
        }),
        ..base
    };
    if cancel.is_cancelled() {
        return Dial::Cancelled;
    }
    spawn_real(binary, &spec, parent_xid, &password, pinned)
}

/// First contact: learn the server's fingerprint without trusting it, then
/// ask the user. The probe pins a fingerprint no certificate can match, so
/// xfreerdp refuses at TLS — after printing what it saw, before any
/// credential could leave — writes nothing to its own store, and exits
/// (~1 s on 3.15, ~0.1 s on 3.32). It is fed an empty password regardless:
/// nothing secret goes to a server the user has not accepted, whatever the
/// peer negotiates. Returns the accepted (and recorded) fingerprint.
fn first_contact(
    env: &DialEnv,
    binary: &str,
    base: &RdpSpec,
    parent_xid: Option<u32>,
    cancel: &CancellationToken,
) -> Result<String, Dial> {
    let (host, port) = (base.host.as_str(), base.port);
    let probe_spec = RdpSpec {
        cert_arg: Some(format!("{CERT_ARG_PREFIX}{PROBE_FINGERPRINT}")),
        ..base.clone()
    };
    if cancel.is_cancelled() {
        return Err(Dial::Cancelled);
    }
    let mut probe = RdpProcess::new(binary, &probe_spec, parent_xid);
    let (tx, _) = mpsc::channel(8);
    let runtime = tokio::runtime::Handle::current();
    let outcome = runtime.block_on(tokio::time::timeout(
        PROBE_TIMEOUT,
        probe.run(&Zeroizing::default(), tx),
    ));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(Dial::Failed(format!("certificate probe failed: {err}"))),
        Err(_) => {
            runtime.block_on(probe.terminate());
            return Err(Dial::Failed(format!(
                "certificate probe for {host}:{port} timed out"
            )));
        }
    }
    let digest = probe.error_digest();
    let Some(seen) = parse_seen_fingerprint(&digest) else {
        let tail = digest_tail(&digest).map_or_else(String::new, |tail| format!(" ({tail})"));
        return Err(Dial::Failed(format!(
            "could not read the certificate fingerprint of {host}:{port}{tail}"
        )));
    };
    if cancel.is_cancelled() {
        return Err(Dial::Cancelled);
    }
    let accepted = (env.ask)(host, port, &seen, cancel).ok_or(Dial::Cancelled)?;
    if let Err(err) = rdp_trust_record(
        &env.db,
        &accepted.host,
        accepted.port,
        &accepted.fingerprint,
    ) {
        tracing::warn!(
            host = %accepted.host,
            port = accepted.port,
            error = %err,
            "failed to record the RDP certificate's trust"
        );
    }
    Ok(accepted.fingerprint)
}

/// Spawn the real session: the runner task owns a process lock guard only
/// across `run`, and the handle triple returns to the GTK thread.
fn spawn_real(
    binary: &str,
    spec: &RdpSpec,
    parent_xid: Option<u32>,
    password: &Zeroizing<Vec<u8>>,
    pinned: String,
) -> Dial {
    let proc: Proc = Arc::new(tokio::sync::Mutex::new(RdpProcess::new(
        binary, spec, parent_xid,
    )));
    let (tx, rx) = mpsc::channel(16);
    let (task_proc, task_password) = (proc.clone(), password.clone());
    let runner = tokio::runtime::Handle::current()
        .spawn(async move { task_proc.lock().await.run(&task_password, tx).await });
    Dial::Ready(ReadyDial {
        proc,
        runner,
        events: rx,
        pinned,
    })
}

/// The embedded widgets an attempt spawned into, if any.
struct Embed {
    area: gtk4::DrawingArea,
    overlay: gtk4::Overlay,
    status: gtk4::Widget,
    host_xid: u32,
    /// The attempt's X connection and its window in the toplevel
    /// ([`open_container`]); `None` when the display refused them.
    x11: Option<(RustConnection, u32)>,
}

impl Embed {
    /// Get ready to embed into `area`, in the toplevel `host_xid`, before
    /// the spawn.
    fn new(
        area: gtk4::DrawingArea,
        overlay: gtk4::Overlay,
        status: gtk4::Widget,
        host_xid: u32,
    ) -> Self {
        // GTK's requests making its window reach the server before ours.
        area.display().sync();
        let x11 = open_container(host_xid)
            .map_err(|err| {
                tracing::warn!(
                    error = %err,
                    "no X11 window for the RDP desktop; it will not be resized"
                );
            })
            .ok();
        Self {
            area,
            overlay,
            status,
            host_xid,
            x11,
        }
    }

    /// The window `/parent-window:` names.
    fn parent_xid(&self) -> u32 {
        self.x11
            .as_ref()
            .map_or(self.host_xid, |(_, container)| *container)
    }

    /// Keep our xfreerdp's window on the area from here on; returns the
    /// overlay and the connecting view on it.
    fn maintain(self, attempt: &Attempt) -> (gtk4::Overlay, gtk4::Widget) {
        if let Some((conn, container)) = self.x11 {
            start_maintenance(attempt, &self.area, conn, self.host_xid, container);
        }
        (self.overlay, self.status)
    }
}

/// Start (or retry) the RDP connect for `page`; `generation` is the attempt
/// generation `start_connect` just bumped.
pub(crate) fn start(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    generation: u64,
) {
    retire_slot(page);
    let our_gen = bump_rdp_gen(page);
    let Some(host) = filled(&session.host) else {
        return show_error_view(notebook, page, session, NO_HOST);
    };
    if filled(&session.username).is_none() {
        return show_error_view(notebook, page, session, NO_USERNAME);
    };
    let (_, version) = match usable_freerdp() {
        Ok(probe) => probe,
        Err(message) => return show_error_view(notebook, page, session, &message),
    };
    let attempt = Attempt::new(notebook, page, session, host, generation, our_gen);
    if separate_window(page).get() {
        // There is no area to wait for.
        set_terminal_area(
            page,
            &centered_label("Running in a separate xfreerdp window…"),
        );
        attempt.publish(page, TransportState::Connecting);
        launch_dial(&attempt, None, None);
        return;
    }
    // The FreeRDP version notice lives in the connecting overlay and
    // disappears at Connected with it.
    let warning = warn_below(version).then(|| {
        format!(
            "FreeRDP {version} — credential pipe buggy band (fixed 3.20); \
             if the password is rejected, check stdin auth"
        )
    });
    attempt.publish(page, TransportState::Connecting);

    let area = build_area();
    let overlay = gtk4::Overlay::new();
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    overlay.set_child(Some(&area));
    let status = connecting_overlay(&attempt, warning.as_deref());
    overlay.add_overlay(&status);
    set_terminal_area(page, &overlay);
    wait_for_xid(attempt, area, overlay, status);
}

/// The connecting overlay: host:port, the optional FreeRDP warning, and a
/// Cancel button. Removed at Connected; any error view replaces the whole
/// overlay.
fn connecting_overlay(attempt: &Attempt, warning: Option<&str>) -> gtk4::Widget {
    let mut text = format!("Connecting to {}:{}…", attempt.host, attempt.port);
    if let Some(warning) = warning {
        text.push('\n');
        text.push_str(warning);
    }
    let attempt = attempt.clone();
    connecting_view(&text, move || {
        let Some(page) = attempt.page() else {
            return;
        };
        attempt.cancel.cancel();
        bump_rdp_gen(&page);
        retire_slot(&page);
        attempt.disconnected(&page);
    })
}

/// Poll for the area's XID, then dial; give up after [`XID_POLLS_MAX`]
/// polls while unmapped.
fn wait_for_xid(
    attempt: Attempt,
    area: gtk4::DrawingArea,
    overlay: gtk4::Overlay,
    status: gtk4::Widget,
) {
    let weak_area = area.downgrade();
    let mut parts = Some((overlay, status));
    let mut ticks = 0;
    glib::timeout_add_local(XID_POLL, move || {
        let (Some(page), Some(area)) = (attempt.page(), weak_area.upgrade()) else {
            return glib::ControlFlow::Break;
        };
        match surface_xid(&area) {
            XidState::Ready(xid) => {
                let Some((overlay, status)) = parts.take() else {
                    return glib::ControlFlow::Break;
                };
                let embed = Embed::new(area, overlay, status, xid);
                launch_dial(&attempt, Some(embed.parent_xid()), Some(embed));
                glib::ControlFlow::Break
            }
            XidState::Wayland => {
                show_wayland_choice(&attempt, &page, None);
                glib::ControlFlow::Break
            }
            XidState::Unmapped if ticks >= XID_POLLS_MAX => {
                attempt.fail(
                    &page,
                    "The RDP container never mapped to a window.".to_string(),
                );
                glib::ControlFlow::Break
            }
            XidState::Unmapped => {
                ticks += 1;
                glib::ControlFlow::Continue
            }
        }
    });
}

/// Run the dial on the blocking pool and attach its result.
fn launch_dial(attempt: &Attempt, parent_xid: Option<u32>, embed: Option<Embed>) {
    let store = attempt.page().as_ref().and_then(page_store);
    let creds = credential_manager(attempt.session.id, &attempt.session.name, store.as_deref());
    let base = spec_from_session(&attempt.session, None);
    let (env, cancel) = (DialEnv::new(), attempt.cancel.clone());
    let task = tokio::task::spawn_blocking(move || dial(&env, base, parent_xid, &creds, &cancel));
    let attempt = attempt.clone();
    glib::MainContext::default().spawn_local(async move {
        let result = task.await;
        let Some(page) = attempt.page() else {
            // Superseded or closed: a late process must not leak its child.
            if let Ok(Dial::Ready(ready)) = result {
                dispose_process(ready.proc, ready.runner);
            }
            return;
        };
        match result {
            Ok(Dial::Ready(ready)) => attach(&attempt, &page, ready, embed),
            Ok(Dial::Cancelled) => attempt.disconnected(&page),
            Ok(Dial::Failed(error)) => attempt.fail(&page, error),
            Err(join_err) => attempt.fail(&page, format!("connect task failed: {join_err}")),
        }
    });
}

/// Show the framebuffer's host area, start X11 maintenance, and pump the
/// runner's events into the page.
fn attach(attempt: &Attempt, page: &gtk4::Widget, ready: ReadyDial, embed: Option<Embed>) {
    let ReadyDial {
        proc,
        runner,
        mut events,
        pinned,
    } = ready;
    set_data(
        page,
        ENGINE_KEY,
        Rc::new(EngineSlot::with_runner(proc.clone(), runner)),
    );
    let overlay = match embed {
        Some(embed) => {
            // As `focus_after_connect` does for terminals.
            let requested = state(page).focus_on_connect.replace(false);
            if requested && current_page(&attempt.notebook).as_ref() == Some(page) {
                embed.area.grab_focus();
            }
            Some(embed.maintain(attempt))
        }
        None => {
            // A top-level window has no host area: say where the desktop went.
            set_terminal_area(
                page,
                &centered_label("Running in a separate xfreerdp window…"),
            );
            None
        }
    };
    let attempt = attempt.clone();
    glib::MainContext::default().spawn_local(async move {
        let mut connected = false;
        while let Some(event) = events.recv().await {
            let Some(page) = attempt.page() else {
                return;
            };
            match event {
                RdpProcessEvent::Connected => {
                    connected = true;
                    match &overlay {
                        Some((overlay, status)) => overlay.remove_overlay(status),
                        None => set_terminal_area(
                            &page,
                            &centered_label(
                                "Connected — the desktop is in the separate xfreerdp window.",
                            ),
                        ),
                    }
                    attempt.publish(&page, TransportState::Connected);
                }
                RdpProcessEvent::Ended { code, signal } => {
                    let digest = proc.lock().await.error_digest();
                    // A pre-connect failure may be a certificate change:
                    // xfreerdp enforces the pin and prints the seen
                    // fingerprint on stderr.
                    let seen = (!connected)
                        .then(|| parse_seen_fingerprint(&digest))
                        .flatten();
                    if let Some(CertDecision::ChangedCert { stored, seen }) =
                        seen.map(|seen| decide(Some(pinned.as_str()), Some(seen.as_str())))
                    {
                        changed_cert(&attempt, &stored, &seen);
                    } else {
                        attempt.fail(&page, ended_message(code, signal, &digest));
                    }
                    return;
                }
            }
        }
    });
}

/// The pinned connect met a different certificate: warn, and only an
/// explicit update records it and retries.
fn changed_cert(attempt: &Attempt, stored: &str, seen: &str) {
    if !attempt.live() {
        return;
    }
    let choice = changed_cert_decision(&attempt.host, attempt.port, stored, seen);
    // The modal ran a nested main loop: the tab may be closed or retried.
    let Some(page) = attempt.page() else {
        return;
    };
    match choice {
        ChangeChoice::UpdateAndRetry => {
            let db = default_db_path();
            if let Err(err) = rdp_trust_record(&db, &attempt.host, attempt.port, seen) {
                tracing::warn!(
                    host = %attempt.host,
                    port = attempt.port,
                    error = %err,
                    "failed to record the RDP certificate's trust"
                );
            }
            start(&attempt.notebook, &page, &attempt.session, attempt.tab_gen);
        }
        ChangeChoice::KeepRefusing => attempt.fail(
            &page,
            "server certificate changed; connection refused".to_string(),
        ),
    }
}

/// The plain-ended message: exit code/signal plus the stderr tail.
fn ended_message(code: Option<i32>, signal: Option<i32>, digest: &[String]) -> String {
    let ending = match (code, signal) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "an unknown cause".to_string(),
    };
    match digest_tail(digest) {
        Some(tail) => format!("The RDP session ended ({ending}): {tail}"),
        None => format!("The RDP session ended ({ending})."),
    }
}

/// The last three stderr lines, newest first, for an error message (they
/// never carry the password — it only travels on stdin); `None` when
/// xfreerdp printed nothing.
fn digest_tail(digest: &[String]) -> Option<String> {
    let tail: Vec<&str> = digest.iter().rev().take(3).map(String::as_str).collect();
    (!tail.is_empty()).then(|| tail.join(" | "))
}

/// Start child discovery, visibility, configure, and focus maintenance for
/// our tracked window. Every callback stops itself once the attempt is
/// superseded or its page is gone.
fn start_maintenance(
    attempt: &Attempt,
    area: &gtk4::DrawingArea,
    conn: RustConnection,
    host: u32,
    container: u32,
) {
    if let Err(err) = watch_clicks(&conn, host) {
        tracing::warn!(error = %err, "clicks on the RDP desktop will not focus it");
    }
    let maintainer = Rc::new(Maintainer {
        gtk_focus: gtk_focus_window(&conn, host),
        conn,
        host,
        container,
        child: Cell::new(0),
        shown: Cell::new(true),
        pointer_inside: Cell::new(false),
    });

    // Follow the area: hide with it, show with it, fit it on resize. A 250 ms
    // poll looks for xfreerdp's window, however late it opens, and catches
    // what the signals miss.
    {
        let maintainer = maintainer.clone();
        area.connect_map(move |area| maintainer.sync(area, true));
    }
    {
        let maintainer = maintainer.clone();
        area.connect_unmap(move |area| maintainer.sync(area, false));
    }
    {
        let maintainer = maintainer.clone();
        area.connect_resize(move |area, _, _| maintainer.sync(area, area.is_mapped()));
    }
    {
        let (attempt, maintainer, weak_area) =
            (attempt.clone(), maintainer.clone(), area.downgrade());
        glib::timeout_add_local(CONFIGURE_POLL, move || {
            let (true, Some(area)) = (attempt.live(), weak_area.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            maintainer.discover();
            maintainer.sync(&area, area.is_mapped());
            glib::ControlFlow::Continue
        });
    }

    // Focus: clicks at once, everything else (window activation, a GTK
    // widget taking focus) on the poll. On teardown both stop and focus is
    // left alone.
    let clicks = glib::MainContext::default()
        .spawn_local(follow_clicks(maintainer.clone(), area.downgrade()));
    let (attempt, weak_area) = (attempt.clone(), area.downgrade());
    glib::timeout_add_local(FOCUS_POLL, move || {
        let (true, Some(area)) = (attempt.live(), weak_area.upgrade()) else {
            clicks.abort();
            return glib::ControlFlow::Break;
        };
        // Also picks up a click another request on the connection read.
        let _ = maintainer.take_clicks(&area);
        maintainer.sync_focus(&area);
        glib::ControlFlow::Continue
    });
}

/// Act on clicks as the X connection delivers them, until it fails.
async fn follow_clicks(maintainer: Rc<Maintainer>, area: glib::WeakRef<gtk4::DrawingArea>) {
    let socket = XSocket(maintainer.clone());
    // SAFETY: XSocket holds the maintainer, whose connection owns the open
    // socket and is never replaced, so it always reports that same fd.
    let Ok(socket) = (unsafe { AsyncFd::register_with_interest(socket, Interest::READABLE) })
    else {
        return;
    };
    while let Ok(mut ready) = socket.readable().await {
        ready.clear_ready();
        let Some(area) = area.upgrade() else {
            return;
        };
        if maintainer.take_clicks(&area).is_err() {
            return;
        }
    }
}

/// The maintainer's X socket.
struct XSocket(Rc<Maintainer>);

impl AsRawFd for XSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.conn.stream().as_raw_fd()
    }
}

/// The x11rb side of one embedded attempt: the host window, GTK's focus
/// window in it, our container, the child tracked in it, whether we last left
/// the two mapped, and whether the pointer is on the child.
struct Maintainer {
    conn: RustConnection,
    host: u32,
    container: u32,
    gtk_focus: u32,
    child: Cell<u32>,
    shown: Cell<bool>,
    pointer_inside: Cell<bool>,
}

impl Maintainer {
    /// Track the window xfreerdp has mapped in the container, when it opens
    /// one and when it replaces it. One not mapped yet is left alone: hiding
    /// the container first, for a hidden tab, would keep xfreerdp from seeing
    /// its window become viewable, which it waits for.
    fn discover(&self) {
        let windows = child_windows(&self.conn, self.container);
        let child = self.child.get();
        if windows.contains(&child) {
            return;
        }
        if child != 0 {
            self.forget();
        }
        let newest = windows.iter().rfind(|&&w| window_mapped(&self.conn, w));
        if let Some(&window) = newest {
            self.track(window);
        }
    }

    /// Let go of a window that is gone: take the keyboard back from around it
    /// and put the container out of the way again, mapped for the next one.
    fn forget(&self) {
        self.settle_focus(false);
        configure_child(&self.conn, self.container, -1, -1, 1, 1);
        set_child_mapped(&self.conn, self.container, true);
        self.child.set(0);
        self.shown.set(true);
        self.pointer_inside.set(false);
    }

    /// Track `child`, a window xfreerdp has mapped.
    fn track(&self, child: u32) {
        self.child.set(child);
        let inside = watch_pointer(&self.conn, self.container, child);
        self.pointer_inside.set(inside.unwrap_or_else(|err| {
            tracing::warn!(error = %err, "clicks on the RDP desktop will not focus it");
            false
        }));
    }

    /// Mirror the area onto our windows: the container on the area with the
    /// child filling it while `visible`, both unmapped while it is not.
    fn sync(&self, area: &gtk4::DrawingArea, visible: bool) {
        let child = self.child.get();
        if child == 0 {
            return;
        }
        if visible {
            let origin = area_origin(area).unwrap_or((0, 0));
            let size = (area.width(), area.height());
            let (x, y, width, height) = device_rect(origin, size, area.scale_factor());
            configure_child(&self.conn, self.container, x, y, width, height);
            configure_child(&self.conn, child, 0, 0, width, height);
        }
        if visible != self.shown.get() {
            if !visible {
                // Before X drops the focus along with what holds it.
                self.settle_focus(false);
            }
            set_child_mapped(&self.conn, self.container, visible);
            set_child_mapped(&self.conn, child, visible);
            self.shown.set(visible);
        }
    }

    /// Give the keyboard to the desktop or back to GTK. Only while the
    /// desktop is on screen: a hidden RDP tab must never take the keys
    /// typed into another tab.
    fn sync_focus(&self, area: &gtk4::DrawingArea) {
        if self.child.get() == 0 || !area.is_mapped() {
            return;
        }
        let remote = desktop_has_focus(area);
        if remote && !area.is_focus() {
            // Off the tab bar: while GTK's focus is there, clicking another
            // tab does not focus that tab's content.
            area.grab_focus();
        }
        self.settle_focus(remote);
    }

    fn settle_focus(&self, remote: bool) {
        let child = self.child.get();
        settle_focus(
            &self.conn,
            self.host,
            self.gtk_focus,
            self.container,
            child,
            remote,
        );
    }

    /// A click on the desktop focuses it, as a click on any widget would.
    fn take_clicks(&self, area: &gtk4::DrawingArea) -> Result<(), x11rb::errors::ConnectionError> {
        if child_clicked(&self.conn, self.child.get(), &self.pointer_inside)? && area.is_mapped() {
            area.grab_focus();
            self.sync_focus(area);
        }
        Ok(())
    }
}

/// Whether GTK's focus leaves the keyboard to the desktop: it is on the
/// area, nowhere, or on a container around it — GTK parks it on the tab bar
/// after a tab switch, where typing would go nowhere.
fn desktop_has_focus(area: &gtk4::DrawingArea) -> bool {
    match area.root().and_then(|root| root.focus()) {
        None => true,
        Some(focus) => focus == *area || area.is_ancestor(&focus),
    }
}

/// The doc-08 choice for Wayland-native GDK: relaunch under X11 or open
/// xfreerdp un-embedded. Never a silent second window. `failed` says why a
/// relaunch did not happen.
fn show_wayland_choice(attempt: &Attempt, page: &gtk4::Widget, failed: Option<&str>) {
    let relaunch = gtk4::Button::with_label("Relaunch under GDK_BACKEND=x11");
    relaunch.add_css_class("suggested-action");
    let for_relaunch = attempt.clone();
    relaunch.connect_clicked(move |button| {
        // No other choice while the new instance starts.
        if let Some(choices) = button.parent() {
            choices.set_sensitive(false);
        }
        relaunch_under_x11(&for_relaunch, std::env::current_exe());
    });
    let separate = gtk4::Button::with_label("Open window instead");
    let attempt = attempt.clone();
    separate.connect_clicked(move |_| {
        let Some(page) = attempt.page() else {
            return;
        };
        // A new connect, so that it goes by the session as saved now. The
        // mark is for that one alone, whether or not it gets to `start`.
        let window = separate_window(&page);
        window.set(true);
        start_connect(&attempt.notebook, &page, &attempt.session);
        window.set(false);
    });
    let mut detail = "This display is Wayland-native, and xfreerdp can only embed into an \
                      X11 window. Relaunch Wayterm under XWayland, or open this session \
                      in a separate xfreerdp window."
        .to_string();
    if let Some(reason) = failed {
        detail = format!("{detail}\n\nThe relaunch failed and Wayterm is still running: {reason}.");
    }
    let view = notice_view("RDP embedding needs X11", &detail, &[relaunch, separate]);
    set_terminal_area(page, &view);
}

/// Hand over to a new instance under X11, started from `program`. Until that
/// one is ready, and if it cannot be started, Wayterm keeps running; then the
/// page says why.
fn relaunch_under_x11(attempt: &Attempt, program: io::Result<PathBuf>) {
    let args = std::env::args_os().skip(1).collect();
    let attempt = attempt.clone();
    glib::MainContext::default().spawn_local(async move {
        if let Err(reason) = relaunch(program, args, quit_application).await {
            tracing::warn!(%reason, "relaunch under X11 failed");
            if let Some(page) = attempt.page() {
                show_wayland_choice(&attempt, &page, Some(&reason));
            }
        }
    });
}

/// Start `program` as this instance's successor and, once it is ready,
/// `quit`. An error says why there is nothing to quit for.
async fn relaunch(
    program: io::Result<PathBuf>,
    args: Vec<OsString>,
    quit: impl FnOnce(),
) -> Result<(), String> {
    let program = program.map_err(|err| format!("the running program cannot be found: {err}"))?;
    let handover =
        tokio::task::spawn_blocking(move || start_successor(&program, &args, READY_WITHIN))
            .await
            .map_err(|err| format!("the relaunch task failed: {err}"))??;
    // Stays open until this process is gone, which the new one waits for.
    std::mem::forget(handover);
    quit();
    Ok(())
}

fn quit_application() {
    if let Some(app) =
        gtk4::gio::Application::default().and_then(|app| app.downcast::<gtk4::Application>().ok())
    {
        app.quit();
    }
}

#[cfg(test)]
mod tests;

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use super::*;

    pub(in crate::ui) fn the_certificate_dialogs_open_with_no_text_selected() {
        use crate::ui::dialogs::hostkey::gtk_tests::opens_unselected;
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let (old, new) = ("a".repeat(64), "b".repeat(64));
        let unknown = opens_unselected("Accept", || unknown_cert_decision("desk", 3389, &new));
        assert_eq!(unknown, None);
        let changed = opens_unselected("Disconnect", || {
            changed_cert_decision("desk", 3389, &old, &new)
        });
        assert_eq!(changed, ChangeChoice::KeepRefusing);
    }

    pub(in crate::ui) fn rdp_embed_builds_and_tracks() {
        // GLib criticals abort instead of scrolling by.
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();

        // The embed area installs no controllers at all: the desktop keeps
        // its keys, and in particular there is no shortcut controller of
        // its own (doc 08 §Tabs).
        let area = build_area();
        assert!(area.is_focusable());
        let controllers = area.observe_controllers();
        assert_eq!(controllers.n_items(), 0, "no controllers, no shortcuts");

        // Unmapped: no XID yet, cleanly Unmapped (not Wayland).
        assert_eq!(surface_xid(&area), XidState::Unmapped);

        // Real X round-trip: present in a window and wait for the map.
        let (window, host) = present(&area, &area);

        // GTK keeps children of its own in the toplevel, so xfreerdp gets a
        // window of its own there: empty until something opens in it, and
        // gone with its connection.
        let (conn, _) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let (own, container) = open_container(host).expect("a container");
        assert!(child_windows(&conn, host).contains(&container));
        assert!(child_windows(&own, container).is_empty());
        drop(own);
        assert!(run_until(Duration::from_secs(1), || !child_windows(
            &conn, host
        )
        .contains(&container)));
        configure_child(&conn, 0, 0, 0, 800, 600);
        // GTK names its focus window; a fallback here would bring back an
        // RDP tab without a keyboard.
        let gtk_focus = gtk_focus_window(&conn, host);
        assert!(
            child_windows(&conn, host).contains(&gtk_focus),
            "GTK's own focus window"
        );
        window.close();
    }

    /// Present `content`, holding `area`, in a window and wait for the map;
    /// returns the window and the host XID.
    fn present(content: &impl IsA<gtk4::Widget>, area: &gtk4::DrawingArea) -> (gtk4::Window, u32) {
        present_in(gtk4::Window::new(), content, area)
    }

    fn present_in(
        window: gtk4::Window,
        content: &impl IsA<gtk4::Widget>,
        area: &gtk4::DrawingArea,
    ) -> (gtk4::Window, u32) {
        window.set_child(Some(content));
        window.present();
        for _ in 0..200 {
            pump();
            if let XidState::Ready(xid) = surface_xid(area) {
                return (window, xid);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("DrawingArea maps to a real X window under xvfb");
    }

    fn pump() {
        while glib::MainContext::default().iteration(false) {}
    }

    /// A tab of its own in `notebook`, with an attempt as `start` makes it.
    fn open_tab(notebook: &gtk4::Notebook) -> (gtk4::DrawingArea, Attempt) {
        let area = build_area();
        area.set_size_request(320, 200);
        let page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        page.append(&area);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        let page: gtk4::Widget = page.upcast();
        let session = Rc::new(SessionConfig::default());
        let (tab_gen, our_gen) = (current_gen(&page), bump_rdp_gen(&page));
        let host = "rdp.example.lan";
        let attempt = Attempt::new(notebook, &page, &session, host, tab_gen, our_gen);
        (area, attempt)
    }

    /// A stand-in for the window an xfreerdp opens in its `/parent-window:`:
    /// made and mapped by an X client that is not Wayterm's.
    fn xfreerdp_window(conn: &RustConnection, parent: u32) -> u32 {
        use x11rb::protocol::xproto::ConnectionExt;
        let window = unmapped_window(conn, parent);
        conn.map_window(window).unwrap().check().unwrap();
        window
    }

    /// [`xfreerdp_window`] before xfreerdp has mapped it.
    fn unmapped_window(conn: &RustConnection, parent: u32) -> u32 {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, WindowClass};
        let window = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            parent,
            0,
            0,
            10,
            10,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        window
    }

    /// Whether `window` is `width` by `height`.
    fn sized(conn: &RustConnection, window: u32, width: i32, height: i32) -> bool {
        use x11rb::protocol::xproto::ConnectionExt;
        let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
        (i32::from(geometry.width), i32::from(geometry.height)) == (width, height)
    }

    /// Whether `window` and everything around it is mapped.
    fn viewable(conn: &RustConnection, window: u32) -> bool {
        use x11rb::protocol::xproto::{ConnectionExt, MapState};
        let attributes = conn.get_window_attributes(window).unwrap().reply().unwrap();
        attributes.map_state == MapState::VIEWABLE
    }

    /// Run the main loop until `done`, for at most `limit`; whether it was.
    fn run_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let end = std::time::Instant::now() + limit;
        loop {
            pump();
            if done() {
                return true;
            }
            if std::time::Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(in crate::ui) fn rdp_tabs_track_only_their_own_windows() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        // Following clicks waits on the X socket, on the app's runtime.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _runtime = runtime.enter();
        let notebook = gtk4::Notebook::new();
        let tabs = [open_tab(&notebook), open_tab(&notebook)];
        let (window, host) = present(&notebook, &tabs[0].0);
        let (conn, _) = x11rb::connect(None).expect("x11rb connect under xvfb");

        // Both get ready before either xfreerdp has a window, as two tabs
        // restored together do.
        let embeds = tabs.each_ref().map(|(area, _)| {
            let status = gtk4::Label::new(None).upcast();
            Embed::new(area.clone(), gtk4::Overlay::new(), status, host)
        });
        let desktops = embeds
            .each_ref()
            .map(|embed| xfreerdp_window(&conn, embed.parent_xid()));
        for (embed, (_, attempt)) in embeds.into_iter().zip(&tabs) {
            embed.maintain(attempt);
        }

        for (shown, hidden) in [(0, 1), (1, 0), (0, 1)] {
            notebook.set_current_page(Some(shown as u32));
            let area = &tabs[shown].0;
            let own_desktop_only = run_until(Duration::from_secs(3), || {
                sized(&conn, desktops[shown], area.width(), area.height())
                    && viewable(&conn, desktops[shown])
                    && !viewable(&conn, desktops[hidden])
            });
            assert!(
                own_desktop_only,
                "tab {shown}: its own desktop fitted {}, shown {}; the other tab's shown {}",
                sized(&conn, desktops[shown], area.width(), area.height()),
                viewable(&conn, desktops[shown]),
                viewable(&conn, desktops[hidden]),
            );
        }
        window.close();
    }

    pub(in crate::ui) fn rdp_finds_the_desktop_whenever_it_opens() {
        use x11rb::protocol::xproto::ConnectionExt;
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        // Following clicks waits on the X socket, on the app's runtime.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _runtime = runtime.enter();
        let notebook = gtk4::Notebook::new();
        let (area, attempt) = open_tab(&notebook);
        let (window, host) = present(&notebook, &area);
        let (conn, _) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let status = gtk4::Label::new(None).upcast();
        let embed = Embed::new(area.clone(), gtk4::Overlay::new(), status, host);
        let parent = embed.parent_xid();
        embed.maintain(&attempt);
        let fitted = |desktop| {
            run_until(Duration::from_secs(1), || {
                sized(&conn, desktop, area.width(), area.height()) && viewable(&conn, desktop)
            })
        };

        // A slow login: the window comes long after the spawn.
        run_until(Duration::from_millis(3500), || false);
        let desktop = xfreerdp_window(&conn, parent);
        assert!(fitted(desktop), "a window opened late is left as it was");

        // Another takes its place.
        conn.destroy_window(desktop).unwrap().check().unwrap();
        let next = xfreerdp_window(&conn, parent);
        assert!(fitted(next), "the window replacing it is left as it was");

        // In a hidden tab it is left to map itself before it is hidden.
        notebook.append_page(&gtk4::Label::new(None), None::<&gtk4::Widget>);
        notebook.set_current_page(Some(1));
        conn.destroy_window(next).unwrap().check().unwrap();
        run_until(Duration::from_millis(600), || false);
        let last = unmapped_window(&conn, parent);
        run_until(Duration::from_millis(600), || false);
        conn.map_window(last).unwrap().check().unwrap();
        assert!(viewable(&conn, last), "hidden before it was mapped");
        assert!(
            run_until(Duration::from_secs(1), || !viewable(&conn, last)),
            "left showing over another tab"
        );
        notebook.set_current_page(Some(0));
        assert!(fitted(last), "not there when its tab is shown again");
        window.close();
    }

    /// The bounding box of the red pixels of `window`, in device pixels.
    fn painted_red(conn: &RustConnection, window: u32) -> Option<(i32, i32, i32, i32)> {
        use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
        let size = conn.get_geometry(window).unwrap().reply().unwrap();
        let (width, height) = (size.width, size.height);
        let format = ImageFormat::Z_PIXMAP;
        // Refused until the window is mapped.
        let image = conn
            .get_image(format, window, 0, 0, width, height, !0)
            .unwrap()
            .reply()
            .ok()?;
        // Four bytes to a pixel: blue, green, red and one unused.
        let red: Vec<(i32, i32)> = image
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, bgra)| bgra[..3] == [0, 0, 255])
            .map(|(i, _)| {
                let i = i32::try_from(i).unwrap();
                (i % i32::from(width), i / i32::from(width))
            })
            .collect();
        let left = red.iter().map(|p| p.0).min()?;
        let top = red.iter().map(|p| p.1).min()?;
        let right = red.iter().map(|p| p.0).max()?;
        let bottom = red.iter().map(|p| p.1).max()?;
        Some((left, top, right - left + 1, bottom - top + 1))
    }

    /// Where `window` is in `host`, and its size, in device pixels.
    fn placed(conn: &RustConnection, window: u32, host: u32) -> (i32, i32, i32, i32) {
        use x11rb::protocol::xproto::ConnectionExt;
        let at = conn.translate_coordinates(window, host, 0, 0).unwrap();
        let at = at.reply().unwrap();
        let size = conn.get_geometry(window).unwrap().reply().unwrap();
        (
            at.dst_x.into(),
            at.dst_y.into(),
            size.width.into(),
            size.height.into(),
        )
    }

    /// Scale every window of the display, as a 200% desktop does. GTK resizes
    /// those that earlier tests closed too, hence the trap.
    fn set_display_scale(scale: i32) {
        let display = gtk4::gdk::Display::default()
            .and_downcast::<gdk4_x11::X11Display>()
            .expect("an X11 display");
        display.error_trap_push();
        display.set_surface_scale(scale);
        display.error_trap_pop_ignored();
    }

    pub(in crate::ui) fn rdp_desktop_covers_the_area_on_a_scaled_display() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        // Following clicks waits on the X socket, on the app's runtime.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _runtime = runtime.enter();
        set_display_scale(2);
        let notebook = gtk4::Notebook::new();
        let (area, attempt) = open_tab(&notebook);
        area.set_draw_func(|_, cr, _, _| {
            cr.set_source_rgb(1.0, 0.0, 0.0);
            cr.paint().expect("paint");
        });
        // A header bar of its own puts a border around the window's widgets,
        // which X counts from outside and GTK from inside.
        let window = gtk4::Window::new();
        window.set_titlebar(Some(&gtk4::HeaderBar::new()));
        let (window, host) = present_in(window, &notebook, &area);
        let (conn, _) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let mut painted = None;
        assert!(run_until(Duration::from_secs(3), || {
            painted = painted_red(&conn, host);
            painted.is_some()
        }));
        let painted = painted.expect("the area, painted");

        let status = gtk4::Label::new(None).upcast();
        let embed = Embed::new(area.clone(), gtk4::Overlay::new(), status, host);
        let desktop = xfreerdp_window(&conn, embed.parent_xid());
        embed.maintain(&attempt);
        assert!(
            run_until(Duration::from_secs(3), || placed(&conn, desktop, host)
                == painted),
            "the desktop is at {:?}, the area at {painted:?}",
            placed(&conn, desktop, host),
        );
        window.close();
        set_display_scale(1);
    }

    pub(in crate::ui) fn closing_or_cancelling_an_rdp_tab_cancels_its_attempt() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let notebook = gtk4::Notebook::new();
        let (_, attempt) = open_tab(&notebook);
        let view = connecting_overlay(&attempt, None);
        let cancel = view.last_child().and_downcast::<gtk4::Button>();
        assert!(!attempt.cancel.is_cancelled());
        cancel.expect("a Cancel button").emit_clicked();
        assert!(attempt.cancel.is_cancelled(), "Cancel left the dial going");

        // As closing the tab and reconnecting it do.
        let (_, attempt) = open_tab(&notebook);
        crate::ui::tabs::bump_gen(&attempt.page().expect("live"));
        assert!(attempt.cancel.is_cancelled(), "the tab left the dial going");
    }

    pub(in crate::ui) fn a_failed_relaunch_says_why_and_keeps_the_choice() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _runtime = runtime.enter();
        let notebook = gtk4::Notebook::new();
        let (_, attempt) = open_tab(&notebook);
        let page = attempt.page().expect("live");
        show_wayland_choice(&attempt, &page, None);
        // What the notice on the page reads, and its row of buttons.
        let notice = || {
            let title = page.first_child()?.first_child()?;
            let text = title.next_sibling().and_downcast::<gtk4::Label>()?;
            Some((text.text().to_string(), text.next_sibling()?))
        };

        relaunch_under_x11(&attempt, Ok("/nonexistent/wayterm".into()));
        let why = "/nonexistent/wayterm could not be started";
        let told = run_until(Duration::from_secs(5), || {
            notice().is_some_and(|(text, _)| text.contains(why))
        });
        assert!(told, "{:?}", notice().map(|(text, _)| text));
        let (_, choices) = notice().expect("the notice");
        assert!(choices.is_sensitive());
        assert!(choices.first_child() != choices.last_child(), "one choice");
        open_window_instead_is_a_new_connect();
    }

    /// The other choice is a new connect: it goes by the session as saved by
    /// then, straight to a window of its own, and the connect after it is an
    /// ordinary one again. Run by the check above: `ui::gtk_tests` names the
    /// checks it runs.
    fn open_window_instead_is_a_new_connect() {
        use crate::store::SessionStore;
        use crate::store::model::SessionType;
        use crate::ui::tabs::{SessionTab, bump_gen};

        if let Err(reason) = usable_freerdp() {
            eprintln!("skipping the separate-window check: {reason}");
            return;
        }
        // The one blocking thread is kept busy, so each dial waits until its
        // attempt is cancelled, then ends with nothing asked or started.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let _runtime = runtime.enter();
        let (release, held) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || held.recv());

        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        let mut row = SessionConfig {
            name: "desk".into(),
            session_type: SessionType::RDP,
            host: Some("old.example.invalid".into()),
            username: Some("ada".into()),
            ..Default::default()
        };
        row.id = store.insert_session(&row).expect("insert");
        let notebook = gtk4::Notebook::new();
        let (_, mut attempt) = open_tab(&notebook);
        attempt.session = Rc::new(row.clone());
        attempt.host = "old.example.invalid".into();
        let page = attempt.page().expect("live");
        assert!(state(&page).store.set(store.clone()).is_ok());
        show_wayland_choice(&attempt, &page, None);
        row.host = Some("new.example.invalid".into());
        store.update_session(&row).expect("save");

        let choices = page.first_child().and_then(|view| view.last_child());
        let window = choices.and_then(|choices| choices.last_child());
        let window = window.and_downcast::<gtk4::Button>();
        window.expect("the choice of a window").emit_clicked();
        let went_by = SessionTab::page_status(&page).expect("a tab").host;
        let shown = page.first_child().and_downcast::<gtk4::Label>();
        let shown = shown.map(|label| label.text().to_string());
        // As Retry does.
        start_connect(&notebook, &page, &attempt.session);
        let next = page.first_child();
        bump_gen(&page);
        drop(release);

        assert_eq!(went_by, "new.example.invalid", "the row as it was");
        assert_eq!(
            shown.as_deref(),
            Some("Running in a separate xfreerdp window…")
        );
        assert!(
            next.is_some_and(|next| next.is::<gtk4::Overlay>()),
            "the next connect took a window of its own too"
        );
    }

    pub(in crate::ui) fn rdp_child_follows_the_area_and_dies_with_the_page() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt, CreateWindowAux, InputFocus,
            MOTION_NOTIFY_EVENT, MapState, WindowClass,
        };
        use x11rb::protocol::xtest::ConnectionExt as _;

        let area = build_area();
        area.set_size_request(320, 200);
        let entry = gtk4::Entry::new();
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        content.append(&entry);
        content.append(&area);
        let (window, host) = present(&content, &area);

        // A stand-in for xfreerdp's window: a plain window in the container.
        let (conn, container) = open_container(host).expect("a container");
        let (xfreerdp, screen) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let root = xfreerdp.setup().roots[screen].root;
        let child = xfreerdp_window(&xfreerdp, container);
        watch_clicks(&conn, host).expect("XInput 2 raw events");
        let maintainer = Maintainer {
            gtk_focus: gtk_focus_window(&conn, host),
            conn,
            host,
            container,
            child: Cell::new(0),
            shown: Cell::new(true),
            pointer_inside: Cell::new(false),
        };
        maintainer.track(child);
        let state = |m: &Maintainer| {
            m.conn
                .get_window_attributes(child)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
        };
        let focus = |m: &Maintainer| m.conn.get_input_focus().unwrap().reply().unwrap().focus;

        // Shown: fitted to the area.
        maintainer.sync(&area, area.is_mapped());
        let geometry = maintainer
            .conn
            .get_geometry(child)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            (i32::from(geometry.width), i32::from(geometry.height)),
            (area.width(), area.height())
        );
        assert_eq!(state(&maintainer), MapState::VIEWABLE);

        // Hidden (another tab selected): the keyboard stays where it is —
        // checked while the child is still viewable, since X itself
        // refuses focus to an unmapped window — and the child unmaps.
        area.set_visible(false);
        pump();
        assert!(!area.is_mapped());
        maintainer
            .conn
            .set_input_focus(InputFocus::PARENT, host, x11rb::CURRENT_TIME)
            .unwrap();
        assert_eq!(state(&maintainer), MapState::VIEWABLE);
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), host, "a hidden tab takes no keys");
        maintainer.sync(&area, area.is_mapped());
        assert_eq!(state(&maintainer), MapState::UNMAPPED);

        // Shown again: mapped, and the keyboard follows the desktop.
        area.set_visible(true);
        pump();
        maintainer.sync(&area, area.is_mapped());
        assert_eq!(state(&maintainer), MapState::VIEWABLE);
        area.grab_focus();
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), child);

        // A GTK widget taking focus takes the keyboard back. X focus lands
        // on GTK's own window, where a window manager's activation also
        // leaves it, and from there the desktop gets it again.
        entry.grab_focus();
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), maintainer.gtk_focus);
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), maintainer.gtk_focus, "typing in GTK");
        area.grab_focus();
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), child);

        // Focus on nothing, or on a container of the desktop, is the
        // desktop's: GTK leaves it there after a tab switch.
        gtk4::prelude::GtkWindowExt::set_focus(&window, None::<&gtk4::Widget>);
        maintainer.sync_focus(&area);
        assert!(area.is_focus());
        content.set_focusable(true);
        content.grab_focus();
        assert!(content.is_focus());
        maintainer.sync_focus(&area);
        assert!(area.is_focus());

        // Focus in another window is left alone.
        let other = maintainer.conn.generate_id().unwrap();
        maintainer
            .conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                other,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
        maintainer.conn.map_window(other).unwrap();
        maintainer
            .conn
            .set_input_focus(InputFocus::PARENT, other, x11rb::CURRENT_TIME)
            .unwrap();
        maintainer.sync_focus(&area);
        assert_eq!(focus(&maintainer), other);
        maintainer.conn.destroy_window(other).unwrap();

        // Clicks: the desktop's own focus it, though GTK never sees them;
        // the wheel does not, nor does a click elsewhere in the window.
        maintainer
            .conn
            .set_input_focus(InputFocus::PARENT, maintainer.gtk_focus, 0u32)
            .unwrap();
        let fake = |kind, detail, x, y| {
            let conn = &maintainer.conn;
            conn.xtest_fake_input(kind, detail, 0, root, x, y, 0)
                .unwrap()
                .check()
                .unwrap();
        };
        let point = |window: u32, x: i16, y: i16| {
            let conn = &maintainer.conn;
            let at = conn.translate_coordinates(window, root, x, y).unwrap();
            let at = at.reply().unwrap();
            fake(MOTION_NOTIFY_EVENT, 0, at.dst_x, at.dst_y);
        };
        let press = |button: u8, window: u32, x: i16, y: i16| {
            point(window, x, y);
            fake(BUTTON_PRESS_EVENT, button, 0, 0);
            fake(BUTTON_RELEASE_EVENT, button, 0, 0);
        };
        let take_clicks = || maintainer.take_clicks(&area).unwrap();
        entry.grab_focus();
        press(1, host, 5, 5);
        take_clicks();
        press(4, child, 10, 10);
        take_clicks();
        assert!(!desktop_has_focus(&area), "no click on the desktop");
        assert_eq!(focus(&maintainer), maintainer.gtk_focus);
        press(1, child, 10, 10);
        take_clicks();
        assert!(area.is_focus(), "a click on the desktop");
        assert_eq!(focus(&maintainer), child);

        // A click counts where it landed, not where the pointer has gone
        // by the time it is handled.
        entry.grab_focus();
        maintainer.sync_focus(&area);
        press(1, host, 5, 5);
        point(child, 10, 10);
        take_clicks();
        assert!(!desktop_has_focus(&area), "the click was on the entry");
        assert_eq!(focus(&maintainer), maintainer.gtk_focus);
        press(1, child, 10, 10);
        point(host, 5, 5);
        take_clicks();
        assert!(area.is_focus());
        assert_eq!(focus(&maintainer), child);

        // xfreerdp ending takes its window along, and X leaves the focus on
        // the window around it: hiding that must not strand the keyboard.
        xfreerdp.destroy_window(child).unwrap().check().unwrap();
        area.set_visible(false);
        pump();
        maintainer.sync(&area, area.is_mapped());
        assert_eq!(focus(&maintainer), maintainer.gtk_focus);
        window.close();

        // An attempt holds its page weakly: once the tab is closed, every
        // timer and task of the attempt stops (and the page's EngineSlot,
        // finalized with it, terminates xfreerdp).
        let notebook = gtk4::Notebook::new();
        let page: gtk4::Widget = gtk4::Paned::new(gtk4::Orientation::Horizontal).upcast();
        notebook.append_page(&page, None::<&gtk4::Widget>);
        let session = Rc::new(SessionConfig::default());
        let (tab_gen, our_gen) = (current_gen(&page), bump_rdp_gen(&page));
        let host = "rdp.example.lan";
        let attempt = Attempt::new(&notebook, &page, &session, host, tab_gen, our_gen);
        assert!(attempt.live());
        bump_rdp_gen(&page);
        assert!(!attempt.live(), "a retry supersedes the attempt");
        let attempt = Attempt {
            our_gen: rdp_gen_value(&page),
            ..attempt
        };
        assert!(attempt.live());
        notebook.remove_page(Some(0));
        drop(page);
        assert!(!attempt.live(), "a closed tab ends the attempt");
    }
}
