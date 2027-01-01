//! The chain against an in-process russh server whose methods, passwords,
//! keys and challenge rounds each test scripts. Agents and key files live
//! in temp directories, keyrings in memory.

use std::collections::VecDeque;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use russh::keys::PublicKey;
use russh::keys::ssh_key::LineEnding;
use russh::server::{self, Auth, PublicKeyOffer, Response, VerifiedPublicKey};

use super::identities::tests::{random_key, random_rsa_key, serve_agent};
use super::*;
use crate::store::model::HostKeyPolicy;
use crate::transport::connection::{AuthMethod, SshConnection};
use crate::transport::credentials::tests::{
    FakeKeyring, MockSource, NAME_ONLY_PASSWORD, keyring, logged_line, secret,
};
use crate::transport::credentials::{CredentialSource, PromptSource};
use crate::transport::hostkey::{HostKeyDecision, HostKeyVerifier};

#[test]
fn method_kinds_display_their_wire_names() {
    let names: Vec<String> = [
        AuthMethodKind::Agent,
        AuthMethodKind::PublicKey,
        AuthMethodKind::Password,
        AuthMethodKind::KeyboardInteractive,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        names,
        ["agent", "publickey", "password", "keyboard-interactive"]
    );
}

#[test]
fn auth_config_debug_redacts_secrets() {
    let creds = manager(vec![MockSource::boxed("keyring", Some(b"hunter2"))]);
    let config = AuthConfig {
        credentials: &creds,
        key_path: Some("/tmp/key".into()),
        key_passphrase: Some(Zeroizing::new(b"supersecret".to_vec())),
        try_agent: true,
        try_password: true,
        try_keyboard_interactive: true,
        challenge_responder: Some(Arc::new(|_| None)),
    };
    let debug = format!("{config:?}");
    assert!(debug.contains("[REDACTED]"), "{debug}");
    assert!(!debug.contains("supersecret") && !debug.contains("hunter2"));
}

// ---------------------------------------------------------------------------
// The scripted server and user
// ---------------------------------------------------------------------------

const PASSWORD: MethodKind = MethodKind::Password;
const KEY: MethodKind = MethodKind::PublicKey;
const KBD: MethodKind = MethodKind::KeyboardInteractive;

/// What happened, in order, on the server and at the user's prompts.
type Log = Arc<Mutex<Vec<String>>>;

/// One challenge round: its prompts, and the answers that pass it.
type Round = (Vec<(&'static str, bool)>, Vec<&'static str>);

fn ask(prompt: &'static str, answer: &'static str) -> Round {
    (vec![(prompt, false)], vec![answer])
}

#[derive(Clone, Default)]
struct Script {
    offers: Vec<MethodKind>,
    password: &'static str,
    /// Methods still required after the right password.
    then: Option<MethodKind>,
    /// Stop offering a method once it has rejected something.
    drops_rejected: bool,
    accepts_key: Option<PublicKey>,
    /// Methods still required after the accepted key.
    then_after_key: Option<MethodKind>,
    /// The key accepted next, when a key is what is still required.
    second_key: Option<PublicKey>,
    /// The hash an accepted RSA key must be offered with.
    rsa_hash: Option<HashAlg>,
    /// What `server-sig-algs` says of RSA; by default it is not sent.
    rsa_sig_algs: Option<Vec<Option<HashAlg>>>,
    /// Sent with every round.
    name: &'static str,
    instructions: &'static str,
    /// Without any, keyboard-interactive fails before it asks.
    rounds: Vec<Round>,
    /// It also does until the password was accepted.
    asks_after_password: bool,
    /// Ask again within the exchange instead of failing it.
    repeats_round: bool,
}

struct Server {
    script: Script,
    offers: MethodSet,
    round: usize,
    log: Log,
}

impl Server {
    fn log(&self, entry: impl Into<String>) {
        self.log.lock().unwrap().push(entry.into());
    }

    fn reject(&mut self, method: MethodKind) -> Auth {
        if self.script.drops_rejected {
            self.offers.remove(method);
        }
        Auth::Reject {
            proceed_with_methods: Some(self.offers.clone()),
            partial_success: false,
        }
    }

    fn round(&self) -> Auth {
        let prompts: Vec<_> = self.script.rounds[self.round]
            .0
            .iter()
            .map(|(prompt, echo)| ((*prompt).into(), *echo))
            .collect();
        Auth::Partial {
            name: self.script.name.into(),
            instructions: self.script.instructions.into(),
            prompts: prompts.into(),
        }
    }
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        self.log(format!("password {password}"));
        if password != self.script.password {
            return Ok(self.reject(PASSWORD));
        }
        Ok(match self.script.then {
            None => Auth::Accept,
            Some(method) => {
                self.offers = MethodSet::from(&[method][..]);
                Auth::Reject {
                    proceed_with_methods: Some(self.offers.clone()),
                    partial_success: true,
                }
            }
        })
    }

    async fn auth_publickey_offered(
        &mut self,
        _: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.log(match offer.algorithm {
            Algorithm::Rsa { .. } => offer.algorithm.as_str(),
            _ => "key",
        });
        let accepted = self.script.accepts_key.as_ref();
        let wrong_hash =
            matches!(offer.algorithm, Algorithm::Rsa { hash } if *hash != self.script.rsa_hash);
        if !wrong_hash && accepted.is_some_and(|key| key.key_data() == offer.public_key.key_data())
        {
            return Ok(Auth::Accept);
        }
        Ok(self.reject(KEY))
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        _: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let Some(method) = self.script.then_after_key.take() else {
            return Ok(Auth::Accept);
        };
        self.script.accepts_key = self.script.second_key.take();
        self.offers = MethodSet::from(&[method][..]);
        Ok(Auth::Reject {
            proceed_with_methods: Some(self.offers.clone()),
            partial_success: true,
        })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        response: Option<Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let Some(response) = response else {
            self.round = 0;
            let too_early = self.script.asks_after_password && self.offers.contains(&PASSWORD);
            return Ok(match self.script.rounds.is_empty() || too_early {
                true => self.reject(KBD),
                false => self.round(),
            });
        };
        let answers: Vec<String> = response
            .map(|answer| String::from_utf8(answer.to_vec()).unwrap())
            .collect();
        self.log(format!("kbd [{}]", answers.join(", ")));
        if answers != self.script.rounds[self.round].1 {
            return Ok(if self.script.repeats_round {
                self.round()
            } else {
                self.reject(KBD)
            });
        }
        self.round += 1;
        Ok(if self.round == self.script.rounds.len() {
            Auth::Accept
        } else {
            self.round()
        })
    }
}

