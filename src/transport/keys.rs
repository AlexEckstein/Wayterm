//! SSH key files: make, name, write and inspect them, and find the one an
//! account already has (doc 04 §Key files).
//!
//! Everything here blocks: file access, bcrypt for an encrypted key, and
//! seconds of arithmetic for an RSA one.

use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use rand::Rng;
use russh::keys::ssh_key::{self, LineEnding};
use russh::keys::{
    Algorithm, Error, PrivateKey, PublicKey, PublicKeyBase64, decode_secret_key,
    parse_public_key_base64,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::store::model::{AuthMethod, SessionConfig, SessionType, collapse_tilde, expand_tilde};
use crate::transport::jump::hop_params;

/// Far above any key file: the largest RSA key takes about 13 KB.
const MAX_FILE_SIZE: u64 = 1024 * 1024;

/// Starts the name of every key file made here.
const PREFIX: &str = "wayterm_";

/// Longest user and host in a file name; with the port, hash, type, number
/// and `.pub` the name stays within the 255 bytes a file name may have.
const MAX_USER: usize = 64;
const MAX_HOST: usize = 128;

const MAX_COMMENT: usize = 128;

/// Names tried before giving up: `name`, `name_2`, …
const MAX_NAMES: u32 = 999;

/// What a key belongs to (doc 04 §Key files).
#[derive(Clone, Debug)]
pub struct Account {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// Host and port of the jump host: behind another one, the same address
    /// can be another machine.
    pub jump: Option<(String, u16)>,
}

impl Account {
    /// `sessions` has the jump host's. `None` for a session that is not SSH,
    /// or when it or its jump host has no host or username.
    pub fn from_session(session: &SessionConfig, sessions: &[SessionConfig]) -> Option<Self> {
        if session.session_type != SessionType::SSH {
            return None;
        }
        let jump = match session.jump_session_id {
            Some(id) => {
                let jump = sessions.iter().find(|other| other.id == id)?;
                let hop = hop_params(jump).ok()?;
                Some((hop.host, hop.port))
            }
            None => None,
        };
        let hop = hop_params(session).ok()?;
        Some(Self {
            user: hop.username,
            host: hop.host,
            port: hop.port,
            jump,
        })
    }

    /// The same text for the same account, and only for it.
    fn id(&self) -> String {
        let host = self.host.to_ascii_lowercase();
        let mut id = format!("{}\0{host}\0{}", self.user, self.port);
        if let Some((host, port)) = &self.jump {
            id.push_str(&format!("\0{}\0{port}", host.to_ascii_lowercase()));
        }
        id
    }
}

impl PartialEq for Account {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl Eq for Account {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyKind {
    Ed25519,
    MlDsa44Ed25519,
    MlDsa87P384,
    Rsa4096,
}

impl KeyKind {
    const ALL: [Self; 4] = [
        Self::Ed25519,
        Self::MlDsa44Ed25519,
        Self::MlDsa87P384,
        Self::Rsa4096,
    ];

    /// Without a `_`, so that no host name can end in one ([`default_name`]).
    fn suffix(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::MlDsa44Ed25519 => "mldsa44-ed25519",
            Self::MlDsa87P384 => "mldsa87-p384",
            Self::Rsa4096 => "rsa",
        }
    }

    fn algorithm(self) -> Algorithm {
        match self {
            Self::Ed25519 => Algorithm::Ed25519,
            Self::MlDsa44Ed25519 => Algorithm::MlDsa44Ed25519,
            Self::MlDsa87P384 => Algorithm::MlDsa87P384,
            // `PrivateKey::random` makes it 4096 bits.
            Self::Rsa4096 => Algorithm::Rsa { hash: None },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("the passphrase is empty")]
    EmptyPassphrase,
    #[error("could not make the key: {0}")]
    Generate(#[from] ssh_key::Error),
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("too many keys named {0}")]
    NoFreeName(String),
    #[error("the file is not a usable private key: {0}")]
    Unusable(Error),
    #[error("the passphrase does not open this key")]
    Locked,
}

impl KeyError {
    fn io(path: &Path) -> impl FnOnce(io::Error) -> Self {
        |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// A key that is not on disk yet; the private half is already encrypted
/// when it has a passphrase.
pub struct NewKey {
    kind: KeyKind,
    private: PrivateKey,
    public: PublicKey,
}

impl NewKey {
    pub fn public(&self) -> &PublicKey {
        &self.public
    }
}

impl fmt::Debug for NewKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewKey")
            .field("kind", &self.kind)
            .field("encrypted", &self.private.is_encrypted())
            .finish_non_exhaustive()
    }
}

pub fn generate(
    kind: KeyKind,
    passphrase: Option<&str>,
    comment: &str,
) -> Result<NewKey, KeyError> {
    if passphrase.is_some_and(str::is_empty) {
        return Err(KeyError::EmptyPassphrase);
    }
    let mut rng = rand::rng();
    let mut private = PrivateKey::random(&mut rng, kind.algorithm())?;
    private.set_comment(clean_comment(comment));
    let public = private.public_key().clone();
    if let Some(passphrase) = passphrase {
        private = private.encrypt(&mut rng, passphrase)?;
    }
    Ok(NewKey {
        kind,
        private,
        public,
    })
}

/// 160 random bits as 32 lowercase letters and digits.
pub fn generate_passphrase() -> Zeroizing<String> {
    let mut bits = Zeroizing::new([0u8; 20]);
    rand::rng().fill_bytes(bits.as_mut_slice());
    let mut text = Zeroizing::new(BASE32_NOPAD.encode(bits.as_slice()));
    text.make_ascii_lowercase();
    text
}

/// `wayterm@<this computer's name>`.
pub fn key_comment() -> String {
    comment_for(&std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default())
}

fn comment_for(machine: &str) -> String {
    match machine.trim() {
        "" => "wayterm".to_string(),
        machine => format!("wayterm@{}", safe(machine)),
    }
}

/// `text` with every character outside `A-Z a-z 0-9 . _ -` as `_`.
fn safe(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// Whether `c` can stand in a [`public_line`]: none of these ends the line,
/// opens a quote or reaches a shell.
pub(crate) fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || " .,_-+=:@/".contains(c)
}

/// `comment` cut to a length, with every character that is not plain as `_`.
fn clean_comment(comment: &str) -> String {
    comment
        .trim()
        .chars()
        .take(MAX_COMMENT)
        .map(|c| if is_plain(c) { c } else { '_' })
        .collect()
}

/// The key as one `authorized_keys` line, without a line ending.
pub fn public_line(key: &PublicKey) -> String {
    let algorithm = key.algorithm();
    let blob = key.public_key_base64();
    let comment = clean_comment(key.comment().as_str_lossy());
    format!("{} {blob} {comment}", algorithm.as_str())
        .trim_end()
        .to_string()
}

/// The private key's file name before any `_2` (doc 04 §Key files). `+`
/// never comes from the user or host, so a port or hash behind it cannot
/// be mistaken for the end of a host name.
pub fn default_name(account: &Account, kind: KeyKind) -> String {
    let host = account.host.to_ascii_lowercase();
    let cut = |text: &str, max| safe(text).chars().take(max).collect::<String>();
    let (safe_user, safe_host) = (cut(&account.user, MAX_USER), cut(&host, MAX_HOST));
    let mut name = format!("{PREFIX}{safe_user}@{safe_host}");
    if account.port != 22 {
        name.push_str(&format!("+{}", account.port));
    }
    if safe_user != account.user || safe_host != host || account.jump.is_some() {
        let hash = Sha256::digest(account.id().as_bytes());
        name.push_str(&format!("+{}", HEXLOWER.encode(&hash[..4])));
    }
    format!("{name}_{}", kind.suffix())
}

/// Write `key` and its `.pub` into `ssh_dir` under the first name of the
/// account that is free for both, and return the private key's path.
/// Nothing that exists is changed, and a failure leaves nothing behind.
pub fn write(ssh_dir: &Path, account: &Account, key: &NewKey) -> Result<PathBuf, KeyError> {
    let private = key.private.to_openssh(LineEnding::LF)?;
    let public = format!("{}\n", public_line(&key.public));
    let mut created = Created::default();
    created.dir(ssh_dir)?;

    let name = default_name(account, key.kind);
    for number in 1..=MAX_NAMES {
        let path = match number {
            1 => ssh_dir.join(&name),
            _ => ssh_dir.join(format!("{name}_{number}")),
        };
        let mut pair = Created::default();
        let Some(mut private_file) = pair.file(&path, 0o600)? else {
            continue;
        };
        let public_path = public_path(&path);
        let Some(mut public_file) = pair.file(&public_path, 0o644)? else {
            continue;
        };
        fill(&mut private_file, private.as_bytes()).map_err(KeyError::io(&path))?;
        fill(&mut public_file, public.as_bytes()).map_err(KeyError::io(&public_path))?;
        pair.keep();
        created.keep();
        return Ok(path);
    }
    Err(KeyError::NoFreeName(name))
}

/// `<path>.pub`.
fn public_path(path: &Path) -> PathBuf {
    let mut public = path.as_os_str().to_owned();
    public.push(".pub");
    public.into()
}

fn fill(file: &mut File, contents: &[u8]) -> io::Result<()> {
    file.write_all(contents)?;
    file.sync_all()
}

/// What a write created; removed on drop unless kept.
#[derive(Default)]
struct Created {
    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
}

impl Created {
    fn dir(&mut self, path: &Path) -> Result<(), KeyError> {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {
                self.dir = Some(path.to_path_buf());
                std::fs::set_permissions(path, Permissions::from_mode(0o700))
                    .map_err(KeyError::io(path))
            }
            Err(_) if path.is_dir() => Ok(()),
            Err(err) => Err(KeyError::io(path)(err)),
        }
    }

    /// Create `path` with exactly `mode`, whatever the umask; `None` when
    /// something, even a dangling symlink, has that name.
    fn file(&mut self, path: &Path, mode: u32) -> Result<Option<File>, KeyError> {
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(None),
            Err(err) => return Err(KeyError::io(path)(err)),
        };
        self.files.push(path.to_path_buf());
        file.set_permissions(Permissions::from_mode(mode))
            .map_err(KeyError::io(path))?;
        Ok(Some(file))
    }

    fn keep(mut self) {
        self.dir = None;
        self.files.clear();
    }
}

impl Drop for Created {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// What a connect would find at a key path.
#[derive(Clone, Debug)]
pub enum KeyFile {
    Missing,
    /// It cannot be read, or holds a damaged or unsupported key; why.
    Unreadable(String),
    /// The public half, which cannot sign in.
    PublicKey,
    NotAKey,
    Key {
        encrypted: bool,
        /// `None` when only the passphrase would tell.
        public: Option<PublicKey>,
    },
}

/// Look at the file a session would sign in with. russh's own decoder
/// decides, so this and a connect agree on what is a key.
pub fn inspect(path: &Path) -> KeyFile {
    let text = match read_text(path) {
        Ok(text) => text,
        Err(err) => {
            return match err.kind() {
                ErrorKind::NotFound => KeyFile::Missing,
                ErrorKind::InvalidData => KeyFile::NotAKey,
                _ => KeyFile::Unreadable(err.to_string()),
            };
        }
    };
    match decode_secret_key(&text, None) {
        Ok(key) => KeyFile::Key {
            encrypted: false,
            public: Some(with_comment_beside(key.public_key().clone(), path)),
        },
        Err(err) if is_encrypted(&text, &err) => KeyFile::Key {
            encrypted: true,
            public: match clear_public_key(&text) {
                Some(key) => Some(with_comment_beside(key, path)),
                None => public_key_beside(path),
            },
        },
        Err(Error::CouldNotReadKey) if is_public_key(&text) => KeyFile::PublicKey,
        Err(Error::CouldNotReadKey) => KeyFile::NotAKey,
        Err(err) => KeyFile::Unreadable(err.to_string()),
    }
}

/// Open the private key at `path` and return its public half, or
/// [`KeyError::Locked`] when `passphrase` does not open it. A key that is
/// not encrypted opens with any.
pub fn unlock(path: &Path, passphrase: Option<&str>) -> Result<PublicKey, KeyError> {
    let text = read_text(path).map_err(KeyError::io(path))?;
    let key = match decode_secret_key(&text, None) {
        Err(err) if is_encrypted(&text, &err) => passphrase
            .and_then(|passphrase| decode_secret_key(&text, Some(passphrase)).ok())
            .ok_or(KeyError::Locked)?,
        other => other.map_err(KeyError::Unusable)?,
    };
    Ok(with_comment_beside(key.public_key().clone(), path))
}

/// Read a regular file as text. A FIFO or device is opened non-blocking
/// and refused; `InvalidData` means too large or not text.
fn read_text(path: &Path) -> io::Result<Zeroizing<String>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let too_large = || io::Error::new(ErrorKind::InvalidData, "too large for a key");
    if meta.len() > MAX_FILE_SIZE {
        return Err(too_large());
    }
    let mut text = Zeroizing::new(String::with_capacity(meta.len() as usize + 1));
    file.take(MAX_FILE_SIZE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_SIZE {
        return Err(too_large());
    }
    Ok(text)
}

/// Whether decoding without a passphrase failed for the lack of one. russh
/// says so for only some of the formats.
fn is_encrypted(text: &str, err: &Error) -> bool {
    matches!(err, Error::KeyIsEncrypted)
        || text
            .lines()
            .any(|line| line == "-----BEGIN ENCRYPTED PRIVATE KEY-----")
        || (is_ppk(text) && text.lines().any(|line| line == "Encryption: aes256-cbc"))
}

fn is_ppk(text: &str) -> bool {
    text.starts_with("PuTTY-User-Key-File-")
}

/// The public key that OpenSSH and PuTTY files hold outside the encrypted
/// part.
fn clear_public_key(text: &str) -> Option<PublicKey> {
    if !is_ppk(text) {
        return Some(PrivateKey::from_openssh(text).ok()?.public_key().clone());
    }
    let mut lines = text.lines();
    let count = lines.find_map(|line| line.strip_prefix("Public-Lines: "))?;
    let blob: String = lines.take(count.parse().ok()?).collect();
    parse_public_key_base64(&blob).ok()
}

/// The key in `<path>.pub`, if there is one.
fn public_key_beside(path: &Path) -> Option<PublicKey> {
    public_key_in(&read_text(&public_path(path)).ok()?)
}

/// `key` with the comment of the same key in `<path>.pub` when it has none:
/// an encrypted file keeps its comment in the encrypted part.
fn with_comment_beside(mut key: PublicKey, path: &Path) -> PublicKey {
    if key.comment().is_empty()
        && let Some(beside) = public_key_beside(path)
        && beside.key_data() == key.key_data()
    {
        key.set_comment(beside.comment().clone());
    }
    key
}

/// The first line that is neither blank nor a `#` comment, as a public key.
fn public_key_in(text: &str) -> Option<PublicKey> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    PublicKey::from_openssh(line).ok()
}

fn is_public_key(text: &str) -> bool {
    public_key_in(text).is_some()
        || text.trim_start().starts_with("---- BEGIN SSH2 PUBLIC KEY")
        || text.lines().any(|line| line.ends_with(" PUBLIC KEY-----"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExistingKey {
    /// As a session row holds it, a leading `~/` included.
    pub path: String,
    /// The id and name of the session that uses it.
    pub session: Option<(i64, String)>,
}

/// The private key files that [`write`] made for any account, the newest
/// first.
pub fn made_files(ssh_dir: &Path) -> Vec<PathBuf> {
    newest_first(ssh_dir, |file| {
        file.starts_with(PREFIX) && !file.ends_with(".pub")
    })
}

/// The private key files under the account's own names ([`write`]), the
/// newest first.
pub fn own_files(account: &Account, ssh_dir: &Path) -> Vec<PathBuf> {
    let names = KeyKind::ALL.map(|kind| default_name(account, kind));
    newest_first(ssh_dir, |file| {
        names
            .iter()
            .any(|name| match file.strip_prefix(name.as_str()) {
                Some("") => true,
                Some(rest) => rest
                    .strip_prefix('_')
                    .is_some_and(|number| number.parse::<u32>().is_ok()),
                None => false,
            })
    })
}

fn newest_first(ssh_dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(ssh_dir).into_iter().flatten().flatten();
    let mut files: Vec<_> = entries
        .filter(|entry| entry.file_name().to_str().is_some_and(&wanted))
        .filter_map(|entry| {
            let path = entry.path();
            let modified = std::fs::metadata(&path).and_then(|file| file.modified());
            Some((modified.ok()?, path))
        })
        .collect();
    files.sort();
    files.into_iter().rev().map(|(_, path)| path).collect()
}

/// The key the account already has: one that a session signs in with, else
/// the newest of its [`own_files`], which a setup that stopped half way left.
pub fn find_existing(
    account: &Account,
    sessions: &[SessionConfig],
    ssh_dir: &Path,
    home: Option<&Path>,
) -> Option<ExistingKey> {
    let is_key = |path: &Path| matches!(inspect(path), KeyFile::Key { .. });
    let used = sessions
        .iter()
        .filter(|session| session.auth_method == Some(AuthMethod::Key))
        .filter(|session| Account::from_session(session, sessions).as_ref() == Some(account))
        .find_map(|session| {
            let path = session.key_path.clone()?;
            is_key(Path::new(&expand_tilde(&path, home))).then(|| ExistingKey {
                path,
                session: Some((session.id, session.name.clone())),
            })
        });
    used.or_else(|| {
        own_files(account, ssh_dir)
            .into_iter()
            .find(|path| is_key(path))
            .map(|path| ExistingKey {
                path: collapse_tilde(&path, home),
                session: None,
            })
    })
}

#[cfg(test)]
mod tests;
