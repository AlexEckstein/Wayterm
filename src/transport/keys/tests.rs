use std::os::unix::fs::symlink;
use std::process::Command;

use russh::keys::{HashAlg, encode_pkcs8_pem, encode_pkcs8_pem_encrypted, load_secret_key};
use tempfile::{TempDir, tempdir};

use super::*;

fn account(user: &str, host: &str, port: u16) -> Account {
    Account {
        user: user.into(),
        host: host.into(),
        port,
        jump: None,
    }
}

fn behind(jump: &str, port: u16, account: Account) -> Account {
    Account {
        jump: Some((jump.into(), port)),
        ..account
    }
}

fn web() -> Account {
    account("deploy", "web.example.com", 22)
}

fn ed25519(passphrase: Option<&str>) -> NewKey {
    generate(KeyKind::Ed25519, passphrase, "wayterm@desk").unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The encryption and public key `inspect` finds; panics if it is no key.
fn key_at(path: &Path) -> (bool, Option<PublicKey>) {
    match inspect(path) {
        KeyFile::Key { encrypted, public } => (encrypted, public),
        other => panic!("not a key: {other:?}"),
    }
}

/// `ssh-keygen` with `args`: its output, or `None` where it is missing.
fn ssh_keygen(args: &[&str], path: &Path) -> Option<String> {
    let output = match Command::new("ssh-keygen").args(args).arg(path).output() {
        Ok(output) => output,
        Err(_) => {
            println!("Skipping: no ssh-keygen");
            return None;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "ssh-keygen {args:?}: {stderr}");
    Some(String::from_utf8(output.stdout).unwrap())
}

#[test]
fn a_key_without_a_passphrase_loads_as_written() {
    let dir = tempdir().unwrap();
    let key = ed25519(None);
    let path = write(dir.path(), &web(), &key).unwrap();
    assert_eq!(
        path,
        dir.path().join("wayterm_deploy@web.example.com_ed25519")
    );
    let loaded = load_secret_key(&path, None).unwrap();
    assert_eq!(loaded.public_key(), key.public());
    assert_eq!(loaded.comment().as_str_lossy(), "wayterm@desk");
    assert_eq!(key_at(&path), (false, Some(key.public().clone())));
    assert_eq!(&unlock(&path, None).unwrap(), key.public());
}

#[test]
fn a_key_with_a_passphrase_opens_with_that_one_only() {
    let dir = tempdir().unwrap();
    let passphrase = generate_passphrase();
    let key = ed25519(Some(&passphrase));
    let path = write(dir.path(), &web(), &key).unwrap();

    let loaded = load_secret_key(&path, Some(&passphrase)).unwrap();
    assert_eq!(loaded.public_key(), key.public());
    assert!(matches!(
        load_secret_key(&path, None),
        Err(Error::KeyIsEncrypted)
    ));
    assert!(load_secret_key(&path, Some("wrong")).is_err());

    assert_eq!(&unlock(&path, Some(&passphrase)).unwrap(), key.public());
    for wrong in ["wrong", ""] {
        assert!(matches!(unlock(&path, Some(wrong)), Err(KeyError::Locked)));
    }
    assert!(matches!(unlock(&path, None), Err(KeyError::Locked)));
}

const POST_QUANTUM: [(KeyKind, &str); 2] = [
    (KeyKind::MlDsa44Ed25519, "mldsa44-ed25519"),
    (KeyKind::MlDsa87P384, "mldsa87-p384"),
];

#[test]
fn post_quantum_keys_are_written_and_found_like_the_others() {
    for (kind, name) in POST_QUANTUM {
        let dir = tempdir().unwrap();
        let passphrase = generate_passphrase();
        let key = generate(kind, Some(&passphrase), "wayterm@desk").unwrap();
        let line = public_line(key.public());
        assert!(line.starts_with(&format!("ssh-{name} ")), "{line}");
        assert!(line.ends_with(" wayterm@desk"), "{line}");
        assert!(line.chars().all(is_plain), "{line}");

        let path = write(dir.path(), &web(), &key).unwrap();
        assert!(path.ends_with(format!("wayterm_deploy@web.example.com_{name}")));
        assert_eq!(key_at(&path), (true, Some(key.public().clone())));
        assert!(matches!(unlock(&path, None), Err(KeyError::Locked)));
        assert_eq!(&unlock(&path, Some(&passphrase)).unwrap(), key.public());
        assert_eq!(own_files(&web(), dir.path()), [path]);
    }
}

/// Where the local OpenSSH knows the type.
#[test]
fn openssh_reads_post_quantum_keys() {
    let Ok(known) = Command::new("ssh").args(["-Q", "key"]).output() else {
        println!("Skipping: no ssh");
        return;
    };
    let known = String::from_utf8(known.stdout).unwrap();
    for (kind, name) in POST_QUANTUM {
        if !known.lines().any(|line| line == format!("ssh-{name}")) {
            println!("Skipping {name}: this OpenSSH does not know it");
            continue;
        }
        let dir = tempdir().unwrap();
        let passphrase = generate_passphrase();
        let key = generate(kind, Some(&passphrase), "wayterm@desk").unwrap();
        let path = write(dir.path(), &web(), &key).unwrap();
        let line = ssh_keygen(&["-y", "-P", &passphrase, "-f"], &path).unwrap();
        assert_eq!(line.trim_end(), public_line(key.public()));
    }
}

#[test]
fn an_empty_passphrase_is_refused() {
    let result = generate(KeyKind::Ed25519, Some(""), "c");
    assert!(matches!(result, Err(KeyError::EmptyPassphrase)));
}

#[test]
#[ignore = "generating an RSA key takes 5 to 30 s in a debug build"]
fn an_rsa_key_has_4096_bits() {
    let key = generate(KeyKind::Rsa4096, None, "wayterm@desk").unwrap();
    let bits = key.public().key_data().rsa().unwrap().key_size();
    assert_eq!(bits, 4096);
}

/// The key comes from `ssh-keygen`, which is quicker than a debug build.
#[test]
fn an_rsa_key_is_written_under_a_name_of_its_own() {
    let dir = tempdir().unwrap();
    let made = dir.path().join("made");
    let args = ["-q", "-t", "rsa", "-b", "2048", "-N", "", "-C", "c", "-f"];
    if ssh_keygen(&args, &made).is_none() {
        return;
    }
    let private = load_secret_key(&made, None).unwrap();
    let key = NewKey {
        kind: KeyKind::Rsa4096,
        public: private.public_key().clone(),
        private,
    };
    let path = write(dir.path(), &web(), &key).unwrap();
    assert!(path.ends_with("wayterm_deploy@web.example.com_rsa"));
    assert_eq!(key_at(&path), (false, Some(key.public().clone())));
    let line = ssh_keygen(&["-y", "-f"], &path).unwrap();
    assert_eq!(line.trim_end(), public_line(key.public()));
    let found = find_existing(&web(), &[], dir.path(), Some(dir.path()));
    assert_eq!(found.unwrap().path, "~/wayterm_deploy@web.example.com_rsa");
}

#[test]
fn openssh_reads_the_files() {
    let dir = tempdir().unwrap();
    let passphrase = generate_passphrase();
    let text = passphrase.as_str();
    for (key, given) in [(ed25519(None), ""), (ed25519(Some(&passphrase)), text)] {
        let path = write(dir.path(), &web(), &key).unwrap();
        let Some(line) = ssh_keygen(&["-y", "-P", given, "-f"], &path) else {
            return;
        };
        assert_eq!(line.trim_end(), public_line(key.public()));
        let listed = ssh_keygen(&["-l", "-f"], &public_path(&path)).unwrap();
        let fingerprint = key.public().fingerprint(HashAlg::Sha256).to_string();
        assert!(listed.contains(&fingerprint), "{listed}");
        assert!(listed.contains("wayterm@desk"), "{listed}");
    }
}

/// The umask is changed for a thread of its own only.
#[test]
fn file_modes_do_not_depend_on_the_umask() {
    for umask in [0o000, 0o777] {
        let home = tempdir().unwrap();
        let ssh_dir = home.path().join(".ssh");
        let path = std::thread::scope(|scope| {
            let write = || {
                // SAFETY: both only change this thread's file system state.
                unsafe {
                    assert_eq!(libc::unshare(libc::CLONE_FS), 0);
                    libc::umask(umask);
                }
                write(&ssh_dir, &web(), &ed25519(None)).unwrap()
            };
            scope.spawn(write).join().unwrap()
        });
        assert_eq!(mode(&ssh_dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&public_path(&path)), 0o644);
    }
}

#[test]
fn an_existing_directory_keeps_its_mode() {
    let dir = tempdir().unwrap();
    std::fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
    write(dir.path(), &web(), &ed25519(None)).unwrap();
    assert_eq!(mode(dir.path()), 0o755);
}

#[test]
fn a_directory_that_cannot_be_used_is_an_error() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "mine").unwrap();
    for ssh_dir in [file.clone(), dir.path().join("missing/.ssh")] {
        let error = write(&ssh_dir, &web(), &ed25519(None)).unwrap_err();
        assert!(matches!(error, KeyError::Io { .. }), "{error}");
    }
    assert_eq!(names(dir.path()), ["file"]);
}

