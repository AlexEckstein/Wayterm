//! A machine and a server for the setup to work between: a home directory,
//! a fake keyring, and an in-process SSH server that runs the install script
//! under the local `sh` and takes the keys that it wrote. Nothing of the
//! user's is in reach.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{
    self, Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelMsg};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use zeroize::Zeroizing;

use super::super::flow::{Env, Setup};
use super::super::passphrase::{KEY_PASSPHRASE, Secret, stored};
use crate::store::SessionStore;
use crate::store::model::{HostKeyPolicy, SessionConfig};
use crate::transport::credentials::tests::{FakeKeyring, keyring_for};
use crate::transport::credentials::{CredentialManager, CredentialSource, PromptSource};
use crate::transport::hostkey::{HostKeyDecision, HostKeyQuestion, HostKeyVerifier};
use crate::transport::jump::hop_auth_method;
use crate::transport::keys::{Account, generate_passphrase, public_line};
use crate::transport::supervisor::{ConnectionSupervisor, HopAuth, Keepalive};
use crate::ui::dialogs::session::collect_peer_sessions;
use crate::ui::tabs::dial::Hop;

/// What the server does, changed while it runs, and what it saw.
#[derive(Default)]
pub(crate) struct Behavior {
    pub(crate) no_shell: AtomicBool,
    pub(crate) refuses_keys: AtomicBool,
    /// Never answers a key that is offered.
    pub(crate) silent: AtomicBool,
    pub(crate) offers: AtomicUsize,
    pub(crate) dials: AtomicUsize,
}