/// A connected, unauthenticated session with a server running `script`.
async fn connect(script: Script, log: &Log) -> SshConnection {
    let mut config = server::Config::default();
    config.methods = MethodSet::from(&script.offers[..]);
    config.auth_rejection_time = std::time::Duration::ZERO;
    config.keys = vec![random_key()];
    // russh sends its key preference as `server-sig-algs`, to a client that
    // asks for the extension.
    let mut client_config = russh::client::Config::default();
    match &script.rsa_sig_algs {
        Some(hashes) => {
            let rsa = hashes.iter().map(|hash| Algorithm::Rsa { hash: *hash });
            config.preferred.key = [Algorithm::Ed25519].into_iter().chain(rsa).collect();
        }
        None => {
            let kex = client_config.preferred.kex.iter().copied();
            client_config.preferred.kex = kex
                .filter(|name| *name != russh::kex::EXTENSION_SUPPORT_AS_CLIENT)
                .collect();
        }
    }
    let config = Arc::new(config);
    let handler = Server {
        offers: MethodSet::from(&script.offers[..]),
        script,
        round: 0,
        log: Arc::clone(log),
    };
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        if let Ok(session) = server::run_stream(config, theirs, handler).await {
            let _ = session.await;
        }
    });
    let accept = Arc::new(|_: &_| HostKeyDecision::Accept);
    let verifier = HostKeyVerifier::new(HostKeyPolicy::Off, accept, None);
    let client = AppClientHandler::new("server.test".into(), 22, verifier);
    let handle = russh::client::connect_stream(Arc::new(client_config), ours, client)
        .await
        .expect("connect to the in-process server");
    SshConnection::new(handle, "server.test".into(), 22, "user".into())
}

fn manager(sources: Vec<Box<dyn CredentialSource>>) -> CredentialManager {
    CredentialManager::for_session("42", sources)
}

/// One sign-in: the server's script, what the user answers at the
/// credential prompt and at each dialog (`None` cancels; running out
/// panics), and the session's sources and keys.
#[derive(Default)]
struct Attempt {
    script: Script,
    sources: Vec<Box<dyn CredentialSource>>,
    identities: Identities,
    prompt: Option<Option<&'static str>>,
    dialogs: Vec<Option<&'static str>>,
    kbd_session: bool,
    agent_session: bool,
    /// The key file of a key session.
    key_path: Option<PathBuf>,
}

impl Attempt {
    /// The result, and the log: `password x`, `key` and `kbd [x]` as the
    /// server got them, `prompt` and `dialog <text>` as the user did, the
    /// latter `own dialog <text>` when it is not the server that asks.
    async fn run(self) -> (Result<(), TransportError>, Vec<String>) {
        let log = Log::default();
        let conn = connect(self.script, &log).await;

        let (prompt, prompted) = (self.prompt, Arc::clone(&log));
        let mut sources = self.sources;
        sources.push(Box::new(PromptSource::new(Arc::new(move |_, _| {
            prompted.lock().unwrap().push("prompt".into());
            prompt
                .expect("the user was asked for the password")
                .map(|answer| secret(answer.as_bytes()))
        }))));
        let creds = manager(sources).with_identities(self.identities);

        let (answers, shown) = (Mutex::new(VecDeque::from(self.dialogs)), Arc::clone(&log));
        let responder: ChallengeResponder = Arc::new(move |challenge| {
            let (dialog, name) = match &challenge.asker {
                Asker::Wayterm => ("own dialog", None),
                Asker::Server { name } => ("dialog", name.as_deref()),
            };
            let prompts = challenge.prompts.iter().map(|p| p.prompt.trim());
            let texts: Vec<&str> = name
                .into_iter()
                .chain(challenge.instructions.as_deref())
                .chain(prompts)
                .collect();
            let text = texts.join(" + ");
            shown.lock().unwrap().push(format!("{dialog} {text}"));
            let answer = answers.lock().unwrap().pop_front();
            answer
                .unwrap_or_else(|| panic!("unexpected dialog: {text}"))
                .map(|answers| {
                    let own = |answer: &str| Zeroizing::new(answer.to_string());
                    answers.split('|').map(own).collect()
                })
        });

        let method = match (self.kbd_session, self.agent_session, self.key_path) {
            (true, ..) => AuthMethod::KeyboardInteractive,
            (_, true, _) => AuthMethod::Agent,
            (.., Some(path)) => AuthMethod::Key {
                path: path.to_str().unwrap().into(),
                passphrase: None,
            },
            _ => AuthMethod::Password(String::new()),
        };
        let result = conn.authenticate(&method, &creds, Some(responder)).await;
        let log = log.lock().unwrap().clone();
        (result, log)
    }
}

