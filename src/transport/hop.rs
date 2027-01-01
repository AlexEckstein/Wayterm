//! One hop of an SSH dial (doc 04 §Connection supervisor, §Jump hosts): where
//! it goes, how it authenticates, and the key exchange and authentication over
//! whatever stream reaches its server. The pool (`transport::supervisor`) and
//! the jump chain (`transport::jump`) both dial through here.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{Config, Handle};
use russh::{Preferred, compression, kex};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::store::model::{AuthMethod as StoredMethod, SessionConfig, SshOptions, expand_tilde};
use crate::transport::auth::ChallengeResponder;
use crate::transport::connection::{AppClientHandler, AuthMethod, HandlerError, SshConnection};
use crate::transport::credentials::CredentialManager;
use crate::transport::handshake::Handshake;
use crate::transport::hostkey::HostKeyVerifier;
use crate::transport::traffic::{CountingStream, Traffic};
use crate::transport::types::TransportError;

/// Where to dial: one identity on one endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
}

/// Where a hop dials: host and username, trimmed, and port (default 22). A
/// row missing either is a connect error, never a dial to the wrong place.
pub fn hop_params(config: &SessionConfig) -> Result<ConnectParams, TransportError> {
    let filled = |field: &Option<String>, what: &str| {
        let text = field.as_deref().unwrap_or_default().trim();
        if text.is_empty() {
            return Err(TransportError::ConnectionFailed(format!(
                "session '{}' has no {what} configured",
                config.name
            )));
        }
        Ok(text.to_string())
    };
    Ok(ConnectParams {
        host: filled(&config.host, "host")?,
        port: config.port.unwrap_or(22),
        username: filled(&config.username, "username")?,
    })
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

/// Map the stored method onto the auth chain's input, for any hop, jumped
/// or not. Secrets are never on the row: the chain asks the credential
/// manager at connect time. A key path's leading `~/` is the user's home
/// directory; the row keeps it as typed.
pub fn hop_auth_method(config: &SessionConfig) -> AuthMethod {
    auth_method_in_home(config, std::env::home_dir().as_deref())
}

fn auth_method_in_home(config: &SessionConfig, home: Option<&Path>) -> AuthMethod {
    match config.auth_method.clone().unwrap_or(StoredMethod::Password) {
        StoredMethod::Password => AuthMethod::Password(String::new()),
        StoredMethod::Key => AuthMethod::Key {
            path: expand_tilde(config.key_path.as_deref().unwrap_or_default(), home),
            passphrase: None,
        },
        StoredMethod::Agent => AuthMethod::Agent,
        StoredMethod::KeyboardInteractive => AuthMethod::KeyboardInteractive,
        StoredMethod::None => AuthMethod::None,
    }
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
fn client_config(params: &ConnectParams, auth: &HopAuth) -> Arc<Config> {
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

/// Exchange SSH keys with the hop's server over `stream`, in what `handshake`
/// has left, with its host-key check (never skipped). The [`Traffic`] counts
/// what passes.
pub(crate) async fn exchange_keys<S>(
    stream: S,
    handshake: &Handshake<'_>,
    params: &ConnectParams,
    auth: &HopAuth,
) -> Result<(Handle<AppClientHandler>, Arc<Traffic>), HandlerError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let traffic = Traffic::new(auth.compression);
    let handler = AppClientHandler::new(params.host.clone(), params.port, auth.verifier.clone())
        .with_traffic(Arc::clone(&traffic));
    let stream = CountingStream::new(stream, Arc::clone(&traffic));
    let handle = handshake
        .connect(client_config(params, auth), stream, handler)
        .await?;
    Ok((handle, traffic))
}

/// The whole of a hop's session over `stream`: [`exchange_keys`], then the
/// auth chain.
pub(crate) async fn dial_over<S>(
    stream: S,
    handshake: &Handshake<'_>,
    params: &ConnectParams,
    auth: &HopAuth,
) -> Result<SshConnection, TransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (handle, traffic) = exchange_keys(stream, handshake, params, auth)
        .await
        .map_err(|err| connect_error(&params.host, err))?;
    authenticated(handle, params, auth, traffic).await
}

/// Wrap a fresh russh handle in an [`SshConnection`] and run the auth chain
/// on it (doc 04 §Authentication), disconnecting on failure; `traffic` is
/// what the dial counts into, measured from here on.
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

#[cfg(test)]
pub(crate) mod tests;
