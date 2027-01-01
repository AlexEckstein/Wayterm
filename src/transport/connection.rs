//! [`SshConnection`]: one authenticated russh session shared by every
//! consumer — terminal channels, the SFTP sidebar, port forwards (doc 04
//! §Connection supervisor).

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::{HashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelId, ChannelMsg, Disconnect};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::transport::auth::{AuthConfig, AuthOutcome, ChallengeResponder, authenticate_chain};
use crate::transport::credentials::{CredentialManager, secret_types};
use crate::transport::handshake::{HandshakeTimeout, ServerClock};
use crate::transport::hostkey::{HostKeyDecision, HostKeyFacts, HostKeyVerifier};
use crate::transport::keys::{KeyError, KeyFile, inspect, unlock};
use crate::transport::traffic::Traffic;
use crate::transport::types::TransportError;

/// How long the server gets to answer a subsystem request: what russh-sftp
/// gives it for each request after that.
const SUBSYSTEM_ANSWER: Duration = Duration::from_secs(10);

/// The method a session uses, which decides what the chain tries
/// (`auth_config`). Secrets are looked up through the
/// [`CredentialManager`] at connect time (doc 04 §Authentication).
#[derive(Clone, Debug, Default)]
pub enum AuthMethod {
    /// The saved password, else the agent's and default keys, else the
    /// prompt; then keyboard-interactive (doc 04 §Password sessions). The
    /// payload is not used: the password never comes from the row.
    Password(String),
    Key {
        path: String,
        passphrase: Option<Zeroizing<String>>,
    },
    Agent,
    KeyboardInteractive,
    #[default]
    None,
}

/// One authenticated SSH session. Consumers hold an `Arc`; the supervisor
/// disconnects it after the last one lets go.
pub struct SshConnection {
    /// Written only to authenticate, which needs it exclusively. Everything
    /// else reads: a channel open waits for the server's answer, and must
    /// not make the other consumers wait with it. Shared with the task of
    /// each open.
    handle: Arc<RwLock<Handle<AppClientHandler>>>,
    host: String,
    port: u16,
    username: String,
    /// The hop this session's channel runs over (doc 04 §Jump hosts). After
    /// `handle` so the session closes before its bastion is let go.
    jump: Option<Arc<SshConnection>>,
    traffic: Arc<Traffic>,
    /// Cancelled when the connection is let go, which ends the channel opens
    /// that are still waiting for an answer.
    released: CancellationToken,
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        self.released.cancel();
    }
}

/// What a channel open asks the server for.
enum Open {
    Session,
    DirectTcpip { host: String, port: u16 },
}

/// A channel on its way to its caller, from the confirmation of its open until
/// it is set up. Closed if it is dropped on the way: one dropped without a
/// close stays open on the server.
pub(crate) struct Unclaimed(Option<Channel<Msg>>);

impl Unclaimed {
    /// The channel, to set it up while it is held here.
    pub(crate) fn channel(&mut self) -> Result<&mut Channel<Msg>, TransportError> {
        self.0.as_mut().ok_or_else(gone)
    }

    /// The channel for good: from here on, closing it is the caller's part.
    pub(crate) fn claim(mut self) -> Result<Channel<Msg>, TransportError> {
        self.0.take().ok_or_else(gone)
    }
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        let channel = self.0.take();
        if let (Some(channel), Ok(runtime)) = (channel, tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move {
                let _ = channel.close().await;
            });
        }
    }
}

/// Only a released connection has no channel to give, and no caller lives to
/// see that: each one holds the connection.
fn gone() -> TransportError {
    TransportError::from_russh(russh::Error::Disconnect)
}

impl SshConnection {
    pub fn new(
        handle: Handle<AppClientHandler>,
        host: String,
        port: u16,
        username: String,
    ) -> Self {
        Self {
            handle: Arc::new(RwLock::new(handle)),
            host,
            port,
            username,
            jump: None,
            traffic: Traffic::new(false),
            released: CancellationToken::new(),
        }
    }

