use std::fs;
use std::path::Path;

use super::*;
use crate::store::model::{AuthMethod, SessionHostKey, SessionType, SshOptions};

fn ssh(text: &str, base: Option<&Path>) -> Parsed {
    parse_source(ImportSource::SshConfig, text, base).unwrap()
}

fn find<'a>(sessions: &'a [SessionConfig], name: &str) -> &'a SessionConfig {
    sessions
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no session {name}"))
}

fn has_warning(report: &ImportReport, needle: &str) -> bool {
    report.warnings.iter().any(|w| w.text.contains(needle))
}

/// [`ssh`] for the local user `me`, so that a missing `User` is known.
fn ssh_as_me(text: &str, base: Option<&Path>) -> Parsed {
    ssh_config::parse_as(text, base, None, Some("me".to_string()))
}

// ---- ~/.ssh/config scanner ----

#[test]
fn ssh_config_value_forms() {
    let text = "\
# leading comment
Host web db   # two aliases
  HostName=10.0.0.5
  user = deploy
  PORT 2222
  IdentityFile \"/keys/my key\" # quoted, with a space
  IdentityFile /keys/second
  IdentitiesOnly yes
  ServerAliveInterval 30
Host bare
  user first
  User second
";
    let (folders, sessions, report) = ssh(text, None);
    assert!(folders.is_empty());
    assert_eq!(sessions.len(), 3);
    for name in ["web", "db"] {
        let s = find(&sessions, name);
        assert_eq!(s.session_type, SessionType::SSH);
        assert_eq!(s.host.as_deref(), Some("10.0.0.5"));
        assert_eq!(s.username.as_deref(), Some("deploy"));
        assert_eq!(s.port, Some(2222));
        assert_eq!(s.key_path.as_deref(), Some("/keys/my key"));
        assert_eq!(s.auth_method, Some(AuthMethod::Key));
        assert_eq!(
            s.ssh_options,
            Some(SshOptions {
                compression: false,
                keepalive_interval: Some(30),
                keepalive_count: None,
                ssh_w_fallback: false,
            })
        );
    }
    let bare = find(&sessions, "bare");
    assert_eq!(bare.username.as_deref(), Some("first"), "first value wins");
    assert_eq!(bare.host.as_deref(), Some("bare"), "the alias is the host");
    assert_eq!(report.templates, 0);
    assert_eq!(report.skipped, 0);
    let others: Vec<_> = report.of_kind(WarningKind::Other).collect();
    assert!(others.is_empty(), "{others:?}");
}

/// Without `HostName` the alias is the host, and without `User` the login is
/// this process's user, as ssh takes them. A template gets neither.
#[test]
fn ssh_config_defaults_to_the_alias_and_the_local_user() {
    let id = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let me = String::from_utf8(id.stdout).unwrap();
    let text = "Host example.com\n  Port 2222\nHost *.corp\n  Port 23\n";
    let (_, sessions, _) = ssh(text, None);
    let session = find(&sessions, "example.com");
    assert_eq!(session.username.as_deref(), Some(me.trim()));
    assert_eq!(session.host.as_deref(), Some("example.com"));
    let template = find(&sessions, "*.corp");
    assert_eq!((&template.host, &template.username), (&None, &None));

    let text = "Host named\n  User them\nHost unnamed\n";
    let (_, sessions, _) = ssh_as_me(text, None);
    assert_eq!(find(&sessions, "named").username.as_deref(), Some("them"));
    assert_eq!(find(&sessions, "unnamed").username.as_deref(), Some("me"));
}

/// `IdentityFile` brings the key method with its path, unless the path
/// holds a token or variable it cannot be loaded with; `none` brings
/// neither, and a host without one keeps no method.
#[test]
fn ssh_config_identity_file_brings_key_method() {
    let text = "\
Host keyed
  IdentityFile /keys/id_work
Host token
  IdentityFile /keys/%h.key
Host variable
  IdentityFile ${HOME}/keys/id_work
Host unkeyed
  IdentityFile none
Host plain
  User u
";
    let (_, sessions, _) = ssh(text, None);
    let keyed = find(&sessions, "keyed");
    assert_eq!(keyed.auth_method, Some(AuthMethod::Key));
    assert_eq!(keyed.key_path.as_deref(), Some("/keys/id_work"));
    for (name, path) in [
        ("token", "/keys/%h.key"),
        ("variable", "${HOME}/keys/id_work"),
    ] {
        let s = find(&sessions, name);
        assert_eq!(s.auth_method, None, "{name}");
        assert_eq!(s.key_path.as_deref(), Some(path), "{name}");
    }
    for name in ["unkeyed", "plain"] {
        let s = find(&sessions, name);
        assert_eq!((&s.auth_method, &s.key_path), (&None, &None), "{name}");
    }
}

/// `Compression` and `ServerAliveInterval` each keep their first value,
/// in either order; `Compression no` alone stores no options.
#[test]
fn ssh_config_compression() {
    let text = "\
Host zipped
  Compression yes
  ServerAliveInterval 20
Host kept
  ServerAliveInterval 10
  Compression YES
Host plain
  Compression no
Host first-wins
  Compression no
  Compression yes
Host bad
  Compression maybe
";
    let (_, sessions, report) = ssh(text, None);
    let options = |name| find(&sessions, name).ssh_options.clone();
    let compressed = |interval| SshOptions {
        compression: true,
        keepalive_interval: interval,
        ..SshOptions::default()
    };
    assert_eq!(options("zipped"), Some(compressed(Some(20))));
    assert_eq!(options("kept"), Some(compressed(Some(10))));
    assert_eq!(options("plain"), None);
    assert_eq!(options("first-wins"), None, "first value wins");
    assert_eq!(options("bad"), None);
    assert!(
        has_warning(&report, "Compression \"maybe\""),
        "{:?}",
        report.warnings
    );
}

#[test]
fn ssh_config_continuation_line() {
    let (_, sessions, _) = ssh("Host one \\\n two\n  User u\n", None);
    assert_eq!(sessions.len(), 2);
    assert_eq!(find(&sessions, "two").username.as_deref(), Some("u"));
}

/// A comment ends with its line, a backslash at its end included.
#[test]
fn ssh_config_comment_ending_in_a_backslash_ends_there() {
    let text = "\
# keys in C:\\ssh\\
Host prod
  HostName p
  User ops # not C:\\ssh\\
Host last
  HostName l
";
    let (_, sessions, _) = ssh(text, None);
    assert_eq!(find(&sessions, "last").host.as_deref(), Some("l"));
    assert_eq!(find(&sessions, "prod").host.as_deref(), Some("p"));
}

#[test]
fn ssh_config_wildcards_become_templates_and_negations_skip() {
    let text = "\
Host *.corp !bastion.corp exact
  HostName %h.internal
  User ops
Host ?b
  Port 23
Host !nope
  User ghost
";
    let (_, sessions, report) = ssh(text, None);
    let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["*.corp", "exact", "?b"]);
    let template = find(&sessions, "*.corp");
    assert_eq!(template.host, None, "no host for a wildcard pattern");
    assert_eq!(template.username.as_deref(), Some("ops"));
    assert_eq!(find(&sessions, "?b").port, Some(23));
    let exact = find(&sessions, "exact");
    assert_eq!(exact.host.as_deref(), Some("exact.internal"));
    assert_eq!(report.templates, 2);
    assert_eq!(report.skipped, 2);
}

/// `#` starts a comment only at the start of a word, as in ssh.
#[test]
fn ssh_config_hash_inside_a_word_is_kept() {
    let text = "\
Host a#b
  HostName h#1
  User ada#1 #a comment
  IdentityFile \"/keys/a\"#b
";
    let (_, sessions, _) = ssh(text, None);
    let session = find(&sessions, "a#b");
    assert_eq!(session.host.as_deref(), Some("h#1"));
    assert_eq!(session.username.as_deref(), Some("ada#1"));
    assert_eq!(session.key_path.as_deref(), Some("/keys/a#b"));
}

#[test]
fn ssh_config_identities_only_takes_true_and_false() {
    let text = "\
Host flagged
  IdentitiesOnly TRUE
Host unflagged
  IdentitiesOnly false
  IdentitiesOnly yes
Host bad
  IdentitiesOnly on
";
    let (_, sessions, report) = ssh(text, None);
    assert_eq!(
        find(&sessions, "flagged").auth_method,
        Some(AuthMethod::Key)
    );
    assert_eq!(find(&sessions, "unflagged").auth_method, None);
    assert_eq!(find(&sessions, "bad").auth_method, None);
    assert!(
        has_warning(&report, "bad: IdentitiesOnly \"on\""),
        "{:?}",
        report.warnings
    );
}

