//! The install script under every POSIX shell this machine has, each time in
//! a throwaway home directory, and what goes into and comes out of it. The
//! server side is `tests/key_install.rs`.

use std::fs::{self, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, encode_pkcs8_pem_encrypted};
use tempfile::TempDir;

use super::*;
use crate::transport::keys::{KeyKind, generate};

const SHELLS: [&[&str]; 4] = [&["sh"], &["dash"], &["busybox", "sh"], &["bash", "--posix"]];

fn random_private_key() -> PrivateKey {
    let mut seed = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut seed))
        .expect("read /dev/urandom");
    PrivateKey::from(Ed25519Keypair::from_seed(&seed))
}

fn random_key(comment: &str) -> PublicKey {
    let key = random_private_key();
    PublicKey::new(key.public_key().key_data().clone(), comment)
}

/// One shell and an account on "the server".
struct Account {
    shell: &'static [&'static str],
    root: TempDir,
    key: PublicKey,
}

impl Account {
    fn home(&self) -> PathBuf {
        self.root.path().join("home of user")
    }

    fn file(&self) -> PathBuf {
        self.home().join(".ssh/authorized_keys")
    }

    fn with_file(&self, content: &str) {
        fs::create_dir(self.home().join(".ssh")).unwrap();
        fs::write(self.file(), content).unwrap();
    }

    fn content(&self) -> String {
        fs::read_to_string(self.file()).unwrap()
    }

    /// `type blob`, without the comment.
    fn bare_key(&self) -> String {
        let line = self.key.to_openssh().unwrap();
        let words: Vec<&str> = line.split(' ').take(2).collect();
        words.join(" ")
    }

    fn line(&self) -> String {
        format!("{} wayterm@laptop\n", self.bare_key())
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.shell[0]);
        command.args(&self.shell[1..]).env("HOME", self.home());
        command
    }

    fn install(&self) -> Result<Installed, InstallError> {
        self.install_with(self.command())
    }

    fn install_with(&self, command: Command) -> Result<Installed, InstallError> {
        let script = install_script(&self.key).unwrap();
        run(command, &script).unwrap_or_else(|| panic!("no result under {:?}", self.shell))
    }
}

/// Have `command` read `script`, as the server's `sh` does.
fn run(mut command: Command, script: &str) -> Option<Result<Installed, InstallError>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A shell that gives up early closes the pipe.
    let _ = stdin.write_all(script.as_bytes());
    drop(stdin);
    parse_result(&child.wait_with_output().unwrap().stdout)
}

fn mode(path: impl AsRef<Path>) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: impl AsRef<Path>, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn failed(reason: &str) -> Result<Installed, InstallError> {
    Err(InstallError::failed(reason))
}

/// Run `test` with a fresh account under each shell there is.
fn under_each_shell(test: impl Fn(&Account)) {
    for shell in SHELLS {
        let there = Command::new(shell[0])
            .args(&shell[1..])
            .args(["-c", "exit 0"])
            .stderr(Stdio::null())
            .status();
        if !there.is_ok_and(|status| status.success()) {
            println!("Skipping {shell:?}: not on this machine");
            continue;
        }
        let account = Account {
            shell,
            root: tempfile::tempdir().unwrap(),
            key: random_key("wayterm@laptop"),
        };
        fs::create_dir(account.home()).unwrap();
        println!("under {shell:?}");
        test(&account);
    }
}

/// Permission bits do not stop root.
fn is_root() -> bool {
    // SAFETY: always succeeds and touches no memory.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn an_empty_home_gets_the_directory_and_the_file() {
    under_each_shell(|account| {
        assert_eq!(account.install(), Ok(Installed::Added));
        assert_eq!(account.content(), account.line());
        assert_eq!(mode(account.home().join(".ssh")), 0o700);
        assert_eq!(mode(account.file()), 0o600);
    });
}

/// The longest line there is, among others.
#[test]
fn a_post_quantum_key_is_added_once() {
    let key = generate(KeyKind::MlDsa87P384, None, "wayterm@laptop").unwrap();
    under_each_shell(|account| {
        let account = Account {
            shell: account.shell,
            root: tempfile::tempdir().unwrap(),
            key: key.public().clone(),
        };
        fs::create_dir(account.home()).unwrap();
        account.with_file("ssh-rsa AAAAother me@old\n");
        assert_eq!(account.install(), Ok(Installed::Added));
        assert_eq!(account.install(), Ok(Installed::AlreadyThere));
        assert_eq!(
            account.content(),
            format!("ssh-rsa AAAAother me@old\n{}", account.line())
        );
    });
}

#[test]
fn a_second_run_adds_nothing() {
    under_each_shell(|account| {
        assert_eq!(account.install(), Ok(Installed::Added));
        assert_eq!(account.install(), Ok(Installed::AlreadyThere));
        assert_eq!(account.content(), account.line());
    });
}

#[test]
fn an_unterminated_last_line_is_ended_first() {
    under_each_shell(|account| {
        account.with_file("ssh-rsa AAAAother me@old\n# a note");
        assert_eq!(account.install(), Ok(Installed::Added));
        assert_eq!(
            account.content(),
            format!("ssh-rsa AAAAother me@old\n# a note\n{}", account.line())
        );
    });
}

