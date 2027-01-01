//! [`ConnectionSupervisor`]: one authenticated SSH session per
//! (host, port, username), host-key verification on or off, set of
//! session-trusted host keys and compression choice, shared by every consumer and disconnected
//! after the last one releases it (doc 04 §Connection supervisor).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use russh::client::{Config, Handle};
use russh::{Preferred, compression, kex};

use crate::store::model::{SessionHostKey, SshOptions};
use crate::transport::auth::ChallengeResponder;
use crate::transport::connection::{AppClientHandler, AuthMethod, HandlerError, SshConnection};
use crate::transport::credentials::CredentialManager;
use crate::transport::handshake::Handshake;
use crate::transport::hostkey::HostKeyVerifier;
use crate::transport::traffic::{CountingStream, Traffic};
use crate::transport::types::TransportError;

/// How often a release monitor checks for the last consumer (short in unit
/// tests so release assertions stay fast).
#[cfg(not(test))]
const MONITOR_POLL: Duration = Duration::from_millis(250);
#[cfg(test)]
const MONITOR_POLL: Duration = Duration::from_millis(25);

/// Where to dial: one identity on one endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
}

/// What a pooled connection is shared under: its identity, whether its
/// host key was checked, the host keys its session trusts beside
/// known_hosts, and whether it offered compression. A session that
/// verifies host keys is never handed a connection dialed with
/// verification off, nor one whose key only another session's set trusts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub params: ConnectParams,
    pub verified: bool,
    pub session_keys: BTreeSet<SessionHostKey>,
    pub compression: bool,
}

impl PoolKey {
    /// The key a dial to `params` with `auth` is shared under, as its
    /// session's key set stands now.
    pub(crate) fn for_hop(params: &ConnectParams, auth: &HopAuth) -> Self {
        Self {
            params: params.clone(),
            verified: auth.verifier.verifies(),
            session_keys: auth.verifier.session_keys().identity(),
            compression: auth.compression,
        }
    }
}

/// What the pool holds: anything it can disconnect once released, and
/// tell apart once closed.
#[async_trait]
pub trait PooledConnection: Send + Sync + 'static {
    async fn disconnect_now(&self);
    fn is_closed(&self) -> bool;
}

#[async_trait]
impl PooledConnection for SshConnection {
    async fn disconnect_now(&self) {
        let _ = self.disconnect().await;
    }

    fn is_closed(&self) -> bool {
        SshConnection::is_closed(self)
    }
}

/// Shared with the release monitors, which outlive the supervisor handle.
type Pool<T> = Arc<Mutex<HashMap<PoolKey, Arc<T>>>>;

fn lock_pool<T>(pool: &Pool<T>) -> MutexGuard<'_, HashMap<PoolKey, Arc<T>>> {
    // A poisoned lock still guards a consistent map.
    pool.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hands out shared `Arc`s; a monitor task per connection disconnects and
/// evicts it once only the pool's own reference is left.
pub struct ConnectionSupervisor<T: PooledConnection = SshConnection> {
    pool: Pool<T>,
}