/// `ServerAliveInterval` is a time (ssh_config(5) TIME FORMATS), and `none`
/// leaves it for a later line.
#[test]
fn ssh_config_server_alive_interval_takes_a_time() {
    let text = "\
Host minute
  ServerAliveInterval 1m
Host long
  ServerAliveInterval 1H30m
Host later
  ServerAliveInterval none
  ServerAliveInterval 20
Host bad
  ServerAliveInterval +5
";
    let (_, sessions, report) = ssh(text, None);
    let interval = |name| {
        let options = find(&sessions, name).ssh_options.as_ref();
        options.and_then(|options| options.keepalive_interval)
    };
    assert_eq!(interval("minute"), Some(60));
    assert_eq!(interval("long"), Some(5400));
    assert_eq!(interval("later"), Some(20));
    assert_eq!(interval("bad"), None);
    let warned: Vec<_> = report.of_kind(WarningKind::Other).collect();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(has_warning(&report, "bad: ServerAliveInterval \"+5\""));
}

/// `%h` in a `HostName` is the alias and `%%` a percent sign. ssh refuses
/// any other token, so such a value is kept as written, with a warning.
#[test]
fn ssh_config_host_name_tokens() {
    let text = "\
Host web1 db1
  HostName %h.corp.example.com
Host app.lab
Host *.lab
  HostName %h.internal
Host literal
  HostName %%h.%h
Host other
  HostName %p.example
Host dangling
  HostName odd%
";
    let (_, sessions, report) = ssh(text, None);
    let host = |name| find(&sessions, name).host.as_deref();
    assert_eq!(host("web1"), Some("web1.corp.example.com"));
    assert_eq!(host("db1"), Some("db1.corp.example.com"));
    assert_eq!(host("app.lab"), Some("app.lab.internal"));
    assert_eq!(host("literal"), Some("%h.literal"));
    assert_eq!(host("other"), Some("%p.example"));
    assert_eq!(host("dangling"), Some("odd%"));
    let warned: Vec<_> = report.of_kind(WarningKind::Other).collect();
    assert_eq!(warned.len(), 2, "{warned:?}");
    assert!(has_warning(&report, "other: HostName \"%p.example\""));
    assert!(has_warning(&report, "dangling: HostName \"odd%\""));
}

/// Every `Host` block matching an alias applies to it, in file order with
/// the first value winning, negations excluding; a wildcard pattern's
/// template has only what its own lines set.
#[test]
fn ssh_config_every_matching_block_applies_to_an_alias() {
    let text = "\
Host web
  HostName web.example
  Port 2201
Host e?rly
  User first
Host early
  User late
Host bastion
  HostName bastion.example
Host *.lab !db.lab
  User tester
  ProxyJump bastion
Host app.lab db.lab
  Port 2300
Host *
  User deploy
  Port 22
  IdentityFile /keys/id_work
  Compression yes
  ServerAliveInterval 30
";
    let (_, sessions, report) = ssh(text, None);
    let jump = sessions.iter().position(|s| s.name == "bastion").unwrap() as i64;

    let web = find(&sessions, "web");
    assert_eq!(web.username.as_deref(), Some("deploy"));
    assert_eq!(web.key_path.as_deref(), Some("/keys/id_work"));
    assert_eq!(web.auth_method, Some(AuthMethod::Key));
    assert_eq!(web.port, Some(2201), "first value wins");
    assert_eq!(
        web.ssh_options,
        Some(SshOptions {
            compression: true,
            keepalive_interval: Some(30),
            ..SshOptions::default()
        })
    );
    assert_eq!(web.jump_session_id, None);
    assert_eq!(
        find(&sessions, "early").username.as_deref(),
        Some("first"),
        "a wildcard block read first wins"
    );
    let app = find(&sessions, "app.lab");
    assert_eq!(app.username.as_deref(), Some("tester"));
    assert_eq!(app.port, Some(2300));
    assert_eq!(app.jump_session_id, Some(jump));
    let excluded = find(&sessions, "db.lab");
    assert_eq!(excluded.username.as_deref(), Some("deploy"), "negated");
    assert_eq!(excluded.jump_session_id, None, "negated");

    let lab = find(&sessions, "*.lab");
    assert_eq!(lab.username.as_deref(), Some("tester"));
    assert_eq!((&lab.port, &lab.key_path), (&None, &None));
    let any = find(&sessions, "*");
    assert_eq!(any.username.as_deref(), Some("deploy"));
    assert_eq!(any.host, None);
    assert_eq!(report.templates, 3);
    assert_eq!(report.skipped, 1);
}

/// `IdentitiesOnly no` is a value like any other: a later `yes` comes too
/// late to set the key method.
#[test]
fn ssh_config_identities_only_no_wins_over_a_later_yes() {
    let text = "\
Host twice
  IdentitiesOnly no
Host twice
  IdentitiesOnly yes
Host once
  IdentitiesOnly no
Host *
  IdentitiesOnly yes
";
    let (_, sessions, _) = ssh(text, None);
    assert_eq!(find(&sessions, "twice").auth_method, None);
    assert_eq!(find(&sessions, "once").auth_method, None);
    assert_eq!(find(&sessions, "*").auth_method, Some(AuthMethod::Key));
}

/// A `ProxyJump` from a wildcard block reaches the jump host itself too,
/// which cannot jump through itself.
#[test]
fn ssh_config_proxy_jump_from_a_wildcard_skips_the_jump_host() {
    let text = "Host app\nHost bastion\nHost *\n  ProxyJump bastion\n";
    let (_, sessions, report) = ssh(text, None);
    let jump = sessions.iter().position(|s| s.name == "bastion").unwrap() as i64;
    assert_eq!(find(&sessions, "app").jump_session_id, Some(jump));
    assert_eq!(find(&sessions, "bastion").jump_session_id, None);
    assert!(
        has_warning(&report, "bastion: ProxyJump bastion is the session itself"),
        "{:?}",
        report.warnings
    );
}

/// ssh ignores a `ProxyJump` that comes after a `ProxyCommand`, so a
/// wildcard block's jump host does not reach such an alias.
#[test]
fn ssh_config_proxy_command_outranks_a_later_proxy_jump() {
    let text = "\
Host web
  ProxyCommand nc %h %p
Host app
Host bastion
Host *
  ProxyJump bastion
";
    let (_, sessions, _) = ssh(text, None);
    assert_eq!(find(&sessions, "web").jump_session_id, None);
    assert!(find(&sessions, "app").jump_session_id.is_some());
}

/// As in ssh, a `Host` line in an included file applies only where the
/// block holding the `Include` does.
#[test]
fn ssh_config_blocks_in_an_include_stay_inside_the_including_block() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("work"),
        "Host *\n  User worker\nHost work-db home\n  Port 5\nHost lost\n  Port 6\n",
    )
    .unwrap();
    let text = "Host work-*\n  Include work\nHost work-web home\n";
    let (_, sessions, report) = ssh(text, Some(dir.path()));
    assert_eq!(
        find(&sessions, "work-web").username.as_deref(),
        Some("worker")
    );
    let db = find(&sessions, "work-db");
    assert_eq!(db.username.as_deref(), Some("worker"));
    assert_eq!(db.port, Some(5));
    for name in ["home", "lost"] {
        let s = find(&sessions, name);
        assert_ne!(s.username.as_deref(), Some("worker"), "{name}");
        assert_eq!(s.port, None, "{name}");
    }
    assert!(
        has_warning(
            &report,
            "lost: ssh never applies the Host block that names it"
        ),
        "{:?}",
        report.warnings
    );
    assert!(!has_warning(&report, "home: ssh never"));
}

#[test]
fn ssh_config_match_blocks_are_skipped() {
    let text = "\
Host a
  User ua
Match host a exec \"true\"
  User from-match
  Port 1
Match all
  Include never-read
Host b
  User ub
";
    let (_, sessions, report) = ssh(text, None);
    assert_eq!(sessions.len(), 2);
    assert_eq!(find(&sessions, "a").username.as_deref(), Some("ua"));
    assert_eq!(find(&sessions, "a").port, None);
    assert_eq!(find(&sessions, "b").username.as_deref(), Some("ub"));
    assert!(
        has_warning(&report, "2 Match blocks skipped"),
        "{:?}",
        report.warnings
    );
    assert!(!has_warning(&report, "never-read"));
}

#[test]
fn ssh_config_global_options_are_reported() {
    let (_, sessions, report) = ssh_as_me("User everyone\nHost a\n", None);
    assert_eq!(find(&sessions, "a").username.as_deref(), Some("me"));
    assert!(has_warning(&report, "outside any Host block"));
}

