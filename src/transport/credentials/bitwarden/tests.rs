use super::*;
use crate::transport::credentials::CredentialError;
use crate::transport::credentials::tests::logged_line;

// ---------------------------------------------------------------------------
// BitwardenSource, against the fake bw under tests/fixtures/ (no real CLI)
// ---------------------------------------------------------------------------

fn fake_bw() -> String {
    format!("{}/tests/fixtures/fake-bw", env!("CARGO_MANIFEST_DIR"))
}

fn bitwarden(session_name: &str, key: Option<&str>) -> BitwardenSource {
    BitwardenSource::with_session_key(
        &fake_bw(),
        session_name,
        key.map(|k| Zeroizing::new(k.to_string())),
    )
}

#[test]
fn bitwarden_item_is_prefixed_session_name() {
    assert_eq!(bitwarden_item_name("prod db"), "wayterm/prod db");
}

#[test]
fn bitwarden_lookup_takes_the_item_with_the_exact_name() {
    // "both" also gets a near-match and a note back, "prod db" an item with
    // the same words in another order, "large" more than a pipe holds.
    for name in ["ok", "both", "prod db", "large"] {
        let secret = bitwarden(name, None).lookup("1", "password");
        assert_eq!(
            secret.as_deref().map(Vec::as_slice),
            Some(&b"test-secret-XYZ"[..]),
            "{name}"
        );
    }
}

#[test]
fn bitwarden_lookup_without_one_exact_item_is_a_logged_miss() {
    for (name, reason) in [
        ("near", "no item has the session's exact name"),
        ("decoy", "no item has the session's exact name"),
        ("case", "no item has the session's exact name"),
        ("none", "no item has the session's exact name"),
        ("twice", "several items have the session's exact name"),
        ("note", "the item has no password"),
        ("null-login", "the item has no password"),
        ("null-password", "the item has no password"),
        ("empty-password", "the item has no password"),
        ("empty", "unreadable bw output"),
        ("malformed", "unreadable bw output"),
        ("wrong-type", "unreadable bw output"),
        ("unexpected", "bw failed: exit status: 1"),
    ] {
        let (buffer, guard) = crate::logging::tests::capture(None);
        let secret = bitwarden(name, None).lookup("7", "password");
        drop(guard);
        assert!(secret.is_none(), "{name}");

        let output = buffer.contents();
        let line = logged_line(&output, "credential lookup failed");
        assert!(line.contains(reason), "{name}: {line}");
        assert!(!output.contains("wayterm/"), "{name}: {output}");
        assert!(!output.contains("-secret"), "{name}: {output}");
    }
}

#[test]
fn bitwarden_passwords_are_unescaped_and_otherwise_verbatim() {
    let password = |json: &str| {
        let items = format!(r#"[{{"name":"wayterm/a\"b","login":{{"password":{json}}}}}]"#);
        item_password(items.as_bytes(), "wayterm/a\"b").map(|p| p.to_vec())
    };
    for text in [
        " spaces kept ",
        "quote \" backslash \\ slash / \\u0041",
        "\u{8}\u{c}\n\r\t\u{1}\u{7f}",
        "é € 😀",
    ] {
        let json = serde_json::to_string(text).unwrap();
        assert_eq!(password(&json), Ok(text.as_bytes().to_vec()), "{json}");
    }
    assert_eq!(
        password(r#""\/\u00e9\u20AC\ud83d\ude00""#),
        Ok("/é€😀".as_bytes().to_vec())
    );
    for not_text in ["12", "{}", r#""\ud83d""#, r#""\ud83dx""#, r#""\ude00""#] {
        assert!(password(not_text).is_err(), "{not_text}");
    }
}

#[test]
fn bitwarden_output_is_read_whole_up_to_the_limit() {
    let output: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
    let read = read_wiping(output.as_slice(), 1 << 20).unwrap();
    assert_eq!(*read, output);
    assert!(read_wiping(output.as_slice(), 50_000).is_err());
    assert!(read_wiping(std::io::repeat(b'x'), 50_000).is_err());
}

#[test]
fn bitwarden_timeout_covers_a_pipe_the_child_left_open() {
    let source = bitwarden("inherited-pipe", None).with_timeout(Duration::from_millis(500));
    let started = Instant::now();
    assert!(source.lookup("1", "password").is_none());
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn bitwarden_passes_the_session_key_through_the_environment() {
    // The fixture exits non-zero if the key shows up in argv.
    let with_key = bitwarden("needs-session", Some("fake-session-key"));
    assert_eq!(
        &*with_key.lookup("1", "password").unwrap(),
        b"test-secret-XYZ"
    );
    assert!(
        bitwarden("needs-session", None)
            .lookup("1", "password")
            .is_none()
    );
}

#[test]
fn bitwarden_missing_binary_is_a_miss() {
    let source = BitwardenSource::with_session_key(
        "/nonexistent/wayterm-test/bw",
        "ok",
        Some(Zeroizing::new("fake-session-key".into())),
    );
    assert!(source.lookup("1", "password").is_none());
}

#[test]
fn a_failed_bitwarden_lookup_is_logged_without_the_item_name() {
    let source = BitwardenSource::with_session_key(
        "/nonexistent/wayterm-test/bw",
        "prod-db",
        Some(Zeroizing::new("fake-session-key".into())),
    );
    let (buffer, guard) = crate::logging::tests::capture(None);
    assert!(source.lookup("7", "password").is_none());
    drop(guard);

    let output = buffer.contents();
    let line = logged_line(&output, "credential lookup failed");
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains(r#"provider="bitwarden""#), "{line}");
    assert!(line.contains("session=7"), "{line}");
    assert!(!output.contains("wayterm/"), "{output}");
    assert!(!output.contains("prod-db"), "{output}");
    assert!(!output.contains("fake-session-key"), "{output}");
}

#[test]
fn bitwarden_timeout_kills_the_child_and_misses() {
    let source = bitwarden("slow", None).with_timeout(Duration::from_millis(300));
    let started = Instant::now();
    assert!(source.lookup("1", "password").is_none());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "child was killed"
    );
}

#[test]
fn bitwarden_is_read_only() {
    let secret = Zeroizing::new(b"x".to_vec());
    assert!(matches!(
        bitwarden("ok", None).store("1", "ok", "password", &secret),
        Err(CredentialError::Unavailable(_))
    ));
}

#[test]
fn bitwarden_status_probe_never_gets_the_session_key() {
    // `bitwarden_status` strips BW_SESSION, so the fixture's guard
    // (exit 91 when it is set) never trips even if the parent has it.
    assert_eq!(
        bitwarden_status(&fake_bw()),
        BitwardenStatus::Detected {
            state: Some("locked".into())
        }
    );
    assert!(matches!(
        bitwarden_status("/nonexistent/wayterm-test/bw"),
        BitwardenStatus::NotDetected(_)
    ));
}

#[test]
fn bitwarden_status_classification() {
    assert_eq!(
        classify_bitwarden_status(true, br#"{"status":"unauthenticated"}"#),
        BitwardenStatus::Detected {
            state: Some("unauthenticated".into())
        }
    );
    assert_eq!(
        classify_bitwarden_status(true, b"not json"),
        BitwardenStatus::Detected { state: None }
    );
    assert!(matches!(
        classify_bitwarden_status(false, b""),
        BitwardenStatus::NotDetected(_)
    ));
}