struct Server {
    home: PathBuf,
    password: String,
    behavior: Arc<Behavior>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(match password == self.password {
            true => Auth::Accept,
            false => Auth::reject(),
        })
    }

    async fn auth_publickey_offered(
        &mut self,
        _: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.behavior.offers.fetch_add(1, Ordering::SeqCst);
        if self.behavior.silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let file = self.home.join(".ssh/authorized_keys");
        let known = std::fs::read_to_string(file).unwrap_or_default();
        let line = public_line(offer.public_key);
        let blob = line.split(' ').nth(1).unwrap();
        let refused = self.behavior.refuses_keys.load(Ordering::SeqCst);
        Ok(match known.contains(blob) && !refused {
            true => Auth::Accept,
            false => Auth::reject(),
        })
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        _: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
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
        _: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.behavior.no_shell.load(Ordering::SeqCst) {
            session.channel_failure(id)?;
            return Ok(());
        }
        session.channel_success(id)?;
        let channel = self.channels.remove(&id).unwrap();
        tokio::spawn(run_sh(channel, self.home.clone()));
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

async fn run_sh(mut channel: Channel<Msg>, home: PathBuf) {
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
    let _ = channel.exit_status(0).await;
    let _ = channel.eof().await;
    let _ = channel.close().await;
}

fn host_key() -> PrivateKey {
    let mut seed = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").unwrap(), &mut seed)
        .unwrap();
    PrivateKey::from(Ed25519Keypair::from_seed(&seed))
}

pub(crate) struct World {
    /// The user's machine; the server's is `server_home`.
    pub(crate) home: TempDir,
    pub(crate) server_home: TempDir,
    pub(crate) keyring: Arc<FakeKeyring>,
    pub(crate) server: Arc<Behavior>,
    pub(crate) port: u16,
    pub(crate) store: std::rc::Rc<SessionStore>,
    /// What the password prompt answers; `None` cancels it.
    pub(crate) password: Arc<Mutex<Option<String>>>,
    pub(crate) prompts: Arc<AtomicUsize>,
    pub(crate) host_key_questions: Arc<Mutex<Vec<HostKeyQuestion>>>,
    supervisor: Arc<ConnectionSupervisor>,
}

impl World {
    pub(crate) async fn new(keyring: FakeKeyring) -> Self {
        let server_home = tempfile::tempdir().unwrap();
        let password = generate_passphrase().to_string();
        let server = Arc::new(Behavior::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = server::Config::default();
        config.keys.push(host_key());
        config.auth_rejection_time = Duration::ZERO;
        let config = Arc::new(config);
        let (home, secret, behavior) = (
            server_home.path().to_path_buf(),
            password.clone(),
            Arc::clone(&server),
        );
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                behavior.dials.fetch_add(1, Ordering::SeqCst);
                let handler = Server {
                    home: home.clone(),
                    password: secret.clone(),
                    behavior: Arc::clone(&behavior),
                    channels: HashMap::new(),
                };
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        Self {
            home: tempfile::tempdir().unwrap(),
            server_home,
            keyring: Arc::new(keyring),
            server,
            port,
            store: std::rc::Rc::new(SessionStore::in_memory().unwrap()),
            password: Arc::new(Mutex::new(Some(password))),
            prompts: Arc::default(),
            host_key_questions: Arc::default(),
            supervisor: Arc::new(ConnectionSupervisor::new()),
        }
    }

    pub(crate) fn env(&self) -> Env {
        let keyring = Arc::clone(&self.keyring);
        let (password, prompts) = (Arc::clone(&self.password), Arc::clone(&self.prompts));
        let questions = Arc::clone(&self.host_key_questions);
        let known_hosts: Arc<std::path::Path> = self.home.path().join("known_hosts").into();
        Env {
            ssh_dir: self.ssh_dir(),
            home: Some(self.home.path().into()),
            open_keyring: Arc::new(move |id, name| keyring_for(&keyring, id, name)),
            supervisor: Arc::clone(&self.supervisor),
            auth: Arc::new(move |hop: &Hop| {
                let (password, prompts) = (Arc::clone(&password), Arc::clone(&prompts));
                let prompt = PromptSource::new(Arc::new(move |_, _| {
                    prompts.fetch_add(1, Ordering::SeqCst);
                    let answer = password.lock().unwrap().clone()?;
                    Some(Zeroizing::new(answer.into_bytes()))
                }));
                let questions = Arc::clone(&questions);
                let verifier = HostKeyVerifier::asking(
                    HostKeyPolicy::Strict,
                    Arc::new(move |question, _| {
                        questions.lock().unwrap().push(question);
                        match question {
                            HostKeyQuestion::Unknown => HostKeyDecision::AcceptAndSave,
                            HostKeyQuestion::Changed => HostKeyDecision::AcceptAndSaveSession,
                        }
                    }),
                    Some(Arc::clone(&known_hosts)),
                );
                let id = hop.session.id.to_string();
                HopAuth {
                    method: hop_auth_method(&hop.session),
                    creds: CredentialManager::for_session(&id, vec![Box::new(prompt)]),
                    verifier: verifier.with_session_keys(hop.keys.clone()),
                    responder: None,
                    keepalive: Keepalive::default(),
                    compression: false,
                }
            }),
        }
    }

    pub(crate) fn ssh_dir(&self) -> PathBuf {
        self.home.path().join(".ssh")
    }

    /// The names in the user's `~/.ssh`.
    pub(crate) fn key_files(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.ssh_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    pub(crate) fn authorized_keys(&self) -> String {
        let file = self.server_home.path().join(".ssh/authorized_keys");
        std::fs::read_to_string(file).unwrap_or_default()
    }

    /// A password session on the server, with `change` made to it.
    pub(crate) fn session(
        &self,
        name: &str,
        change: impl FnOnce(&mut SessionConfig),
    ) -> SessionConfig {
        let mut session = SessionConfig {
            name: name.into(),
            host: Some("127.0.0.1".into()),
            port: Some(self.port),
            username: Some("deploy".into()),
            ..SessionConfig::default()
        };
        change(&mut session);
        let id = self.store.insert_session(&session).unwrap();
        self.row(id)
    }

    pub(crate) fn row(&self, id: i64) -> SessionConfig {
        self.store.get_session(id).unwrap()
    }

    pub(crate) fn setup(&self, session: &SessionConfig) -> Setup {
        Setup::new(self.env(), self.store.clone(), session.clone()).expect("a setup")
    }

    pub(crate) fn account(&self, session: &SessionConfig) -> Account {
        Account::from_session(session, &collect_peer_sessions(&self.store)).unwrap()
    }

    /// The passphrase the keyring holds for `session`.
    pub(crate) fn saved(&self, session: &SessionConfig) -> Option<Secret> {
        let id = session.id.to_string();
        let saved = keyring_for(&self.keyring, &id, &session.name).lookup(&id, KEY_PASSPHRASE)?;
        Some(Secret::new(String::from_utf8(saved.to_vec()).unwrap()))
    }

    pub(crate) fn save(&self, session: &SessionConfig, secret_type: &str, secret: &Secret) {
        let id = session.id.to_string();
        keyring_for(&self.keyring, &id, &session.name)
            .store(&id, &session.name, secret_type, &stored(secret))
            .unwrap();
    }

    pub(crate) fn dials(&self) -> usize {
        self.server.dials.load(Ordering::SeqCst)
    }
}