#[test]
fn ssh_config_include_chain() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join("config.d")).unwrap();
    fs::write(
        base.join("config.d/10-work"),
        "Host work\n  HostName work.example\n  User inc\n",
    )
    .unwrap();
    fs::write(base.join("config.d/20-lab"), "Host lab\n  Port 2200\n").unwrap();
    fs::write(base.join("config.d/notes.txt"), "Host not-globbed\n").unwrap();
    fs::write(base.join("extra"), "Host extra\n").unwrap();
    let main = format!(
        "Include config.d/??-* extra\nInclude missing-file\nInclude {}/extra\n\
         Host work\n  User main\n  Port 2201\n",
        base.display()
    );
    let (_, sessions, report) = ssh(&main, Some(base));
    let work = find(&sessions, "work");
    assert_eq!(work.host.as_deref(), Some("work.example"));
    assert_eq!(
        work.username.as_deref(),
        Some("inc"),
        "included value came first"
    );
    assert_eq!(work.port, Some(2201), "later values fill gaps");
    assert_eq!(find(&sessions, "lab").port, Some(2200));
    find(&sessions, "extra");
    assert!(!sessions.iter().any(|s| s.name == "not-globbed"));
    assert!(
        has_warning(&report, "missing-file: file not found"),
        "{:?}",
        report.warnings
    );
}

/// `~/` is the home directory, also when more slashes follow it.
#[test]
fn ssh_config_include_from_the_home_directory() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("one-slash"), "Host one\n").unwrap();
    fs::write(home.path().join("two-slashes"), "Host two\n").unwrap();
    let text = "Include ~/one-slash\nInclude ~//two-slashes\n";
    let (_, sessions, report) =
        ssh_config::parse_as(text, None, Some(home.path().to_path_buf()), None);
    let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["one", "two"], "{:?}", report.warnings);
}

/// As in glob(7), only a pattern that starts with a dot matches a dot file.
#[test]
fn ssh_config_include_glob_skips_dot_files() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join("config.d")).unwrap();
    fs::write(base.join("config.d/work"), "Host web\n  HostName visible\n").unwrap();
    let hidden = "Host web\n  HostName hidden\nHost old\n";
    fs::write(base.join("config.d/.work"), hidden).unwrap();

    let (_, sessions, _) = ssh("Include config.d/*\n", Some(base));
    assert_eq!(find(&sessions, "web").host.as_deref(), Some("visible"));
    assert_eq!(sessions.len(), 1);
    let (_, sessions, _) = ssh("Include config.d/?work\n", Some(base));
    assert!(sessions.is_empty(), "`?` does not match a leading dot");
    for pattern in ["config.d/.w*", "config.d/.work"] {
        let (_, sessions, _) = ssh(&format!("Include {pattern}\n"), Some(base));
        assert_eq!(find(&sessions, "web").host.as_deref(), Some("hidden"));
    }
}

/// A backslash escapes a quote, another backslash and, outside quotes, a
/// space, as ssh reads them; before anything else it stays.
#[test]
fn ssh_config_backslash_escapes() {
    let text = r#"
Host space
  IdentityFile /k/my\ key
Host quoted-space
  IdentityFile "/k/q\ x"
Host quotes
  IdentityFile /k/a\"b\'c
Host doubled
  IdentityFile /k/a\\\\b
Host single
  User CORP\alice
Host trailing
  User odd\\
  Port 2200
"#;
    let (_, sessions, _) = ssh(text, None);
    let key = |name| find(&sessions, name).key_path.as_deref();
    assert_eq!(key("space"), Some("/k/my key"));
    assert_eq!(key("quoted-space"), Some(r"/k/q\ x"));
    assert_eq!(key("quotes"), Some(r#"/k/a"b'c"#));
    assert_eq!(key("doubled"), Some(r"/k/a\\b"));
    let user = |name| find(&sessions, name).username.as_deref();
    assert_eq!(user("single"), Some(r"CORP\alice"));
    assert_eq!(user("trailing"), Some(r"odd\"));
    assert_eq!(find(&sessions, "trailing").port, Some(2200));
}

/// In the file name of an `Include`, `[…]` is a set as in glob(7), with
/// ranges and `!`; as for ssh, `^` in one stands for itself.
#[test]
fn ssh_config_include_glob_sets() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join("conf.d")).unwrap();
    for (file, host) in [
        ("1a", "one"),
        ("9b", "nine"),
        ("ab", "a"),
        ("bb", "b"),
        ("cb", "c"),
        ("^b", "caret"),
        ("[x", "bracket"),
        (".ab", "hidden"),
    ] {
        fs::write(base.join("conf.d").join(file), format!("Host {host}\n")).unwrap();
    }
    let cases: [(&str, &[&str]); 8] = [
        ("[0-9]*", &["one", "nine"]),
        ("[ab]b", &["a", "b"]),
        ("[a-b]b", &["a", "b"]),
        ("[!a]b", &["nine", "b", "c", "caret"]),
        ("[^a]b", &["caret", "a"]),
        ("[[]x", &["bracket"]),
        ("[x", &["bracket"]),
        ("[.]ab", &[]),
    ];
    for (pattern, hosts) in cases {
        let (_, sessions, _) = ssh(&format!("Include conf.d/{pattern}\n"), Some(base));
        let mut names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        let mut hosts = hosts.to_vec();
        names.sort_unstable();
        hosts.sort_unstable();
        assert_eq!(names, hosts, "{pattern}");
    }
}

/// ssh refuses port 0, so it is no port to import.
#[test]
fn ssh_config_port_zero_is_not_a_port() {
    let (_, sessions, report) = ssh("Host zero\n  Port 0\n", None);
    assert_eq!(find(&sessions, "zero").port, None);
    assert!(
        has_warning(&report, "zero: Port \"0\" is not a port number"),
        "{:?}",
        report.warnings
    );
}

/// ssh expands `%` tokens and `${…}` variables in a `User`; an import keeps
/// them as written and says so.
#[test]
fn ssh_config_user_with_a_token_is_warned_about() {
    let text = "\
Host token
  User %u
Host variable
  User ${USER}
Host *.lab
  User %r
Host plain
  User ada
";
    let (_, sessions, report) = ssh(text, None);
    let warned: Vec<_> = report.of_kind(WarningKind::Other).collect();
    assert_eq!(warned.len(), 3, "{warned:?}");
    for (name, user) in [("token", "%u"), ("variable", "${USER}"), ("*.lab", "%r")] {
        assert_eq!(find(&sessions, name).username.as_deref(), Some(user));
        let warning = format!("{name}: User \"{user}\" holds a token or variable");
        assert!(has_warning(&report, &warning), "{warned:?}");
    }
}

/// ssh tries every `IdentityFile` that applies; an import keeps one, and a
/// host's own comes before a wildcard's, wherever they are in the file.
#[test]
fn ssh_config_a_hosts_own_identity_file_wins() {
    let text = "\
Host *
  IdentityFile /keys/any
Host web
  IdentityFile /keys/web
  IdentityFile /keys/web-second
Host db mail
  User x
Host db
  IdentityFile /keys/db
";
    let (_, sessions, _) = ssh(text, None);
    let key = |name| find(&sessions, name).key_path.as_deref();
    assert_eq!(key("web"), Some("/keys/web"));
    assert_eq!(key("db"), Some("/keys/db"));
    assert_eq!(key("mail"), Some("/keys/any"), "it has no key of its own");
}

/// A `*` in an `Include` is a wildcard also where the file's name holds one.
#[test]
fn ssh_config_include_glob_takes_a_file_named_with_a_star() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join("conf.d")).unwrap();
    fs::write(base.join("conf.d/*s.conf"), "Host star\n").unwrap();
    fs::write(base.join("conf.d/a.conf"), "Host plain\n").unwrap();
    for pattern in ["*", "*.conf"] {
        let (_, sessions, _) = ssh(&format!("Include conf.d/{pattern}\n"), Some(base));
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["star", "plain"], "{pattern}");
    }
}

/// Only a directory an `Include` names itself can be a pattern: the folder
/// of the chosen file is a name, whatever it holds.
#[test]
fn ssh_config_include_glob_below_a_folder_with_brackets() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("backup[1]");
    fs::create_dir_all(base.join("conf.d")).unwrap();
    fs::write(base.join("conf.d/web"), "Host web\n").unwrap();

    let (_, sessions, report) = ssh("Include conf.d/*\n", Some(&base));
    assert_eq!(sessions.len(), 1, "{:?}", report.warnings);
    assert_eq!(sessions[0].name, "web");

    let (_, sessions, report) = ssh("Include conf.[d]/*\n", Some(&base));
    assert!(sessions.is_empty());
    assert!(
        has_warning(&report, "wildcards in directory names are not supported"),
        "{:?}",
        report.warnings
    );
}

#[test]
fn ssh_config_include_inside_host_applies_to_that_host() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("common"),
        "User shared\nHost other\n  User o\n",
    )
    .unwrap();
    let (_, sessions, _) = ssh_as_me("Host a\n  Include common\n  Port 7\n", Some(dir.path()));
    let a = find(&sessions, "a");
    assert_eq!(a.username.as_deref(), Some("shared"));
    assert_eq!(
        a.port,
        Some(7),
        "the including block resumes after the Include"
    );
    // The included file's own `Host` line counts only inside `Host a`, so
    // ssh gives `other` nothing from it.
    assert_eq!(find(&sessions, "other").username.as_deref(), Some("me"));
}