#[test]
fn a_name_is_used_only_when_both_files_are_free() {
    let dir = tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let base = default_name(&web(), KeyKind::Ed25519);
    std::fs::write(at(&base), "mine").unwrap();
    std::fs::write(at(&format!("{base}_2.pub")), "mine too").unwrap();

    let path = write(dir.path(), &web(), &ed25519(None)).unwrap();
    assert_eq!(path, at(&format!("{base}_3")));
    assert_eq!(std::fs::read_to_string(at(&base)).unwrap(), "mine");
    let taken = std::fs::read_to_string(at(&format!("{base}_2.pub"))).unwrap();
    assert_eq!(taken, "mine too");
    assert_eq!(
        names(dir.path()),
        [
            base.clone(),
            format!("{base}_2.pub"),
            format!("{base}_3"),
            format!("{base}_3.pub")
        ]
    );
}

#[test]
fn a_planted_symlink_is_never_followed() {
    let dir = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    let base = default_name(&web(), KeyKind::Ed25519);
    let existing = elsewhere.path().join("existing");
    std::fs::write(&existing, "mine").unwrap();
    symlink(&existing, dir.path().join(&base)).unwrap();
    for name in [format!("{base}_2"), format!("{base}_3.pub")] {
        symlink(elsewhere.path().join("dangling"), dir.path().join(name)).unwrap();
    }
    let path = write(dir.path(), &web(), &ed25519(None)).unwrap();
    assert_eq!(path, dir.path().join(format!("{base}_4")));
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "mine");
    assert_eq!(names(elsewhere.path()), ["existing"]);
}