fn keyring_with(password: &[u8]) -> Arc<FakeKeyring> {
    let fake = Arc::new(FakeKeyring::default());
    keyring(&fake)
        .store("42", "prod-db", "password", &secret(password))
        .unwrap();
    fake
}

fn saved_in(fake: &Arc<FakeKeyring>) -> Option<String> {
    let found = keyring(fake).lookup("42", "password")?;
    Some(String::from_utf8(found.to_vec()).unwrap())
}

fn failure(result: Result<(), TransportError>) -> String {
    match result {
        Err(TransportError::AuthFailed(reason)) => reason,
        other => panic!("expected AuthFailed, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The saved password and keyboard-interactive
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_saved_password_answers_a_keyboard_interactive_only_server() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KEY, KBD],
            // sshd with PAM ends the exchange with a round of no prompts.
            rounds: vec![ask("Password: ", "right"), (vec![], vec![])],
            ..Script::default()
        },
        sources: vec![Box::new(keyring(&keyring_with(b"right")))],
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["kbd [right]", "kbd []"]);
}

/// The password is for the first round only, and only if that round asks
/// for it alone and hidden.
#[tokio::test]
async fn other_prompts_never_get_the_saved_password() {
    let rounds: [(Vec<Round>, &[&str]); 5] = [
        (
            vec![ask("Verification code: ", "123456")],
            &["dialog Verification code:", "kbd [123456]"],
        ),
        (
            vec![ask("One-time password: ", "123456")],
            &["dialog One-time password:", "kbd [123456]"],
        ),
        (
            vec![(vec![("Password: ", true)], vec!["123456"])],
            &["dialog Password:", "kbd [123456]"],
        ),
        (
            vec![(
                vec![("Password: ", false), ("Code: ", false)],
                vec!["right", "123456"],
            )],
            &["dialog Password: + Code:", "kbd [right, 123456]"],
        ),
        (
            vec![ask("Code: ", "123456"), ask("Password: ", "right")],
            &[
                "dialog Code:",
                "kbd [123456]",
                "dialog Password:",
                "kbd [right]",
            ],
        ),
    ];
    for (rounds, expected) in rounds {
        let dialogs = match rounds.as_slice() {
            [(prompts, _)] if prompts.len() == 2 => vec![Some("right|123456")],
            _ => vec![Some("123456"), Some("right")],
        };
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds,
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&keyring_with(b"right")))],
            dialogs,
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(log, expected);
    }
}

#[tokio::test]
async fn the_code_after_the_saved_password_is_the_users() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KBD],
            rounds: vec![ask("Password: ", "right"), ask("Code: ", "123456")],
            ..Script::default()
        },
        sources: vec![Box::new(keyring(&keyring_with(b"right")))],
        dialogs: vec![Some("123456")],
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["kbd [right]", "dialog Code:", "kbd [123456]"]);
}