#[test]
fn ssh_config_include_cycle_and_depth_cap() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::write(base.join("loop-a"), "Host la\nInclude loop-b\n").unwrap();
    fs::write(base.join("loop-b"), "Host lb\nInclude loop-a\n").unwrap();
    let (_, sessions, report) = ssh("Include loop-a\n", Some(base));
    assert_eq!(sessions.len(), 2);
    assert!(
        has_warning(&report, "include cycle"),
        "{:?}",
        report.warnings
    );

    for level in 1..=7 {
        let next = format!("Host d{level}\nInclude d{}\n", level + 1);
        fs::write(base.join(format!("d{level}")), next).unwrap();
    }
    let (_, sessions, report) = ssh("Include d1\n", Some(base));
    let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["d1", "d2", "d3", "d4", "d5"]);
    assert!(
        has_warning(&report, "nested deeper than 5"),
        "{:?}",
        report.warnings
    );
}

#[test]
fn ssh_config_include_refuses_non_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join("adir")).unwrap();
    std::os::unix::fs::symlink(base.join("adir"), base.join("link-to-dir")).unwrap();
    let fifo = base.join("fifo");
    let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a valid NUL-terminated path; mkfifo only creates the node.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    let (_, sessions, report) = ssh("Include link-to-dir fifo\nHost after\n", Some(base));
    assert_eq!(sessions.len(), 1);
    let refusals = report
        .warnings
        .iter()
        .filter(|w| w.text.contains("not a regular file"))
        .count();
    assert_eq!(refusals, 2, "{:?}", report.warnings);
}

#[test]
fn ssh_config_relative_include_without_base_warns() {
    let (_, _, report) = ssh("Include config.d/*\n", None);
    assert!(has_warning(&report, "no base directory"));
}

#[test]
fn ssh_config_proxy_jump_resolves_or_drops() {
    let text = "\
Host app
  ProxyJump bastion
Host bastion
  HostName bastion.example
Host far
  ProxyJump nowhere
Host chain
  ProxyJump bastion,app
Host self
  ProxyJump self
";
    let (folders, sessions, report) = ssh(text, None);
    let bastion = sessions.iter().position(|s| s.name == "bastion").unwrap();
    assert_eq!(find(&sessions, "app").jump_session_id, Some(bastion as i64));
    for dropped in ["far", "chain", "self"] {
        assert_eq!(find(&sessions, dropped).jump_session_id, None, "{dropped}");
    }
    assert!(has_warning(&report, "far: ProxyJump nowhere is not a Host"));
    assert!(has_warning(&report, "several hops"));

    let store = SessionStore::in_memory().unwrap();
    let report = apply_import(&store, folders, sessions, report).unwrap();
    assert_eq!(report.imported, 5);
    let stored = store.list_sessions(None).unwrap();
    let bastion_id = find(&stored, "bastion").id;
    assert_eq!(find(&stored, "app").jump_session_id, Some(bastion_id));
}

// ---- apply_import ----

#[test]
fn apply_import_remaps_folders_and_drops_second_hops() {
    let folders = vec![
        FolderSpec {
            name: "a".into(),
            parent: None,
            icon: Some("star".into()),
        },
        FolderSpec {
            name: "a".into(),
            parent: Some("a".into()),
            icon: None,
        },
        FolderSpec {
            name: "orphan".into(),
            parent: Some("nope".into()),
            icon: None,
        },
    ];
    let session = |name: &str, folder: Option<i64>, jump: Option<i64>| SessionConfig {
        name: name.into(),
        folder_id: folder,
        jump_session_id: jump,
        ..SessionConfig::default()
    };
    let sessions = vec![
        session("inner", Some(1), Some(1)),
        session("hop", Some(0), Some(2)),
        session("target", None, None),
        session("lost", Some(9), Some(8)),
    ];
    let store = SessionStore::in_memory().unwrap();
    let report = apply_import(&store, folders, sessions, ImportReport::default()).unwrap();
    assert_eq!(report.imported, 4);
    let root = store.list_folders(None).unwrap();
    let outer = root.iter().find(|f| f.name == "a").unwrap();
    assert_eq!(outer.icon.as_deref(), Some("star"), "folder icons import");
    assert!(root.iter().any(|f| f.name == "orphan"));
    let inner_folder = &store.list_folders(Some(outer.id)).unwrap()[0];
    assert_eq!(inner_folder.name, "a");
    let inner = &store.list_sessions(Some(inner_folder.id)).unwrap()[0];
    assert_eq!(inner.name, "inner");
    assert_eq!(inner.jump_session_id, None, "its target itself jumps");
    let root_sessions = store.list_sessions(None).unwrap();
    let hop = &store.list_sessions(Some(outer.id)).unwrap()[0];
    assert_eq!(hop.jump_session_id, Some(find(&root_sessions, "target").id));
    let lost = find(&root_sessions, "lost");
    assert_eq!((lost.folder_id, lost.jump_session_id), (None, None));
    for needle in [
        "parent \"nope\" not found",
        "inner\": jump host dropped",
        "lost\": folder not found",
        "lost\": jump host dropped — target not found",
    ] {
        assert!(
            has_warning(&report, needle),
            "{needle}: {:?}",
            report.warnings
        );
    }
}

#[test]
fn apply_import_drops_a_jump_through_a_session_that_is_not_ssh() {
    let sessions = vec![
        SessionConfig {
            name: "screen".into(),
            session_type: SessionType::VNC,
            ..SessionConfig::default()
        },
        SessionConfig {
            name: "app".into(),
            jump_session_id: Some(0),
            ..SessionConfig::default()
        },
    ];
    let store = SessionStore::in_memory().unwrap();
    let report = apply_import(&store, Vec::new(), sessions, ImportReport::default()).unwrap();
    let stored = store.list_sessions(None).unwrap();
    assert_eq!(find(&stored, "app").jump_session_id, None);
    assert!(
        has_warning(&report, "\"screen\" is not an SSH session"),
        "{:?}",
        report.warnings
    );
}

/// A write that fails partway leaves the store as it was, with no
/// transaction left open.
#[test]
fn a_failed_import_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wayterm.sqlite3");
    let store = SessionStore::open(&path).unwrap();
    let other = rusqlite::Connection::open(&path).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON sessions WHEN NEW.name = 'refused' \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    let folders = vec![FolderSpec {
        name: "lab".into(),
        parent: None,
        icon: Some("star".into()),
    }];
    let sessions = ["first", "refused"]
        .map(|name| SessionConfig {
            name: name.into(),
            folder_id: Some(0),
            ..SessionConfig::default()
        })
        .to_vec();
    let rows = |table: &str| {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        other.query_row(&sql, [], |row| row.get::<_, i64>(0))
    };

    assert!(apply_import(&store, folders, sessions, ImportReport::default()).is_err());
    assert_eq!(rows("folders").unwrap(), 0);
    assert_eq!(rows("sessions").unwrap(), 0);

    store.insert_folder("after", None).unwrap();
    assert_eq!(rows("folders").unwrap(), 1, "a later write is committed");
}

// ---- JSON ----

/// A store with root/sub folders, nested sessions, a jump, and a root
/// session.
fn sample_store() -> SessionStore {
    let store = SessionStore::in_memory().unwrap();
    let prod = store.insert_folder("prod", None).unwrap();
    let web = store.insert_folder("web", Some(prod)).unwrap();
    store.insert_folder("empty", None).unwrap();
    let bastion = store
        .insert_session(&SessionConfig {
            name: "bastion".into(),
            folder_id: Some(prod),
            host: Some("bastion.example".into()),
            port: Some(22),
            auth_method: Some(AuthMethod::Password),
            ..SessionConfig::default()
        })
        .unwrap();
    store
        .insert_session(&SessionConfig {
            name: "web1".into(),
            folder_id: Some(web),
            host: Some("10.0.0.1".into()),
            port: Some(2222),
            jump_session_id: Some(bastion),
            ..SessionConfig::default()
        })
        .unwrap();
    store
        .insert_session(&SessionConfig {
            name: "desk".into(),
            session_type: SessionType::RDP,
            host: Some("desk.example".into()),
            port: Some(3389),
            ..SessionConfig::default()
        })
        .unwrap();
    store
}

/// (folder path, name, host, port, type) for every session, sorted.
type Row = (String, String, Option<String>, Option<u16>, SessionType);

fn snapshot(store: &SessionStore) -> Vec<Row> {
    fn walk(store: &SessionStore, parent: Option<i64>, path: &str, out: &mut Vec<Row>) {
        for s in store.list_sessions(parent).unwrap() {
            out.push((path.into(), s.name, s.host, s.port, s.session_type));
        }
        for f in store.list_folders(parent).unwrap() {
            let child = format!("{path}/{}", f.name);
            out.push((
                child.clone(),
                String::new(),
                None,
                None,
                SessionType::LocalShell,
            ));
            walk(store, Some(f.id), &child, out);
        }
    }
    let mut out = Vec::new();
    walk(store, None, "", &mut out);
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    out
}