    /// Keep `jump` alive for as long as this connection lives.
    pub(crate) fn holding_jump(mut self, jump: Arc<SshConnection>) -> Self {
        self.jump = Some(jump);
        self
    }

    /// The counters its dial set up (doc 04 §Compression savings).
    pub(crate) fn with_traffic(mut self, traffic: Arc<Traffic>) -> Self {
        self.traffic = traffic;
        self
    }

    pub fn traffic(&self) -> &Arc<Traffic> {
        &self.traffic
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// Shell/exec/PTY channels (`SSHTransport`, the SFTP sidebar's shell
    /// probes).
    pub async fn open_session_channel(&self) -> Result<Channel<Msg>, TransportError> {
        self.open_unclaimed_session().await?.claim()
    }

    /// The same, still held, for a caller with more to ask of the channel
    /// before it has one to close.
    pub(crate) async fn open_unclaimed_session(&self) -> Result<Unclaimed, TransportError> {
        self.open(Open::Session).await
    }

    /// direct-tcpip channels for local forwards and jump hosts (doc 04
    /// §Jump hosts, §Port forwarding). Originator address/port are
    /// client-side metadata, so the loopback/0 convention (like OpenSSH
    /// `-W`) is used; callers only name the destination.
    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Channel<Msg>, TransportError> {
        let host = host.to_string();
        self.open(Open::DirectTcpip { host, port }).await?.claim()
    }

    /// Open a channel in a task of its own. A caller may give up while the
    /// server still has to answer (a stopped forward, a cancelled or timed
    /// out dial), and russh leaves a channel that is confirmed after that
    /// open on the server. The task sees the open through and closes such a
    /// channel. It holds the russh handle but not this connection, and ends
    /// when the connection is let go.
    async fn open(&self, request: Open) -> Result<Unclaimed, TransportError> {
        let handle = Arc::clone(&self.handle);
        let released = self.released.clone();
        let opening = tokio::spawn(async move {
            let open = async {
                let handle = handle.read().await;
                let opened = match request {
                    Open::Session => handle.channel_open_session().await,
                    Open::DirectTcpip { host, port } => {
                        handle
                            .channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0)
                            .await
                    }
                };
                opened.map(|channel| Unclaimed(Some(channel)))
            };
            released.run_until_cancelled(open).await
        });
        match opening.await {
            Ok(Some(opened)) => opened.map_err(TransportError::from_russh),
            // `None` once released.
            Ok(None) => Err(gone()),
            Err(failed) => Err(TransportError::ChannelError(failed.to_string())),
        }
    }

