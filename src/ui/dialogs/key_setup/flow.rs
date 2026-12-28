//! The key setup without its widgets (doc 04 §Key setup): what the first
//! page needs to know, making and installing the key, the proof, and the
//! switch. [`Setup`] lives on the main thread with the store; keyring, files
//! and keys are [`Work`] for the blocking pool, and so is every dial.
//!
//! The passphrase is saved and found again before the key file is written,
//! the file is there before anything is dialed, and the row changes only
//! after the proof.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use russh::keys::{Algorithm, PublicKey};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::passphrase::{AtStake, OpenKeyring, Opened, Passphrases, SavedPassphrase, Secret};
use crate::store::SessionStore;
use crate::store::model::{AuthMethod, SessionConfig, SessionType, collapse_tilde, expand_tilde};
use crate::transport::connection::SshConnection;
use crate::transport::credentials::KeyringSource;
use crate::transport::jump::hop_params;
use crate::transport::key_install::{self, InstallError, ProofError, ProofJump};
use crate::transport::keys::{self, Account, ExistingKey, KeyError, KeyFile, KeyKind};
use crate::transport::supervisor::{ConnectionSupervisor, HopAuth};
use crate::transport::types::TransportError;
use crate::ui::dialogs::session::collect_peer_sessions;
use crate::ui::settings::credentials::{CredentialSettings, on_runtime_pool};
use crate::ui::tabs::dial::{Dial, Hop, save_accepted_keys, spawn_dial};

/// Under a proof the server refused without a reason to be seen.
pub(super) const REFUSED_HINT: &str = "It does not say why. A common cause is a home directory there \
     that others may write to: “chmod go-w ~” on the server ends that. The server may also read \
     its keys from another file.";
pub(super) const MLDSA44_HINT: &str = "The server may be too old for this type of key, which needs \
     OpenSSH 10.6 or later. Ed25519 works with older ones. On a server that is new enough, a \
     common cause is a home directory there that others may write to: “chmod go-w ~” ends that.";
pub(super) const MLDSA87_HINT: &str = "The server may be too old for this type of key, which needs \
     OpenSSH 10.7 or later. Ed25519 works with older ones. On a server that is new enough, a \
     common cause is a home directory there that others may write to: “chmod go-w ~” ends that.";

/// What to look at when the server refused a key of this type.
fn refused_hint(algorithm: &Algorithm) -> &'static str {
    match algorithm {
        Algorithm::MlDsa44Ed25519 => MLDSA44_HINT,
        Algorithm::MlDsa87P384 => MLDSA87_HINT,
        _ => REFUSED_HINT,
    }
}

/// What the setup works with outside itself.
#[derive(Clone)]
pub(super) struct Env {
    pub(super) ssh_dir: PathBuf,
    pub(super) home: Option<PathBuf>,
    pub(super) open_keyring: OpenKeyring,
    pub(super) supervisor: Arc<ConnectionSupervisor>,
    pub(super) auth: Arc<dyn Fn(&Hop) -> HopAuth + Send + Sync>,
}

impl Env {
    /// The user's own files and keyring; `None` without a home directory.
    pub(super) fn of_the_user(supervisor: Arc<ConnectionSupervisor>) -> Option<Self> {
        let home = std::env::home_dir().filter(|home| home.is_absolute())?;
        Some(Self {
            ssh_dir: home.join(".ssh"),
            home: Some(home),
            open_keyring: Arc::new(KeyringSource::new),
            supervisor,
            auth: Arc::new(Hop::auth),
        })
    }
}

/// Why `session` cannot be set up, as far as its row tells.
pub(super) fn refusal(session: &SessionConfig, sessions: &[SessionConfig]) -> Option<&'static str> {
    if session.session_type != SessionType::SSH {
        return Some("Only SSH sessions sign in with a key.");
    }
    if hop_params(session).is_err() {
        return Some(
            "The session needs a host and a username first. Edit the session to add them.",
        );
    }
    Account::from_session(session, sessions)
        .is_none()
        .then_some(
            "Its jump host needs a host and a username first. Edit that session to add them.",
        )
}

/// The path of the key `session` signs in with already. Setting up another
/// could replace the passphrase that opens it. Reads the file, off the UI
/// thread.
pub(crate) async fn key_in_use(session: &SessionConfig, home: Option<&Path>) -> Option<String> {
    if session.auth_method != Some(AuthMethod::Key) {
        return None;
    }
    let path = session.key_path.clone()?;
    let file = expand_tilde(&path, home);
    let look = move || matches!(keys::inspect(Path::new(&file)), KeyFile::Key { .. });
    on_runtime_pool(look).await?.then_some(path)
}

