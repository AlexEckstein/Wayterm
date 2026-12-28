//! The key setup's server side (doc 04 §Key setup) against an in-process
//! russh server: the install over a real channel, and the proof that a key
//! signs in. Needs no sshd.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{
    self, Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelMsg, MethodKind, MethodSet};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use zeroize::Zeroizing;

use wayterm::store::model::{HostKeyPolicy, SessionConfig};
use wayterm::transport::connection::{AuthMethod, SshConnection};
use wayterm::transport::hostkey::{HostKeyDecision, HostKeyVerifier};
use wayterm::transport::key_install::{
    InstallError, Installed, ProofError, ProofJump, install, install_within, verify,
};
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor};
use wayterm::transport::types::TransportError;

/// What the server does with an exec request.
#[derive(Clone, Default)]
enum Shell {
    /// Run `sh` in this home directory, after printing the text.
    Runs(PathBuf, &'static str),
    /// Answer with this text and never run anything.
    Prints(&'static str),
    #[default]
    Refuses,
    /// Say yes, and nothing after that.
    Silent,
    /// Drop the whole connection.
    HangsUp,
}

#[derive(Clone, Default)]
struct Script {
    shell: Shell,
    accepts: Option<PublicKey>,
    second_factor: bool,
}

/// What the server saw.
#[derive(Default)]
struct Seen {
    auth: Mutex<Vec<&'static str>>,
    dials: AtomicUsize,
    live: AtomicUsize,
}

impl Seen {
    fn auth(&self) -> Vec<&'static str> {
        self.auth.lock().unwrap().clone()
    }

    fn dials(&self) -> usize {
        self.dials.load(Ordering::SeqCst)
    }

    async fn until_live(&self, connections: usize) {
        timeout(Duration::from_secs(10), async {
            while self.live.load(Ordering::SeqCst) != connections {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never at {connections} live connections"));
    }
}

struct Server {
    script: Script,
    seen: Arc<Seen>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl Server {
    fn saw(&self, method: &'static str) {
        self.seen.auth.lock().unwrap().push(method);
    }
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        self.saw("none");
        Ok(Auth::reject())
    }

    async fn auth_password(&mut self, _: &str, _: &str) -> Result<Auth, Self::Error> {
        self.saw("password");
        Ok(Auth::Accept)
    }

    async fn auth_publickey_offered(
        &mut self,
        _: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.saw("key");
        let accepts = self.script.accepts.as_ref();
        Ok(match accepts.map(PublicKey::key_data) {
            Some(key) if key == offer.public_key.key_data() => Auth::Accept,
            _ => Auth::reject(),
        })
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        _: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.script.second_factor {
            return Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(
                    &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
                )),
                partial_success: true,
            });
        }
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(command, b"sh");
        match self.script.shell.clone() {
            Shell::Refuses => session.channel_failure(id)?,
            Shell::HangsUp => return Err(russh::Error::Disconnect),
            Shell::Silent => session.channel_success(id)?,
            Shell::Prints(text) => {
                session.channel_success(id)?;
                let channel = self.channels.remove(&id).unwrap();
                channel.data(text.as_bytes()).await?;
                tokio::spawn(finish(channel));
            }
            Shell::Runs(home, noise) => {
                session.channel_success(id)?;
                let channel = self.channels.remove(&id).unwrap();
                tokio::spawn(run_sh(channel, home, noise));
            }
        }
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let address = format!("{host}:{port}");
        reply.accept().await;
        tokio::spawn(async move {
            let mut outbound = TcpStream::connect(address).await.unwrap();
            let mut inbound = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
        });
        Ok(())
    }
}

async fn finish(channel: Channel<Msg>) {
    let _ = channel.exit_status(0).await;
    let _ = channel.eof().await;
    let _ = channel.close().await;
}

async fn run_sh(mut channel: Channel<Msg>, home: PathBuf, noise: &'static str) {
    channel.data(noise.as_bytes()).await.unwrap();
    let mut child = tokio::process::Command::new("sh")
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => stdin.write_all(&data).await.unwrap(),
            ChannelMsg::Eof => break,
            _ => {}
        }
    }
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    channel.data(&output.stdout[..]).await.unwrap();
    finish(channel).await;
}