/// An export is a backup: it fails as a whole rather than leave a row out.
#[test]
fn json_export_fails_on_a_row_it_cannot_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let folder = store.insert_folder("prod", None).unwrap();
    let web = SessionConfig {
        name: "web".to_string(),
        folder_id: Some(folder),
        ..Default::default()
    };
    let web = store.insert_session(&web).unwrap();
    let damage = |sql: &str| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(sql, []).unwrap();
    };

    damage("UPDATE sessions SET type = 'floppy'");
    assert!(export_json(&store).is_err());

    store.delete_session(web).unwrap();
    export_json(&store).unwrap();
    damage("UPDATE folders SET sort_order = 'last'");
    assert!(export_json(&store).is_err());
}

/// An import is no backup: rows that cannot be read do not stop it, and a
/// session among them still counts as one of its name.
#[test]
fn an_import_works_beside_rows_that_cannot_be_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let named = |name: &str, folder_id| SessionConfig {
        name: name.to_string(),
        folder_id,
        ..Default::default()
    };
    let folder = store.insert_folder("prod", None).unwrap();
    store.insert_session(&named("web", None)).unwrap();
    store.insert_session(&named("db", Some(folder))).unwrap();
    let damage = |sql: &str| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(sql, []).unwrap();
    };
    damage("UPDATE sessions SET type = 'floppy' WHERE name = 'web'");
    damage("UPDATE folders SET sort_order = 'last'");

    let sessions = vec![named("web", None), named("db", None)];
    let mut report = ImportReport::default();
    report.check_names(&store, &sessions).unwrap();
    let warning = &report.warnings[0];
    assert_eq!(warning.kind, WarningKind::Security);
    assert!(
        warning.text.ends_with(": \"web\", \"db\""),
        "{}",
        warning.text
    );
    let report = apply_import(&store, Vec::new(), sessions, report).unwrap();
    assert_eq!(report.imported, 2);
}

#[test]
fn json_roundtrip_keeps_nesting_and_jumps() {
    let source = sample_store();
    let text = export_json(&source).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["folders"][1]["name"], "prod");
    assert_eq!(doc["folders"][1]["children"][0]["name"], "web");
    let web1 = &doc["folders"][1]["children"][0]["sessions"][0];
    assert_eq!(web1["name"], "web1");
    assert_eq!(web1["jump_session"], "bastion");
    for key in ["id", "folder_id", "jump_session_id"] {
        assert!(web1.get(key).is_none(), "export carries no {key}");
    }
    assert_eq!(
        doc["sessions"][0]["name"], "desk",
        "root sessions stay at the root"
    );

    let (folders, sessions, report) = parse_source(ImportSource::Wayterm, &text, None).unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let target = SessionStore::in_memory().unwrap();
    let report = apply_import(&target, folders, sessions, report).unwrap();
    assert_eq!(report.imported, 3);
    assert_eq!(snapshot(&source), snapshot(&target));

    let prod = target.list_folders(None).unwrap();
    let prod = prod.iter().find(|f| f.name == "prod").unwrap();
    let bastion = &target.list_sessions(Some(prod.id)).unwrap()[0];
    let web = &target.list_folders(Some(prod.id)).unwrap()[0];
    let web1 = &target.list_sessions(Some(web.id)).unwrap()[0];
    assert_eq!(web1.jump_session_id, Some(bastion.id));
}

/// Sessions may share a name, so a jump host is told apart by more than
/// that: two folders each hold a `bastion` and an `app` that jumps through
/// it.
#[test]
fn json_roundtrip_keeps_jumps_through_same_named_hosts_apart() {
    let source = SessionStore::in_memory().unwrap();
    for folder in ["prod", "staging"] {
        let folder = source.insert_folder(folder, None).unwrap();
        let session = |name: &str, jump_session_id| {
            let config = SessionConfig {
                name: name.into(),
                folder_id: Some(folder),
                jump_session_id,
                ..SessionConfig::default()
            };
            source.insert_session(&config).unwrap()
        };
        let bastion = session("bastion", None);
        session("app", Some(bastion));
    }

    let text = export_json(&source).unwrap();
    let (folders, sessions, report) = parse_source(ImportSource::Wayterm, &text, None).unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let target = SessionStore::in_memory().unwrap();
    apply_import(&target, folders, sessions, report).unwrap();
    for folder in target.list_folders(None).unwrap() {
        let sessions = target.list_sessions(Some(folder.id)).unwrap();
        assert_eq!(
            find(&sessions, "app").jump_session_id,
            Some(find(&sessions, "bastion").id),
            "{}",
            folder.name
        );
    }
}

/// A jump host is taken only when the document leaves no doubt which SSH
/// session it means; otherwise the jump is dropped with a warning.
#[test]
fn json_import_drops_a_jump_it_cannot_place() {
    let text = r#"{"version": 1, "sessions": [
        {"name": "gate", "session_type": "rdp"},
        {"name": "gate"},
        {"name": "twin"},
        {"name": "twin"},
        {"name": "screen", "session_type": "vnc"},
        {"name": "one", "jump_session": "gate"},
        {"name": "two", "jump_session": "twin"},
        {"name": "three", "jump_session": "screen"},
        {"name": "four", "jump_session": "twin", "jump_session_nth": 1},
        {"name": "five", "jump_session": "twin", "jump_session_nth": 2},
        {"name": "six", "jump_session": "gate", "jump_session_nth": 0}
    ]}"#;
    let (_, sessions, report) = parse_source(ImportSource::Wayterm, text, None).unwrap();
    let jump = |name| find(&sessions, name).jump_session_id;
    assert_eq!(jump("one"), Some(1), "the only SSH session of that name");
    assert_eq!(jump("four"), Some(3), "the second of the two");
    for name in ["two", "three", "five", "six"] {
        assert_eq!(jump(name), None, "{name}");
    }
    for needle in [
        "two: jump session \"twin\" names 2 SSH sessions",
        "three: jump session \"screen\" is not an SSH session",
        "five: jump session \"twin\" has no jump_session_nth 2",
        "six: jump session \"gate\" is not an SSH session",
    ] {
        assert!(
            has_warning(&report, needle),
            "{needle}: {:?}",
            report.warnings
        );
    }
}

#[test]
fn json_roundtrip_keeps_icons() {
    let source = SessionStore::in_memory().unwrap();
    let folder = source.insert_folder("lab", None).unwrap();
    source
        .update_folder(folder, "lab", Some("wayterm-homelab"))
        .unwrap();
    source
        .insert_session(&SessionConfig {
            name: "nas".into(),
            folder_id: Some(folder),
            icon: Some("drive-multidisk-symbolic".into()),
            ..SessionConfig::default()
        })
        .unwrap();

    let text = export_json(&source).unwrap();
    let (folders, sessions, report) = parse_source(ImportSource::Wayterm, &text, None).unwrap();
    let target = SessionStore::in_memory().unwrap();
    let report = apply_import(&target, folders, sessions, report).unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let lab = &target.list_folders(None).unwrap()[0];
    assert_eq!(lab.icon.as_deref(), Some("wayterm-homelab"));
    let nas = &target.list_sessions(Some(lab.id)).unwrap()[0];
    assert_eq!(nas.icon.as_deref(), Some("drive-multidisk-symbolic"));
}