/// The server's own prompt takes the place of the re-prompt, also when the
/// server stops offering the method that rejected the password, which must
/// not read as "never offered".
#[tokio::test]
async fn a_rejected_password_is_not_sent_again() {
    for drops_rejected in [false, true] {
        let fake = keyring_with(b"stale");
        let (result, log) = Attempt {
            script: Script {
                offers: vec![PASSWORD, KBD],
                password: "unknown",
                drops_rejected,
                rounds: vec![ask("Password: ", "right")],
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some("right")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(log, ["password stale", "dialog Password:", "kbd [right]"]);
        assert_eq!(saved_in(&fake).as_deref(), Some("right"));
    }
}

/// OpenSSH without PAM offers keyboard-interactive and has nothing to ask.
#[tokio::test]
async fn a_server_that_offers_to_ask_but_does_not_leaves_the_retry() {
    let run = async |answer, drops_rejected| {
        let fake = keyring_with(b"stale");
        let (result, log) = Attempt {
            script: Script {
                offers: vec![PASSWORD, KBD],
                password: "right",
                drops_rejected,
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some(answer)],
            ..Attempt::default()
        }
        .run()
        .await;
        (result, log, saved_in(&fake).unwrap())
    };
    let retry = |answer| {
        let sent = format!("password {answer}");
        ["password stale", "own dialog Password (retry):", &sent].map(String::from)
    };
    let (result, log, saved) = run("right", false).await;
    result.unwrap();
    assert_eq!(log, retry("right"));
    assert_eq!(saved, "right");

    let (result, log, saved) = run("typo", false).await;
    assert!(failure(result).starts_with("password: rejected after retry"));
    assert_eq!(log, retry("typo"));
    assert_eq!(saved, "stale");

    let (result, log, _) = run("right", true).await;
    failure(result);
    assert_eq!(log, ["password stale"], "it takes no other password");
}

#[tokio::test]
async fn a_password_corrected_at_the_retry_is_followed_by_the_second_factor() {
    for (code, saved) in [("123456", "right"), ("000000", "stale")] {
        let fake = keyring_with(b"stale");
        let (result, log) = Attempt {
            script: Script {
                offers: vec![PASSWORD, KBD],
                password: "right",
                then: Some(KBD),
                rounds: vec![ask("Code: ", "123456")],
                asks_after_password: true,
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some("right"), Some(code)],
            ..Attempt::default()
        }
        .run()
        .await;
        assert_eq!(result.is_ok(), saved == "right");
        let sent = format!("kbd [{code}]");
        assert_eq!(
            log,
            [
                "password stale",
                "own dialog Password (retry):",
                "password right",
                "dialog Code:",
                &sent
            ]
        );
        assert_eq!(saved_in(&fake).as_deref(), Some(saved));
    }
}

#[tokio::test]
async fn only_repeated_wrong_passwords_hint_at_a_lockout() {
    let kbd = |offers: &[MethodKind], then| Script {
        offers: offers.to_vec(),
        password: "right",
        then,
        rounds: vec![ask("Password: ", "right")],
        ..Script::default()
    };
    let no_prompt = Script {
        drops_rejected: true,
        rounds: Vec::new(),
        ..kbd(&[PASSWORD, KBD], None)
    };
    for (script, saved, dialogs, hint) in [
        (password_server(), "stale", vec![Some("typo")], true),
        (
            kbd(&[PASSWORD, KBD], None),
            "stale",
            vec![Some("typo")],
            true,
        ),
        (kbd(&[KBD], None), "stale", vec![Some("typo")], true),
        (no_prompt, "stale", vec![], false),
        (
            kbd(&[PASSWORD], Some(KBD)),
            "right",
            vec![Some("typo")],
            false,
        ),
    ] {
        let context = format!("{:?}", script.offers);
        let fake = keyring_with(saved.as_bytes());
        let (result, _) = Attempt {
            script,
            sources: vec![Box::new(keyring(&fake))],
            dialogs,
            ..Attempt::default()
        }
        .run()
        .await;
        let reason = failure(result);
        let hinted = reason.contains("refuse even the right one");
        assert_eq!(hinted, hint, "{context}: {reason}");
    }
}

#[tokio::test]
async fn an_accepted_password_is_not_sent_again_for_the_second_factor() {
    let fake = keyring_with(b"right");
    let (result, log) = Attempt {
        script: Script {
            offers: vec![PASSWORD],
            password: "right",
            then: Some(KBD),
            rounds: vec![ask("LDAP password: ", "second")],
            ..Script::default()
        },
        sources: vec![Box::new(keyring(&fake))],
        dialogs: vec![Some("second")],
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(
        log,
        ["password right", "dialog LDAP password:", "kbd [second]"]
    );
    assert_eq!(saved_in(&fake).as_deref(), Some("right"));
}

#[tokio::test]
async fn a_keyboard_interactive_session_asks_the_user() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KBD],
            rounds: vec![ask("Password: ", "right")],
            ..Script::default()
        },
        sources: vec![Box::new(keyring(&keyring_with(b"right")))],
        dialogs: vec![Some("right")],
        kbd_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["dialog Password:", "kbd [right]"]);
}

#[tokio::test]
async fn a_round_shows_the_servers_name_and_instructions() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KBD],
            name: "Example\u{1b} 2FA",
            instructions: "Open the app.\r\n",
            rounds: vec![ask("Code\u{202e}: ", "123456")],
            ..Script::default()
        },
        dialogs: vec![Some("123456")],
        kbd_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(
        log,
        ["dialog Example 2FA + Open the app. + Code:", "kbd [123456]"]
    );
}

#[tokio::test]
async fn too_many_prompts_fail_the_method_without_a_dialog() {
    for kbd_session in [false, true] {
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds: vec![(vec![("Password: ", false); 17], vec![])],
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&keyring_with(b"right")))],
            kbd_session,
            ..Attempt::default()
        }
        .run()
        .await;
        let reason = failure(result);
        assert!(reason.contains("17 prompts"), "{reason}");
        assert!(log.is_empty(), "{log:?}");
    }
}

/// Whether the saved password answers is decided on the prompt as sent.
#[tokio::test]
async fn cleaning_a_prompt_does_not_change_who_answers_it() {
    let hidden_code: &str =
        Box::leak(format!("Password{0} and one-time code{0}:", " .".repeat(1000)).into_boxed_str());
    for (prompt, automatic) in [
        ("\u{1b}Password:\u{7} ", true),
        ("Welcome.\r\nPassword: ", true),
        (hidden_code, false),
        ("New\u{1b}password: ", false),
    ] {
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds: vec![ask(prompt, "right")],
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&keyring_with(b"right")))],
            dialogs: vec![Some("right")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(log.len() == 1, automatic, "{log:?}");
    }
}

/// The credential prompt takes the round, so its keyring hint shows; no
/// second dialog follows.
#[tokio::test]
async fn an_unsaved_password_is_asked_for_once() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KBD],
            rounds: vec![ask("Password: ", "right")],
            ..Script::default()
        },
        prompt: Some(Some("right")),
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["prompt", "kbd [right]"]);
}

#[tokio::test]
async fn a_server_that_takes_no_password_is_not_worth_a_prompt() {
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KEY],
            ..Script::default()
        },
        ..Attempt::default()
    }
    .run()
    .await;
    let reason = failure(result);
    assert!(reason.contains("accepts publickey"), "{reason}");
    assert!(log.is_empty(), "{log:?}");
}

// ---------------------------------------------------------------------------
// Replacing a stale saved password
// ---------------------------------------------------------------------------

fn password_server() -> Script {
    Script {
        offers: vec![PASSWORD, KEY],
        password: "right",
        ..Script::default()
    }
}