async fn start_server(script: Script) -> (u16, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    config.auth_rejection_time = Duration::ZERO;
    let config = Arc::new(config);
    let seen = Arc::new(Seen::default());
    let watched = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (config, seen) = (Arc::clone(&config), Arc::clone(&watched));
            let handler = Server {
                script: script.clone(),
                seen: Arc::clone(&seen),
                channels: HashMap::new(),
            };
            seen.dials.fetch_add(1, Ordering::SeqCst);
            seen.live.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
                seen.live.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (port, seen)
}

/// Signed in with a password, and pooled in `supervisor`.
async fn pooled(supervisor: &ConnectionSupervisor, port: u16) -> Arc<SshConnection> {
    let params = ConnectParams {
        host: "127.0.0.1".into(),
        port,
        username: "user".into(),
    };
    supervisor
        .get_or_connect(&params, &common::password_auth("any"))
        .await
        .expect("connect to the in-process server")
}

async fn install_on(shell: Shell) -> Result<Installed, InstallError> {
    let (port, _) = start_server(Script {
        shell,
        ..Script::default()
    })
    .await;
    let conn = pooled(&ConnectionSupervisor::new(), port).await;
    install_within(
        &conn,
        common::host_key().public_key(),
        Duration::from_secs(20),
    )
    .await
}

fn session(id: i64, port: u16) -> SessionConfig {
    SessionConfig {
        id,
        name: format!("session-{id}"),
        host: Some("127.0.0.1".into()),
        port: Some(port),
        username: Some("user".into()),
        ..SessionConfig::default()
    }
}

/// A key of the user's, in a file.
struct KeyFile {
    dir: TempDir,
    public: PublicKey,
}

impl KeyFile {
    fn new(passphrase: Option<&str>) -> Self {
        Self::of(common::host_key(), passphrase)
    }

    fn of(key: PrivateKey, passphrase: Option<&str>) -> Self {
        let public = key.public_key().clone();
        let key = match passphrase {
            None => key,
            // One round: the tests are not about how slow a guess is.
            Some(passphrase) => {
                let kdf = Kdf::Bcrypt {
                    salt: vec![7; 16],
                    rounds: 1,
                };
                key.encrypt_with(Cipher::Aes256Ctr, kdf, 1, passphrase)
                    .unwrap()
            }
        };
        let dir = tempfile::tempdir().unwrap();
        key.write_openssh_file(dir.path().join("key").as_path(), LineEnding::LF)
            .unwrap();
        Self { dir, public }
    }

    fn path(&self) -> String {
        self.dir.path().join("key").to_str().unwrap().to_string()
    }
}

async fn proof(port: u16, key: &KeyFile, passphrase: Option<&str>) -> Result<(), ProofError> {
    let passphrase = passphrase.map(|p| Zeroizing::new(p.to_string()));
    let verifier = common::accept_all_verifier();
    verify(&session(1, port), &key.path(), passphrase, verifier, None).await
}

fn auth_failure(result: Result<(), ProofError>) -> String {
    match result {
        Err(ProofError::Other(TransportError::AuthFailed(reason))) => reason,
        other => panic!("expected a failed authentication, got {other:?}"),
    }
}

#[tokio::test]
async fn install_adds_the_key_once_over_a_channel() {
    let home = tempfile::tempdir().unwrap();
    let (port, _) = start_server(Script {
        shell: Shell::Runs(home.path().into(), ""),
        ..Script::default()
    })
    .await;
    let conn = pooled(&ConnectionSupervisor::new(), port).await;
    let key = common::host_key().public_key().clone();

    assert_eq!(install(&conn, &key).await, Ok(Installed::Added));
    assert_eq!(install(&conn, &key).await, Ok(Installed::AlreadyThere));

    let file = fs::read_to_string(home.path().join(".ssh/authorized_keys")).unwrap();
    assert_eq!(file.trim_end(), key.to_openssh().unwrap().trim_end());
}

#[tokio::test]
async fn login_noise_does_not_hide_the_result() {
    let home = tempfile::tempdir().unwrap();
    let noise = "Welcome!\nwayterm-key: is not a result\nand an unfinished line";
    let installed = install_on(Shell::Runs(home.path().into(), noise)).await;
    assert_eq!(installed, Ok(Installed::Added));
}

#[tokio::test]
async fn a_server_without_a_shell_is_no_shell() {
    assert_eq!(install_on(Shell::Refuses).await, Err(InstallError::NoShell));
    for answer in ["", "This service allows sftp connections only.\n"] {
        let installed = install_on(Shell::Prints(answer)).await;
        assert_eq!(installed, Err(InstallError::NoShell));
    }
}