impl<T: PooledConnection> Default for ConnectionSupervisor<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: PooledConnection> ConnectionSupervisor<T> {
    pub fn new() -> Self {
        Self {
            pool: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The pooled connection for `key`. A closed one is evicted instead, so
    /// the caller dials fresh rather than opening channels on a dead session.
    fn lookup(&self, key: &PoolKey) -> Option<Arc<T>> {
        let mut pool = lock_pool(&self.pool);
        let conn = pool.get(key)?;
        let (host, port) = (&key.params.host, key.params.port);
        if conn.is_closed() {
            pool.remove(key);
            tracing::info!(host = %host, port, "pooled connection found closed; evicting it");
            None
        } else {
            tracing::debug!(host = %host, port, "reusing the pooled connection");
            Some(Arc::clone(conn))
        }
    }

    /// Reuse the pooled connection for `key`, else `dial` one. No lock is
    /// held across the dial, so two dials for one key may race; the loser
    /// disconnects its own connection and adopts the winner's, unless that
    /// one has closed since.
    #[cfg(test)]
    async fn get_or_connect_with<F, Fut>(
        &self,
        key: PoolKey,
        dial: F,
    ) -> Result<Arc<T>, TransportError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<T>, TransportError>>,
    {
        self.get_or_connect_settled(key, dial, PoolKey::clone).await
    }

    /// [`Self::get_or_connect_with`], pooling the new connection under
    /// `settle(&key)`: a dial whose session accepted a changed key trusts
    /// one more key than it was looked up with, and only sessions that
    /// trust it too may share the connection.
    async fn get_or_connect_settled<F, Fut, S>(
        &self,
        key: PoolKey,
        dial: F,
        settle: S,
    ) -> Result<Arc<T>, TransportError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<T>, TransportError>>,
        S: FnOnce(&PoolKey) -> PoolKey,
    {
        if let Some(conn) = self.lookup(&key) {
            return Ok(conn);
        }
        let conn = dial().await?;
        let key = settle(&key);
        let winner = {
            let mut pool = lock_pool(&self.pool);
            match pool.get(&key).filter(|pooled| !pooled.is_closed()) {
                Some(theirs) => Some(Arc::clone(theirs)),
                None => {
                    pool.insert(key.clone(), Arc::clone(&conn));
                    None
                }
            }
        };
        match winner {
            Some(theirs) => {
                tracing::debug!(
                    host = %key.params.host,
                    port = key.params.port,
                    "lost a dial race; adopting the pooled connection"
                );
                conn.disconnect_now().await;
                Ok(theirs)
            }
            None => {
                let pool = Arc::clone(&self.pool);
                let weak = Arc::downgrade(&conn);
                tokio::spawn(monitored_release(key, weak, pool));
                Ok(conn)
            }
        }
    }
}

/// Only logs: pooled connections stay with their release monitors.
impl<T: PooledConnection> Drop for ConnectionSupervisor<T> {
    fn drop(&mut self) {
        let pooled = lock_pool(&self.pool).len();
        tracing::info!(pooled, "connection supervisor shut down");
    }
}

/// How one hop authenticates (doc 04 §Authentication): the method, where its secrets
/// come from, the host-key check, and who answers challenges, plus the
/// keepalives its connection runs and whether it offers compression. Each
/// hop of a jumped connection brings its own.
pub struct HopAuth {
    pub method: AuthMethod,
    pub creds: CredentialManager,
    pub verifier: HostKeyVerifier,
    pub responder: Option<ChallengeResponder>,
    pub keepalive: Keepalive,
    pub compression: bool,
}

/// SSH keepalives (doc 04 §Keepalives): a probe after `interval` with
/// nothing from the server, and the session closes once more than `max`
/// go unanswered. `max` 0 keeps probing but never closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keepalive {
    pub interval: Option<Duration>,
    pub max: usize,
}

impl Default for Keepalive {
    fn default() -> Self {
        Self {
            interval: Some(Duration::from_secs(15)),
            max: 3,
        }
    }
}

impl Keepalive {
    /// A session's stored `ssh_options`, field by field over the default.
    /// An interval of 0 turns probes off, as OpenSSH's `ServerAliveInterval`.
    pub fn from_options(options: Option<&SshOptions>) -> Self {
        let default = Self::default();
        let Some(options) = options else {
            return default;
        };
        Self {
            interval: match options.keepalive_interval {
                None => default.interval,
                Some(0) => None,
                Some(secs) => Some(Duration::from_secs(secs.into())),
            },
            max: options
                .keepalive_count
                .map_or(default.max, |count| count as usize),
        }
    }

