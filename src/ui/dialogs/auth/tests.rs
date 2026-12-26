//! The dialog's display-free logic and its closure adapter (with a fake
//! runner in place of the dialog).

use std::sync::Arc;

use super::*;

/// Own the default main context for the test's body, so
/// `run_on_gtk_main_thread` takes its inline path. Without this, another
/// test thread touching glib can make `invoke` queue the work on a context
/// nobody iterates, and the test hangs. Never leak the guard: ownership is
/// thread-bound and would block every other test.
#[cfg(test)]
pub(crate) fn acquire_default_ctx() -> gtk4::glib::MainContextAcquireGuard<'static> {
    let ctx: &'static gtk4::glib::MainContext =
        Box::leak(Box::new(gtk4::glib::MainContext::default()));
    let mut attempts = 0;
    loop {
        match ctx.acquire() {
            Ok(guard) => return guard,
            Err(_) => {
                attempts += 1;
                assert!(attempts < 200, "default MainContext stuck owned");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

fn prompt(text: &str, echo: bool) -> ChallengePrompt {
    ChallengePrompt {
        prompt: text.to_string(),
        echo,
    }
}

fn answers(texts: &[&str]) -> Vec<Zeroizing<String>> {
    let own = |text: &&str| Zeroizing::new(text.to_string());
    texts.iter().map(own).collect()
}

#[test]
fn field_specs_preserve_order_and_echo_flags() {
    let prompts = [
        prompt("Password: ", false),
        prompt("Verification code: ", true),
    ];
    let specs = field_specs(&prompts);
    assert_eq!(specs.len(), 2);
    assert_eq!(
        specs,
        vec![
            ChallengeField {
                label: "Password:".to_string(),
                echo: false,
            },
            ChallengeField {
                label: "Verification code:".to_string(),
                echo: true,
            },
        ]
    );
}

#[test]
fn field_specs_relabel_empty_prompts() {
    let specs = field_specs(&[prompt("   ", false)]);
    assert_eq!(specs[0].label, "Response");
    assert!(!specs[0].echo);
}

#[test]
fn field_specs_of_empty_prompt_list_is_empty() {
    assert!(field_specs(&[]).is_empty());
}

#[test]
fn window_title_names_the_target() {
    let title = window_title("bastion");
    assert!(title.contains("bastion"), "{title}");
    assert!(title.contains("Authentication"), "{title}");
}

#[test]
fn the_headings_name_the_asker() {
    assert_eq!(server_heading("alex@bastion"), "alex@bastion asks:");
    let own = own_heading("prod");
    assert!(own.contains("Wayterm") && own.contains("prod"), "{own}");
}

#[test]
fn responses_match_prompt_count_and_order() {
    let prompts = [prompt("Password: ", false), prompt("OTP: ", true)];
    let fields = answers(&["hunter2", "123456"]);
    let responses = responses_from_fields(&prompts, fields);
    assert_eq!(responses, answers(&["hunter2", "123456"]));
    assert_eq!(responses.len(), prompts.len());
}

#[test]
fn responses_pad_missing_entries() {
    let prompts = [prompt("a", false), prompt("b", true), prompt("c", false)];
    let fields = answers(&["one"]);
    assert_eq!(
        responses_from_fields(&prompts, fields),
        answers(&["one", "", ""])
    );
}

#[test]
fn responses_drop_extra_entries() {
    let prompts = [prompt("a", false)];
    let fields = answers(&["one", "two"]);
    assert_eq!(responses_from_fields(&prompts, fields), answers(&["one"]));
}

#[test]
fn responses_of_no_prompts_is_empty() {
    assert!(responses_from_fields(&[], answers(&["stray"])).is_empty());
}

#[test]
fn responses_keep_secrets_verbatim() {
    // Passwords must not be trimmed: a leading or trailing space is significant.
    let prompts = [prompt("Passphrase: ", false)];
    let fields = answers(&["  pad d e  "]);
    assert_eq!(
        responses_from_fields(&prompts, fields),
        answers(&["  pad d e  "])
    );
}

fn challenge(asker: Asker, prompts: &[ChallengePrompt]) -> Challenge {
    Challenge {
        asker,
        instructions: None,
        prompts: prompts.to_vec(),
    }
}

fn responder_with<R>(runner: R) -> ChallengeResponder
where
    R: Fn(&str, &str, &Challenge) -> Option<Vec<Zeroizing<String>>> + Send + Sync + 'static,
{
    challenge_responder_with("prod".to_string(), "alex@bastion".to_string(), runner)
}

#[test]
fn challenge_responder_forwards_the_challenge_to_the_runner() {
    let _ctx = acquire_default_ctx();
    let asked = challenge(
        Asker::Server {
            name: Some("2FA".into()),
        },
        &[prompt("Password: ", false), prompt("OTP: ", true)],
    );
    let expected = asked.clone();
    let responder = responder_with(move |name, _, challenge| {
        assert_eq!(name, "prod");
        assert_eq!(*challenge, expected);
        Some(answers(&["one", "two"]))
    });
    assert_eq!(
        responder(&asked).expect("answered"),
        answers(&["one", "two"])
    );
}

/// The retry of a wrong password comes through the same responder, but
/// Wayterm asks it.
#[test]
fn the_responder_heads_each_challenge_by_its_asker() {
    let _ctx = acquire_default_ctx();
    let responder = responder_with(|_, heading, _| Some(answers(&[heading])));
    let server = challenge(Asker::Server { name: None }, &[prompt("Password: ", false)]);
    assert_eq!(
        responder(&server).unwrap(),
        answers(&[&server_heading("alex@bastion")])
    );
    let own = Challenge::own("Password (retry): ", None);
    assert_eq!(responder(&own).unwrap(), answers(&[&own_heading("prod")]));
}

/// The auth chain calls the responder once per round; a cancelled round must
/// keep reporting cancellation rather than caching an answer.
#[test]
fn challenge_responder_propagates_every_cancellation() {
    let _ctx = acquire_default_ctx();
    let responder = responder_with(|_, _, _| None);
    for _ in 0..3 {
        assert!(responder(&Challenge::own("Password: ", None)).is_none());
    }
}

#[test]
fn challenge_responder_is_send_and_sync() {
    // No guard needed: never invokes a context, only moves the Arc across threads.
    let responder = challenge_responder("prod", "alex@bastion");
    let handle = std::thread::spawn(move || {
        let _ = Arc::strong_count(&responder);
    });
    handle.join().expect("responder moved across threads");
}