/// The steps, in the order they are taken.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Step {
    /// Nothing is running.
    Idle,
    MakeKey,
    SaveKey,
    Connect,
    Install,
    Verify,
    Switch,
}

/// An existing key the first page offers.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Existing {
    pub(super) key: ExistingKey,
    /// Nothing saved opens it.
    pub(super) ask: bool,
    /// Using it saves another session's passphrase for this one.
    pub(super) copies: bool,
}

/// What the first page is built from.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Found {
    pub(super) keyring: bool,
    pub(super) existing: Option<Existing>,
    /// What saving another passphrase would lock.
    pub(super) at_stake: Option<AtStake>,
}

pub(super) enum Protection {
    Generated,
    Typed { passphrase: Secret, save: bool },
    None,
}

pub(super) enum KeyChoice {
    New {
        kind: KeyKind,
        protection: Protection,
    },
    /// With the passphrase the user typed for it, and whether to save it.
    Existing {
        key: ExistingKey,
        typed: Option<(Secret, bool)>,
    },
}

/// The first page's answer.
pub(super) struct Plan {
    pub(super) key: KeyChoice,
    pub(super) by_hand: bool,
}

/// Where a run of the setup ended.
#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    /// Back to the choices; why, unless the user cancelled a prompt.
    Choose(Option<String>),
    /// The user has to add the key; why, if the setup tried.
    AddByHand(Option<String>),
    Unproven {
        reason: String,
        hint: Option<&'static str>,
    },
    /// The key signs in, or was to be taken on trust, but the row is no
    /// longer the one the setup started with, or a connect would not find
    /// the key's passphrase.
    NotSwitched(String),
    Switched,
    /// On the user's word, so the next connect is the proof.
    SwitchedUnproven,
    Cancelled,
}

/// A key on disk whose passphrase a connect will find, or ask for.
#[derive(Clone)]
struct Ready {
    key: ExistingKey,
    public: PublicKey,
    passphrase: Option<Secret>,
    /// The setup saved the passphrase for this session.
    save: bool,
}

pub(super) struct Setup {
    env: Env,
    store: Rc<SessionStore>,
    /// As it was when the setup started.
    session: SessionConfig,
    account: Account,
    work: Work,
    step: watch::Receiver<Step>,
    ready: RefCell<Option<Ready>>,
    /// Held so that the proof finds the jump host's connection pooled.
    conn: RefCell<Option<Arc<SshConnection>>>,
}

impl Setup {
    /// `None` when [`refusal`] has a reason.
    pub(super) fn new(env: Env, store: Rc<SessionStore>, session: SessionConfig) -> Option<Self> {
        let account = Account::from_session(&session, &collect_peer_sessions(&store))?;
        let settings = CredentialSettings::load(&store);
        let (report, step) = watch::channel(Step::Idle);
        let work = Work {
            session_id: session.id,
            account: account.clone(),
            key_path: session.key_path.clone(),
            ssh_dir: env.ssh_dir.clone(),
            home: env.home.clone(),
            passphrases: Passphrases {
                open_keyring: Arc::clone(&env.open_keyring),
                bitwarden_bin: settings.bitwarden_enabled.then_some(settings.bitwarden_bin),
                session_id: session.id.to_string(),
                session_name: session.name.clone(),
            },
            cancel: CancellationToken::new(),
            report: Arc::new(report),
        };
        Some(Self {
            env,
            store,
            session,
            account,
            work,
            step,
            ready: RefCell::default(),
            conn: RefCell::default(),
        })
    }

    pub(super) fn session(&self) -> &SessionConfig {
        &self.session
    }

    pub(super) fn account(&self) -> &Account {
        &self.account
    }

    /// Follows the running step.
    pub(super) fn step(&self) -> watch::Receiver<Step> {
        self.step.clone()
    }

    /// End whatever runs. Nothing is switched after this.
    pub(super) fn cancel(&self) {
        self.work.cancel.cancel();
    }

    #[cfg(test)]
    pub(super) fn cancel_token(&self) -> CancellationToken {
        self.work.cancel.clone()
    }

    fn cancelled(&self) -> bool {
        self.work.cancel.is_cancelled()
    }