/// The host keys a session trusts are public, so an export carries them
/// whole and an import stores them as they were; a session without any
/// exports no `host_keys` field at all.
#[test]
fn json_roundtrip_keeps_the_host_keys_a_session_trusts() {
    let keys = vec![
        SessionHostKey {
            key_type: "ssh-ed25519".into(),
            key: "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ".into(),
        },
        SessionHostKey {
            key_type: "ecdsa-sha2-nistp256".into(),
            key: "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTY".into(),
        },
    ];
    let source = SessionStore::in_memory().unwrap();
    source
        .insert_session(&SessionConfig {
            name: "web".into(),
            host_keys: Some(keys.clone()),
            ..SessionConfig::default()
        })
        .unwrap();
    source
        .insert_session(&SessionConfig {
            name: "plain".into(),
            ..SessionConfig::default()
        })
        .unwrap();

    let text = export_json(&source).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let exported = doc["sessions"].as_array().unwrap();
    let by_name = |name: &str| {
        exported
            .iter()
            .find(|session| session["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by_name("web")["host_keys"],
        serde_json::json!([
            {"key_type": "ssh-ed25519", "key": keys[0].key},
            {"key_type": "ecdsa-sha2-nistp256", "key": keys[1].key},
        ])
    );
    assert!(by_name("plain").get("host_keys").is_none());

    let (folders, sessions, report) = parse_source(ImportSource::Wayterm, &text, None).unwrap();
    let target = SessionStore::in_memory().unwrap();
    apply_import(&target, folders, sessions, report).unwrap();
    let imported = target.list_sessions(None).unwrap();
    let find = |name: &str| imported.iter().find(|s| s.name == name).unwrap();
    assert_eq!(find("web").host_keys, Some(keys));
    assert_eq!(find("plain").host_keys, None);
}

#[test]
fn json_import_shapes() {
    // `notes` is in exports made before sessions lost the field: ignored.
    let text = r#"{
        "version": 1,
        "future_field": {"x": 1},
        "sessions": [{"name": "loose", "host": "h", "id": 99, "folder_id": 42, "notes": "old"}],
        "folders": [{"name": "f", "sessions": [{"name": "s", "jump_session": "ghost"}]}]
    }"#;
    let (folders, sessions, report) = parse_source(ImportSource::Wayterm, text, None).unwrap();
    assert_eq!(folders.len(), 1);
    let loose = find(&sessions, "loose");
    assert_eq!(
        (loose.id, loose.folder_id),
        (0, None),
        "ids are never imported"
    );
    assert_eq!(find(&sessions, "s").folder_id, Some(0));
    assert!(has_warning(&report, "\"ghost\" is not in this import"));
}

#[test]
fn json_newer_version_is_refused() {
    let err = parse_source(
        ImportSource::Wayterm,
        r#"{"version": 2, "folders": []}"#,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ImportError::UnsupportedVersion(2)));
    assert!(err.to_string().contains('2'));
    assert!(matches!(
        parse_source(ImportSource::Wayterm, "not json", None),
        Err(ImportError::Parse(_))
    ));
}

#[test]
fn json_export_holds_no_secrets() {
    let text = export_json(&sample_store()).unwrap();
    for needle in ["password=", "ssh_password="] {
        assert!(!text.contains(needle), "export contains {needle}");
    }
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut keys = Vec::new();
    collect_keys(&doc, &mut keys);
    for key in keys {
        let key = key.to_ascii_lowercase();
        assert!(
            !key.contains("password") && !key.contains("passphrase") && !key.contains("secret"),
            "secret-like key {key}"
        );
    }
}

fn collect_keys(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                out.push(key.clone());
                collect_keys(child, out);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_keys(v, out)),
        _ => {}
    }
}

// ---- other sources ----

/// No imported field holds `secret`.
fn assert_secret_absent(sessions: &[SessionConfig], secret: &str) {
    for session in sessions {
        let text = serde_json::to_string(session).unwrap();
        assert!(!text.contains(secret), "{} leaked a secret", session.name);
    }
}

const REMMINA: &str = "\
[remmina]
name=Build box
group=Work/CI
protocol=SSH
server=builder@ci.example:2022
username=ignored
ssh_auth=1
ssh_privatekey=/home/u/.ssh/id_ci
password=c2VjcmV0LXZhbHVl
ssh_passphrase=c2VjcmV0LXZhbHVl
ssh_tunnel_enabled=1
window_width=640
";

#[test]
fn remmina_fixture() {
    let (folders, sessions, report) = parse_source(ImportSource::Remmina, REMMINA, None).unwrap();
    assert_eq!(
        folders,
        vec![
            FolderSpec {
                name: "Work".into(),
                parent: None,
                icon: None
            },
            FolderSpec {
                name: "CI".into(),
                parent: Some("Work".into()),
                icon: None
            },
        ]
    );
    let s = &sessions[0];
    assert_eq!(s.name, "Build box");
    assert_eq!(s.folder_id, Some(1));
    assert_eq!(s.host.as_deref(), Some("ci.example"));
    assert_eq!(s.port, Some(2022));
    assert_eq!(s.username.as_deref(), Some("builder"));
    assert_eq!(s.auth_method, Some(AuthMethod::Key));
    assert_eq!(s.key_path.as_deref(), Some("/home/u/.ssh/id_ci"));
    assert_secret_absent(&sessions, "c2VjcmV0LXZhbHVl");
    assert!(has_warning(&report, "password: secret skipped"));
    assert!(has_warning(&report, "ssh_passphrase: secret skipped"));
    assert!(has_warning(&report, "tunnel"));

    let rdp =
        "[remmina]\nprotocol=RDP\nserver=[fe80::1]:3390\ndomain=CORP\nresolution_width=1920\n";
    let (_, sessions, _) = parse_source(ImportSource::Remmina, rdp, None).unwrap();
    let s = &sessions[0];
    assert_eq!(s.session_type, SessionType::RDP);
    assert_eq!(
        s.name, "[fe80::1]:3390",
        "the server names an unnamed profile"
    );
    assert_eq!((s.host.as_deref(), s.port), (Some("fe80::1"), Some(3390)));
    assert_eq!(s.rdp_domain.as_deref(), Some("CORP"));
    assert_eq!(s.rdp_width, Some(1920));
}

/// A key path with no `ssh_auth` brings the key method; a stated method
/// stays, and one Wayterm cannot map stays unset.
#[test]
fn remmina_key_path_without_ssh_auth() {
    let method = |auth: &str| {
        let profile = format!(
            "[remmina]\nprotocol=SSH\nserver=ci.example\n{auth}ssh_privatekey=/home/u/id_ci\n"
        );
        let (_, sessions, _) = parse_source(ImportSource::Remmina, &profile, None).unwrap();
        sessions[0].auth_method.clone()
    };
    assert_eq!(method(""), Some(AuthMethod::Key));
    assert_eq!(method("ssh_auth=0\n"), Some(AuthMethod::Password));
    assert_eq!(method("ssh_auth=4\n"), None);
}

/// A size of zero is no size, and only a depth a session can use is taken.
#[test]
fn remmina_rdp_size_and_depth() {
    let import = |width: &str, height: &str, depth: &str| {
        let profile = format!(
            "[remmina]\nprotocol=RDP\nserver=h\nusername=u\nresolution_width={width}\n\
             resolution_height={height}\ncolordepth={depth}\n"
        );
        let (_, sessions, report) = parse_source(ImportSource::Remmina, &profile, None).unwrap();
        let s = &sessions[0];
        ((s.rdp_width, s.rdp_height, s.rdp_color_depth), report)
    };
    // 99 is Remmina's "Automatic", the default of a new install.
    let (kept, report) = import("0", "0", "99");
    assert_eq!(kept, (None, None, None));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let (kept, report) = import("1920", "1080", "32");
    assert_eq!(kept, (Some(1920), Some(1080), Some(32)));
    assert!(report.warnings.is_empty());
    // Its other 32-bit modes are 32.
    for (depth, want) in [
        ("16", 16),
        ("24", 24),
        ("0", 32),
        ("63", 32),
        ("64", 32),
        ("65", 32),
        ("66", 32),
    ] {
        let (kept, report) = import("0", "0", depth);
        assert_eq!(kept.2, Some(want), "{depth}");
        assert!(report.warnings.is_empty(), "{depth}: {:?}", report.warnings);
    }
    for depth in ["15", "8", "62", "67", "auto"] {
        let (kept, report) = import("0", "0", depth);
        assert_eq!(kept.2, None, "{depth}");
        assert!(
            has_warning(&report, &format!("colordepth {depth}")),
            "{depth}"
        );
    }
}

/// Values are read as GLib writes them into a key file; a backslash that
/// starts no escape stays.
#[test]
fn remmina_values_are_unescaped() {
    let profile = [
        "[remmina]",
        r"name=\sbuild\tbox\\",
        "protocol=RDP",
        "server=h",
        r"username=CORP\\ada",
        r"domain=a\nb\rc\q\",
    ]
    .join("\n");
    let (_, sessions, _) = parse_source(ImportSource::Remmina, &profile, None).unwrap();
    let s = &sessions[0];
    assert_eq!(s.username.as_deref(), Some(r"CORP\ada"));
    assert_eq!(s.name, " build\tbox\\");
    assert_eq!(s.rdp_domain.as_deref(), Some("a\nb\rc\\q\\"));
}

const MOBAXTERM: &str = "\
[Bookmarks]
SubRep=
ImgNum=42
root box=#109#0%10.1.1.1%22%admin%%-1%-1%%%%%0%0%0%%%-1%0%0%0%%1080%%0%0%1#MobaFont%10%0#0# #-1

[Bookmarks_1]
SubRep=Sites\\Berlin
ImgNum=41
desk=#91#4%desk.berlin%3389%anna%-1%0%0%0#MobaFont%10#0# #-1
screen=#128#5%vnc.berlin%5900%%-1#MobaFont%10#0# #-1
old telnet=#98#1%legacy%23%%#MobaFont#0# #-1

[Passwords]
admin@10.1.1.1=c2VjcmV0LXZhbHVl

[Misc]
Theme=dark
";