#[tokio::test]
async fn a_corrected_password_replaces_the_saved_one() {
    let fake = keyring_with(b"stale");
    let (result, log) = Attempt {
        script: password_server(),
        sources: vec![Box::new(keyring(&fake))],
        dialogs: vec![Some("right")],
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(
        log,
        [
            "password stale",
            "own dialog Password (retry):",
            "password right"
        ]
    );
    assert_eq!(saved_in(&fake).as_deref(), Some("right"));
    assert_eq!(fake.len(), 1);
}

/// Keyboard-interactive alone: the user gets an exchange of their own. A
/// server that repeats its prompt within the first one has not said that it
/// rejected the saved password.
#[tokio::test]
async fn a_password_corrected_at_a_challenge_replaces_a_rejected_one() {
    for (repeats_round, saved) in [(false, "right"), (true, "stale")] {
        let fake = keyring_with(b"stale");
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds: vec![ask("Password: ", "right"), ask("Code: ", "123456")],
                repeats_round,
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some("right"), Some("123456")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(
            log,
            [
                "kbd [stale]",
                "dialog Password:",
                "kbd [right]",
                "dialog Code:",
                "kbd [123456]"
            ]
        );
        assert_eq!(saved_in(&fake).as_deref(), Some(saved));
    }
}

#[tokio::test]
async fn a_second_password_does_not_replace_the_saved_one() {
    for second_prompt in ["LDAP password: ", "Password: "] {
        let fake = keyring_with(b"right");
        let (result, _) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds: vec![ask("Password: ", "right"), ask(second_prompt, "second")],
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some("second")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(saved_in(&fake).as_deref(), Some("right"), "{second_prompt}");
    }
}

#[tokio::test]
async fn a_one_time_password_is_the_users_and_is_not_saved() {
    for prompt in ["TOTP password: ", "HOTP password: "] {
        let fake = keyring_with(b"right");
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KBD],
                rounds: vec![ask(prompt, "123456")],
                ..Script::default()
            },
            sources: vec![Box::new(keyring(&fake))],
            dialogs: vec![Some("123456")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(
            log,
            [format!("dialog {}", prompt.trim()), "kbd [123456]".into()]
        );
        assert_eq!(saved_in(&fake).as_deref(), Some("right"));
    }
}

/// Neither a correction that fails nor one whose second factor does.
#[tokio::test]
async fn a_failed_sign_in_leaves_the_saved_password() {
    let second_factor = Script {
        then: Some(KBD),
        rounds: vec![ask("Code: ", "123456")],
        ..password_server()
    };
    for (script, dialogs) in [
        (password_server(), vec![Some("typo")]),
        (second_factor, vec![Some("right"), Some("000000")]),
    ] {
        let fake = keyring_with(b"stale");
        let (result, _) = Attempt {
            script,
            sources: vec![Box::new(keyring(&fake))],
            dialogs,
            ..Attempt::default()
        }
        .run()
        .await;
        failure(result);
        assert_eq!(saved_in(&fake).as_deref(), Some("stale"));
    }
}

#[tokio::test]
async fn a_password_the_keyring_did_not_supply_is_not_saved() {
    let typed = (None, Some(Some("typo")));
    let bitwarden = (Some(MockSource::boxed("bitwarden", Some(b"stale"))), None);
    for (other_source, prompt) in [typed, bitwarden] {
        let fake = Arc::new(FakeKeyring::default());
        let mut sources: Vec<Box<dyn CredentialSource>> = vec![Box::new(keyring(&fake))];
        sources.extend(other_source);
        let (result, _) = Attempt {
            script: password_server(),
            sources,
            prompt,
            dialogs: vec![Some("right")],
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(fake.len(), 0);
    }
}

#[tokio::test]
async fn another_tools_item_keeps_its_password() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"stale");
    let (result, _) = Attempt {
        script: password_server(),
        sources: vec![Box::new(keyring(&fake))],
        dialogs: vec![Some("right")],
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(saved_in(&fake).as_deref(), Some("right"));
    assert_eq!(fake.len(), 2);
    keyring(&fake).delete_entry("42", "password").unwrap();
    assert_eq!(saved_in(&fake).as_deref(), Some("stale"));
}

#[tokio::test]
async fn a_keyring_that_refuses_the_correction_does_not_fail_the_connect() {
    let fake = Arc::new(FakeKeyring::read_only("collection is locked"));
    fake.seed(&NAME_ONLY_PASSWORD, b"stale");
    let (buffer, guard) = crate::logging::tests::capture(None);
    let (result, _) = Attempt {
        script: password_server(),
        sources: vec![Box::new(keyring(&fake))],
        dialogs: vec![Some("right")],
        ..Attempt::default()
    }
    .run()
    .await;
    drop(guard);
    result.unwrap();
    let output = buffer.contents();
    let line = logged_line(&output, "the corrected password was not saved");
    assert!(
        line.contains("WARN") && line.contains("session=42"),
        "{line}"
    );
    assert!(line.contains("collection is locked"), "{line}");
    for hidden in ["stale", "right", "prod-db"] {
        assert!(!output.contains(hidden), "{output}");
    }
}

// ---------------------------------------------------------------------------
// Keys before the prompt
// ---------------------------------------------------------------------------

/// A runtime dir with an agent holding `agent`, and an ssh dir with
/// `files`.
fn identities(dir: &Path, agent: Vec<PrivateKey>, files: &[(&str, &PrivateKey)]) -> Identities {
    if !agent.is_empty() {
        serve_agent(&dir.join("run/ssh-agent"), agent);
    }
    let ssh: PathBuf = dir.join("ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    for (name, key) in files {
        key.write_openssh_file(ssh.join(name), LineEnding::LF)
            .unwrap();
    }
    Identities::at(None, Some(&dir.join("run")), Some(&ssh))
}