    /// The key as the line for `authorized_keys`, and its path.
    pub(super) fn key(&self) -> Option<(String, String)> {
        let ready = self.ready.borrow();
        let ready = ready.as_ref()?;
        Some((keys::public_line(&ready.public), ready.key.path.clone()))
    }

    pub(super) async fn look(&self) -> Found {
        // The session itself has no usable key, or it would not be here.
        let others: Vec<SessionConfig> = collect_peer_sessions(&self.store)
            .into_iter()
            .filter(|other| other.id != self.session.id)
            .collect();
        let in_hand = self.ready.borrow().as_ref().map(|ready| ready.key.clone());
        let work = self.work.clone();
        on_runtime_pool(move || work.look(&others, in_hand))
            .await
            .unwrap_or_default()
    }

    /// Carry out `plan` as far as it goes by itself.
    pub(super) async fn start(&self, plan: Plan) -> Outcome {
        let outcome = self.make_and_install(plan).await;
        self.finished(outcome)
    }

    /// Install the key there is, after a try that failed, and go on.
    pub(super) async fn install_again(&self) -> Outcome {
        let outcome = self.install_and_switch().await;
        self.finished(outcome)
    }

    /// Prove that the key signs in, and switch the session to it.
    pub(super) async fn prove(&self) -> Outcome {
        let outcome = self.prove_and_switch().await;
        self.finished(outcome)
    }

    /// Switch on the user's word that the server has the key.
    pub(super) async fn switch_unproven(&self) -> Outcome {
        let outcome = match self.switch().await {
            Outcome::Switched => Outcome::SwitchedUnproven,
            other => other,
        };
        self.finished(outcome)
    }

    fn finished(&self, outcome: Outcome) -> Outcome {
        self.work.report.send_replace(Step::Idle);
        let outcome = match outcome {
            Outcome::Switched | Outcome::SwitchedUnproven => outcome,
            _ if self.cancelled() => Outcome::Cancelled,
            _ => outcome,
        };
        tracing::info!(session = self.session.id, ?outcome, "key setup");
        outcome
    }

    async fn make_and_install(&self, plan: Plan) -> Outcome {
        let by_hand = plan.by_hand;
        let in_hand = match &plan.key {
            KeyChoice::Existing { key, .. } => self
                .ready
                .borrow()
                .clone()
                .filter(|ready| ready.key == *key),
            KeyChoice::New { .. } => None,
        };
        let ready = match in_hand {
            Some(ready) => ready,
            None => {
                let work = self.work.clone();
                let prepared = on_runtime_pool(move || work.prepare(plan.key)).await;
                match prepared.unwrap_or_else(|| Err(Stopped::because("The setup failed."))) {
                    Ok(ready) => ready,
                    Err(Stopped::Cancelled) => return Outcome::Cancelled,
                    Err(Stopped::Failed(why)) => return Outcome::Choose(Some(why)),
                }
            }
        };
        self.ready.replace(Some(ready));
        if by_hand {
            return Outcome::AddByHand(None);
        }
        self.install_and_switch().await
    }

    async fn install_and_switch(&self) -> Outcome {
        let Some(key) = self.ready.borrow().as_ref().map(|r| r.public.clone()) else {
            return Outcome::Choose(None);
        };
        if self.cancelled() {
            return Outcome::Cancelled;
        }
        match self.install(key).await {
            Ok(()) => self.prove_and_switch().await,
            Err(outcome) => outcome,
        }
    }

    async fn install(&self, key: PublicKey) -> Result<(), Outcome> {
        let report = Arc::clone(&self.work.report);
        let mut session = self.session.clone();
        // Its key cannot be read, or there would be no setup.
        if session.auth_method == Some(AuthMethod::Key) {
            session.auth_method = Some(AuthMethod::Password);
        }
        let installed = self
            .dial(Step::Connect, &session, move |dial, env| async move {
                let auth = dial.auth_with(&*env.auth);
                let conn = dial.connect(&env.supervisor, &auth).await?;
                report.send_replace(Step::Install);
                let installed = key_install::install(&conn, &key).await;
                Ok((conn, installed))
            })
            .await;
        let by_hand = |why: String| Outcome::AddByHand(Some(why));
        match installed {
            Ok((conn, installed)) => {
                self.conn.replace(Some(conn));
                installed.map(|_| ()).map_err(|err| {
                    by_hand(match err {
                        InstallError::Unconfirmed(_) => format!(
                            "The key may be on the server already, but that was not confirmed: \
                             {err}. Verify shows whether it is."
                        ),
                        _ => format!("The key was not installed: {err}."),
                    })
                })
            }
            // The user cancelled a prompt, or the whole setup.
            Err(Failed::Dial(TransportError::Cancelled)) => Err(Outcome::Choose(None)),
            Err(err) => Err(by_hand(format!(
                "Could not connect to install the key: {err}."
            ))),
        }
    }