#[tokio::test]
async fn a_lost_connection_is_not_a_missing_shell() {
    assert_eq!(
        install_on(Shell::HangsUp).await,
        Err(InstallError::Unconfirmed("the connection was lost".into()))
    );
}

#[tokio::test]
async fn a_silent_server_runs_into_the_time_limit() {
    let (port, _) = start_server(Script {
        shell: Shell::Silent,
        ..Script::default()
    })
    .await;
    let conn = pooled(&ConnectionSupervisor::new(), port).await;
    let key = common::host_key();
    let installed = install_within(&conn, key.public_key(), Duration::from_millis(200)).await;
    let Err(InstallError::Unconfirmed(reason)) = installed else {
        panic!("{installed:?}");
    };
    assert!(reason.contains("did not answer"), "{reason}");
    conn.open_session_channel()
        .await
        .expect("the connection stays usable");
}

#[tokio::test]
async fn a_key_the_server_takes_is_proven_on_a_connection_of_its_own() {
    let key = KeyFile::new(None);
    let (port, seen) = start_server(Script {
        accepts: Some(key.public.clone()),
        ..Script::default()
    })
    .await;
    let supervisor = ConnectionSupervisor::new();
    let _tab = pooled(&supervisor, port).await;
    let before = seen.auth().len();

    proof(port, &key, None).await.expect("the key signs in");

    assert_eq!(seen.dials(), 2);
    assert_eq!(seen.auth()[before..], ["key"]);
    // Only the tab's connection is left.
    seen.until_live(1).await;
}

#[tokio::test]
async fn post_quantum_keys_sign_in() {
    for algorithm in [Algorithm::MlDsa44Ed25519, Algorithm::MlDsa87P384] {
        let key = PrivateKey::random(&mut rand::rng(), algorithm).unwrap();
        let key = KeyFile::of(key, Some("a passphrase"));
        let (port, seen) = start_server(Script {
            accepts: Some(key.public.clone()),
            ..Script::default()
        })
        .await;
        proof(port, &key, Some("a passphrase"))
            .await
            .expect("the key signs in");
        assert_eq!(seen.auth(), ["key"]);
    }
}

#[tokio::test]
async fn a_key_the_server_rejects_is_not_followed_by_anything_else() {
    let key = KeyFile::new(None);
    let (port, seen) = start_server(Script::default()).await;

    let result = proof(port, &key, None).await;

    assert!(
        matches!(&result, Err(ProofError::Refused(note)) if note.is_empty()),
        "{result:?}"
    );
    assert_eq!(seen.auth(), ["key"]);
    seen.until_live(0).await;
}

#[tokio::test]
async fn a_server_that_wants_a_second_factor_fails_the_proof() {
    let key = KeyFile::new(None);
    let (port, seen) = start_server(Script {
        accepts: Some(key.public.clone()),
        second_factor: true,
        ..Script::default()
    })
    .await;

    let reason = auth_failure(proof(port, &key, None).await);

    assert!(reason.contains("another factor"), "{reason}");
    assert_eq!(seen.auth(), ["key"]);
    seen.until_live(0).await;
}

#[tokio::test]
async fn an_encrypted_key_needs_the_right_passphrase_before_anything_is_dialed() {
    let key = KeyFile::new(Some("open sesame"));
    let (port, seen) = start_server(Script {
        accepts: Some(key.public.clone()),
        ..Script::default()
    })
    .await;

    let missing = auth_failure(proof(port, &key, None).await);
    assert!(missing.contains("no passphrase was given"), "{missing}");
    let wrong = auth_failure(proof(port, &key, Some("open barley")).await);
    assert!(wrong.contains("does not open the key"), "{wrong}");
    assert!(!wrong.contains("barley"), "{wrong}");
    assert_eq!(seen.dials(), 0);

    proof(port, &key, Some("open sesame"))
        .await
        .expect("the key signs in");
}

#[tokio::test]
async fn a_missing_key_file_is_named() {
    let key = KeyFile::new(None);
    fs::remove_file(key.path()).unwrap();
    let reason = auth_failure(proof(1, &key, None).await);
    assert!(reason.contains(&key.path()), "{reason}");
}

