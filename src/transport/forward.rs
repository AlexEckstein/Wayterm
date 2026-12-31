//! Local port-forward engine (doc 04 §Port forwarding).
//!
//! The engine is owned by the caller (the SSH tab's connect flow), not by
//! the connection: one [`ForwardEngine`] per live [`SshConnection`],
//! [`start`](ForwardEngine::start)ed with the session's rules; every
//! (re)connect [`stop`](ForwardEngine::stop)s the old engine and starts a
//! fresh one on the new connection `Arc`. Listeners never migrate across
//! connections.
//!
//! Per enabled [`ForwardKind::Local`](crate::store::model::ForwardKind)
//! rule the engine binds one `TcpListener` per address the bind address
//! resolves to; each accepted connection opens one direct-tcpip channel to
//! the rule's remote and pipes both directions until both have ended or the
//! server closes the channel. A refused remote closes only the accepted
//! socket (reported as
//! [`ForwardState::LastFailed`]); the listeners keep serving.
//! `Remote`/`Dynamic` rules are not supported (doc 04 §Limitations): each is
//! skipped with one log line and a [`ForwardState::Stopped`] event, so the
//! status snapshot stays honest.
//!
//! The accept/copy/shutdown core runs against a `ChannelOpener` closure:
//! unit tests inject an in-process fake, [`ForwardEngine::new`] the real
//! direct-tcpip path (`tests/forward_sshd.rs`).

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;

use russh::{Channel, ChannelMsg, ChannelWriteHalf, client};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::store::model::{ForwardKind, ForwardRule};
use crate::transport::connection::SshConnection;
use crate::transport::types::TransportError;

/// How long a listener waits after a failed `accept` before the next.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Index into the rules slice handed to [`ForwardEngine::start`]. It names a
/// rule of that call only: whoever holds another rule list matches its
/// entries against [`ForwardEngine::rules`], never by position.
pub type RuleId = usize;

/// The address a rule binds. An empty one means loopback, never 0.0.0.0:
/// doc 09's example binds 127.0.0.1, and a tunnel that silently listens on
/// every interface would be a safety hole, not a convenience.
pub(crate) fn bind_address(bind_addr: &str) -> &str {
    match bind_addr.trim() {
        "" => "127.0.0.1",
        addr => addr,
    }
}

/// A rule's forwarding state, reported once per transition; `Active`
/// carries the live connection count.
#[derive(Clone, Debug, PartialEq)]
pub enum ForwardState {
    Listening,
    Active { conns: u32 },
    LastFailed { error: String },
    Stopped,
}

/// One status transition for one rule.
#[derive(Clone, Debug, PartialEq)]
pub struct ForwardEvent {
    pub rule_id: RuleId,
    pub state: ForwardState,
}

/// One connection on its way through, until it has ended.
pub(crate) type PipeFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// The opened far end of a forwarded connection: takes the accepted socket
/// and pipes the two. The production opener's runs over a russh channel;
/// tests' over an in-process fake.
pub(crate) type Pipe = Box<dyn FnOnce(TcpStream) -> PipeFuture + Send>;
pub(crate) type OpenerFuture = Pin<Box<dyn Future<Output = Result<Pipe, TransportError>> + Send>>;
/// `(remote_host, remote_port) -> open channel`. `Send + Sync` so one
/// opener serves every listener and connection task.
pub(crate) type ChannelOpener = Arc<dyn Fn(String, u16) -> OpenerFuture + Send + Sync>;

/// Caller-owned engine handle: cheap to clone, all clones drive the same
/// listeners. `start` replaces any running rules; `stop` is idempotent.
/// Its methods only spawn and abort tasks, so they never block, but they
/// need a tokio runtime.
#[derive(Clone)]
pub struct ForwardEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    opener: ChannelOpener,
    events: mpsc::Sender<ForwardEvent>,
    rules: Mutex<Vec<ForwardRule>>,
    tasks: Mutex<HashMap<RuleId, RuleTasks>>,
}

impl EngineInner {
    /// Best-effort, never blocking: events are a status snapshot, and a
    /// full dialog channel must not stall forwarding or shutdown.
    fn emit(&self, rule_id: RuleId, state: ForwardState) {
        let _ = self.events.try_send(ForwardEvent { rule_id, state });
    }