    async fn prove_and_switch(&self) -> Outcome {
        let Some(Ready {
            key,
            public,
            passphrase,
            ..
        }) = self.ready.borrow().clone()
        else {
            return Outcome::Choose(None);
        };
        let file = self.work.file(&key.path);
        let proven = self
            .dial(Step::Verify, &self.session, move |dial, env| async move {
                let auth = dial.auth_with(&*env.auth);
                let jump = dial.jump.as_ref().zip(auth.jump.as_ref());
                let jump = jump.map(|(hop, auth)| ProofJump {
                    supervisor: &env.supervisor,
                    config: &hop.session,
                    auth,
                });
                let verifier = auth.target.verifier.clone();
                let target = &dial.target.session;
                Ok(key_install::verify(target, &file, passphrase, verifier, jump).await)
            })
            .await;
        let (reason, hint) = match proven {
            Ok(Ok(())) => return self.switch().await,
            Ok(Err(ProofError::JumpHost(TransportError::Cancelled))) => {
                ("The sign-in to the jump host was cancelled.".into(), None)
            }
            Ok(Err(ProofError::JumpHost(err))) => {
                (format!("The jump host could not be used: {err}."), None)
            }
            Ok(Err(ProofError::Refused(note))) => (
                format!("The server refused the key{note}."),
                note.is_empty().then(|| refused_hint(&public.algorithm())),
            ),
            Ok(Err(ProofError::Other(err))) => (format!("{err}."), None),
            Err(err) => (format!("{err}."), None),
        };
        Outcome::Unproven { reason, hint }
    }

    /// Run `call` as a tab of `session` runs its dial, and save the host keys the user
    /// accepts during it. The key is for the account the setup started with,
    /// so a jump host with another address by now is not dialed.
    async fn dial<T, F>(
        &self,
        step: Step,
        session: &SessionConfig,
        call: impl FnOnce(Dial, Env) -> F,
    ) -> Result<T, Failed>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, TransportError>> + Send + 'static,
    {
        self.work.enter(step);
        let dial = Dial::new(session, Some(&self.store)).map_err(Failed::Other)?;
        let jump = dial.jump.as_ref().map(|hop| hop.session.clone());
        if Account::from_session(session, jump.as_slice()).as_ref() != Some(&self.account) {
            return Err(Failed::Other(
                "the address of the jump host changed in the meantime".into(),
            ));
        }
        let trusted = dial.trusted();
        let dialing = spawn_dial(
            self.work.cancel.clone(),
            &trusted,
            call(dial, self.env.clone()),
        );
        let result = dialing.await;
        save_accepted_keys(Some(&self.store), &trusted);
        result
            .map_err(|err| Failed::Other(format!("connect task failed: {err}")))?
            .map_err(Failed::Dial)
    }

    /// Point the row, as it is now, at the key, if a connect finds the
    /// passphrase of just this key: another window's setup of the same
    /// session may have saved its own since. That one stays, or comes back,
    /// when the row is not switched.
    async fn switch(&self) -> Outcome {
        if self.cancelled() {
            return Outcome::Cancelled;
        }
        self.work.enter(Step::Switch);
        let Some(ready) = self.ready.borrow().clone() else {
            return Outcome::Choose(None);
        };
        if let Err(why) = self.row_to_switch() {
            return Outcome::NotSwitched(why);
        }
        let Some(passphrase) = ready.passphrase else {
            return self.switch_row(ready.key.path);
        };
        let passphrases = self.work.passphrases.clone();
        let settled = on_runtime_pool(move || passphrases.settle(&passphrase, ready.save)).await;
        let saved = match settled {
            Some(Ok(saved)) => saved,
            Some(Err(why)) => return Outcome::NotSwitched(why),
            None => return Outcome::NotSwitched("The passphrase could not be checked.".into()),
        };
        match self.switch_row(ready.key.path) {
            Outcome::Switched => {
                saved.keep();
                Outcome::Switched
            }
            Outcome::NotSwitched(why) => {
                let reason = why.clone();
                let undone = on_runtime_pool(move || saved.undo(&reason)).await;
                Outcome::NotSwitched(undone.unwrap_or(why))
            }
            outcome => {
                on_runtime_pool(move || drop(saved)).await;
                outcome
            }
        }
    }

