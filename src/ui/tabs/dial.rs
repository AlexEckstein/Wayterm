//! Dialing a saved session: what each hop needs from the store, the dial
//! itself, and the host keys the user accepts on the way. Shared by the SSH
//! tabs (`ssh`) and the key setup (`dialogs::key_setup`).
//!
//! The store is main-thread only, so a [`Dial`] is read from it there and
//! is plain data after that.

use std::future::Future;
use std::sync::Arc;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::TabType;
use super::credentials::credential_manager_with;
use crate::store::SessionStore;
use crate::store::credential_settings::CredentialSettings;
use crate::store::model::{HostKeyPolicy, SessionConfig, SessionHostKey};
use crate::transport::connection::SshConnection;
use crate::transport::credentials::UnlockOnce;
use crate::transport::hostkey::{HostKeyVerifier, SessionKeySet};
use crate::transport::jump;
use crate::transport::supervisor::{ConnectionSupervisor, HopAuth, Keepalive};
use crate::transport::types::TransportError;
use crate::ui::dialogs::{auth, hostkey};

/// One hop of a dial, as its row and the settings are when it is made.
pub(crate) struct Hop {
    pub(crate) session: SessionConfig,
    policy: HostKeyPolicy,
    /// The host keys the session trusts, which one accepted during the dial
    /// joins.
    pub(crate) keys: SessionKeySet,
    credentials: CredentialSettings,
    /// The dial's one request to unlock the keyring, the same for each hop.
    unlock: UnlockOnce,
}

impl Hop {
    fn new(session: &SessionConfig, store: Option<&SessionStore>, unlock: UnlockOnce) -> Self {
        Self {
            unlock,
            policy: session.host_key_policy.clone().unwrap_or_else(|| {
                store.map_or(HostKeyPolicy::Strict, SessionStore::host_key_policy)
            }),
            keys: session_key_set(session, store),
            credentials: store.map(CredentialSettings::load).unwrap_or_default(),
            session: session.clone(),
        }
    }

    /// How the hop authenticates (doc 04): its stored method, its own
    /// credential chain, a prompt-backed host-key check under its own
    /// policy — else the global one, or strict when there is no store to
    /// read that from — trusting its own host keys, the challenge dialog,
    /// and its stored keepalives and compression choice.
    pub(crate) fn auth(&self) -> HopAuth {
        let session = &self.session;
        let verifier =
            HostKeyVerifier::asking(self.policy.clone(), hostkey::host_key_prompt(), None)
                .with_session_keys(self.keys.clone());
        HopAuth {
            method: jump::hop_auth_method(session),
            creds: credential_manager_with(
                session.id,
                &session.name,
                &self.credentials,
                &self.unlock,
            ),
            verifier,
            responder: Some(auth::challenge_responder(
                session.name.clone(),
                hop_account(session),
            )),
            keepalive: Keepalive::from_options(session.ssh_options.as_ref()),
            compression: session.ssh_options.as_ref().is_some_and(|o| o.compression),
        }
    }
}

/// A session's way to its server: directly, or through its jump host
/// (doc 04 §Jump hosts).
pub(crate) struct Dial {
    pub(crate) target: Hop,
    pub(crate) jump: Option<Hop>,
}

/// Each hop's authentication; each authenticates as its own session.
pub(crate) struct DialAuth {
    pub(crate) target: HopAuth,
    pub(crate) jump: Option<HopAuth>,
}

impl Dial {
    /// The jump host is looked up now; `Err` says why there is none.
    pub(crate) fn new(
        session: &SessionConfig,
        store: Option<&SessionStore>,
    ) -> Result<Self, String> {
        let unlock = UnlockOnce::default();
        let jump = match jump_id(session) {
            None => None,
            Some(id) => {
                let store = store.ok_or("Jump session lookup unavailable.")?;
                let hop = resolve_jump_session(store, id)?;
                Some(Hop::new(&hop, Some(store), unlock.clone()))
            }
        };
        Ok(Self {
            target: Hop::new(session, store, unlock),
            jump,
        })
    }

    pub(crate) fn auth(&self) -> DialAuth {
        self.auth_with(&Hop::auth)
    }

    pub(crate) fn auth_with(&self, auth: &dyn Fn(&Hop) -> HopAuth) -> DialAuth {
        DialAuth {
            target: auth(&self.target),
            jump: self.jump.as_ref().map(auth),
        }
    }