#[tokio::test]
async fn a_key_path_in_the_home_directory_is_resolved() {
    let name = format!("wayterm-no-such-key-{}", common::unique_tag());
    let verifier = common::accept_all_verifier();
    let result = verify(&session(1, 1), &format!("~/{name}"), None, verifier, None).await;
    let resolved = std::env::home_dir().unwrap().join(name);
    let reason = auth_failure(result);
    assert!(reason.contains(resolved.to_str().unwrap()), "{reason}");
}

#[tokio::test]
async fn a_rejected_host_key_fails_the_proof_before_the_key_is_offered() {
    let key = KeyFile::new(None);
    let (port, seen) = start_server(Script {
        accepts: Some(key.public.clone()),
        ..Script::default()
    })
    .await;
    let known_hosts = tempfile::tempdir().unwrap();
    let verifier = HostKeyVerifier::new(
        HostKeyPolicy::Strict,
        Arc::new(|_| HostKeyDecision::Reject),
        Some(known_hosts.path().join("known_hosts").into()),
    );

    let result = verify(&session(1, port), &key.path(), None, verifier, None).await;

    assert!(
        matches!(
            result,
            Err(ProofError::Other(TransportError::HostKeyRejected(_)))
        ),
        "{result:?}"
    );
    assert!(seen.auth().is_empty());
}

#[tokio::test]
async fn a_jumped_session_is_proven_through_its_jump_host() {
    let key = KeyFile::new(None);
    let (jump_port, jump_seen) = start_server(Script::default()).await;
    let (port, seen) = start_server(Script {
        accepts: Some(key.public.clone()),
        ..Script::default()
    })
    .await;
    let supervisor = ConnectionSupervisor::new();
    let jump = session(1, jump_port);
    let target = SessionConfig {
        jump_session_id: Some(1),
        ..session(2, port)
    };
    let verifier = common::accept_all_verifier();

    let without = verify(&target, &key.path(), None, verifier.clone(), None).await;
    assert!(
        matches!(
            without,
            Err(ProofError::Other(TransportError::ConnectionFailed(_)))
        ),
        "{without:?}"
    );
    assert_eq!(seen.dials(), 0, "never dialed around the jump host");

    let auth = common::password_auth("any");
    let through = ProofJump {
        supervisor: &supervisor,
        config: &jump,
        auth: &auth,
    };
    verify(&target, &key.path(), None, verifier, Some(through))
        .await
        .expect("the key signs in");

    assert!(jump_seen.auth().contains(&"password"));
    assert_eq!(seen.auth(), ["key"]);
    seen.until_live(0).await;
    // The supervisor lets the hop go once the proof has.
    jump_seen.until_live(0).await;
}

/// The jump host turns its own session's key down, which says nothing about
/// the key to prove.
#[tokio::test]
async fn a_jump_host_that_refuses_its_own_key_is_not_the_server_refusing_this_one() {
    let (key, jump_key) = (KeyFile::new(None), KeyFile::new(None));
    let (jump_port, _) = start_server(Script::default()).await;
    let (port, seen) = start_server(Script::default()).await;
    let target = SessionConfig {
        jump_session_id: Some(1),
        ..session(2, port)
    };
    let mut auth = common::no_auth();
    auth.method = AuthMethod::Key {
        path: jump_key.path(),
        passphrase: None,
    };
    let through = ProofJump {
        supervisor: &ConnectionSupervisor::new(),
        config: &session(1, jump_port),
        auth: &auth,
    };
    let verifier = common::accept_all_verifier();
    let result = verify(&target, &key.path(), None, verifier, Some(through)).await;
    assert!(
        matches!(
            result,
            Err(ProofError::JumpHost(TransportError::AuthFailed(_)))
        ),
        "{result:?}"
    );
    assert_eq!(seen.dials(), 0);
}

#[tokio::test]
async fn a_dropped_proof_ends_its_dial() {
    let key = KeyFile::new(None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let path = key.path();
    let dial = tokio::spawn(async move {
        let verifier = common::accept_all_verifier();
        verify(&session(1, port), &path, None, verifier, None).await
    });
    let (mut stream, _) = timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the proof dials")
        .unwrap();

    dial.abort();

    let mut greeting = Vec::new();
    let read = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut greeting);
    timeout(Duration::from_secs(10), read)
        .await
        .expect("the socket closes with the proof")
        .ok();
}