    fn switch_row(&self, path: String) -> Outcome {
        if self.cancelled() {
            return Outcome::Cancelled;
        }
        let mut row = match self.row_to_switch() {
            Ok(row) => row,
            Err(why) => return Outcome::NotSwitched(why),
        };
        row.auth_method = Some(AuthMethod::Key);
        row.key_path = Some(path);
        match self.store.update_session(&row) {
            Ok(()) => Outcome::Switched,
            Err(err) => Outcome::NotSwitched(format!("The session could not be saved: {err}.")),
        }
    }

    /// The row as it is now, if it is still the account of this setup.
    fn row_to_switch(&self) -> Result<SessionConfig, String> {
        let row = self
            .store
            .get_session(self.session.id)
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => {
                    "The session was deleted in the meantime.".to_string()
                }
                err => format!("The session could not be read: {err}."),
            })?;
        let account = Account::from_session(&row, &collect_peer_sessions(&self.store));
        if account.as_ref() != Some(&self.account)
            || row.jump_session_id != self.session.jump_session_id
        {
            return Err("Its host, port, username or jump host changed in the meantime.".into());
        }
        Ok(row)
    }

    /// Whether the keyring still holds the session's password.
    pub(super) async fn password_saved(&self) -> bool {
        let (passphrases, id) = (self.work.passphrases.clone(), self.session.id.to_string());
        on_runtime_pool(move || passphrases.keyring().contains(&id, "password"))
            .await
            .is_some_and(|saved| saved.unwrap_or(false))
    }

    /// Whether a password is still saved after it, one that is found by the
    /// session's name.
    pub(super) async fn forget_password(&self) -> Result<bool, String> {
        let (passphrases, id) = (self.work.passphrases.clone(), self.session.id.to_string());
        match on_runtime_pool(move || passphrases.keyring().delete_entry(&id, "password")).await {
            Some(Ok(())) => Ok(self.password_saved().await),
            Some(Err(err)) => {
                let session = self.session.id;
                tracing::warn!(session, error = %err, "the saved password was not removed");
                Err(format!("Could not remove the saved password: {err}."))
            }
            None => Err("Could not remove the saved password.".into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum Failed {
    #[error("{0}")]
    Dial(TransportError),
    #[error("{0}")]
    Other(String),
}

/// Why [`Work::prepare`] ended early; nothing it did remains.
enum Stopped {
    Cancelled,
    Failed(String),
}

impl Stopped {
    fn because(why: impl Into<String>) -> Self {
        Self::Failed(why.into())
    }

    /// `why` in the words of a page.
    fn key(why: KeyError) -> Self {
        Self::because(match why {
            KeyError::Locked => "The passphrase does not open this key.".to_string(),
            other => format!("The key cannot be used: {other}."),
        })
    }
}

/// The blocking half: the keyring, `bw`, key files and arithmetic.
#[derive(Clone)]
struct Work {
    session_id: i64,
    account: Account,
    /// The row's own, whose file is missing or no key.
    key_path: Option<String>,
    ssh_dir: PathBuf,
    home: Option<PathBuf>,
    passphrases: Passphrases,
    cancel: CancellationToken,
    report: Arc<watch::Sender<Step>>,
}

impl Work {
    fn enter(&self, step: Step) {
        tracing::info!(session = self.session_id, ?step, "key setup");
        self.report.send_replace(step);
    }

    fn file(&self, path: &str) -> String {
        expand_tilde(path, self.home.as_deref())
    }

    /// `in_hand` is the key this setup already has.
    fn look(&self, others: &[SessionConfig], in_hand: Option<ExistingKey>) -> Found {
        let keyring = self.passphrases.keyring().available();
        let home = self.home.as_deref();
        let existing = match in_hand {
            Some(key) => Some(Existing {
                key,
                ask: false,
                copies: false,
            }),
            None => keys::find_existing(&self.account, others, &self.ssh_dir, home).map(|key| {
                let opened = self
                    .passphrases
                    .open(&key, Path::new(&self.file(&key.path)));
                let (ask, copies) = match opened {
                    Ok(Opened::NotEncrypted(_) | Opened::Saved(..)) => (false, false),
                    // It has to be saved for this session too.
                    Ok(Opened::SavedForOther(..)) => (!keyring, keyring),
                    // Any other error shows once the key is chosen.
                    Err(err) => (matches!(err, KeyError::Locked), false),
                };
                Existing { key, ask, copies }
            }),
        };
        let own_path = self.key_path.as_deref();
        // The session may have been another account when the passphrase was
        // saved, so the files of every account count, its own first.
        let files = keys::own_files(&self.account, &self.ssh_dir);
        let files = files.into_iter().chain(keys::made_files(&self.ssh_dir));
        let mut paths: Vec<String> = Vec::new();
        for path in existing
            .iter()
            .map(|existing| existing.key.path.clone())
            .chain(own_path.map(str::to_string))
            .chain(files.map(|file| collapse_tilde(&file, home)))
        {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        Found {
            keyring,
            at_stake: self
                .passphrases
                .at_stake(paths.iter().map(String::as_str), own_path, home),
            existing,
        }
    }

    fn go_on(&self) -> Result<(), Stopped> {
        if self.cancel.is_cancelled() {
            return Err(Stopped::Cancelled);
        }
        Ok(())
    }

    fn prepare(&self, choice: KeyChoice) -> Result<Ready, Stopped> {
        match choice {
            KeyChoice::New { kind, protection } => self.make(kind, protection),
            KeyChoice::Existing { key, typed } => self.take(key, typed),
        }
    }

    fn make(&self, kind: KeyKind, protection: Protection) -> Result<Ready, Stopped> {
        self.enter(Step::MakeKey);
        let (passphrase, save) = match protection {
            Protection::Generated => (Some(keys::generate_passphrase()), true),
            Protection::Typed { passphrase, save } => (Some(passphrase), save),
            Protection::None => (None, false),
        };
        let key = keys::generate(
            kind,
            passphrase.as_deref().map(String::as_str),
            &keys::key_comment(),
        )
        .map_err(|err| Stopped::because(format!("No key was made: {err}.")))?;
        self.go_on()?;

        self.enter(Step::SaveKey);
        let saved = self.settle(passphrase.as_ref(), save)?;
        let file = match keys::write(&self.ssh_dir, &self.account, &key) {
            Ok(file) => file,
            Err(err) => {
                let why = format!("The key file was not written: {err}.");
                return Err(Stopped::Failed(saved.undo(&why)));
            }
        };
        saved.keep();
        let path = collapse_tilde(&file, self.home.as_deref());
        tracing::info!(session = self.session_id, path = %path, "key file written");
        Ok(Ready {
            key: ExistingKey {
                path,
                session: None,
            },
            public: key.public().clone(),
            passphrase,
            save,
        })
    }

    /// Make the existing `key` this session's too.
    fn take(&self, key: ExistingKey, typed: Option<(Secret, bool)>) -> Result<Ready, Stopped> {
        self.enter(Step::SaveKey);
        let file = self.file(&key.path);
        let file = Path::new(&file);
        let (public, passphrase, save) = match typed {
            Some((passphrase, save)) => {
                let public = keys::unlock(file, Some(&passphrase)).map_err(Stopped::key)?;
                (public, Some(passphrase), save)
            }
            None => match self.passphrases.open(&key, file).map_err(Stopped::key)? {
                Opened::NotEncrypted(public) => (public, None, false),
                Opened::Saved(public, passphrase) => (public, Some(passphrase), false),
                Opened::SavedForOther(public, passphrase) => (public, Some(passphrase), true),
            },
        };
        self.go_on()?;
        self.settle(passphrase.as_ref(), save)?.keep();
        Ok(Ready {
            key,
            public,
            passphrase,
            save,
        })
    }

    /// [`Passphrases::settle`] for a key that may have no passphrase; undone
    /// when the setup was cancelled meanwhile.
    fn settle(&self, passphrase: Option<&Secret>, save: bool) -> Result<SavedPassphrase, Stopped> {
        let Some(passphrase) = passphrase else {
            return Ok(SavedPassphrase::default());
        };
        let saved = self
            .passphrases
            .settle(passphrase, save)
            .map_err(Stopped::Failed)?;
        self.go_on()?;
        Ok(saved)
    }
}
