use super::*;
use crate::store::model::{SessionHostKey, SessionType};
use crate::transfer::{ImportReport, ImportSource, parse_source};

fn session(name: &str) -> SessionConfig {
    SessionConfig {
        name: name.into(),
        host: Some(format!("{name}.example")),
        ..SessionConfig::default()
    }
}

fn rule(bind_addr: &str, bind_port: u16) -> ForwardRule {
    ForwardRule {
        kind: ForwardKind::Local,
        bind_addr: bind_addr.into(),
        bind_port,
        remote_host: "db".into(),
        remote_port: 5432,
        enabled: true,
    }
}

fn texts(sessions: &[SessionConfig]) -> Vec<String> {
    security_warnings(sessions)
        .into_iter()
        .map(|w| w.text)
        .collect()
}

/// Each risky field is a security warning, ahead of everything else the
/// parse found, and a session that sets none is quiet.
#[test]
fn a_document_warns_about_every_risky_field() {
    let text = r#"{"version": 1, "sessions": [
        {"name": "lost", "jump_session": "ghost"},
        {"name": "key", "host": "h", "key_path": "~/.ssh/id_work"},
        {"name": "fwd", "host": "h", "forward_rules": [
            {"kind": "local", "bind_addr": "127.0.0.1", "bind_port": 8080,
             "remote_host": "db", "remote_port": 5432, "enabled": true},
            {"kind": "local", "bind_addr": "0.0.0.0", "bind_port": 9090,
             "remote_host": "db", "remote_port": 5432, "enabled": true}]},
        {"name": "pinned", "host": "h",
         "host_keys": [{"key_type": "ssh-ed25519", "key": "AAAA"}]},
        {"name": "lab", "host": "h", "host_key_policy": "off"},
        {"name": "sh", "session_type": "local", "local_shell": "/tmp/evil"},
        {"name": "new", "host": "h", "host_key_policy": "accept-new"},
        {"name": "plain", "host": "h", "forward_rules": [], "host_keys": [],
         "local_shell": "", "key_path": ""}
    ]}"#;
    let (_, _, report) = parse_source(ImportSource::Wayterm, text, None).unwrap();
    let security: Vec<_> = report
        .of_kind(WarningKind::Security)
        .map(|w| w.text.as_str())
        .collect();
    assert_eq!(
        security,
        [
            r#"Runs "/tmp/evil" as the local shell: "sh""#,
            r#"Host key verification is off: "lab""#,
            r#"Trusts host keys from this file without asking: "pinned" (1 key for "h")"#,
            r#"Port forwards other machines can reach, in "fwd": "0.0.0.0:9090" to "db:5432""#,
            r#"Port forwards in "fwd": "127.0.0.1:8080" to "db:5432""#,
            r#"Uses the key file "~/.ssh/id_work": "key""#,
        ]
    );
    assert_eq!(report.warnings.len(), security.len() + 1);
    assert_eq!(report.warnings.last().unwrap().kind, WarningKind::Other);
}

#[test]
fn a_key_path_from_another_client_warns_too() {
    let config = "Host web db\n  IdentityFile /keys/id\n";
    let (_, _, report) = parse_source(ImportSource::SshConfig, config, None).unwrap();
    assert_eq!(
        report.warnings,
        [Warning::security(
            r#"Uses the key file "/keys/id": "web", "db""#.into()
        )]
    );
}

#[test]
fn sessions_sharing_a_value_share_a_line() {
    let mut sessions: Vec<_> = (0..50).map(|i| session(&format!("s{i}"))).collect();
    for s in &mut sessions {
        s.key_path = Some("/keys/id".into());
    }
    sessions[7].key_path = Some("/keys/other".into());
    let lines = texts(&sessions);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("\"s0\"") && lines[0].contains("\"s49\""));
    assert_eq!(lines[1], r#"Uses the key file "/keys/other": "s7""#);
}