    /// A session channel with the `sftp` subsystem requested; the SFTP task
    /// turns it into a session with `into_stream()` (doc 07). A server that
    /// refuses the subsystem is an error.
    pub async fn open_sftp_channel(&self) -> Result<Channel<Msg>, TransportError> {
        // Held until the answer is in, so that a caller which gives up while it
        // is owed, or a refusal, closes the channel.
        let mut opened = self.open_unclaimed_session().await?;
        let channel = opened.channel()?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(TransportError::from_russh)?;
        // Read here, since the stream the channel becomes drops the answer.
        // Nothing else is due before it: the client speaks SFTP first.
        let answer = tokio::time::timeout(SUBSYSTEM_ANSWER, async {
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Success) => return Ok(()),
                    Some(ChannelMsg::Failure) => {
                        return Err("the server refused the sftp subsystem");
                    }
                    Some(ChannelMsg::Close) | None => {
                        return Err("the channel closed before the sftp subsystem started");
                    }
                    Some(_) => {}
                }
            }
        })
        .await;
        // No answer at all is left to the SFTP handshake.
        if let Ok(Err(why)) = answer {
            return Err(TransportError::ChannelError(why.into()));
        }
        opened.claim()
    }

    /// Whether the session has ended: a server disconnect, or a dead link
    /// caught by keepalives (doc 04 §Keepalives). A session still
    /// authenticating counts as open.
    pub fn is_closed(&self) -> bool {
        self.handle
            .try_read()
            .is_ok_and(|handle| handle.is_closed())
    }

    pub async fn disconnect(&self) -> Result<(), TransportError> {
        tracing::info!(host = %self.host, port = self.port, "disconnecting");
        self.handle
            .read()
            .await
            .disconnect(Disconnect::ByApplication, "", "English")
            .await
            .map_err(|err| {
                // A session that is already closed errors routinely.
                tracing::debug!(
                    host = %self.host,
                    port = self.port,
                    error = %err,
                    "disconnect reported an error"
                );
                TransportError::from_russh(err)
            })
    }

    /// Run the auth chain on this session (doc 04 §Authentication).
    pub async fn authenticate(
        &self,
        method: &AuthMethod,
        creds: &CredentialManager,
        responder: Option<ChallengeResponder>,
    ) -> Result<(), TransportError> {
        let (host, port, session) = (&self.host, self.port, creds.session_id());
        let config = auth_config(method, creds, responder).inspect_err(|_| {
            tracing::info!(
                host = %host,
                port,
                session = %session,
                "authentication cancelled at a credential prompt"
            );
        })?;
        let mut handle = self.handle.write().await;
        let outcome = authenticate_chain(&mut handle, &self.username, &config)
            .await
            .inspect_err(|err| {
                tracing::warn!(
                    host = %host,
                    port,
                    session = %session,
                    error = %err,
                    "authentication failed"
                );
            })?;
        match outcome {
            AuthOutcome::Success => {
                tracing::info!(host = %host, port, session = %session, "authenticated");
                Ok(())
            }
            AuthOutcome::Cancelled => {
                tracing::info!(host = %host, port, session = %session, "authentication cancelled");
                Err(TransportError::Cancelled)
            }
            AuthOutcome::Failed { reason, .. } => {
                tracing::warn!(
                    host = %host,
                    port,
                    session = %session,
                    reason = %reason,
                    "authentication failed"
                );
                Err(TransportError::AuthFailed(reason))
            }
        }
    }
}

impl fmt::Debug for SshConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConnection")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Turn the preferred method into the chain's inputs. A key passphrase is
/// looked up here ([`key_passphrase`]); a prompt for it the user cancels
/// aborts the connect with [`TransportError::Cancelled`] instead of falling
/// through to a failure screen. The chain looks the password up itself, when
/// it needs one.
pub(crate) fn auth_config<'a>(
    method: &AuthMethod,
    creds: &'a CredentialManager,
    responder: Option<ChallengeResponder>,
) -> Result<AuthConfig<'a>, TransportError> {
    let mut config = AuthConfig {
        credentials: creds,
        key_path: None,
        key_passphrase: None,
        try_agent: false,
        try_password: false,
        try_keyboard_interactive: false,
        challenge_responder: responder,
    };
    match method {
        AuthMethod::Agent => config.try_agent = true,
        AuthMethod::Key { path, passphrase } => {
            config.key_path = Some(path.clone());
            config.key_passphrase = match passphrase {
                Some(pw) => Some(Zeroizing::new(pw.as_bytes().to_vec())),
                // Only an encrypted key prompts; nothing can rescue a
                // missing or corrupt one.
                None if key_needs_passphrase(path) => Some(key_passphrase(path, creds)?),
                None => None,
            };
        }
        AuthMethod::Password(_) => {
            config.try_password = true;
            config.try_keyboard_interactive = true;
        }
        AuthMethod::KeyboardInteractive => config.try_keyboard_interactive = true,
        AuthMethod::None => {}
    }
    Ok(config)
}

fn key_needs_passphrase(path: &str) -> bool {
    matches!(
        inspect(Path::new(path)),
        KeyFile::Key {
            encrypted: true,
            ..
        }
    )
}