    /// How long a server may stay silent before the keepalives give it up:
    /// `interval` × (`max` + 1). `None` when they never do.
    pub(crate) fn allowed_silence(&self) -> Option<Duration> {
        let intervals = u32::try_from(self.max)
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        self.interval
            .filter(|_| self.max > 0)
            .map(|interval| interval.saturating_mul(intervals))
    }
}

/// Compression offers (doc 04 §Compression): delayed zlib as OpenSSH's
/// `Compression yes` sends it, or none. `none` is always listed, so a
/// server without zlib still connects.
const COMPRESSED: &[compression::Name] = &[compression::ZLIB_LEGACY, compression::NONE];
const UNCOMPRESSED: &[compression::Name] = &[compression::NONE];

/// russh's key exchanges with DH groups 16 and 18 put back ahead of the
/// weaker group 14 (doc 04 §Key exchange).
fn key_exchanges() -> Vec<kex::Name> {
    let mut offer = Preferred::DEFAULT.kex.to_vec();
    let group14 = offer.iter().position(|name| *name == kex::DH_G14_SHA256);
    let at = group14.unwrap_or(offer.len());
    offer.splice(at..at, [kex::DH_G16_SHA512, kex::DH_G18_SHA512]);
    offer
}

/// The russh client config for one dial to `params`, direct or through a
/// jump host: the hop's keepalives and compression offer, the key
/// exchanges, and the host-key algorithms in the order its known_hosts
/// entries ask for (doc 04 §Host key verification).
pub(crate) fn client_config(params: &ConnectParams, auth: &HopAuth) -> Arc<Config> {
    let compression = if auth.compression {
        COMPRESSED
    } else {
        UNCOMPRESSED
    };
    let mut config = Config::default();
    config.keepalive_interval = auth.keepalive.interval;
    config.keepalive_max = auth.keepalive.max;
    config.preferred = Preferred {
        kex: key_exchanges().into(),
        key: auth.verifier.key_preference(&params.host, params.port),
        compression: compression.into(),
        ..Preferred::default()
    };
    Arc::new(config)
}

impl ConnectionSupervisor<SshConnection> {
    /// The pooled connection for `params`, dialing and authenticating with
    /// `auth` only when none is live.
    pub async fn get_or_connect(
        &self,
        params: &ConnectParams,
        auth: &HopAuth,
    ) -> Result<Arc<SshConnection>, TransportError> {
        let key = PoolKey::for_hop(params, auth);
        let dial = || async { Ok(Arc::new(dial_direct(params, auth).await?)) };
        self.get_or_connect_settled(key, dial, |_| PoolKey::for_hop(params, auth))
            .await
    }
}

/// Dial `params` over TCP and authenticate with `auth`. The connection is
/// the caller's own: nothing pools it.
pub(crate) async fn dial_direct(
    params: &ConnectParams,
    auth: &HopAuth,
) -> Result<SshConnection, TransportError> {
    let session = auth.creds.session_id();
    let traffic = Traffic::new(auth.compression);
    let handler = AppClientHandler::new(params.host.clone(), params.port, auth.verifier.clone())
        .with_traffic(Arc::clone(&traffic));
    tracing::info!(host = %params.host, port = params.port, session = %session, "connecting");
    let handshake = Handshake::start(params);
    let handle = async {
        let socket = handshake.tcp(auth.keepalive.allowed_silence()).await?;
        let stream = CountingStream::new(socket, Arc::clone(&traffic));
        handshake
            .connect(client_config(params, auth), stream, handler)
            .await
    }
    .await
    .map_err(|err| {
        let err = connect_error(&params.host, err);
        tracing::warn!(
            host = %params.host,
            port = params.port,
            session = %session,
            error = %err,
            "connect failed"
        );
        err
    })?;
    let conn = authenticated(handle, params, auth, traffic).await?;
    tracing::info!(host = %params.host, port = params.port, session = %session, "connected");
    Ok(conn)
}

/// Wrap a fresh russh handle in an [`SshConnection`] and run the auth chain
/// on it (doc 04 §Authentication), disconnecting on failure; `traffic` is
/// what the dial counts into, measured from here on. Shared by the direct
/// dial above and the jump dial (`transport::jump`), which arrives with a
/// handle built over a direct-tcpip channel instead of a TCP socket.
pub(crate) async fn authenticated(
    handle: Handle<AppClientHandler>,
    params: &ConnectParams,
    auth: &HopAuth,
    traffic: Arc<Traffic>,
) -> Result<SshConnection, TransportError> {
    let conn = SshConnection::new(
        handle,
        params.host.clone(),
        params.port,
        params.username.clone(),
    )
    .with_traffic(Arc::clone(&traffic));
    let authenticated = conn
        .authenticate(&auth.method, &auth.creds, auth.responder.clone())
        .await;
    if let Err(err) = authenticated {
        let _ = conn.disconnect().await;
        return Err(err);
    }
    traffic.mark_authenticated();
    Ok(conn)
}

/// A rejected host key is its own outcome (doc 04), not a connect failure.
pub(crate) fn connect_error(host: &str, err: HandlerError) -> TransportError {
    match err {
        HandlerError::HostKeyRejected(_) | HandlerError::Ssh(russh::Error::UnknownKey) => {
            TransportError::HostKeyRejected(host.to_string())
        }
        other => TransportError::ConnectionFailed(other.to_string()),
    }
}

/// Disconnect and evict once every consumer has released the connection.
/// Consumers clone under the pool lock and the count is read under it too,
/// so a strong count of 1 means exactly "only the pool's `Arc` is left".
async fn monitored_release<T: PooledConnection>(key: PoolKey, weak: Weak<T>, pool: Pool<T>) {
    loop {
        tokio::time::sleep(MONITOR_POLL).await;
        let released = {
            let mut guard = lock_pool(&pool);
            match guard.get(&key) {
                // Evicted, or replaced by a later dial.
                None => return,
                Some(conn) if Arc::as_ptr(conn) != weak.as_ptr() => return,
                Some(conn) if Arc::strong_count(conn) > 1 => {
                    drop(guard);
                    continue;
                }
                Some(_) => guard.remove(&key),
            }
        };
        if let Some(conn) = released {
            tracing::info!(
                host = %key.params.host,
                port = key.params.port,
                "last consumer released; disconnecting"
            );
            conn.disconnect_now().await;
            return;
        }
    }
}

#[cfg(test)]
mod tests;