    /// Record a connection accepted on `socket`, so stopping its rule aborts
    /// it. Aborts it here if that already happened, even if the rule is
    /// serving again on another socket.
    fn track(&self, id: RuleId, socket: &Arc<Mutex<Socket>>, conn: JoinHandle<()>) {
        match lock(&self.tasks).get_mut(&id) {
            Some(entry) if Arc::ptr_eq(&entry.socket, socket) => {
                entry.conns.retain(|h| !h.is_finished());
                entry.conns.push(conn);
            }
            _ => conn.abort(),
        }
    }
}

/// A rule's listening sockets, one per address, shared by its task and the
/// engine. An aborted task drops what it owns only once the runtime gets to
/// it; closing the sockets here frees the port at once, for the next engine
/// to bind.
enum Socket {
    Binding,
    Open(Vec<TcpListener>),
    Closed,
}

impl Socket {
    /// Listen on every one of `addrs` that can be bound, as `ssh -L` does;
    /// `false` if the rule was stopped first. Fails only when none can be.
    /// Nothing awaits between that check and `Open`, so a stop never misses a
    /// bound socket.
    fn open(&mut self, addrs: &[SocketAddr]) -> io::Result<bool> {
        if matches!(self, Socket::Closed) {
            return Ok(false);
        }
        let (mut listeners, mut missed) = (Vec::new(), Vec::new());
        for (index, addr) in addrs.iter().enumerate() {
            // A resolver may list an address twice.
            if addrs[..index].contains(addr) {
                continue;
            }
            match listen(*addr) {
                Ok(listener) => listeners.push(listener),
                Err(err) => missed.push((addr, err)),
            }
        }
        if listeners.is_empty() {
            let last = missed.pop().map(|(_, err)| err);
            return Err(last.unwrap_or_else(|| io::Error::other("no address to bind")));
        }
        for (addr, err) in missed {
            tracing::warn!(address = %addr, error = %err, "forward skips an address");
        }
        *self = Socket::Open(listeners);
        Ok(true)
    }

    /// Stop listening. Dropping a listener is not enough: a child forked for a
    /// shell or a helper holds a copy of it until it execs, and the port stays
    /// open that long. A shutdown reaches every copy.
    fn close(&mut self) {
        if let Socket::Open(listeners) = std::mem::replace(self, Socket::Closed) {
            for listener in &listeners {
                // SAFETY: a plain call on a descriptor `listener` keeps open.
                unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
            }
        }
    }
}

fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// The next connection on any of the rule's sockets, or `None` once the rule
/// was stopped. `turn` picks the one asked first, so that a busy one does not
/// starve the others.
async fn accept(socket: &Mutex<Socket>, turn: usize) -> Option<io::Result<TcpStream>> {
    poll_fn(|cx| match &*lock(socket) {
        Socket::Open(listeners) => {
            let count = listeners.len();
            for listener in listeners.iter().cycle().skip(turn % count).take(count) {
                if let Poll::Ready(accepted) = listener.poll_accept(cx) {
                    return Poll::Ready(Some(accepted.map(|(stream, _)| stream)));
                }
            }
            Poll::Pending
        }
        Socket::Binding | Socket::Closed => Poll::Ready(None),
    })
    .await
}

/// One serving rule: its listener and the connections it accepted.
struct RuleTasks {
    socket: Arc<Mutex<Socket>>,
    listener: JoinHandle<()>,
    conns: Vec<JoinHandle<()>>,
}