#[tokio::test]
async fn a_saved_password_offers_no_keys() {
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let (result, log) = Attempt {
        script: Script {
            accepts_key: Some(key.public_key().clone()),
            ..password_server()
        },
        sources: vec![Box::new(keyring(&keyring_with(b"right")))],
        identities: identities(dir.path(), vec![key.clone()], &[("id_ed25519", &key)]),
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["password right"]);
}

#[tokio::test]
async fn without_a_saved_password_an_agent_key_signs_in_unasked() {
    let dir = tempfile::tempdir().unwrap();
    let keys = [random_key(), random_key()];
    let (result, log) = Attempt {
        script: Script {
            accepts_key: Some(keys[1].public_key().clone()),
            ..password_server()
        },
        identities: identities(dir.path(), keys.to_vec(), &[]),
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["key", "key"]);
}

/// An encrypted file is passed over: unlocking it would be a prompt.
#[tokio::test]
async fn without_an_agent_a_default_key_file_signs_in_unasked() {
    use russh::keys::ssh_key::{Cipher, Kdf};
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let kdf = Kdf::Bcrypt {
        salt: vec![7; 16],
        rounds: 1,
    };
    let encrypted = random_key()
        .encrypt_with(Cipher::Aes256Ctr, kdf, 1, "passphrase")
        .unwrap();
    let (result, log) = Attempt {
        script: Script {
            accepts_key: Some(key.public_key().clone()),
            ..password_server()
        },
        identities: identities(
            dir.path(),
            vec![],
            &[("id_ed25519", &encrypted), ("id_rsa", &key)],
        ),
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["key"]);
}

#[tokio::test]
async fn three_rejected_keys_are_followed_by_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let many: Vec<PrivateKey> = (0..5).map(|_| random_key()).collect();
    let (a, b, c) = (random_key(), random_key(), random_key());
    // A file the agent holds as well counts once.
    let files = [("id_ed25519", &a), ("id_ecdsa", &b), ("id_rsa", &c)];
    for (name, agent, files) in [
        ("agent", many, &files[..]),
        ("mixed", vec![a.clone()], &files[..]),
    ] {
        let (result, log) = Attempt {
            script: password_server(),
            identities: identities(&dir.path().join(name), agent, files),
            prompt: Some(Some("right")),
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(log, ["key", "key", "key", "prompt", "password right"]);
    }
}

#[tokio::test]
async fn keys_stop_when_the_server_takes_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let keys = identities(dir.path(), vec![random_key(), random_key()], &[]);
    for (offers, expected) in [
        (
            vec![PASSWORD, KEY],
            &["key", "prompt", "password right"][..],
        ),
        (vec![PASSWORD], &["prompt", "password right"][..]),
    ] {
        let (result, log) = Attempt {
            script: Script {
                offers,
                drops_rejected: true,
                ..password_server()
            },
            identities: keys.clone(),
            prompt: Some(Some("right")),
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(log, expected);
    }
}

/// `AuthenticationMethods publickey,publickey`: the server lists `publickey`
/// again after the first key, and so gets the next one, from the agent or the
/// default key files, within the three offers.
#[tokio::test]
async fn a_password_session_gives_a_second_key_to_a_server_that_wants_two() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (random_key(), random_key());
    let script = Script {
        offers: vec![KEY],
        accepts_key: Some(first.public_key().clone()),
        then_after_key: Some(KEY),
        second_key: Some(second.public_key().clone()),
        ..Script::default()
    };
    let agent = vec![first.clone(), second.clone()];
    let files = [("id_ed25519", &first), ("id_ecdsa", &second)];
    let fourth = vec![first.clone(), random_key(), random_key(), second.clone()];
    for (name, keys, signs_in) in [
        ("agent", identities(&dir.path().join("a"), agent, &[]), true),
        (
            "files",
            identities(&dir.path().join("f"), vec![], &files),
            true,
        ),
        (
            "fourth",
            identities(&dir.path().join("4"), fourth, &[]),
            false,
        ),
    ] {
        let (result, log) = Attempt {
            script: script.clone(),
            identities: keys,
            ..Attempt::default()
        }
        .run()
        .await;
        if signs_in {
            result.unwrap();
            assert_eq!(log, ["key", "key"], "{name}");
        } else {
            failure(result);
            assert_eq!(log, ["key", "key", "key"], "{name}");
        }
    }
}

#[tokio::test]
async fn cancelling_a_prompt_cancels_the_connect() {
    let dir = tempfile::tempdir().unwrap();
    let kbd = Script {
        offers: vec![KBD],
        rounds: vec![ask("Password: ", "right")],
        ..Script::default()
    };
    let keys = identities(dir.path(), vec![random_key()], &[]);
    for (script, expected) in [
        (password_server(), &["key", "prompt"][..]),
        (kbd, &["prompt"][..]),
    ] {
        let (result, log) = Attempt {
            script,
            identities: keys.clone(),
            prompt: Some(None),
            ..Attempt::default()
        }
        .run()
        .await;
        assert!(matches!(result, Err(TransportError::Cancelled)));
        assert_eq!(log, expected);
    }

    let (result, _) = Attempt {
        script: password_server(),
        sources: vec![Box::new(keyring(&keyring_with(b"stale")))],
        dialogs: vec![None],
        ..Attempt::default()
    }
    .run()
    .await;
    assert!(matches!(result, Err(TransportError::Cancelled)));
}