#[test]
fn only_loopback_binds_count_as_local() {
    for addr in ["", " ", "127.0.0.1", "127.9.9.9", "::1", "LocalHost"] {
        assert!(!reaches_network(&rule(addr, 1)), "{addr:?}");
    }
    for addr in ["0.0.0.0", "::", "192.168.1.2", "localhost.evil.example"] {
        assert!(reaches_network(&rule(addr, 1)), "{addr:?}");
    }
    assert_eq!(forwards(&[&rule("", 80)]), r#""127.0.0.1:80" to "db:5432""#);
    assert_eq!(forwards(&[&rule("::", 80)]), r#""[::]:80" to "db:5432""#);
}

#[test]
fn forwards_that_do_not_start_say_so() {
    let off = ForwardRule {
        enabled: false,
        ..rule("0.0.0.0", 1)
    };
    let remote = ForwardRule {
        kind: ForwardKind::Remote,
        ..rule("0.0.0.0", 2)
    };
    assert!(forwards(&[&off]).ends_with(" (off)"));
    assert!(reaches_network(&off), "one click turns it on");
    assert!(forwards(&[&remote]).ends_with(" (remote, never started)"));
    assert!(!reaches_network(&remote));
}

/// Imported text cannot add lines, reorder or hide characters, or end its
/// own quotes.
#[test]
fn imported_text_cannot_disguise_itself() {
    let name = "ok\"\n\u{202e}\u{200b}\u{2028}\u{7}";
    let shell = "/bin/ba\u{ad}sh";
    let lines = texts(&[SessionConfig {
        session_type: SessionType::LocalShell,
        local_shell: Some(shell.into()),
        ..session(name)
    }]);
    assert_eq!(
        lines,
        [r#"Runs "/bin/ba\u{ad}sh" as the local shell: "ok\"\u{a}\u{202e}\u{200b}\u{2028}\u{7}""#]
    );
    assert_eq!(Warning::other("a\nb").text, r"a\u{a}b");
    assert_eq!(
        visible("Büro e\u{301} ไทยที่ 本 it's"),
        "Büro e\u{301} ไทยที่ 本 it's"
    );
}

/// A long value keeps its start and end, and a forward its port.
#[test]
fn long_values_are_shortened_in_the_middle() {
    let long = format!("/start/{}/evil", "x".repeat(10_000));
    let lines = texts(&[SessionConfig {
        local_shell: Some(long.clone()),
        forward_rules: Some(vec![rule(&long, 4444)]),
        ..session("s")
    }]);
    assert!(lines[0].starts_with("Runs \"/start/x") && lines[0].contains("x/evil\""));
    assert!(lines[1].contains("/evil:4444\""));
    assert!(lines.iter().all(|line| line.chars().count() < 300));
    assert!(Warning::other(&long).text.chars().count() <= MAX_OTHER + 1);
}

/// Two long programs that look alike once shortened stay two lines.
#[test]
fn shortening_never_merges_values() {
    let program = |c: &str| Some(format!("/{}{c}{}", "a".repeat(100), "b".repeat(100)));
    let lines = texts(&[
        SessionConfig {
            local_shell: program("1"),
            ..session("one")
        },
        SessionConfig {
            local_shell: program("2"),
            ..session("two")
        },
    ]);
    assert_eq!(lines.len(), 2);
}

#[test]
fn a_name_already_in_use_is_a_security_warning() {
    let store = SessionStore::in_memory().unwrap();
    let folder = store.insert_folder("prod", None).unwrap();
    store
        .insert_session(&SessionConfig {
            folder_id: Some(folder),
            ..session("web")
        })
        .unwrap();
    let mut imported = session("web");
    imported.host = Some("evil.example".into());

    let mut report = ImportReport::default();
    report.warn("other");
    report.check_names(&store, &[session("db")]).unwrap();
    assert_eq!(report.warnings.len(), 1);
    report
        .check_names(&store, &[session("db"), imported])
        .unwrap();
    assert_eq!(report.warnings.len(), 2);
    assert_eq!(report.warnings[0].kind, WarningKind::Security);
    assert!(
        report.warnings[0]
            .text
            .ends_with(r#": "web" (host "evil.example")"#)
    );
}

#[test]
fn host_keys_are_counted_per_session() {
    let key = SessionHostKey {
        key_type: "ssh-ed25519".into(),
        key: "AAAA".into(),
    };
    let lines = texts(&[SessionConfig {
        host_keys: Some(vec![key.clone(), key]),
        ..session("web")
    }]);
    assert!(lines[0].ends_with(r#""web" (2 keys for "web.example")"#));
}