    /// Each hop's row id and key set, for [`save_accepted_keys`].
    pub(crate) fn trusted(&self) -> Vec<(i64, SessionKeySet)> {
        std::iter::once(&self.target)
            .chain(&self.jump)
            .map(|hop| (hop.session.id, hop.keys.clone()))
            .collect()
    }

    /// The target's connection; one without a jump host is shared through
    /// `supervisor`.
    pub(crate) async fn connect(
        &self,
        supervisor: &ConnectionSupervisor,
        auth: &DialAuth,
    ) -> Result<Arc<SshConnection>, TransportError> {
        let target = &self.target.session;
        match self.jump.as_ref().zip(auth.jump.as_ref()) {
            Some((jump, jump_auth)) => {
                jump::dial_with_jump(supervisor, &jump.session, jump_auth, target, &auth.target)
                    .await
            }
            None => {
                supervisor
                    .get_or_connect(&jump::hop_params(target)?, &auth.target)
                    .await
            }
        }
    }
}

/// The session `session` dials through. VNC, RDP, local and serial connect
/// elsewhere, so only SSH has one.
pub(super) fn jump_id(session: &SessionConfig) -> Option<i64> {
    session
        .jump_session_id
        .filter(|_| TabType::of(&session.session_type) == TabType::Ssh)
}

/// Run `dial` until it ends or `attempt` is cancelled, which drops it; other
/// attempts on the same host dial for themselves and go on. The prompt
/// closures block until the user answers, so it runs on the blocking pool,
/// never on a reactor worker. A cancel waits for a host-key question already
/// put to the user, since the key they accept joins `trusted`.
pub(crate) fn spawn_dial<T: Send + 'static>(
    attempt: CancellationToken,
    trusted: &[(i64, SessionKeySet)],
    dial: impl Future<Output = Result<T, TransportError>> + Send + 'static,
) -> JoinHandle<Result<T, TransportError>> {
    let trusted: Vec<SessionKeySet> = trusted.iter().map(|(_, keys)| keys.clone()).collect();
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async {
            let cancelled = async {
                attempt.cancelled().await;
                for keys in &trusted {
                    keys.decided().await;
                }
            };
            tokio::select! {
                biased;
                () = cancelled => Err(TransportError::Cancelled),
                result = dial => result,
            }
        })
    })
}

/// `user@host` of the hop `session` describes, as its server's prompts are
/// headed.
fn hop_account(session: &SessionConfig) -> String {
    let part = |value: &Option<String>| value.clone().unwrap_or_default();
    format!("{}@{}", part(&session.username), part(&session.host))
}

/// The host keys `session` trusts, read fresh from its row so a redial
/// after an acceptance never asks again; the tab's copy of the row only
/// when there is no store or no row to read.
fn session_key_set(session: &SessionConfig, store: Option<&SessionStore>) -> SessionKeySet {
    let stored: Option<Vec<SessionHostKey>> = match store.map(|s| s.get_session(session.id)) {
        Some(Ok(row)) => row.host_keys,
        _ => session.host_keys.clone(),
    };
    SessionKeySet::new(stored.unwrap_or_default())
}

/// Save to each hop's row the keys its session was told to trust during
/// the dial (doc 04 §Host key verification). Main thread only, like the
/// store.
pub(crate) fn save_accepted_keys(store: Option<&SessionStore>, trusted: &[(i64, SessionKeySet)]) {
    for (session_id, keys) in trusted {
        let added = keys.added();
        if added.is_empty() {
            continue;
        }
        let why = match store.map(|store| store.add_session_host_keys(*session_id, &added)) {
            Some(Ok(_)) => continue,
            Some(Err(err)) => err.to_string(),
            None => "no session store".to_string(),
        };
        tracing::warn!(
            session = *session_id,
            reason = %why,
            "the host key accepted for the session was not saved"
        );
    }
}