impl RuleTasks {
    fn stop(self) {
        lock(&self.socket).close();
        self.listener.abort();
        self.conns.iter().for_each(JoinHandle::abort);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock still guards a consistent map.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ForwardEngine {
    /// An engine opening direct-tcpip channels on `connection`. Dropping it
    /// does not stop forwarding: call [`stop`](ForwardEngine::stop), which
    /// also emits the final `Stopped` events.
    pub fn new(connection: Arc<SshConnection>, events: mpsc::Sender<ForwardEvent>) -> Self {
        let opener: ChannelOpener = Arc::new(move |host: String, port: u16| {
            let conn = Arc::clone(&connection);
            Box::pin(async move {
                let channel = conn.open_direct_tcpip(&host, port).await?;
                let pipe = move |local| Box::pin(relay(channel, local)) as PipeFuture;
                Ok(Box::new(pipe) as Pipe)
            }) as OpenerFuture
        });
        Self::with_opener(opener, events)
    }

    pub(crate) fn with_opener(opener: ChannelOpener, events: mpsc::Sender<ForwardEvent>) -> Self {
        Self {
            inner: Arc::new(EngineInner {
                opener,
                events,
                rules: Mutex::new(Vec::new()),
                tasks: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Apply a rule set: stops anything running, then serves every enabled
    /// `Local` rule. Disabled rules and skipped (`Remote`/`Dynamic`) kinds
    /// each report one [`ForwardState::Stopped`] so the dialog can render
    /// the full set.
    pub fn start(&self, rules: Vec<ForwardRule>) {
        // Quietly: every rule reports its fresh state right after.
        self.stop_all(false);
        lock(&self.inner.rules).clone_from(&rules);
        for (id, rule) in rules.iter().enumerate() {
            self.start_rule(id, rule);
        }
    }

    /// The rules of the latest [`start`](Self::start), in [`RuleId`] order,
    /// each with `enabled` as it is now; none once stopped.
    pub fn rules(&self) -> Vec<ForwardRule> {
        lock(&self.inner.rules).clone()
    }

    /// Live enable toggle for the Tunnels dialog: starts or stops one
    /// rule's listener without touching the others. Unknown ids are
    /// ignored, as is every id once the engine was stopped; disabling aborts
    /// that rule's live connections.
    pub fn set_enabled(&self, rule_id: RuleId, enabled: bool) {
        // Held until the listener is claimed, so a stop cannot come between.
        let mut rules = lock(&self.inner.rules);
        let Some(rule) = rules.get_mut(rule_id) else {
            return;
        };
        rule.enabled = enabled;
        if enabled {
            self.start_rule(rule_id, rule);
        } else {
            self.stop_rule(rule_id, true);
        }
    }

    /// Close all listeners and abort all per-connection tasks, emitting
    /// `Stopped` for every rule that was running, and forget the rules, so
    /// that a late toggle cannot start one again. Idempotent. After `stop`,
    /// either drop the engine or `start` it again (on a fresh connection
    /// `Arc`, build a fresh engine instead — see the module docs).
    pub fn stop(&self) {
        let mut rules = lock(&self.inner.rules);
        rules.clear();
        self.stop_all(true);
    }

    fn start_rule(&self, id: RuleId, rule: &ForwardRule) {
        if !rule.enabled {
            return self.inner.emit(id, ForwardState::Stopped);
        }
        if !matches!(rule.kind, ForwardKind::Local) {
            tracing::warn!(
                rule = id,
                kind = ?rule.kind,
                "forward rule skipped: only local forwards are supported"
            );
            return self.inner.emit(id, ForwardState::Stopped);
        }
        // Checked and claimed under one lock: two starts of a rule never
        // both bind.
        let mut tasks = lock(&self.inner.tasks);
        if tasks.contains_key(&id) {
            return;
        }
        let socket = Arc::new(Mutex::new(Socket::Binding));
        let listener = tokio::spawn(serve_rule(
            Arc::clone(&self.inner),
            id,
            rule.clone(),
            Arc::clone(&socket),
        ));
        tasks.insert(
            id,
            RuleTasks {
                socket,
                listener,
                conns: Vec::new(),
            },
        );
    }

    /// Stop rule `id` if it is serving, `announce`-ing `Stopped`.
    fn stop_rule(&self, id: RuleId, announce: bool) {
        let tasks = lock(&self.inner.tasks).remove(&id);
        if let Some(tasks) = tasks {
            tasks.stop();
            tracing::info!(rule = id, "forward stopped");
            if announce {
                self.inner.emit(id, ForwardState::Stopped);
            }
        }
    }

    fn stop_all(&self, announce: bool) {
        let ids: Vec<RuleId> = lock(&self.inner.tasks).keys().copied().collect();
        for id in ids {
            self.stop_rule(id, announce);
        }
    }
}

/// One rule's listener: bind, then accept until `stop` or
/// `set_enabled(false)` closes `socket`. A dead underlying
/// connection surfaces here as `LastFailed` on the next accepted socket —
/// the listener itself is a local socket and stays up; the reconnect
/// driver replaces the whole engine on a fresh connection `Arc`.
async fn serve_rule(
    inner: Arc<EngineInner>,
    id: RuleId,
    rule: ForwardRule,
    socket: Arc<Mutex<Socket>>,
) {
    let bind_addr = bind_address(&rule.bind_addr);
    let opened = match lookup_host((bind_addr, rule.bind_port)).await {
        Ok(addrs) => {
            let addrs: Vec<SocketAddr> = addrs.collect();
            // `Listening` goes out under the lock, so it never follows the
            // `Stopped` of a rule stopped meanwhile.
            let mut socket = lock(&socket);
            let opened = socket.open(&addrs);
            if matches!(opened, Ok(true)) {
                inner.emit(id, ForwardState::Listening);
            }
            opened
        }
        Err(err) => Err(err),
    };
    match opened {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!(
                rule = id,
                bind_addr = %bind_addr,
                bind_port = rule.bind_port,
                error = %err,
                "forward failed to bind"
            );
            let error = format!("bind {bind_addr}:{} failed: {err}", rule.bind_port);
            return inner.emit(id, ForwardState::LastFailed { error });
        }
    }
    tracing::info!(
        rule = id,
        bind_addr = %bind_addr,
        bind_port = rule.bind_port,
        remote_host = %rule.remote_host,
        remote_port = rule.remote_port,
        "forward listening"
    );
    let active = Arc::new(AtomicU32::new(0));
    let mut turn = 0_usize;
    while let Some(accepted) = accept(&socket, turn).await {
        turn = turn.wrapping_add(1);
        let Ok(stream) = accepted else {
            // Out of descriptors, most likely, and the error repeats at
            // once: wait, so a flood of local connections cannot spin a
            // worker.
            tokio::time::sleep(ACCEPT_RETRY).await;
            continue;
        };
        let conn = tokio::spawn(handle_one(
            Arc::clone(&inner),
            id,
            rule.clone(),
            Arc::clone(&active),
            stream,
        ));
        inner.track(id, &socket, conn);
    }
}

/// One accepted connection: open the channel, pipe both directions. A
/// failed open closes only this socket (clean EOF for the local client)
/// and the listener keeps serving.
async fn handle_one(
    inner: Arc<EngineInner>,
    id: RuleId,
    rule: ForwardRule,
    active: Arc<AtomicU32>,
    socket: TcpStream,
) {
    let opened = (inner.opener)(rule.remote_host.clone(), rule.remote_port).await;
    let pipe = match opened {
        Ok(pipe) => pipe,
        Err(err) => {
            tracing::warn!(
                rule = id,
                remote_host = %rule.remote_host,
                remote_port = rule.remote_port,
                error = %err,
                "forward channel failed to open"
            );
            let error = format!(
                "channel to {}:{} failed: {err}",
                rule.remote_host, rule.remote_port
            );
            return inner.emit(id, ForwardState::LastFailed { error });
        }
    };
    let conns = active.fetch_add(1, Ordering::SeqCst) + 1;
    tracing::debug!(rule = id, conns, "forward connection opened");
    inner.emit(id, ForwardState::Active { conns });
    pipe(socket).await;
    let conns = active.fetch_sub(1, Ordering::SeqCst) - 1;
    tracing::debug!(rule = id, conns, "forward connection closed");
    inner.emit(id, ForwardState::Active { conns });
}

/// Sends the channel's close when dropped: russh's halves send none, and a
/// stop aborts a connection wherever it is.
struct CloseOnDrop(Option<ChannelWriteHalf<client::Msg>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(channel) = self.0.take() {
            tokio::spawn(async move { channel.close().await });
        }
    }
}

/// Pipe `local` over `channel` until both directions have ended, the server
/// has closed the channel, or one of them failed.
///
/// The close has to be watched for: a writer that used up the server's window
/// waits for more, which a closed channel never gets. Neither russh's channel
/// stream nor its writer reports the close, so the messages are read here.
async fn relay(channel: Channel<client::Msg>, mut local: TcpStream) {
    let (mut incoming, outgoing) = channel.split();
    let mut remote = outgoing.make_writer();
    let _outgoing = CloseOnDrop(Some(outgoing));
    let (mut from_local, mut to_local) = local.split();
    // Its sender is dropped once the server has no more to send.
    let (server_sending, server_done) = oneshot::channel::<()>();

    let download = async move {
        let mut server_sending = Some(server_sending);
        loop {
            match incoming.wait().await {
                Some(ChannelMsg::Data { data }) => to_local.write_all(&data).await?,
                Some(ChannelMsg::Eof) => {
                    to_local.shutdown().await?;
                    drop(server_sending.take());
                }
                Some(ChannelMsg::Close) | None => return to_local.shutdown().await,
                Some(_) => {}
            }
        }
    };
    let upload = async {
        tokio::io::copy(&mut from_local, &mut remote).await?;
        remote.shutdown().await?;
        // The server may still be sending.
        let _ = server_done.await;
        Ok::<(), io::Error>(())
    };
    // The first to return ends the connection, and drops the other where it
    // waits.
    let _ = tokio::select! {
        result = download => result,
        result = upload => result,
    };
}

#[cfg(test)]
mod tests;