#[test]
fn mobaxterm_fixture() {
    let (folders, sessions, report) =
        parse_source(ImportSource::MobaXterm, MOBAXTERM, None).unwrap();
    let paths: Vec<String> = folders.iter().map(FolderSpec::path).collect();
    assert_eq!(paths, ["Sites", "Sites/Berlin"]);
    assert_eq!(sessions.len(), 3);
    let root = find(&sessions, "root box");
    assert_eq!(root.folder_id, None);
    assert_eq!(
        (root.host.as_deref(), root.port, root.username.as_deref()),
        (Some("10.1.1.1"), Some(22), Some("admin"))
    );
    let desk = find(&sessions, "desk");
    assert_eq!(desk.session_type, SessionType::RDP);
    assert_eq!(desk.folder_id, Some(1));
    let screen = find(&sessions, "screen");
    assert_eq!(screen.session_type, SessionType::VNC);
    assert_eq!(screen.username, None);
    assert_eq!(report.skipped, 1);
    assert!(has_warning(&report, "old telnet: session type 98"));
    assert!(has_warning(&report, "[Passwords] section skipped"));
    assert!(has_warning(&report, "only host, port and user"));
    assert_secret_absent(&sessions, "c2VjcmV0LXZhbHVl");
}

const ASBRU: &str = "\
---
__PAC__EXPORTED__FULL__: 1
environments:
  g-1:
    _is_group: 1
    name: Datacenter
    parent: __PAC__ROOT__
    children:
      g-2: 1
  g-2:
    _is_group: 1
    name: Rack 4
    parent: g-1
  g-3:
    _is_group: '1'
    name: Unused
    parent: __PAC__ROOT__
  s-1:
    _is_group: 0
    name: db01
    parent: g-2
    method: SSH
    ip: db01.dc
    port: 2222
    user: ''
    passphrase user: postgres
    auth type: publickey
    public key: /home/u/.ssh/id_db
    pass: c2VjcmV0LXZhbHVl
    passphrase: c2VjcmV0LXZhbHVl
    description: primary database
    terminal options:
      use personal settings: 1
  s-2:
    name: kiosk
    parent: __PAC__ROOT__
    method: RDP (xfreerdp)
    ip: 10.9.9.9
  s-3:
    name: modem
    method: Serial (cu)
    ip: /dev/ttyS0
";

#[test]
fn asbru_fixture() {
    let (folders, sessions, report) = parse_source(ImportSource::Asbru, ASBRU, None).unwrap();
    let paths: Vec<String> = folders.iter().map(FolderSpec::path).collect();
    assert_eq!(paths, ["Datacenter", "Datacenter/Rack 4", "Unused"]);
    assert_eq!(sessions.len(), 2);
    let db = find(&sessions, "db01");
    assert_eq!(db.folder_id, Some(1));
    assert_eq!(
        (db.host.as_deref(), db.port, db.username.as_deref()),
        (Some("db01.dc"), Some(2222), Some("postgres"))
    );
    assert_eq!(db.auth_method, Some(AuthMethod::Key));
    assert_eq!(db.key_path.as_deref(), Some("/home/u/.ssh/id_db"));
    let kiosk = find(&sessions, "kiosk");
    assert_eq!(
        (kiosk.session_type.clone(), kiosk.folder_id),
        (SessionType::RDP, None)
    );
    assert_eq!(report.skipped, 1);
    assert!(has_warning(&report, "modem: method \"Serial (cu)\""));
    assert!(has_warning(&report, "secret skipped: pass, passphrase"));
    assert!(!has_warning(&report, "passphrase user"));
    assert!(has_warning(
        &report,
        "Asbru fields not imported: description, terminal options"
    ));
    assert_secret_absent(&sessions, "c2VjcmV0LXZhbHVl");

    let store = SessionStore::in_memory().unwrap();
    let report = apply_import(&store, folders, sessions, report).unwrap();
    assert_eq!(report.imported, 2);
    let dc = &store.list_folders(None).unwrap()[0];
    let rack = &store.list_folders(Some(dc.id)).unwrap()[0];
    assert_eq!(store.list_sessions(Some(rack.id)).unwrap()[0].name, "db01");
}

/// A public key entry logs in as its `passphrase user`, else as its `user`;
/// any other entry as its `user`.
#[test]
fn asbru_login_by_auth_type() {
    let login = |fields: &str| {
        let text = format!("s: {{name: s, method: SSH, ip: h, user: u, {fields}}}\n");
        let (_, sessions, _) = parse_source(ImportSource::Asbru, &text, None).unwrap();
        sessions[0].username.clone().unwrap()
    };
    assert_eq!(login("auth type: publickey, passphrase user: ada"), "ada");
    assert_eq!(login("auth type: publickey, passphrase user: ''"), "u");
    assert_eq!(login("auth type: userpass, passphrase user: ada"), "u");
}

#[test]
fn asbru_nested_too_deeply_is_a_parse_error() {
    let chain = "- ".repeat(200_000) + "x\n";
    let steps: String = (0..5_000).map(|i| " ".repeat(i) + "a:\n").collect();
    // One level too many, only when the alias counts what it names.
    let aliased = format!("a: &a\n {}x\nb: [*a]\n", "? ".repeat(asbru::MAX_DEPTH - 1));
    for text in [
        chain.clone(),
        "? ".repeat(200_000) + "x\n",
        format!("\u{feff}{chain}"),
        format!("a:\r {chain}"),
        "- ".repeat(asbru::MAX_DEPTH + 1) + "x\n",
        aliased,
        steps,
    ] {
        assert!(matches!(
            parse_source(ImportSource::Asbru, &text, None),
            Err(ImportError::Parse(_))
        ));
    }
}

#[test]
fn asbru_deepest_accepted_nesting_still_loads() {
    // Flow collections as far as the YAML reader lets them go, two levels
    // each, inside block ones: a mapping and its sequence for each column.
    const FLOW: usize = 255;
    let columns = (asbru::MAX_DEPTH - 2 * FLOW) / 2;
    let mut mixed: String = (0..columns)
        .map(|i| format!("{pad}a:\n{pad}-\n", pad = " ".repeat(i)))
        .collect();
    mixed += &" ".repeat(columns);
    mixed += &("[a: ".repeat(FLOW) + "x" + &"]".repeat(FLOW) + "\n");
    // Mappings as each other's keys, the reader's costliest shape, anchored
    // and named again.
    let keys = format!("a: &a\n {}x\nb: *a\n", "? ".repeat(asbru::MAX_DEPTH - 1));
    // The app reads the file on its main thread, which has 8 MiB of stack.
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            for text in [mixed, keys] {
                assert!(parse_source(ImportSource::Asbru, &text, None).is_ok());
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// An alias nests as deeply as what it names, so a short file can nest
/// further than the YAML reader's stack goes: here each entry holds the one
/// before it, in a key.
#[test]
fn asbru_nesting_through_aliases_is_a_parse_error() {
    let mut text = String::from("a0: &a0 x\n");
    for i in 1..=80 {
        let (open, close) = ("[".repeat(200), "]".repeat(200));
        text += &format!("a{i}: &a{i} {{? {open}*a{}{close} : 1}}\n", i - 1);
    }
    // The app reads the file on its main thread, which has 8 MiB of stack.
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            assert!(matches!(
                parse_source(ImportSource::Asbru, &text, None),
                Err(ImportError::Parse(_))
            ));
        })
        .unwrap()
        .join()
        .unwrap();

    // An alias of something shallow is read as ever.
    let text = "a: &a {name: web, method: SSH, ip: h}\nb: *a\n";
    let (_, sessions, _) = parse_source(ImportSource::Asbru, text, None).unwrap();
    assert_eq!(sessions.len(), 2);
}

/// Whether the file was refused for what it holds once aliases are copied out.
fn refused_as_too_large<T>(result: &Result<T, ImportError>) -> bool {
    matches!(result, Err(ImportError::Parse(why)) if why.contains("an alias counting"))
}

/// An alias stands for a copy of what it names, so a short file can hold far
/// more than it shows. Each of these is a document a little past a limit.
#[test]
fn asbru_expanding_past_the_limits_is_a_parse_error() {
    // 3,000 lists, named again 1,500 times. The copies go through a key,
    // which the YAML reader's own limit on aliases does not look into.
    let lists = "[], ".repeat(3_000);
    let copies = "*w, ".repeat(asbru::MAX_NODES / 2_000);
    let in_keys = format!("a: &a [{lists}]\nw: &w {{? *a : 1}}\nb: [{copies}]\n");
    // A long value, then a long tag on a list and on a plain value, each
    // named again and again.
    let long = "x".repeat(1 << 20);
    let copies = "*a, ".repeat(asbru::MAX_TEXT >> 20);
    let text = format!("a: &a {long}\nb: [{copies}]\n");
    let tag = format!("a: &a !{long} []\nb: [{copies}]\n");
    let scalar_tag = format!("a: &a !{long} v\nb: [{copies}]\n");
    // The reader keeps a copy of every anchored node, here 200 deep.
    let open: String = (0..200).map(|i| format!("&a{i} [")).collect();
    let (lists, close) = ("[], ".repeat(16_000), "]".repeat(200));
    let nested = format!("a: {open}{lists}{close}\n");

    let accepted: Vec<&str> = [
        ("copies in keys", in_keys),
        ("long text", text),
        ("long tags", tag),
        ("scalar tags", scalar_tag),
        ("nested anchors", nested),
    ]
    .into_iter()
    .filter(|(_, file)| !refused_as_too_large(&parse_source(ImportSource::Asbru, file, None)))
    .map(|(what, _)| what)
    .collect();
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
}