#[test]
fn a_key_that_is_there_in_any_form_is_not_added_again() {
    under_each_shell(|account| {
        let key = account.bare_key();
        let (kind, blob) = key.split_once(' ').unwrap();
        account.with_file("");
        for line in [
            format!("{key}\n"),
            key.clone(),
            format!("{key} another comment\r\n"),
            format!("{key}\r\n"),
            format!("  {kind}\t {blob}\tx\n"),
            format!("no-pty,no-X11-forwarding {key} x\n"),
            format!("command=\"echo \\\"a b\\\" c\",no-pty\t{key} x\n"),
            format!("ssh-rsa AAAAother x\n\n{key} \u{e9}\nssh-rsa AAAAthird"),
        ] {
            fs::write(account.file(), &line).unwrap();
            assert_eq!(account.install(), Ok(Installed::AlreadyThere), "{line}");
            assert_eq!(account.content(), line);
        }
    });
}

#[test]
fn a_mention_of_the_key_is_not_the_key() {
    under_each_shell(|account| {
        let key = account.bare_key();
        account.with_file("");
        for line in [
            format!("#{key}\n"),
            format!("  # {key} x\n"),
            format!("ssh-rsa AAAAother {key}\n"),
            format!("command=\"{key} \" ssh-rsa AAAAother\n"),
            format!("command=\"a\\\" {key} \" ssh-rsa AAAAother\n"),
            format!("{key}AAAA x\n"),
            format!("{}\n", key.replace("ssh-ed25519", "ssh-rsa")),
        ] {
            fs::write(account.file(), &line).unwrap();
            assert_eq!(account.install(), Ok(Installed::Added), "{line}");
            assert_eq!(account.content(), format!("{line}{}", account.line()));
        }
    });
}

#[test]
fn write_access_of_others_is_taken_away_and_nothing_else() {
    under_each_shell(|account| {
        account.with_file(&account.line());
        chmod(account.home(), 0o775);
        chmod(account.home().join(".ssh"), 0o777);
        chmod(account.file(), 0o664);
        assert_eq!(account.install(), Ok(Installed::AlreadyThere));
        assert_eq!(mode(account.home()), 0o775);
        assert_eq!(mode(account.home().join(".ssh")), 0o755);
        assert_eq!(mode(account.file()), 0o644);
    });
}

#[test]
fn a_symlinked_file_is_followed_and_stays_a_link() {
    under_each_shell(|account| {
        let target = account.root.path().join("dotfiles keys");
        for exists in [true, false] {
            if exists {
                fs::create_dir(account.home().join(".ssh")).unwrap();
                fs::write(&target, "ssh-rsa AAAAother x\n").unwrap();
                symlink(&target, account.file()).unwrap();
            } else {
                fs::remove_file(&target).unwrap();
            }
            assert_eq!(account.install(), Ok(Installed::Added));
            assert!(account.file().is_symlink());
            let content = fs::read_to_string(&target).unwrap();
            assert!(content.ends_with(&account.line()));
            assert_eq!(content.starts_with("ssh-rsa AAAAother x\n"), exists);
        }
    });
}

#[test]
fn what_cannot_be_written_is_named() {
    if is_root() {
        return println!("Skipping: root writes everywhere");
    }
    under_each_shell(|account| {
        let ssh = account.home().join(".ssh");
        chmod(account.home(), 0o500);
        assert_eq!(account.install(), failed("cannot create ~/.ssh"));
        chmod(account.home(), 0o700);

        fs::create_dir(&ssh).unwrap();
        chmod(&ssh, 0o500);
        assert_eq!(
            account.install(),
            failed("cannot create ~/.ssh/authorized_keys")
        );
        chmod(&ssh, 0o700);

        fs::write(account.file(), "ssh-rsa AAAAother x\n").unwrap();
        chmod(account.file(), 0o400);
        assert_eq!(
            account.install(),
            failed("cannot write to ~/.ssh/authorized_keys")
        );
        assert_eq!(account.content(), "ssh-rsa AAAAother x\n");
        chmod(account.file(), 0o200);
        assert_eq!(
            account.install(),
            failed("cannot read ~/.ssh/authorized_keys")
        );
    });
}

#[test]
fn a_file_that_is_a_directory_fails() {
    under_each_shell(|account| {
        fs::create_dir_all(account.file()).unwrap();
        assert_eq!(
            account.install(),
            failed("cannot read ~/.ssh/authorized_keys")
        );
    });
}

#[test]
fn without_a_home_nothing_is_written() {
    under_each_shell(|account| {
        let mut command = account.command();
        command.env_remove("HOME").current_dir(account.root.path());
        assert_eq!(
            account.install_with(command),
            failed("the account has no home directory")
        );
        let mut command = account.command();
        let missing = account.root.path().join("missing");
        command.env("HOME", &missing);
        assert_eq!(
            account.install_with(command),
            failed("cannot create ~/.ssh")
        );
        assert!(!missing.exists());
    });
}