/// The passphrase of the encrypted key at `path`: a saved one that opens it,
/// else what the user types, asked once. That is neither checked here nor
/// saved.
fn key_passphrase(
    path: &str,
    creds: &CredentialManager,
) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    creds
        .lookup_saved(secret_types::KEY_PASSPHRASE)
        .map(|saved| saved.secret)
        .filter(|saved| !is_wrong_passphrase(path, saved))
        .or_else(|| creds.ask(secret_types::KEY_PASSPHRASE))
        .ok_or(TransportError::Cancelled)
}

/// Whether `passphrase` fails to open the key at `path`. A file that cannot
/// be read or holds no usable key is not the passphrase's fault: the chain
/// reports it.
fn is_wrong_passphrase(path: &str, passphrase: &[u8]) -> bool {
    // As the chain reads it.
    let text = Zeroizing::new(String::from_utf8_lossy(passphrase).into_owned());
    matches!(unlock(Path::new(path), Some(&text)), Err(KeyError::Locked))
}

/// Why a dial ended during key exchange, as the handler saw it.
#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    #[error(transparent)]
    Ssh(#[from] russh::Error),
    #[error(transparent)]
    Timeout(#[from] HandshakeTimeout),
    /// The verifier refused the server's key (doc 04): its own outcome,
    /// `TransportError::HostKeyRejected`, never a connect failure.
    #[error("host key rejected for {0}")]
    HostKeyRejected(String),
    /// Host certificates are not supported (doc 04 §Limitations).
    #[error("certificate-based host auth not supported yet")]
    HostCertificate,
}

/// The russh client handler: host-key verification happens here, during
/// key exchange and before authentication.
pub struct AppClientHandler {
    host: String,
    port: u16,
    verifier: HostKeyVerifier,
    traffic: Arc<Traffic>,
    clock: Arc<ServerClock>,
}

impl AppClientHandler {
    /// The handler for a dial to `host:port`, checking its key with
    /// `verifier`.
    pub fn new(host: String, port: u16, verifier: HostKeyVerifier) -> Self {
        Self {
            host,
            port,
            verifier,
            traffic: Traffic::new(false),
            clock: Arc::default(),
        }
    }

    /// Stop `clock` while the host key is checked, which may wait on the user.
    pub(crate) fn with_clock(mut self, clock: Arc<ServerClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Count incoming channel data into `traffic`.
    pub(crate) fn with_traffic(mut self, traffic: Arc<Traffic>) -> Self {
        self.traffic = traffic;
        self
    }
}

impl client::Handler for AppClientHandler {
    type Error = HandlerError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key,
            PublicKeyOrCertificate::Certificate(_) => {
                tracing::warn!(
                    host = %self.host,
                    port = self.port,
                    "host certificate presented; certificates are not supported"
                );
                return Err(HandlerError::HostCertificate);
            }
        };
        let facts = HostKeyFacts {
            host: self.host.clone(),
            port: self.port,
            key_type: key.algorithm().to_string(),
            fingerprint_sha256: key.fingerprint(HashAlg::Sha256).to_string(),
        };
        // The verifier may wait on the user for as long as they take, and
        // this task shares its worker thread with every other session's I/O,
        // so it runs on the blocking pool. The clock stops for all of it.
        let decision = {
            let _paused = self.clock.pause();
            let verifier = self.verifier.clone();
            let deciding = verifier.session_keys().deciding();
            let (asked, key) = (facts.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                let _deciding = deciding;
                verifier.verify(&asked, &key)
            })
            .await
            // A prompt that panicked gave no answer to trust.
            .unwrap_or(HostKeyDecision::Reject)
        };
        match decision {
            HostKeyDecision::Accept
            | HostKeyDecision::AcceptAndSave
            | HostKeyDecision::AcceptAndSaveSession => Ok(true),
            HostKeyDecision::Reject => {
                tracing::warn!(
                    host = %self.host,
                    port = self.port,
                    key_type = %facts.key_type,
                    "host key rejected"
                );
                Err(HandlerError::HostKeyRejected(self.host.clone()))
            }
        }
    }

    /// Banners may carry sensitive host info, so they are not logged; the UI
    /// does not show them yet.
    async fn auth_banner(
        &mut self,
        _banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn data(
        &mut self,
        _channel: ChannelId,
        data: &[u8],
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.traffic.add_data(data.len(), false);
        Ok(())
    }

    async fn extended_data(
        &mut self,
        _channel: ChannelId,
        _ext: u32,
        data: &[u8],
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.traffic.add_data(data.len(), true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use russh::keys::load_secret_key;

    use super::*;
    use crate::transport::credentials::{CredentialSource, PromptSource};

    const SESSION: &str = "42";

    /// Answers only `secret_type` prompts for [`SESSION`], with `secret`.
    fn creds_for(secret_type: &'static str, secret: &'static [u8]) -> CredentialManager {
        let prompt = PromptSource::new(Arc::new(move |session_id, asked| {
            (session_id == SESSION && asked == secret_type).then(|| Zeroizing::new(secret.to_vec()))
        }));
        CredentialManager::for_session(SESSION, vec![Box::new(prompt)])
    }

    fn no_creds() -> CredentialManager {
        CredentialManager::new(vec![])
    }

    fn cancelling_creds() -> CredentialManager {
        CredentialManager::new(vec![Box::new(PromptSource::new(Arc::new(|_, _| None)))])
    }

    fn key(path: impl Into<String>) -> AuthMethod {
        AuthMethod::Key {
            path: path.into(),
            passphrase: None,
        }
    }

    /// A throwaway ed25519 key generated at runtime (no key material is
    /// committed); `None` when `ssh-keygen` is unavailable.
    fn generate_test_key(dir: &Path, passphrase: &str) -> Option<PathBuf> {
        let path = dir.join("id_ed25519");
        std::process::Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-q", "-f"])
            .arg(&path)
            .args(["-N", passphrase])
            .status()
            .ok()?
            .success()
            .then_some(path)
    }

    #[test]
    fn agent_and_none_enable_only_what_they_name() {
        let creds = no_creds();
        let agent = auth_config(&AuthMethod::Agent, &creds, None).unwrap();
        assert!(agent.try_agent && !agent.try_keyboard_interactive);
        assert!(agent.key_path.is_none() && !agent.try_password);

        let none = auth_config(&AuthMethod::None, &creds, None).unwrap();
        assert!(!none.try_agent && !none.try_keyboard_interactive);
        assert!(none.key_path.is_none() && !none.try_password);
    }

    #[test]
    fn key_uses_an_inline_passphrase() {
        let method = AuthMethod::Key {
            path: "/tmp/key".into(),
            passphrase: Some(Zeroizing::new("inline-pass".into())),
        };
        let creds = no_creds();
        let config = auth_config(&method, &creds, None).unwrap();
        assert_eq!(config.key_path.as_deref(), Some("/tmp/key"));
        assert_eq!(
            config.key_passphrase.as_deref(),
            Some(&b"inline-pass".to_vec())
        );
    }

    #[test]
    fn only_an_encrypted_key_asks_for_a_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let Some(encrypted) = generate_test_key(dir.path(), "key-secret") else {
            eprintln!("ssh-keygen unavailable; skipping");
            return;
        };
        let path = encrypted.to_string_lossy().into_owned();
        let creds = creds_for("key_passphrase", b"cm-pass");
        let config = auth_config(&key(&path), &creds, None);
        assert_eq!(
            config.unwrap().key_passphrase.as_deref(),
            Some(&b"cm-pass".to_vec())
        );
        let cancelling = cancelling_creds();
        let cancelled = auth_config(&key(&path), &cancelling, None);
        assert!(matches!(cancelled, Err(TransportError::Cancelled)));

        let plain_dir = tempfile::tempdir().unwrap();
        let plain = generate_test_key(plain_dir.path(), "").unwrap();
        let config = auth_config(&key(plain.to_string_lossy()), &creds, None).unwrap();
        assert!(
            config.key_passphrase.is_none(),
            "unencrypted key: no prompt"
        );

        let config = auth_config(&key("/nonexistent-wayterm-key"), &creds, None).unwrap();
        assert!(config.key_passphrase.is_none(), "unreadable key: no prompt");
    }

    /// A source that answers without asking, as the keyring does.
    struct Saved(&'static [u8]);

    impl CredentialSource for Saved {
        fn lookup(&self, _: &str, _: &str) -> Option<Zeroizing<Vec<u8>>> {
            Some(Zeroizing::new(self.0.to_vec()))
        }

        fn source_name(&self) -> &str {
            "saved"
        }
    }

    /// `saved` in a saved source, then a prompt answering `typed`, and how
    /// often it was asked.
    fn saved_then_prompt(
        saved: &'static [u8],
        typed: Option<&'static [u8]>,
    ) -> (CredentialManager, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let prompt = PromptSource::new(Arc::new(move |_, _| {
            count.fetch_add(1, Ordering::SeqCst);
            typed.map(|typed| Zeroizing::new(typed.to_vec()))
        }));
        let sources: Vec<Box<dyn CredentialSource>> =
            vec![Box::new(Saved(saved)), Box::new(prompt)];
        (CredentialManager::for_session(SESSION, sources), asked)
    }

    /// The key's passphrase was changed, with `ssh-keygen -p` say, since it
    /// was saved.
    #[test]
    fn a_saved_passphrase_that_does_not_open_the_key_is_asked_for_once() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = generate_test_key(dir.path(), "new-secret") else {
            eprintln!("ssh-keygen unavailable; skipping");
            return;
        };
        let method = key(path.to_string_lossy());
        let passphrase = |creds: &CredentialManager| {
            let config = auth_config(&method, creds, None)?;
            let secret = config.key_passphrase.expect("an encrypted key");
            Ok::<_, TransportError>(String::from_utf8(secret.to_vec()).unwrap())
        };

        let (creds, asked) = saved_then_prompt(b"old-secret", Some(b"new-secret"));
        let typed = passphrase(&creds).unwrap();
        load_secret_key(&path, Some(&typed)).expect("the key loads");
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        let (creds, asked) = saved_then_prompt(b"new-secret", None);
        assert_eq!(passphrase(&creds).unwrap(), "new-secret");
        assert_eq!(asked.load(Ordering::SeqCst), 0, "it opens the key");

        // One question: a wrong answer is the chain's to report.
        let (creds, asked) = saved_then_prompt(b"old-secret", Some(b"wrong-too"));
        assert_eq!(passphrase(&creds).unwrap(), "wrong-too");
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        let (creds, _) = saved_then_prompt(b"old-secret", None);
        assert!(matches!(passphrase(&creds), Err(TransportError::Cancelled)));
    }

    #[test]
    fn a_password_is_not_looked_up_before_the_chain_needs_it() {
        let creds = cancelling_creds();
        let method = AuthMethod::Password("ignored".into());
        let config = auth_config(&method, &creds, None).unwrap();
        assert!(config.try_password && config.try_keyboard_interactive);
        assert!(!config.try_agent && config.key_path.is_none());
    }

    #[test]
    fn keyboard_interactive_keeps_the_responder() {
        let responder: ChallengeResponder =
            Arc::new(|_| Some(vec![Zeroizing::new("answer".into())]));
        let creds = no_creds();
        let config =
            auth_config(&AuthMethod::KeyboardInteractive, &creds, Some(responder)).unwrap();
        assert!(config.try_keyboard_interactive && config.challenge_responder.is_some());
        assert!(!config.try_password);
    }
}