#[test]
fn what_a_failed_write_created_is_removed() {
    let home = tempdir().unwrap();
    let ssh_dir = home.path().join(".ssh");
    let mut created = Created::default();
    created.dir(&ssh_dir).unwrap();
    created.file(&ssh_dir.join("key"), 0o600).unwrap().unwrap();
    drop(created);
    assert!(names(home.path()).is_empty());

    std::fs::create_dir(&ssh_dir).unwrap();
    std::fs::write(ssh_dir.join("mine"), "").unwrap();
    let mut created = Created::default();
    created.dir(&ssh_dir).unwrap();
    assert!(
        created
            .file(&ssh_dir.join("mine"), 0o600)
            .unwrap()
            .is_none()
    );
    created.file(&ssh_dir.join("key"), 0o600).unwrap().unwrap();
    drop(created);
    assert_eq!(names(&ssh_dir), ["mine"]);
}

#[test]
fn file_names_follow_the_account() {
    let name = |user, host, port| default_name(&account(user, host, port), KeyKind::Ed25519);
    assert_eq!(name("a", "Web-1.LAN", 22), "wayterm_a@web-1.lan_ed25519");
    assert_eq!(name("a", "web", 2222), "wayterm_a@web+2222_ed25519");
    assert_eq!(
        default_name(&account("a", "web", 22), KeyKind::Rsa4096),
        "wayterm_a@web_rsa"
    );
    assert_ne!(
        name("a", "web_mldsa44", 22),
        default_name(&account("a", "web", 22), KeyKind::MlDsa44Ed25519)
    );
    let changed = name("a", "fe80::1", 22);
    assert!(changed.starts_with("wayterm_a@fe80__1+"), "{changed}");
    assert!(!name("../../x", "/etc", 22).contains('/'));

    let jumped = |jump| default_name(&behind(jump, 22, account("a", "web", 22)), KeyKind::Ed25519);
    let changed = jumped("bastion");
    assert!(changed.starts_with("wayterm_a@web+"), "{changed}");
    assert_eq!(changed, jumped("Bastion"));
}