/// The check reads the parser's events only, so a file of many doublings takes
/// it no time and no memory, and its count stops at the top rather than
/// wrapping round.
#[test]
fn asbru_doubling_aliases_are_refused_before_the_reader() {
    let mut text = String::from("a0: &a0 x\n");
    for i in 1..=80 {
        let last = i - 1;
        text += &format!("a{i}: &a{i} {{? [*a{last}, *a{last}] : 1}}\n");
    }
    // A thousand plain values after the chain bring a count that wrapped
    // round back to a small total.
    let plain: String = (0..1_000).map(|i| format!("- v{i}\n")).collect();
    text += &format!("b:\n{plain}");
    let result = asbru::check_limits(&text);
    assert!(refused_as_too_large(&result), "{result:?}");
}

/// A large real file is well within the limits, and an alias of something
/// small is read as ever.
#[test]
fn asbru_large_plain_file_is_within_the_limits() {
    // 10,000 sessions of 60 fields each.
    let fields: String = (0..60).map(|i| format!("  field {i}: value\n")).collect();
    let text: String = (0..10_000)
        .map(|i| format!("session {i}:\n{fields}"))
        .collect();
    assert!(asbru::check_limits(&text).is_ok());

    let text = "host: &h db.example\nweb: {name: web, method: SSH, ip: *h}\n";
    let (_, sessions, _) = parse_source(ImportSource::Asbru, text, None).unwrap();
    assert_eq!(sessions[0].host.as_deref(), Some("db.example"));
}

#[test]
fn read_source_reads_regular_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config");
    fs::write(&file, "Host x\n").unwrap();
    assert_eq!(read_source(&file).unwrap(), "Host x\n");
    assert!(matches!(read_source(dir.path()), Err(ImportError::Io(_))));
    assert!(matches!(
        read_source(&dir.path().join("missing")),
        Err(ImportError::Io(_))
    ));
}

#[test]
fn split_server_forms() {
    let cases = [
        ("host", (None, "host", Ok(None))),
        ("u@host:22", (Some("u"), "host", Ok(Some(22)))),
        ("[::1]:2200", (None, "::1", Ok(Some(2200)))),
        ("fe80::1", (None, "fe80::1", Ok(None))),
        ("h:bad", (None, "h", Err("h:bad".to_string()))),
    ];
    for (input, (user, host, port)) in cases {
        let got = split_server(input);
        assert_eq!(
            got,
            (user.map(str::to_string), host.to_string(), port),
            "{input}"
        );
    }
}

/// Small import files whose folders form a chain of `depth` levels, each
/// with one session in the deepest folder.
fn folder_chain_files(depth: usize) -> [(ImportSource, String); 3] {
    let names: Vec<String> = (1..=depth).map(|i| format!("g{i}")).collect();
    let mut asbru = String::new();
    for (i, name) in names.iter().enumerate() {
        let parent = if i == 0 {
            "__PAC__ROOT__".to_string()
        } else {
            names[i - 1].clone()
        };
        asbru.push_str(&format!(
            "{name}: {{_is_group: 1, name: {name}, parent: {parent}}}\n"
        ));
    }
    asbru.push_str(&format!(
        "s: {{name: s, method: SSH, ip: h, parent: {}}}\n",
        names.last().unwrap()
    ));
    [
        (ImportSource::Asbru, asbru),
        (
            ImportSource::MobaXterm,
            format!(
                "[Bookmarks]\nSubRep={}\ns=#109#0%h%22%u%\n",
                names.join("\\")
            ),
        ),
        (
            ImportSource::Remmina,
            format!(
                "[remmina]\nname=s\nprotocol=SSH\nserver=h\ngroup={}\n",
                names.join("/")
            ),
        ),
    ]
}

fn folder_parse_err(text: &str, source: ImportSource) -> String {
    match parse_source(source, text, None) {
        Err(ImportError::Parse(why)) => {
            assert!(
                why.contains(&MAX_FOLDER_DEPTH.to_string()),
                "error names the limit {MAX_FOLDER_DEPTH}: {why}"
            );
            why
        }
        Ok((folders, sessions, _)) => panic!(
            "expected a depth parse error, got Ok ({} folders, {} sessions)",
            folders.len(),
            sessions.len()
        ),
        Err(e) => panic!("expected a depth parse error, got Err({e})"),
    }
}

#[test]
fn folder_nesting_at_the_limit_imports_and_past_it_is_refused() {
    for (source, text) in folder_chain_files(MAX_FOLDER_DEPTH) {
        let (folders, sessions, _) = parse_source(source, &text, None)
            .unwrap_or_else(|e| panic!("{source:?} at the limit refused: {e}"));
        assert_eq!(folders.len(), MAX_FOLDER_DEPTH, "{source:?}");
        assert_eq!(
            folders.last().unwrap().path().split('/').count(),
            MAX_FOLDER_DEPTH,
            "{source:?}"
        );
        assert_eq!(sessions.len(), 1, "{source:?}");
        assert_eq!(
            sessions[0].folder_id,
            Some((MAX_FOLDER_DEPTH - 1) as i64),
            "{source:?}"
        );
    }
    for (source, text) in folder_chain_files(MAX_FOLDER_DEPTH + 1) {
        folder_parse_err(&text, source);
    }

    // Much longer chains are refused all the same, and stay small.
    for (source, text) in folder_chain_files(4 * MAX_FOLDER_DEPTH) {
        assert!(text.len() < 64 * 1024, "{source:?} test file size");
        folder_parse_err(&text, source);
    }

    // Past the limit in Wayterm JSON is refused too.
    let mut json = String::from(r#"{"version":1,"folders":["#);
    for i in 0..=MAX_FOLDER_DEPTH {
        json.push_str(&format!(r#"{{"name":"f{i}","children":["#));
    }
    json.push_str(r#"{"name":"leaf"}"#);
    for _ in 0..=MAX_FOLDER_DEPTH {
        json.push_str(r#"],"sessions":[]}"#);
    }
    json.push_str("]}");
    folder_parse_err(&json, ImportSource::Wayterm);
}

#[test]
fn a_tree_at_the_folder_limit_survives_json_export_and_reimport() {
    use crate::store::model::{ForwardKind, ForwardRule, SessionHostKey};

    for (source, text) in folder_chain_files(MAX_FOLDER_DEPTH) {
        let (folders, sessions, report) =
            parse_source(source, &text, None).expect("at the limit parses");
        let store = crate::store::SessionStore::in_memory().unwrap();
        apply_import(&store, folders, sessions, report).unwrap();
        // A session with nested lists of objects at the deepest level is
        // what reaches JSON's deepest containers.
        store
            .insert_session(&SessionConfig {
                name: "rich".to_string(),
                session_type: SessionType::SSH,
                host: Some("h".to_string()),
                folder_id: Some((MAX_FOLDER_DEPTH - 1) as i64),
                forward_rules: Some(vec![ForwardRule {
                    kind: ForwardKind::Local,
                    bind_addr: "127.0.0.1".to_string(),
                    bind_port: 1080,
                    remote_host: "db".to_string(),
                    remote_port: 5432,
                    enabled: true,
                }]),
                host_keys: Some(vec![SessionHostKey {
                    key_type: "ssh-ed25519".to_string(),
                    key: "AAAA".to_string(),
                }]),
                ..SessionConfig::default()
            })
            .unwrap();

        let exported = export_json(&store).unwrap();
        let (folders, sessions, report) = parse_source(ImportSource::Wayterm, &exported, None)
            .unwrap_or_else(|e| panic!("{source:?} export did not reimport: {e}"));
        let again = crate::store::SessionStore::in_memory().unwrap();
        apply_import(&again, folders, sessions, report).unwrap();
        assert_eq!(export_json(&again).unwrap(), exported, "{source:?}");

        // The listing walks stay able to read a tree this deep.
        let rows = crate::ui::panels::session_tree::collect_rows(&store).unwrap();
        assert_eq!(
            rows.iter().filter(|r| r.is_folder).count(),
            MAX_FOLDER_DEPTH
        );
        assert_eq!(
            crate::ui::dialogs::session::collect_folders(&store)
                .unwrap()
                .len(),
            MAX_FOLDER_DEPTH
        );
        assert_eq!(
            crate::ui::dialogs::session::collect_peer_sessions(&store).len(),
            2
        );
    }
}