// ---------------------------------------------------------------------------
// The agent method
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_agent_session_offers_every_agent_key() {
    let dir = tempfile::tempdir().unwrap();
    let keys: Vec<PrivateKey> = (0..5).map(|_| random_key()).collect();
    let (result, log) = Attempt {
        script: Script {
            accepts_key: Some(keys[4].public_key().clone()),
            ..password_server()
        },
        identities: identities(dir.path(), keys, &[]),
        agent_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["key"; 5]);
}

#[tokio::test]
async fn an_agent_session_without_an_agent_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let (result, log) = Attempt {
        script: password_server(),
        identities: identities(dir.path(), vec![], &[("id_ed25519", &key)]),
        agent_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    let reason = failure(result);
    assert!(reason.contains("no SSH agent found"), "{reason}");
    assert!(
        log.is_empty(),
        "key files are not the agent method: {log:?}"
    );
}

// ---------------------------------------------------------------------------
// Key paths that are no key file
// ---------------------------------------------------------------------------

fn make_fifo(path: &Path) {
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: `name` is a valid C string for the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// `attempt` on a thread and runtime of its own, since opening a FIFO blocks
/// the thread that does it. Past five seconds the write end of `fifo` is
/// opened, which lets that thread go, and the test fails.
fn sign_in_within_5s(attempt: Attempt, fifo: &Path) -> (Result<(), TransportError>, Vec<String>) {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        done.send(runtime.block_on(attempt.run()))
    });
    let waited = finished.recv_timeout(std::time::Duration::from_secs(5));
    waited.unwrap_or_else(|err| {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo);
        panic!("the sign-in did not end: {err}")
    })
}

/// A key path can come from an imported file. A FIFO there would hold the dial
/// in `open` for good, and a device such as /dev/zero would be read until
/// memory runs out.
#[test]
fn a_key_path_that_is_no_key_file_fails_the_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    make_fifo(&fifo);
    let large = dir.path().join("large");
    let file = std::fs::File::create(&large).unwrap();
    file.set_len(2 * 1024 * 1024).unwrap();
    for (path, why) in [(&fifo, "not a regular file"), (&large, "too large")] {
        let attempt = Attempt {
            script: Script {
                offers: vec![KEY],
                ..Script::default()
            },
            key_path: Some(path.clone()),
            ..Attempt::default()
        };
        let (result, log) = sign_in_within_5s(attempt, &fifo);
        let reason = failure(result);
        assert!(reason.starts_with("publickey: load key "), "{reason}");
        assert!(reason.contains(why), "{reason}");
        assert!(log.is_empty(), "{log:?}");
    }
}

/// The same for the default key files, which a password session reads unasked.
#[test]
fn a_default_key_file_that_is_no_file_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let identities = identities(dir.path(), vec![], &[("id_ecdsa", &key)]);
    let fifo = dir.path().join("ssh/id_ed25519");
    make_fifo(&fifo);
    let attempt = Attempt {
        script: Script {
            accepts_key: Some(key.public_key().clone()),
            ..password_server()
        },
        identities,
        ..Attempt::default()
    };
    let (result, log) = sign_in_within_5s(attempt, &fifo);
    result.unwrap();
    assert_eq!(log, ["key"]);
}

/// `AuthenticationMethods publickey,password`: the server takes the key, and
/// no further key is what it wants.
#[tokio::test]
async fn an_agent_session_names_the_second_factor_the_server_wants() {
    let dir = tempfile::tempdir().unwrap();
    let keys: Vec<PrivateKey> = (0..3).map(|_| random_key()).collect();
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KEY],
            accepts_key: Some(keys[0].public_key().clone()),
            then_after_key: Some(PASSWORD),
            ..Script::default()
        },
        identities: identities(dir.path(), keys, &[]),
        agent_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    assert_eq!(
        failure(result),
        "agent: the server takes the key but wants another factor too"
    );
    assert_eq!(log, ["key"]);
}

/// `AuthenticationMethods publickey,publickey`: the server lists `publickey`
/// again, so the next key is its second factor, if the agent has it.
#[tokio::test]
async fn an_agent_session_gives_a_second_key_to_a_server_that_wants_two() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (random_key(), random_key());
    for has_second in [true, false] {
        let other = if has_second {
            second.clone()
        } else {
            random_key()
        };
        let (result, log) = Attempt {
            script: Script {
                offers: vec![KEY],
                accepts_key: Some(first.public_key().clone()),
                then_after_key: Some(KEY),
                second_key: Some(second.public_key().clone()),
                ..Script::default()
            },
            identities: identities(
                &dir.path().join(has_second.to_string()),
                vec![first.clone(), other],
                &[],
            ),
            agent_session: true,
            ..Attempt::default()
        }
        .run()
        .await;
        if has_second {
            result.unwrap();
        } else {
            let reason = failure(result);
            assert!(reason.contains("wants another factor"), "{reason}");
        }
        assert_eq!(log, ["key", "key"]);
    }
}

