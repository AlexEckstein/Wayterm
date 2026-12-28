//! The flow against a machine and a server of its own ([`world`]), branch by
//! branch, and the first page's rules.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::timeout;
use zeroize::Zeroizing;

use super::flow::{
    Existing, Found, KeyChoice, MLDSA44_HINT, MLDSA87_HINT, Outcome, Plan, Protection,
    REFUSED_HINT, Setup, Step, key_in_use, refusal,
};
use super::form::{Form, Protect, account_text, existing_text};
use super::passphrase::{AtStake, KEY_PASSPHRASE, Secret};
use crate::store::model::{AuthMethod, SessionConfig, SessionHostKey, SessionType};
use crate::transport::credentials::tests::{FakeKeyring, NAME_ONLY_PASSWORD};
use crate::transport::hostkey::HostKeyQuestion;
use crate::transport::keys::{
    self, Account, ExistingKey, KeyError, KeyKind, generate_passphrase, unlock,
};
use crate::ui::settings::credentials::{save_bin, save_enabled};

pub(super) mod world;
use world::World;

fn new_key(protection: Protection) -> Plan {
    new_key_of(KeyKind::Ed25519, protection)
}

fn new_key_of(kind: KeyKind, protection: Protection) -> Plan {
    Plan {
        key: KeyChoice::New { kind, protection },
        by_hand: false,
    }
}

fn typed(passphrase: &Secret, save: bool) -> Protection {
    Protection::Typed {
        passphrase: passphrase.clone(),
        save,
    }
}

fn by_hand(plan: Plan) -> Plan {
    Plan {
        by_hand: true,
        ..plan
    }
}

fn use_key(key: &ExistingKey, typed: Option<(Secret, bool)>) -> Plan {
    Plan {
        key: KeyChoice::Existing {
            key: key.clone(),
            typed,
        },
        by_hand: false,
    }
}

fn chosen(outcome: Outcome) -> String {
    match outcome {
        Outcome::Choose(Some(why)) => why,
        other => panic!("expected to be back at the choices: {other:?}"),
    }
}

/// `before`, signing in with the key at `path`.
fn switched(before: &SessionConfig, path: &str) -> String {
    let after = SessionConfig {
        auth_method: Some(AuthMethod::Key),
        key_path: Some(path.into()),
        ..before.clone()
    };
    serde_json::to_string(&after).unwrap()
}

fn json(session: &SessionConfig) -> String {
    serde_json::to_string(session).unwrap()
}

impl World {
    async fn fresh() -> Self {
        Self::new(FakeKeyring::default()).await
    }

    fn file(&self, path: &str) -> std::path::PathBuf {
        self.home.path().join(path.strip_prefix("~/").unwrap())
    }

    /// The default name of `session`'s Ed25519 key, as a row holds it.
    fn default_path(&self, session: &SessionConfig) -> String {
        let name = keys::default_name(&self.account(session), KeyKind::Ed25519);
        format!("~/.ssh/{name}")
    }

    /// Write a key for `session`'s account under its default name.
    fn key_file(&self, session: &SessionConfig, passphrase: Option<&Secret>) -> String {
        let passphrase = passphrase.map(|p| p.as_str());
        let key = keys::generate(KeyKind::Ed25519, passphrase, "test").unwrap();
        keys::write(&self.ssh_dir(), &self.account(session), &key).unwrap();
        self.default_path(session)
    }