/// `cat` does the writing, so a stand-in for it plays a disk that is full,
/// or that loses what it is given.
#[test]
fn a_failed_or_lost_write_is_noticed() {
    under_each_shell(|account| {
        for (cat, reason) in [
            (
                "echo 'cat: write error: No space left on device' >&2; exit 1",
                "the server's disk is full, or the account is over its quota",
            ),
            (
                "exit 0",
                "the key is missing from ~/.ssh/authorized_keys after adding it",
            ),
        ] {
            let script = install_script(&account.key).unwrap();
            // Every shell looks at functions before PATH, or its own applets.
            let script = format!("cat() ( {cat} )\n{script}");
            assert_eq!(run(account.command(), &script), Some(failed(reason)));
        }
    });
}

#[test]
fn a_script_cut_off_on_the_way_changes_nothing() {
    under_each_shell(|account| {
        let script = install_script(&account.key).unwrap();
        for cut in (0..script.len() - "main\n".len()).step_by(97) {
            assert_eq!(run(account.command(), &script[..cut]), None, "cut at {cut}");
            assert!(!account.home().join(".ssh").exists(), "cut at {cut}");
        }
    });
}

#[test]
fn a_hostile_comment_stays_a_comment() {
    under_each_shell(|account| {
        let witness = account.root.path().join("witness");
        let touch = format!("touch '{}'", witness.display());
        for comment in [
            format!("x'; {touch}; '"),
            format!("$({touch})"),
            format!("`{touch}`"),
            format!("\"; {touch}; \""),
            format!("x\n{touch}\nssh-rsa AAAAevil"),
            format!("x\\'; {touch} #"),
            "alex laptop".to_string(),
            "%s%n\\n\r\0é".to_string(),
        ] {
            let account = Account {
                shell: account.shell,
                root: tempfile::tempdir().unwrap(),
                key: random_key(&comment),
            };
            fs::create_dir(account.home()).unwrap();
            assert_eq!(account.install(), Ok(Installed::Added), "{comment:?}");
            let content = account.content();
            assert_eq!(content.lines().count(), 1, "{content}");
            // The same line that the dialog shows to add by hand.
            assert_eq!(content, format!("{}\n", public_line(&account.key)));
            assert!(content.starts_with(&account.bare_key()));
            assert!(!witness.exists(), "{comment:?} ran");
        }
    });
}

#[test]
fn a_key_without_a_comment_ends_after_the_blob() {
    under_each_shell(|account| {
        let account = Account {
            shell: account.shell,
            root: tempfile::tempdir().unwrap(),
            key: random_key(""),
        };
        fs::create_dir(account.home()).unwrap();
        assert_eq!(account.install(), Ok(Installed::Added));
        assert_eq!(account.content(), format!("{}\n", account.bare_key()));
    });
}

#[test]
fn only_a_whole_marked_line_is_a_result() {
    let parsed = |text: &str| parse_result(text.as_bytes());
    assert_eq!(
        parsed("Welcome!\nwayterm-key:added\r\nbye\n"),
        Some(Ok(Installed::Added))
    );
    assert_eq!(
        parsed("wayterm-key:present"),
        Some(Ok(Installed::AlreadyThere))
    );
    assert_eq!(parsed(""), None);
    assert_eq!(parsed("x wayterm-key:added\n"), None);
    assert_eq!(parsed("wayterm-key:added or not\n"), None);
    assert_eq!(parsed("wayterm-key:failed:\u{1b}[31mpwned\n"), None);
    // A device that echoes what it is sent.
    let script = install_script(&random_key("x")).unwrap();
    assert_eq!(parsed(&script), None);
}

#[test]
fn a_refused_key_keeps_the_note_that_explains_it() {
    let refused = |reason: &str| match target_error(TransportError::AuthFailed(reason.into())) {
        ProofError::Refused(note) => Some(note),
        _ => None,
    };
    assert_eq!(refused(KEY_REJECTED).as_deref(), Some(""));
    let noted = format!("{KEY_REJECTED}; no SHA-2");
    assert_eq!(refused(&noted).as_deref(), Some("; no SHA-2"));
    assert_eq!(refused("publickey: load key /k: gone"), None);
}

/// PKCS#8, one of the encrypted forms that are not OpenSSH's.
#[test]
fn an_encrypted_pem_key_is_reported_as_locked_not_as_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    let passphrase = crate::transport::keys::generate_passphrase();
    let mut pem = Vec::new();
    let key = random_private_key();
    encode_pkcs8_pem_encrypted(&key, passphrase.as_bytes(), 1000, &mut pem).unwrap();
    fs::write(&path, pem).unwrap();

    let missing = key_opens(&path, None).unwrap_err();
    assert!(missing.contains("no passphrase was given"), "{missing}");
    let wrong = key_opens(&path, Some(Zeroizing::new("other".into()))).unwrap_err();
    assert!(wrong.contains("does not open the key"), "{wrong}");
    assert_eq!(key_opens(&path, Some(passphrase)), Ok(()));
}