#[test]
fn accounts_that_clean_up_alike_get_names_of_their_own() {
    let accounts = [
        account("a:b", "web", 22),
        account("a_b", "web", 22),
        account("a/b", "web", 22),
        account("a_b", "web", 2222),
        account("a_b", "web-2222", 22),
        account("a_b", "web+2222", 22),
        account("a_b@web", "web", 22),
        account("a_b", "web@web", 22),
        account("A_b", "web", 22),
        account("a_b", &"w".repeat(200), 22),
        account("a_b", &"w".repeat(201), 22),
        behind("a", 22, account("a_b", "web", 22)),
        behind("a", 2222, account("a_b", "web", 22)),
        behind("b", 22, account("a_b", "web", 22)),
        behind("a", 22, account("a_b", "web", 2222)),
    ];
    let mut names: Vec<String> = accounts
        .iter()
        .map(|account| default_name(account, KeyKind::Ed25519))
        .collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), accounts.len(), "{names:#?}");
}

#[test]
fn the_longest_name_fits_a_file_system() {
    let long = account(&"é".repeat(300), &"ü".repeat(300), 65535);
    let name = default_name(&long, KeyKind::Ed25519);
    assert!(format!("{name}_{MAX_NAMES}.pub").len() <= 255, "{name}");
    let dir = tempdir().unwrap();
    write(dir.path(), &long, &ed25519(None)).unwrap();
}

#[test]
fn generated_passphrases_are_32_random_characters() {
    let (one, other) = (generate_passphrase(), generate_passphrase());
    assert_eq!(one.len(), 32);
    assert!(one.chars().all(|c| matches!(c, 'a'..='z' | '2'..='7')));
    assert_ne!(one, other);
}

#[test]
fn debug_output_and_errors_hold_no_secret() {
    let passphrase = generate_passphrase();
    let text = passphrase.as_str();
    let dir = tempdir().unwrap();
    let key = ed25519(Some(&passphrase));
    let debug = format!("{key:?}");
    assert_eq!(debug, "NewKey { kind: Ed25519, encrypted: true, .. }");
    let path = write(dir.path(), &web(), &key).unwrap();
    let error = unlock(&path, Some(&format!("{text}x"))).unwrap_err();
    assert!(!format!("{error:?} {error}").contains(text));
}

#[test]
fn the_comment_names_the_machine_in_safe_characters() {
    assert_eq!(comment_for("desk.lan\n"), "wayterm@desk.lan");
    assert_eq!(comment_for("my \"desk\"\nx"), "wayterm@my__desk__x");
    assert_eq!(comment_for(""), "wayterm");
    assert!(key_comment().starts_with("wayterm"));
}

#[test]
fn the_public_line_is_one_line_whatever_the_comment() {
    let mut key = ed25519(None).public().clone();
    let blob = key.public_key_base64();
    assert_eq!(
        public_line(&key),
        format!("ssh-ed25519 {blob} wayterm@desk")
    );
    key.set_comment("a\nssh-rsa AAAA \"'`$\r\\ b\0");
    let line = public_line(&key);
    assert_eq!(line, format!("ssh-ed25519 {blob} a_ssh-rsa AAAA ______ b_"));
    key.set_comment("");
    let bare = format!("ssh-ed25519 {blob}");
    assert_eq!(public_line(&key), bare);
    key.set_comment("x".repeat(5000));
    assert_eq!(public_line(&key).len(), bare.len() + 1 + MAX_COMMENT);
}

#[test]
fn files_that_are_no_key_are_told_apart() {
    let dir = tempdir().unwrap();
    let at = |name: &str, contents: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let line = public_line(ed25519(None).public());
    let missing = dir.path().join("missing");
    let dangling = dir.path().join("dangling");
    symlink(&missing, &dangling).unwrap();
    for path in [&missing, &dangling] {
        assert!(matches!(inspect(path), KeyFile::Missing));
    }
    for public in [
        format!("# mine\n{line}\n"),
        "---- BEGIN SSH2 PUBLIC KEY ----\nAAAA\n".to_string(),
        "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n".to_string(),
    ] {
        let path = at("public", public.as_bytes());
        assert!(matches!(inspect(&path), KeyFile::PublicKey), "{public}");
    }
    let large = vec![b'a'; MAX_FILE_SIZE as usize + 1];
    for other in [&b""[..], b"Host web\n", b"\xff\xfe\0", &large] {
        let path = at("other", other);
        assert!(matches!(inspect(&path), KeyFile::NotAKey));
    }
    let damaged = at(
        "damaged",
        b"-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
    );
    assert!(matches!(inspect(&damaged), KeyFile::Unreadable(_)));
    assert!(matches!(unlock(&damaged, None), Err(KeyError::Unusable(_))));
}