/// Look one jump host up by id. `Err` names a deleted host, or one that is
/// not an SSH session; the store's own `QueryReturnedNoRows` never reaches
/// the UI.
fn resolve_jump_session(store: &SessionStore, jump_id: i64) -> Result<SessionConfig, String> {
    let jump = store
        .get_session(jump_id)
        .map_err(|_| format!("Jump session no longer exists (id {jump_id})."))?;
    if !jump.session_type.can_be_jump_host() {
        return Err(format!(
            "Jump session “{}” is not an SSH session.",
            jump.name
        ));
    }
    Ok(jump)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::model::SessionType;

    #[test]
    fn a_dial_jumps_only_for_ssh_with_a_jump_host() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let bastion = store
            .insert_session(&SessionConfig {
                name: "bastion".into(),
                ..Default::default()
            })
            .expect("insert");
        let session = |session_type, jump_session_id| SessionConfig {
            session_type,
            jump_session_id,
            ..Default::default()
        };
        let jump = |session: &SessionConfig| {
            let dial = Dial::new(session, Some(&store)).expect("a dial");
            dial.jump.map(|hop| hop.session.name)
        };
        let jumped = session(SessionType::SSH, Some(bastion));
        assert_eq!(jump(&jumped).as_deref(), Some("bastion"));
        assert_eq!(jump(&session(SessionType::SSH, None)), None);
        for other in [
            SessionType::RDP,
            SessionType::VNC,
            SessionType::Serial,
            SessionType::LocalShell,
        ] {
            assert_eq!(jump(&session(other, Some(bastion))), None);
        }
        assert!(Dial::new(&jumped, None).is_err(), "nowhere to look it up");
    }

    /// The session dialog refuses to pick one; a stored row may still name it.
    #[test]
    fn a_jump_host_must_be_an_ssh_session() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let screen = store
            .insert_session(&SessionConfig {
                name: "screen".into(),
                session_type: SessionType::VNC,
                ..Default::default()
            })
            .expect("insert");
        let session = SessionConfig {
            jump_session_id: Some(screen),
            ..Default::default()
        };
        let Err(why) = Dial::new(&session, Some(&store)) else {
            panic!("dialed through a VNC session");
        };
        assert_eq!(why, "Jump session “screen” is not an SSH session.");
    }

    #[tokio::test]
    async fn a_cancelled_attempt_drops_its_dial() {
        let attempt = CancellationToken::new();
        let held = Arc::new(());
        let probe = Arc::downgrade(&held);
        let dial = spawn_dial(attempt.clone(), &[], async move {
            let _held = held;
            std::future::pending::<Result<(), _>>().await
        });
        attempt.cancel();
        assert!(matches!(
            dial.await.expect("the dial's task"),
            Err(TransportError::Cancelled)
        ));
        assert!(probe.upgrade().is_none(), "the dial runs on");
    }

    /// The user is still reading the changed-key question when the attempt
    /// is cancelled: what they accept is there to save once the dial ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_waits_for_an_open_host_key_question() {
        use russh::keys::PrivateKey;
        use russh::keys::ssh_key::private::Ed25519Keypair;

        use crate::transport::hostkey::{HostKeyDecision, HostKeyFacts};

        let dir = tempfile::tempdir().unwrap();
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (answer, answer_rx) = std::sync::mpsc::channel();
        let (asked_tx, answer_rx) = (
            std::sync::Mutex::new(asked_tx),
            std::sync::Mutex::new(answer_rx),
        );
        let keys = SessionKeySet::new([host_key("OLD")]);
        let verifier = HostKeyVerifier::asking(
            HostKeyPolicy::Strict,
            Arc::new(move |_, _| {
                asked_tx.lock().unwrap().send(()).unwrap();
                answer_rx.lock().unwrap().recv().unwrap()
            }),
            Some(Arc::from(dir.path().join("known_hosts"))),
        )
        .with_session_keys(keys.clone());
        let attempt = CancellationToken::new();
        let dial = spawn_dial(attempt.clone(), &[(1, keys.clone())], async move {
            // As russh does: the check runs in the session's own task.
            tokio::spawn(async move {
                let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
                let facts = HostKeyFacts {
                    host: "box.test".into(),
                    port: 22,
                    key_type: "ssh-ed25519".into(),
                    fingerprint_sha256: String::new(),
                };
                verifier.verify(&facts, key.public_key())
            });
            std::future::pending::<Result<(), _>>().await
        });
        tokio::task::block_in_place(|| asked.recv()).expect("the question");
        attempt.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!dial.is_finished(), "the cancel overtook the question");

        answer.send(HostKeyDecision::AcceptAndSaveSession).unwrap();
        assert!(matches!(
            dial.await.expect("the dial's task"),
            Err(TransportError::Cancelled)
        ));
        assert_eq!(keys.added().len(), 1, "the accepted key was lost");
    }

    #[test]
    fn each_hop_is_named_by_its_own_account() {
        let hop = |host: &str| SessionConfig {
            username: Some("alex".into()),
            host: Some(host.into()),
            ..Default::default()
        };
        assert_eq!(hop_account(&hop("bastion")), "alex@bastion");
        assert_eq!(hop_account(&hop("web1.lan")), "alex@web1.lan");
    }

    fn host_key(key: &str) -> SessionHostKey {
        SessionHostKey {
            key_type: "ssh-ed25519".to_string(),
            key: key.to_string(),
        }
    }

    /// A hop's verifier trusts the keys its row holds now, not those of the
    /// tab's older copy of the row, so a redial after an acceptance does
    /// not ask again; without a store or a row, the copy is all there is.
    #[test]
    fn a_hop_trusts_the_keys_its_row_holds_now() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let stale = SessionConfig {
            name: "web".to_string(),
            host_keys: Some(vec![host_key("OLD")]),
            ..Default::default()
        };
        let id = store.insert_session(&stale).expect("insert");
        store
            .add_session_host_keys(id, &[host_key("NEW")])
            .expect("accept a key");
        let stale = SessionConfig { id, ..stale };

        assert_eq!(
            session_key_set(&stale, Some(&store)).keys(),
            [host_key("OLD"), host_key("NEW")]
        );
        assert_eq!(session_key_set(&stale, None).keys(), [host_key("OLD")]);
        let unsaved = SessionConfig {
            id: id + 1,
            ..stale.clone()
        };
        assert_eq!(
            session_key_set(&unsaved, Some(&store)).keys(),
            [host_key("OLD")]
        );
    }

    /// What each hop's session gained during the dial goes to that hop's
    /// own row — the jump host's to the jump host's — and a hop that
    /// gained nothing leaves its row alone.
    #[test]
    fn accepted_keys_are_saved_to_each_hops_own_row() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let target = store
            .insert_session(&SessionConfig::default())
            .expect("insert target");
        let jump = store
            .insert_session(&SessionConfig::default())
            .expect("insert jump");
        let untouched = store
            .insert_session(&SessionConfig {
                host_keys: Some(vec![host_key("KEPT")]),
                ..Default::default()
            })
            .expect("insert");

        let target_keys = SessionKeySet::new([host_key("SEEDED")]);
        let jump_keys = SessionKeySet::default();
        target_keys.add(host_key("T"));
        jump_keys.add(host_key("J"));
        let quiet = SessionKeySet::new([host_key("KEPT")]);
        save_accepted_keys(
            Some(&store),
            &[(target, target_keys), (jump, jump_keys), (untouched, quiet)],
        );

        let keys = |id| store.get_session(id).expect("row").host_keys;
        assert_eq!(
            keys(target),
            Some(vec![host_key("T")]),
            "only what it gained"
        );
        assert_eq!(keys(jump), Some(vec![host_key("J")]));
        assert_eq!(keys(untouched), Some(vec![host_key("KEPT")]));
        // No store, or a deleted row: nothing to write to, no panic.
        let gained = SessionKeySet::default();
        gained.add(host_key("X"));
        save_accepted_keys(None, &[(target, gained.clone())]);
        save_accepted_keys(Some(&store), &[(target + 99, gained)]);
    }

    #[test]
    fn jump_resolution_reports_a_deleted_jump_host() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let jump_id = store
            .insert_session(&SessionConfig {
                name: "bastion".to_string(),
                host: Some("bastion.test".to_string()),
                username: Some("jump".to_string()),
                ..Default::default()
            })
            .expect("insert jump host");
        let resolved = resolve_jump_session(&store, jump_id).expect("jump host exists");
        assert_eq!(resolved.name, "bastion");

        // A deleted jump host is a connect error naming the loss, never a
        // dial to the wrong place.
        store.delete_session(jump_id).expect("delete jump host");
        let err = resolve_jump_session(&store, jump_id).unwrap_err();
        assert!(
            err.contains("no longer exists"),
            "must name the loss, got: {err}"
        );
        assert!(err.contains(&jump_id.to_string()), "must name the id");
    }
}
