//! [`ConnectionSupervisor`]: one authenticated SSH session per
//! (host, port, username), host-key verification on or off, set of
//! session-trusted host keys and compression choice, shared by every consumer and disconnected
//! after the last one releases it (doc 04 §Connection supervisor).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;

use crate::store::model::SessionHostKey;
use crate::transport::connection::{AppClientHandler, SshConnection};
use crate::transport::handshake::Handshake;
use crate::transport::hop::{authenticated, client_config, connect_error};
use crate::transport::traffic::{CountingStream, Traffic};
use crate::transport::types::TransportError;

pub use crate::transport::hop::{ConnectParams, HopAuth, Keepalive};

/// How often a release monitor checks for the last consumer (short in unit
/// tests so release assertions stay fast).
#[cfg(not(test))]
const MONITOR_POLL: Duration = Duration::from_millis(250);
#[cfg(test)]
const MONITOR_POLL: Duration = Duration::from_millis(25);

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