/// Opening the FIFO the plain way would hang here.
#[test]
fn only_regular_files_are_read() {
    let dir = tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `name` is a valid C string for the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    for path in [&fifo, dir.path(), Path::new("/dev/zero")] {
        match inspect(path) {
            KeyFile::Unreadable(why) => assert_eq!(why, "not a regular file"),
            other => panic!("{}: {other:?}", path.display()),
        }
    }
}

#[test]
fn an_encrypted_key_shows_its_public_half_and_the_comment_beside_it() {
    let dir = tempdir().unwrap();
    let key = ed25519(Some(&generate_passphrase()));
    let path = write(dir.path(), &web(), &key).unwrap();
    assert_eq!(key_at(&path), (true, Some(key.public().clone())));

    let other = public_line(ed25519(None).public());
    std::fs::write(public_path(&path), other).unwrap();
    let (_, public) = key_at(&path);
    let public = public.unwrap();
    assert_eq!(public.key_data(), key.public().key_data());
    assert!(public.comment().is_empty(), "another key's comment");
}

#[test]
fn an_encrypted_pem_key_shows_the_public_key_beside_it() {
    let dir = tempdir().unwrap();
    let key = ed25519(None);
    let passphrase = generate_passphrase();
    let path = dir.path().join("pem");
    let mut pem = Vec::new();
    encode_pkcs8_pem_encrypted(&key.private, passphrase.as_bytes(), 1000, &mut pem).unwrap();
    std::fs::write(&path, &pem).unwrap();
    assert_eq!(key_at(&path), (true, None));
    assert!(matches!(unlock(&path, None), Err(KeyError::Locked)));
    let unlocked = unlock(&path, Some(&passphrase)).unwrap();
    assert_eq!(unlocked.key_data(), key.public().key_data());

    std::fs::write(public_path(&path), public_line(key.public())).unwrap();
    assert_eq!(key_at(&path), (true, Some(key.public().clone())));

    pem.clear();
    encode_pkcs8_pem(&key.private, &mut pem).unwrap();
    std::fs::write(&path, &pem).unwrap();
    assert_eq!(key_at(&path), (false, Some(key.public().clone())));
}

#[test]
fn an_encrypted_putty_key_shows_its_public_half() {
    let dir = tempdir().unwrap();
    let key = ed25519(None);
    let blob = key.public().public_key_base64();
    let (first, second) = blob.split_at(64);
    let path = dir.path().join("key.ppk");
    let ppk = format!(
        "PuTTY-User-Key-File-2: ssh-ed25519\nEncryption: aes256-cbc\nComment: c\n\
         Public-Lines: 2\n{first}\n{second}\nPrivate-Lines: 1\nAAAA\nPrivate-MAC: 00\n"
    );
    std::fs::write(&path, ppk).unwrap();
    let (encrypted, public) = key_at(&path);
    assert!(encrypted);
    assert_eq!(public.unwrap().key_data(), key.public().key_data());
    assert!(matches!(unlock(&path, None), Err(KeyError::Locked)));
}

fn session(id: i64, host: &str, key_path: &Path) -> SessionConfig {
    SessionConfig {
        id,
        name: format!("session {id}"),
        host: Some(host.into()),
        username: Some("deploy".into()),
        auth_method: Some(AuthMethod::Key),
        key_path: Some(key_path.to_str().unwrap().into()),
        ..Default::default()
    }
}

#[test]
fn an_account_needs_an_ssh_session_with_host_and_user() {
    let full = session(1, "web", Path::new("k"));
    let of = |change: fn(&mut SessionConfig)| {
        let mut session = full.clone();
        change(&mut session);
        Account::from_session(&session, &[])
    };
    assert_eq!(of(|_| ()), Some(account("deploy", "WEB", 22)));
    assert_eq!(
        of(|s| s.port = Some(2222)),
        Some(account("deploy", "web", 2222))
    );
    assert_ne!(of(|_| ()), Some(account("Deploy", "web", 22)));
    assert_eq!(
        of(|s| s.host = Some(" web ".into())),
        Some(account("deploy", "web", 22))
    );
    assert_eq!(of(|s| s.host = Some(" ".into())), None);
    assert_eq!(of(|s| s.username = None), None);
    assert_eq!(of(|s| s.session_type = SessionType::RDP), None);
}