    /// Nothing was made, sent or changed for `session`.
    fn assert_untouched(&self, session: &SessionConfig) {
        assert_eq!(self.key_files(), [""; 0]);
        assert_eq!(self.dials(), 0);
        assert_eq!(json(&self.row(session.id)), json(session));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_password_session_ends_up_with_a_key_of_its_own() {
    let world = World::fresh().await;
    let session = world.session("web", |s| {
        s.tmux_enabled = true;
        s.icon = Some("wayterm-router-symbolic".into());
    });
    let setup = world.setup(&session);

    let found = setup.look().await;
    assert_eq!(
        found,
        Found {
            keyring: true,
            ..Found::default()
        }
    );
    let outcome = setup.start(new_key(Protection::Generated)).await;
    assert_eq!(outcome, Outcome::Switched);

    let path = world.default_path(&session);
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
    let passphrase = world.saved(&session).expect("saved");
    assert_eq!(passphrase.len(), 32);
    let file = world.file(&path);
    assert!(matches!(unlock(&file, None), Err(KeyError::Locked)));
    let public = unlock(&file, Some(&passphrase)).expect("opens");
    let (line, shown) = setup.key().unwrap();
    assert_eq!(line, keys::public_line(&public));
    assert_eq!(shown, path);
    let blob = line.split(' ').nth(1).unwrap();
    assert!(world.authorized_keys().contains(blob));
    // One connection to install, one to prove; one question about the host.
    assert_eq!(world.dials(), 2);
    assert_eq!(world.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(
        *world.host_key_questions.lock().unwrap(),
        [HostKeyQuestion::Unknown]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_steps_are_taken_in_order() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    let mut step = setup.step();
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while step.changed().await.is_ok() {
            seen.push(*step.borrow_and_update());
        }
        seen
    });
    setup.start(new_key(Protection::None)).await;
    drop(setup);
    let mut seen = seen.await.unwrap();
    // A fast step may pass unseen, but none comes back.
    assert_eq!(seen.pop(), Some(Step::Idle));
    assert!(seen.is_sorted(), "{seen:?}");
    assert!(seen.contains(&Step::Connect) && seen.contains(&Step::Verify));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_passphrase_is_saved_only_if_asked() {
    for save in [true, false] {
        let world = World::fresh().await;
        let session = world.session("web", |_| {});
        let passphrase = generate_passphrase();
        let setup = world.setup(&session);
        let outcome = setup.start(new_key(typed(&passphrase, save))).await;
        assert_eq!(outcome, Outcome::Switched);
        assert_eq!(world.saved(&session), save.then(|| passphrase.clone()));
        let file = world.file(&world.default_path(&session));
        assert!(unlock(&file, Some(&passphrase)).is_ok());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_keyring_only_an_unsaved_passphrase_or_none_works() {
    for (protection, works) in [
        (Protection::Generated, false),
        (typed(&generate_passphrase(), true), false),
        (typed(&generate_passphrase(), false), true),
        (Protection::None, true),
    ] {
        let mut world = World::fresh().await;
        world.keyring = FakeKeyring::broken("no such service");
        let session = world.session("web", |_| {});
        let setup = world.setup(&session);
        assert!(!setup.look().await.keyring);
        let outcome = setup.start(new_key(protection)).await;
        if works {
            assert_eq!(outcome, Outcome::Switched);
        } else {
            let why = chosen(outcome);
            assert!(why.contains("Could not save"), "{why}");
            assert!(why.contains("no such service"), "{why}");
            world.assert_untouched(&session);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passphrase_that_cannot_be_saved_or_found_again_makes_no_key() {
    for (keyring, reason) in [
        (FakeKeyring::read_only("it is locked"), "it is locked"),
        (FakeKeyring::forgetful(), "finds nothing"),
    ] {
        let world = World::new(keyring).await;
        let session = world.session("web", |_| {});
        let setup = world.setup(&session);
        let why = chosen(setup.start(new_key(Protection::Generated)).await);
        assert!(why.contains(reason), "{why}");
        world.assert_untouched(&session);
        assert_eq!(setup.key(), None);
    }
}

/// Bitwarden, or an entry from before, would answer the connect instead.
#[tokio::test(flavor = "multi_thread")]
async fn an_unsaved_passphrase_is_refused_when_a_connect_finds_another() {
    let refused = async |world: &World, session: &SessionConfig| {
        let plan = new_key(typed(&generate_passphrase(), false));
        let why = chosen(world.setup(session).start(plan).await);
        assert!(why.contains("already saved for this session"), "{why}");
        world.assert_untouched(session);
    };
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let old = generate_passphrase();
    world.save(&session, KEY_PASSPHRASE, &old);
    refused(&world, &session).await;
    assert_eq!(world.saved(&session), Some(old));

    let world = World::fresh().await;
    save_enabled(&world.store, true).unwrap();
    let bw = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-bw");
    save_bin(&world.store, bw.to_str().unwrap()).unwrap();
    // The fixture has an item for this name.
    let session = world.session("ok", |_| {});
    refused(&world, &session).await;

    // The keyring comes first, so a saved one wins over Bitwarden.
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    assert_eq!(outcome, Outcome::Switched);
}

/// `end` happens while the passphrase is being saved.
async fn stopped_before_the_file(end: impl FnOnce(&World, &Setup)) -> (Outcome, World) {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let old = generate_passphrase();
    world.save(&session, KEY_PASSPHRASE, &old);
    let setup = world.setup(&session);
    end(&world, &setup);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    assert_eq!(world.saved(&session), Some(old), "the entry from before");
    assert_eq!(world.keyring.len(), 1);
    assert_eq!(world.dials(), 0);
    assert_eq!(json(&world.row(session.id)), json(&session));
    (outcome, world)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_file_is_written_puts_the_old_passphrase_back() {
    let (outcome, world) = stopped_before_the_file(|world, setup| {
        let cancel = setup.cancel_token();
        world.keyring.after_next_find(move || cancel.cancel());
    })
    .await;
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(world.key_files(), [""; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_file_that_cannot_be_written_puts_the_old_passphrase_back() {
    let (outcome, _world) = stopped_before_the_file(|world, _| {
        std::fs::write(world.ssh_dir(), "not a directory").unwrap();
    })
    .await;
    let why = chosen(outcome);
    assert!(why.contains("was not written"), "{why}");
}

/// The keyring locks right after the new passphrase was saved, or before.
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_passphrase_that_is_lost_is_told() {
    for (had_one, locks_before, lost) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let world = World::fresh().await;
        let session = world.session("web", |_| {});
        let old = generate_passphrase();
        if had_one {
            world.save(&session, KEY_PASSPHRASE, &old);
        }
        std::fs::write(world.ssh_dir(), "not a directory").unwrap();
        let keyring = Arc::clone(&world.keyring);
        let lock = move || keyring.refuse_writes(Some("it is locked"));
        if locks_before {
            lock();
        } else {
            // The entry from before is looked up, then the new one.
            let keyring = Arc::clone(&world.keyring);
            world
                .keyring
                .after_next_find(move || keyring.after_next_find(lock));
        }
        let setup = world.setup(&session);
        let why = chosen(setup.start(new_key(Protection::Generated)).await);
        let failed = match locks_before {
            true => "Could not save the passphrase",
            false => "was not written",
        };
        assert!(why.contains(failed), "{why}");
        assert_eq!(why.contains("could not be put back"), lost, "{why}");
        assert_eq!(world.saved(&session) == Some(old), had_one && !lost);
    }
}

/// Without an entry from before, none is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_before_the_file_leaves_no_new_entry() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    std::fs::write(world.ssh_dir(), "not a directory").unwrap();
    chosen(
        world
            .setup(&session)
            .start(new_key(Protection::Generated))
            .await,
    );
    assert_eq!(world.keyring.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_server_leaves_the_key_for_the_user_to_add() {
    let world = World::fresh().await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let session = world.session("web", |s| s.port = Some(port));
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    let Outcome::AddByHand(Some(why)) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(why.contains("Could not connect"), "{why}");
    assert_eq!(json(&world.row(session.id)), json(&session));
    let (_, path) = setup.key().unwrap();
    let saved = world.saved(&session).expect("kept");
    assert!(unlock(&world.file(&path), Some(&saved)).is_ok());
}

/// The key and its passphrase are those of the first try.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_try_to_add_the_key_can_be_repeated() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let right = world.password.lock().unwrap().clone();
    *world.password.lock().unwrap() = Some(generate_passphrase().to_string());
    let setup = world.setup(&session);
    let failed = |outcome: Outcome, reason: &str| match outcome {
        Outcome::AddByHand(Some(why)) => assert!(why.contains(reason), "{why}"),
        other => panic!("{other:?}"),
    };
    let outcome = setup.start(new_key(Protection::Generated)).await;
    failed(outcome, "Could not connect");
    let (key, saved) = (setup.key(), world.saved(&session));
    failed(setup.install_again().await, "Could not connect");

    *world.password.lock().unwrap() = right;
    world.server.no_shell.store(true, Ordering::SeqCst);
    failed(setup.install_again().await, "did not run");
    assert_eq!(json(&world.row(session.id)), json(&session));

    world.server.no_shell.store(false, Ordering::SeqCst);
    assert_eq!(setup.install_again().await, Outcome::Switched);
    assert_eq!((setup.key(), world.saved(&session)), (key, saved));
    assert_eq!(world.key_files().len(), 2, "no second key");
    let path = world.default_path(&session);
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
}

/// The key's file is gone, so the password installs the new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_key_is_missing_signs_in_with_the_password() {
    let world = World::fresh().await;
    let session = world.session("web", |s| {
        s.auth_method = Some(AuthMethod::Key);
        s.key_path = Some("~/.ssh/gone".into());
    });
    world.server.refuses_keys.store(true, Ordering::SeqCst);
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    assert!(matches!(outcome, Outcome::Unproven { .. }), "{outcome:?}");
    assert_eq!(world.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(json(&world.row(session.id)), json(&session));

    world.server.refuses_keys.store(false, Ordering::SeqCst);
    assert_eq!(setup.prove().await, Outcome::Switched);
    let path = world.default_path(&session);
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_a_shell_is_finished_by_hand() {
    let world = World::fresh().await;
    world.server.no_shell.store(true, Ordering::SeqCst);
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    let Outcome::AddByHand(Some(why)) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(why.contains("did not run the install script"), "{why}");

    // Too early.
    let Outcome::Unproven { reason, hint } = setup.prove().await else {
        panic!("the key is not there yet");
    };
    assert!(reason.contains("refused"), "{reason}");
    assert_eq!(hint, Some(REFUSED_HINT));

    let (line, path) = setup.key().unwrap();
    let dir = world.server_home.path().join(".ssh");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("authorized_keys"), format!("{line}\n")).unwrap();
    assert_eq!(setup.prove().await, Outcome::Switched);
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_proof_changes_nothing_and_can_be_tried_again() {
    let world = World::fresh().await;
    world.server.refuses_keys.store(true, Ordering::SeqCst);
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    let Outcome::Unproven { hint, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(hint, Some(REFUSED_HINT));
    assert_eq!(json(&world.row(session.id)), json(&session));
    assert!(world.saved(&session).is_some());
    assert_eq!(world.key_files().len(), 2);

    // A later setup of the same session picks the key up.
    let later = world.setup(&session);
    let existing = later.look().await.existing.expect("the key from before");
    assert_eq!(existing.key.path, setup.key().unwrap().1);
    assert!(!existing.ask);

    world.server.refuses_keys.store(false, Ordering::SeqCst);
    assert_eq!(setup.prove().await, Outcome::Switched);
    assert_eq!(world.key_files().len(), 2);
}

/// The refusal names the version the type needs, since an older server
/// refuses it like any other key.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_quantum_key_is_set_up_or_its_refusal_names_the_version() {
    for (kind, expected) in [
        (KeyKind::MlDsa44Ed25519, MLDSA44_HINT),
        (KeyKind::MlDsa87P384, MLDSA87_HINT),
    ] {
        let world = World::fresh().await;
        world.server.refuses_keys.store(true, Ordering::SeqCst);
        let session = world.session("web", |_| {});
        let setup = world.setup(&session);
        let outcome = setup.start(new_key_of(kind, Protection::Generated)).await;
        let Outcome::Unproven { hint, .. } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(hint, Some(expected));
        assert_eq!(json(&world.row(session.id)), json(&session));

        world.server.refuses_keys.store(false, Ordering::SeqCst);
        assert_eq!(setup.prove().await, Outcome::Switched);
        let (line, path) = setup.key().unwrap();
        assert_eq!(world.authorized_keys(), format!("{line}\n"));
        assert_eq!(json(&world.row(session.id)), switched(&session, &path));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_password_prompt_goes_back_and_the_key_is_used_next_time() {
    let world = World::fresh().await;
    let password = world.password.lock().unwrap().take();
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    // Not saved, so only this setup knows the passphrase.
    let plan = new_key(typed(&generate_passphrase(), false));
    assert_eq!(setup.start(plan).await, Outcome::Choose(None));
    assert_eq!(world.authorized_keys(), "");
    assert_eq!(json(&world.row(session.id)), json(&session));

    let found = setup.look().await;
    let existing = found.existing.expect("the key just made");
    assert_eq!(existing.key.path, world.default_path(&session));
    assert!(!existing.ask, "it is still in hand");
    *world.password.lock().unwrap() = password;
    let outcome = setup.start(use_key(&existing.key, None)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(world.key_files().len(), 2, "no second key");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_ends_a_proof_that_the_server_never_answers() {
    let world = World::fresh().await;
    world.server.silent.store(true, Ordering::SeqCst);
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    let cancel = setup.cancel_token();
    let server = Arc::clone(&world.server);
    tokio::spawn(async move {
        while server.offers.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();
    });
    let run = setup.start(new_key(Protection::None));
    let outcome = timeout(Duration::from_secs(20), run).await.expect("ends");
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(json(&world.row(session.id)), json(&session));
    assert_eq!(setup.switch_unproven().await, Outcome::Cancelled);
    assert_eq!(json(&world.row(session.id)), json(&session));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_added_by_hand_dials_nothing_and_may_be_taken_on_trust() {
    let world = World::fresh().await;
    let session = world.session("web", |s| s.auth_method = Some(AuthMethod::None));
    let setup = world.setup(&session);
    let outcome = setup.start(by_hand(new_key(Protection::Generated))).await;
    assert_eq!(outcome, Outcome::AddByHand(None));
    assert_eq!(world.dials(), 0);
    assert_eq!(json(&world.row(session.id)), json(&session));
    assert_eq!(setup.switch_unproven().await, Outcome::SwitchedUnproven);
    let path = world.default_path(&session);
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_changed_meanwhile_is_switched_only_if_it_is_the_same_account() {
    type Change = fn(&mut SessionConfig);
    let changes: [(Change, bool); 6] = [
        (|s| s.name = "renamed".into(), true),
        (|s| s.tmux_enabled = true, true),
        (|s| s.host = Some("other.test".into()), false),
        (|s| s.port = Some(2), false),
        (|s| s.username = Some("root".into()), false),
        (|s| s.jump_session_id = Some(1), false),
    ];
    for (index, (change, same)) in changes.into_iter().enumerate() {
        let world = World::fresh().await;
        world.session("bastion", |_| {});
        let session = world.session("web", |_| {});
        let setup = world.setup(&session);
        setup.start(by_hand(new_key(Protection::None))).await;
        let mut row = world.row(session.id);
        change(&mut row);
        world.store.update_session(&row).unwrap();

        let outcome = setup.switch_unproven().await;
        if same {
            assert_eq!(outcome, Outcome::SwitchedUnproven, "change {index}");
            let path = world.default_path(&session);
            assert_eq!(json(&world.row(session.id)), switched(&row, &path));
        } else {
            assert!(matches!(outcome, Outcome::NotSwitched(_)), "change {index}");
            assert_eq!(json(&world.row(session.id)), json(&row));
        }
    }

    let world = World::fresh().await;
    let mut bastion = world.session("bastion", |_| {});
    let session = world.session("web", |s| s.jump_session_id = Some(bastion.id));
    let setup = world.setup(&session);
    setup.start(by_hand(new_key(Protection::None))).await;
    bastion.host = Some("other.test".into());
    world.store.update_session(&bastion).unwrap();
    let outcome = setup.switch_unproven().await;
    assert!(matches!(outcome, Outcome::NotSwitched(_)), "{outcome:?}");
    assert_eq!(json(&world.row(session.id)), json(&session));

    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    setup.start(by_hand(new_key(Protection::None))).await;
    world.store.delete_session(session.id).unwrap();
    let Outcome::NotSwitched(why) = setup.switch_unproven().await else {
        panic!("the row is gone");
    };
    assert!(why.contains("deleted"), "{why}");
}

/// Two windows set the same session up; the later one saved its passphrase
/// over the first one's and stopped there.
#[tokio::test(flavor = "multi_thread")]
async fn the_key_that_is_switched_to_has_its_passphrase_saved() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let (first, second) = (world.setup(&session), world.setup(&session));
    first.start(by_hand(new_key(Protection::Generated))).await;
    second.start(by_hand(new_key(Protection::Generated))).await;
    let file = world.file(&first.key().unwrap().1);
    let opens = || unlock(&file, world.saved(&session).as_ref().map(|p| p.as_str())).is_ok();
    assert!(!opens());
    let outcome = first.switch_unproven().await;
    assert_eq!(outcome, Outcome::SwitchedUnproven);
    let row = world.row(session.id);
    assert_eq!(world.file(row.key_path.as_ref().unwrap()), file);
    assert!(opens());

    // One that is not to be saved is not saved over the other one either.
    let session = world.session("db", |s| s.username = Some("db".into()));
    let setup = world.setup(&session);
    let plan = new_key(typed(&generate_passphrase(), false));
    setup.start(by_hand(plan)).await;
    let other = generate_passphrase();
    world.save(&session, KEY_PASSPHRASE, &other);
    let Outcome::NotSwitched(why) = setup.switch_unproven().await else {
        panic!("a connect could not open the key");
    };
    assert!(why.contains("Another passphrase"), "{why}");
    assert_eq!(world.saved(&session), Some(other));
    assert_eq!(json(&world.row(session.id)), json(&session));
}

/// The newer window finished after the jump host moved; the older one is
/// still open.
#[tokio::test(flavor = "multi_thread")]
async fn a_setup_that_does_not_switch_leaves_the_saved_passphrase() {
    let world = World::fresh().await;
    let mut bastion = world.session("bastion", |_| {});
    let session = world.session("web", |s| s.jump_session_id = Some(bastion.id));
    let old = world.setup(&session);
    old.start(by_hand(new_key(Protection::Generated))).await;
    bastion.host = Some("localhost".into());
    world.store.update_session(&bastion).unwrap();
    let new = world.setup(&session);
    new.start(by_hand(new_key(Protection::Generated))).await;
    assert_eq!(new.switch_unproven().await, Outcome::SwitchedUnproven);
    let (saved, row) = (world.saved(&session), world.row(session.id));

    let outcome = old.switch_unproven().await;
    assert!(matches!(outcome, Outcome::NotSwitched(_)), "{outcome:?}");
    assert_eq!(world.saved(&session), saved);
    assert_eq!(json(&world.row(session.id)), json(&row));

    // Stopped after its own passphrase was saved, it puts the other back.
    let session = world.session("db", |s| s.username = Some("db".into()));
    let (first, second) = (world.setup(&session), world.setup(&session));
    first.start(by_hand(new_key(Protection::Generated))).await;
    second.start(by_hand(new_key(Protection::Generated))).await;
    let saved = world.saved(&session);
    let cancel = first.cancel_token();
    world.keyring.after_next_find(move || cancel.cancel());
    assert_eq!(first.switch_unproven().await, Outcome::Cancelled);
    assert_eq!(world.saved(&session), saved);
    assert_eq!(json(&world.row(session.id)), json(&session));
}

#[tokio::test(flavor = "multi_thread")]
async fn another_sessions_key_comes_with_its_saved_passphrase() {
    let world = World::fresh().await;
    let (session, passphrase) = (world.session("web", |_| {}), generate_passphrase());
    let path = world.key_file(&session, Some(&passphrase));
    let other = world.session("web as key", |s| {
        s.auth_method = Some(AuthMethod::Key);
        s.key_path = Some(path.clone());
    });
    world.save(&other, KEY_PASSPHRASE, &passphrase);

    let setup = world.setup(&session);
    let existing = setup.look().await.existing.expect("the other one's key");
    assert_eq!(
        existing,
        Existing {
            key: ExistingKey {
                path: path.clone(),
                session: Some((other.id, "web as key".into())),
            },
            ask: false,
            copies: true,
        }
    );
    let outcome = setup.start(use_key(&existing.key, None)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(world.saved(&session), Some(passphrase));
    assert_eq!(json(&world.row(session.id)), switched(&session, &path));
    assert_eq!(world.key_files().len(), 2, "no new key");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_key_that_nothing_opens_needs_its_passphrase() {
    let world = World::fresh().await;
    let (session, passphrase) = (world.session("web", |_| {}), generate_passphrase());
    world.key_file(&session, Some(&passphrase));
    let setup = world.setup(&session);
    let existing = setup.look().await.existing.expect("the default file");
    assert!(existing.ask);

    for given in [None, Some((generate_passphrase(), true))] {
        let why = chosen(setup.start(use_key(&existing.key, given)).await);
        assert!(why.contains("does not open this key"), "{why}");
        assert_eq!((world.keyring.len(), world.dials()), (0, 0));
    }
    let given = Some((passphrase.clone(), true));
    let outcome = setup.start(use_key(&existing.key, given)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(world.saved(&session), Some(passphrase));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_key_without_a_passphrase_saves_none() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    world.key_file(&session, None);
    let setup = world.setup(&session);
    let existing = setup.look().await.existing.expect("the default file");
    assert!(!existing.ask);
    let outcome = setup.start(use_key(&existing.key, None)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(world.keyring.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passphrase_that_a_new_key_would_replace_is_noticed() {
    let world = World::fresh().await;
    let (session, passphrase) = (world.session("web", |_| {}), generate_passphrase());
    let path = world.key_file(&session, Some(&passphrase));
    let at_stake = async |session: &SessionConfig| world.setup(session).look().await.at_stake;
    assert_eq!(at_stake(&session).await, None, "nothing is saved");
    world.save(&session, KEY_PASSPHRASE, &generate_passphrase());
    assert_eq!(at_stake(&session).await, None, "it opens nothing");
    world.save(&session, KEY_PASSPHRASE, &passphrase);
    assert_eq!(at_stake(&session).await, Some(AtStake::Opens(path.clone())));

    let bastion = world.session("bastion", |_| {});
    let mut moved = session.clone();
    moved.jump_session_id = Some(bastion.id);
    world.store.update_session(&moved).unwrap();
    assert_eq!(
        at_stake(&moved).await,
        Some(AtStake::Opens(path)),
        "the session is another account now, with the same keyring entry"
    );

    let gone = world.home.path().join("usb/key").display().to_string();
    let session = world.session("on a stick", |s| {
        s.host = Some("elsewhere.test".into());
        s.auth_method = Some(AuthMethod::Key);
        s.key_path = Some(gone.clone());
    });
    assert_eq!(at_stake(&session).await, None);
    world.save(&session, KEY_PASSPHRASE, &generate_passphrase());
    assert_eq!(at_stake(&session).await, Some(AtStake::MayOpen(gone)));
}

/// The first connection asks about the changed key; the proof's does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_key_accepted_on_the_way_is_saved_and_asked_about_once() {
    let world = World::fresh().await;
    let old = SessionHostKey {
        key_type: "ssh-ed25519".into(),
        key: "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
    };
    let session = world.session("web", |s| s.host_keys = Some(vec![old]));
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::None)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(
        *world.host_key_questions.lock().unwrap(),
        [HostKeyQuestion::Changed]
    );
    assert_eq!(world.row(session.id).host_keys.unwrap().len(), 2);
}

/// The jump host's connection is pooled, so its password is asked for once.
#[tokio::test(flavor = "multi_thread")]
async fn a_jumped_session_is_set_up_through_its_jump_host() {
    let world = World::fresh().await;
    let bastion = world.session("bastion", |s| s.username = Some("jump".into()));
    let session = world.session("web", |s| s.jump_session_id = Some(bastion.id));
    let setup = world.setup(&session);
    let outcome = setup.start(new_key(Protection::Generated)).await;
    assert_eq!(outcome, Outcome::Switched);
    assert_eq!(world.prompts.load(Ordering::SeqCst), 2, "one for each hop");
    assert_eq!(json(&world.row(bastion.id)), json(&bastion));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_address_behind_another_jump_host_gets_a_key_of_its_own() {
    let world = World::fresh().await;
    let bastion = |name: &str, host: &str| {
        world.session(name, |s| {
            s.host = Some(host.into());
            s.username = Some("jump".into());
        })
    };
    let (a, b) = (bastion("a", "127.0.0.1"), bastion("b", "b.test"));
    let behind = |jump: &SessionConfig| world.session("web", |s| s.jump_session_id = Some(jump.id));
    let first = behind(&a);
    let outcome = world
        .setup(&first)
        .start(new_key(Protection::Generated))
        .await;
    assert_eq!(outcome, Outcome::Switched);

    let offered = async |session: &SessionConfig| world.setup(session).look().await.existing;
    let shared = offered(&behind(&a)).await.expect("the first one's key");
    assert_eq!(shared.key.session, Some((first.id, first.name.clone())));
    assert_eq!(Some(shared.key.path), world.row(first.id).key_path);
    assert_eq!(offered(&behind(&b)).await, None);
    assert_eq!(offered(&world.session("direct", |_| {})).await, None);
}

/// Both addresses reach the server, as two real jump hosts might.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_dialed_through_a_jump_host_whose_address_changed() {
    let world = World::fresh().await;
    let mut bastion = world.session("bastion", |s| s.username = Some("jump".into()));
    let session = world.session("web", |s| s.jump_session_id = Some(bastion.id));
    let (install, prove) = (world.setup(&session), world.setup(&session));
    prove.start(by_hand(new_key(Protection::None))).await;
    bastion.host = Some("localhost".into());
    world.store.update_session(&bastion).unwrap();

    let outcome = install.start(new_key(Protection::None)).await;
    let Outcome::AddByHand(Some(why)) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(why.contains("jump host changed"), "{why}");
    let outcome = prove.prove().await;
    let Outcome::Unproven { reason, hint: None } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("jump host changed"), "{reason}");
    assert_eq!(world.dials(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jump_host_that_cannot_be_used_is_named_as_the_cause() {
    let world = World::fresh().await;
    let own = world.session("own", |s| s.username = Some("jump".into()));
    let unknown = world.file(&world.key_file(&own, None));
    let bastion = world.session("bastion", |s| {
        s.auth_method = Some(AuthMethod::Key);
        s.key_path = Some(unknown.display().to_string());
    });
    let session = world.session("web", |s| s.jump_session_id = Some(bastion.id));
    let setup = world.setup(&session);
    setup.start(by_hand(new_key(Protection::None))).await;
    let Outcome::Unproven { reason, hint } = setup.prove().await else {
        panic!("the jump host does not know its key");
    };
    assert!(reason.contains("jump host"), "{reason}");
    assert_eq!(hint, None, "the server never saw the key");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_saved_password_goes_only_when_told_to() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    let setup = world.setup(&session);
    assert!(!setup.password_saved().await);
    world.save(&session, "password", &generate_passphrase());
    setup.start(new_key(Protection::Generated)).await;
    assert!(setup.password_saved().await);
    // Another tool's, found by the session's name, is not the setup's own.
    let named = NAME_ONLY_PASSWORD.map(|(key, value)| match key {
        "session_name" => (key, "web"),
        _ => (key, value),
    });
    world.keyring.seed(&named, b"another");
    assert_eq!(setup.forget_password().await, Ok(true));
    assert!(setup.password_saved().await);
    assert_eq!(setup.forget_password().await, Ok(false));
    assert!(!setup.password_saved().await);
    assert!(world.saved(&session).is_some(), "the passphrase stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_ssh_sessions_without_a_usable_key_are_set_up() {
    let world = World::fresh().await;
    let session = world.session("web", |_| {});
    assert_eq!(refusal(&session, &[]), None);
    let without = |change: fn(&mut SessionConfig)| {
        let mut session = session.clone();
        change(&mut session);
        refusal(&session, &[])
    };
    assert!(without(|s| s.host = None).unwrap().contains("a host"));
    assert!(without(|s| s.username = Some(" ".into())).is_some());
    assert!(without(|s| s.session_type = SessionType::VNC).is_some());

    let nowhere = world.session("bastion", |s| s.host = None);
    let jumped = world.session("behind", |s| s.jump_session_id = Some(nowhere.id));
    let why = refusal(&jumped, &[nowhere]).unwrap();
    assert!(why.contains("jump host"), "{why}");

    let home = Some(world.home.path());
    let path = world.key_file(&session, None);
    let with = async |method, path: Option<&str>| {
        let session = SessionConfig {
            auth_method: Some(method),
            key_path: path.map(str::to_string),
            ..session.clone()
        };
        key_in_use(&session, home).await
    };
    let (key, public) = (AuthMethod::Key, format!("{path}.pub"));
    assert_eq!(with(key.clone(), Some(&path)).await, Some(path.clone()));
    assert_eq!(with(AuthMethod::Password, Some(&path)).await, None);
    assert_eq!(with(key.clone(), None).await, None);
    assert_eq!(with(key.clone(), Some("~/.ssh/gone")).await, None);
    assert_eq!(with(key, Some(&public)).await, None);
}

fn found(keyring: bool, existing: Option<bool>) -> Found {
    Found {
        keyring,
        existing: existing.map(|ask| Existing {
            key: ExistingKey {
                path: "~/.ssh/k".into(),
                session: Some((7, "db".into())),
            },
            ask,
            copies: false,
        }),
        at_stake: Some(AtStake::Opens("~/.ssh/k".into())),
    }
}

fn text(text: &str) -> Zeroizing<String> {
    Zeroizing::new(text.into())
}

#[test]
fn the_form_starts_with_the_key_there_is_and_what_the_keyring_allows() {
    let form = Form::first(&found(true, None));
    assert!(!form.use_existing && form.protect == Protect::Generated && form.save_typed);
    let form = Form::first(&found(false, None));
    assert!(form.protect == Protect::Typed && !form.save_typed && !form.save_existing);
    assert!(Form::first(&found(true, Some(true))).use_existing);
}

#[test]
fn the_form_waits_for_a_passphrase_where_one_is_needed() {
    let (open, locked, none) = (
        found(true, Some(false)),
        found(true, Some(true)),
        found(true, None),
    );
    assert_eq!(Form::first(&open).check(&open), (true, ""));
    let mut form = Form::first(&locked);
    assert_eq!(form.check(&locked), (false, ""));
    form.existing_passphrase = text("a");
    assert_eq!(form.check(&locked), (true, ""));
    assert!(matches!(
        form.plan(&locked).key,
        KeyChoice::Existing { typed: Some((given, true)), .. } if given.as_str() == "a"
    ));

    let mut form = Form::first(&none);
    assert!(form.check(&none).0);
    form.protect = Protect::Typed;
    assert!(!form.check(&none).0, "nothing typed");
    form.typed = text("a");
    form.repeated = text("b");
    let (ready, why) = form.check(&none);
    assert!(!ready && !why.is_empty());
    form.repeated = text("a");
    assert_eq!(form.check(&none), (true, ""));
    form.by_hand = true;
    let plan = form.plan(&none);
    assert!(plan.by_hand);
    assert!(matches!(
        plan.key,
        KeyChoice::New {
            protection: Protection::Typed { save: true, .. },
            ..
        }
    ));
}

#[test]
fn the_form_warns_only_about_a_passphrase_it_would_replace() {
    let found = found(true, Some(false));
    let mut form = Form::first(&found);
    assert_eq!(form.at_stake(&found), None, "the existing key is used");
    form.use_existing = false;
    assert!(form.at_stake(&found).unwrap().contains("~/.ssh/k"));
    form.protect = Protect::None;
    assert_eq!(form.at_stake(&found), None);
    form.protect = Protect::Typed;
    assert!(form.at_stake(&found).is_some());
    form.save_typed = false;
    assert_eq!(form.at_stake(&found), None);

    let mut found = found;
    let mut form = Form::first(&found);
    let mut existing = |ask, copies| {
        let existing = found.existing.as_mut().unwrap();
        (existing.ask, existing.copies) = (ask, copies);
        found.clone()
    };
    assert!(form.at_stake(&existing(false, true)).is_some(), "a copy");
    let ask = existing(true, false);
    assert!(form.at_stake(&ask).is_some(), "typed and saved");
    form.save_existing = false;
    assert_eq!(form.at_stake(&ask), None, "typed but not saved");
}

#[test]
fn accounts_and_existing_keys_are_named() {
    let account = |port| Account {
        user: "alex".into(),
        host: "web".into(),
        port,
        jump: None,
    };
    assert_eq!(account_text(&account(22)), "alex@web");
    assert_eq!(account_text(&account(2222)), "alex@web, port 2222");
    let through = |port| Account {
        jump: Some(("bastion".into(), port)),
        ..account(22)
    };
    assert_eq!(account_text(&through(22)), "alex@web through bastion");
    assert_eq!(
        account_text(&through(2222)),
        "alex@web through bastion, port 2222"
    );
    let found = found(true, Some(false));
    let existing = found.existing.unwrap();
    assert_eq!(existing_text(&existing), "~/.ssh/k, used by “db”");
}