#[tokio::test]
async fn an_agent_session_stops_when_the_server_takes_no_more_keys() {
    let dir = tempfile::tempdir().unwrap();
    let (result, log) = Attempt {
        script: Script {
            drops_rejected: true,
            ..password_server()
        },
        identities: identities(dir.path(), vec![random_key(), random_key()], &[]),
        agent_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    assert_eq!(failure(result), "agent: no identity accepted by server");
    assert_eq!(log, ["key"]);
}

/// OpenSSL's container for an encrypted key, which russh does not report as
/// encrypted.
#[tokio::test]
async fn an_encrypted_pkcs8_key_asks_for_its_passphrase_and_signs_in() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    let passphrase = "a passphrase";
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ecdsa", "-m", "PKCS8", "-N", passphrase, "-f"])
        .arg(&path)
        .status();
    if !made.is_ok_and(|status| status.success()) {
        println!("Skipping: no ssh-keygen");
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("-----BEGIN ENCRYPTED PRIVATE KEY-----"));
    let public = std::fs::read_to_string(path.with_extension("pub")).unwrap();
    let (result, log) = Attempt {
        script: Script {
            offers: vec![KEY],
            accepts_key: Some(PublicKey::from_openssh(&public).unwrap()),
            ..Script::default()
        },
        prompt: Some(Some(passphrase)),
        key_path: Some(path),
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["prompt", "key"]);
}

// ---------------------------------------------------------------------------
// RSA signatures (doc 04 §RSA signatures)
// ---------------------------------------------------------------------------

const SHA256: Option<HashAlg> = Some(HashAlg::Sha256);
const SHA512: Option<HashAlg> = Some(HashAlg::Sha512);

/// A server that takes `key` signed with `hash`.
fn rsa_server(
    key: &PrivateKey,
    hash: Option<HashAlg>,
    sig_algs: Option<Vec<Option<HashAlg>>>,
) -> Script {
    Script {
        offers: vec![KEY],
        accepts_key: Some(key.public_key().clone()),
        rsa_hash: hash,
        rsa_sig_algs: sig_algs,
        ..Script::default()
    }
}

/// A key session and an agent session with the one RSA key.
async fn sign_in_with_rsa(
    key: &PrivateKey,
    script: Script,
) -> [(Result<(), TransportError>, Vec<String>); 2] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    key.write_openssh_file(&path, LineEnding::LF).unwrap();
    let key_session = Attempt {
        script: script.clone(),
        key_path: Some(path),
        ..Attempt::default()
    };
    let agent_session = Attempt {
        script,
        identities: identities(dir.path(), vec![key.clone()], &[]),
        agent_session: true,
        ..Attempt::default()
    };
    [key_session.run().await, agent_session.run().await]
}

#[tokio::test]
async fn an_rsa_key_signs_with_the_sha2_hash_the_server_takes() {
    let Some(key) = random_rsa_key() else { return };
    let both = &["rsa-sha2-512", "rsa-sha2-256"][..];
    for (hash, sig_algs, offered) in [
        (SHA512, Some(vec![SHA256, SHA512, None]), &both[..1]),
        (SHA256, Some(vec![SHA256, None]), &both[1..]),
        (SHA512, None, &both[..1]),
        (SHA256, None, both),
    ] {
        for (result, log) in sign_in_with_rsa(&key, rsa_server(&key, hash, sig_algs)).await {
            result.unwrap();
            assert_eq!(log, offered);
        }
    }
}

#[tokio::test]
async fn an_rsa_key_is_never_offered_with_sha1() {
    let Some(key) = random_rsa_key() else { return };
    for (sig_algs, offered, why) in [
        (
            Some(vec![None]),
            &[][..],
            "takes RSA keys only with SHA-1 signatures",
        ),
        (
            None,
            &["rsa-sha2-512", "rsa-sha2-256"][..],
            "does not say which RSA signatures it takes",
        ),
    ] {
        for (result, log) in sign_in_with_rsa(&key, rsa_server(&key, None, sig_algs)).await {
            let reason = failure(result);
            assert!(reason.contains(why), "{reason}");
            if reason.starts_with("publickey") {
                // Only a key that was offered can have been turned down.
                assert_eq!(reason.starts_with(KEY_REJECTED), !offered.is_empty());
            }
            assert_eq!(log, offered);
        }
    }
}

/// Second hashes neither take another key's turn nor the password's.
#[tokio::test]
async fn every_key_is_offered_before_an_rsa_key_is_offered_again() {
    let Some(rsa) = random_rsa_key() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (ed25519, file) = (random_key(), random_key());
    let agent = vec![rsa.clone(), ed25519.clone()];

    let (result, log) = Attempt {
        script: rsa_server(&ed25519, None, None),
        identities: identities(&dir.path().join("agent"), agent.clone(), &[]),
        agent_session: true,
        ..Attempt::default()
    }
    .run()
    .await;
    result.unwrap();
    assert_eq!(log, ["rsa-sha2-512", "key"]);

    for (files, third) in [(&[("id_ed25519", &file)][..], "key"), (&[], "rsa-sha2-256")] {
        let (result, log) = Attempt {
            script: password_server(),
            identities: identities(&dir.path().join(third), agent.clone(), files),
            prompt: Some(Some("right")),
            ..Attempt::default()
        }
        .run()
        .await;
        result.unwrap();
        assert_eq!(
            log,
            ["rsa-sha2-512", "key", third, "prompt", "password right"]
        );
    }
}

/// A key the server cannot take leaves its turn to the others, and the
/// reason to a server that takes nothing else.
#[tokio::test]
async fn a_password_session_skips_rsa_keys_for_a_sha1_only_server() {
    let Some(rsa) = random_rsa_key() else { return };
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let files = [("id_ed25519", &key), ("id_rsa", &rsa)];
    let (result, log) = Attempt {
        script: rsa_server(&rsa, None, Some(vec![None])),
        identities: identities(dir.path(), vec![], &files),
        ..Attempt::default()
    }
    .run()
    .await;
    let reason = failure(result);
    assert!(reason.contains("only with SHA-1 signatures"), "{reason}");
    assert_eq!(log, ["key"]);
}