#[test]
fn the_jump_hosts_address_is_part_of_the_account() {
    let jump = |id, host| session(id, host, Path::new("k"));
    let sessions = [jump(2, "a"), jump(3, "A"), jump(4, "b"), jump(5, " ")];
    let through = |id| {
        let mut target = session(1, "web", Path::new("k"));
        target.jump_session_id = id;
        Account::from_session(&target, &sessions)
    };
    let direct = account("deploy", "web", 22);
    assert_eq!(through(None), Some(direct.clone()));
    assert_eq!(through(Some(2)), Some(behind("a", 22, direct.clone())));
    assert_eq!(through(Some(2)), through(Some(3)), "two rows, one host");
    assert_ne!(through(Some(2)), through(Some(4)));
    assert_ne!(through(Some(2)), Some(direct));
    assert_eq!(through(Some(5)), None, "it has no host");
    assert_eq!(through(Some(9)), None, "it is gone");
}

/// A home directory with a key for [`web`] under its default name.
fn home_with_default_key() -> (TempDir, PathBuf) {
    let home = tempdir().unwrap();
    let ssh_dir = home.path().join(".ssh");
    write(&ssh_dir, &web(), &ed25519(None)).unwrap();
    (home, ssh_dir)
}

#[test]
fn a_key_another_session_uses_comes_before_the_default_file() {
    let (home, ssh_dir) = home_with_default_key();
    let find =
        |sessions: &[SessionConfig]| find_existing(&web(), sessions, &ssh_dir, Some(home.path()));
    let default = "~/.ssh/wayterm_deploy@web.example.com_ed25519";
    let default_file = Some(ExistingKey {
        path: default.into(),
        session: None,
    });
    assert_eq!(find(&[]), default_file);

    let mine = write(&ssh_dir, &account("x", "y", 22), &ed25519(None)).unwrap();
    std::fs::rename(&mine, home.path().join("mine")).unwrap();
    let unrelated = session(1, "db.example.com", Path::new("~/mine"));
    let gone = session(2, "web.example.com", Path::new("~/gone"));
    let mut password = session(3, "web.example.com", Path::new("~/mine"));
    password.auth_method = Some(AuthMethod::Password);
    let skipped = [unrelated, gone, password];
    assert_eq!(find(&skipped), default_file);

    let mut sessions = skipped.to_vec();
    sessions.push(session(4, "WEB.example.com", Path::new("~/mine")));
    assert_eq!(
        find(&sessions),
        Some(ExistingKey {
            path: "~/mine".into(),
            session: Some((4, "session 4".into())),
        })
    );
}

/// A setup that stopped half way may have left its key under a later name,
/// or one of the other type.
#[test]
fn the_newest_of_the_accounts_own_files_is_found() {
    let (home, ssh_dir) = home_with_default_key();
    let default = ssh_dir.join(default_name(&web(), KeyKind::Ed25519));
    let second = write(&ssh_dir, &web(), &ed25519(None)).unwrap();
    assert!(second.to_str().unwrap().ends_with("_ed25519_2"));
    let rsa = ssh_dir.join(default_name(&web(), KeyKind::Rsa4096));
    std::fs::copy(&default, &rsa).unwrap();
    for name in ["_old", "_2.bak"] {
        let other = format!("{}{name}", default.display());
        std::fs::copy(&default, other).unwrap();
    }
    let at = |path: &Path, seconds| {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(time))
            .unwrap();
    };
    for order in [[&default, &rsa, &second], [&second, &default, &rsa]] {
        for (seconds, path) in (1..).zip(order) {
            at(path, seconds);
        }
        let newest_first: Vec<_> = order.into_iter().rev().cloned().collect();
        assert_eq!(own_files(&web(), &ssh_dir), newest_first);
        let found = find_existing(&web(), &[], &ssh_dir, Some(home.path())).unwrap();
        assert_eq!(found.path, collapse_tilde(order[2], Some(home.path())));
    }
    std::fs::write(&rsa, "").unwrap();
    let found = find_existing(&web(), &[], &ssh_dir, None).unwrap();
    assert_eq!(
        Path::new(&found.path),
        default,
        "one that is no key is passed over"
    );
}

#[test]
fn an_account_without_a_usable_key_has_none() {
    let (home, ssh_dir) = home_with_default_key();
    let find = |account| find_existing(&account, &[], &ssh_dir, Some(home.path()));
    assert_eq!(find(account("deploy", "web.example.com", 2222)), None);
    let default = ssh_dir.join(default_name(&web(), KeyKind::Ed25519));
    std::fs::write(default, "").unwrap();
    assert_eq!(find(web()), None);
}
