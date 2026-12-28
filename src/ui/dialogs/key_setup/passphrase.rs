//! The passphrase of the key being set up (doc 05 §Key passphrases): found
//! where a connect would look, and saved so that a connect finds it.
//! Everything here blocks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use russh::keys::PublicKey;
use zeroize::Zeroizing;

use crate::store::model::expand_tilde;
use crate::transport::credentials::{
    CredentialError, CredentialManager, CredentialSource, KeyringSource, saved_sources,
};
use crate::transport::keys::{self, ExistingKey, KeyError, KeyFile};

pub(super) const KEY_PASSPHRASE: &str = "key_passphrase";

pub(super) type Secret = Zeroizing<String>;

/// A [`Secret`] as the credential sources hold it, which may be no text.
pub(super) type Stored = Zeroizing<Vec<u8>>;

pub(super) fn stored(secret: &Secret) -> Stored {
    Zeroizing::new(secret.as_bytes().to_vec())
}

/// The key at `file`, opened with `saved`, and the passphrase as text.
fn open_with(file: &Path, saved: &Stored) -> Result<(PublicKey, Secret), KeyError> {
    let text = std::str::from_utf8(saved).map_err(|_| KeyError::Locked)?;
    let public = keys::unlock(file, Some(text))?;
    Ok((public, Zeroizing::new(text.to_string())))
}

/// The keyring as the session with this id and name reaches it.
pub(super) type OpenKeyring = Arc<dyn Fn(&str, &str) -> KeyringSource + Send + Sync>;

/// The saved passphrases, as the session being set up sees them.
#[derive(Clone)]
pub(super) struct Passphrases {
    pub(super) open_keyring: OpenKeyring,
    /// The CLI to run, when Bitwarden is on.
    pub(super) bitwarden_bin: Option<String>,
    pub(super) session_id: String,
    pub(super) session_name: String,
}

/// A key file that needs the passphrase saved for the session.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum AtStake {
    Opens(String),
    /// The file is missing now.
    MayOpen(String),
}

/// An existing key, opened without asking.
pub(super) enum Opened {
    NotEncrypted(PublicKey),
    /// A connect of this session finds the passphrase already.
    Saved(PublicKey, Secret),
    /// Only the session that uses the key has it.
    SavedForOther(PublicKey, Secret),
}

impl Passphrases {
    pub(super) fn keyring(&self) -> KeyringSource {
        (self.open_keyring)(&self.session_id, &self.session_name)
    }

    /// What a connect of the session `id`, `name` finds before it would ask.
    fn lookup_for(&self, id: &str, name: &str) -> Option<Stored> {
        let keyring = Box::new((self.open_keyring)(id, name));
        let sources = saved_sources(self.bitwarden_bin.as_deref(), name, keyring);
        let found = CredentialManager::for_session(id, sources).lookup_saved(KEY_PASSPHRASE)?;
        Some(found.secret)
    }

    /// Open `key` with a saved passphrase; [`KeyError::Locked`] when none
    /// opens it.
    pub(super) fn open(&self, key: &ExistingKey, file: &Path) -> Result<Opened, KeyError> {
        match keys::unlock(file, None) {
            Ok(public) => return Ok(Opened::NotEncrypted(public)),
            Err(KeyError::Locked) => {}
            Err(err) => return Err(err),
        }
        if let Some(own) = self.lookup_for(&self.session_id, &self.session_name)
            && let Ok((public, own)) = open_with(file, &own)
        {
            return Ok(Opened::Saved(public, own));
        }
        let (id, name) = key.session.as_ref().ok_or(KeyError::Locked)?;
        let other = self
            .lookup_for(&id.to_string(), name)
            .ok_or(KeyError::Locked)?;
        let (public, other) = open_with(file, &other)?;
        Ok(Opened::SavedForOther(public, other))
    }

    /// What the passphrase saved for this session is good for, which saving
    /// another would end: the first of `paths` that it opens, else the
    /// session's `own_path` while that file is missing.
    pub(super) fn at_stake<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        own_path: Option<&str>,
        home: Option<&Path>,
    ) -> Option<AtStake> {
        let own = self.keyring().own_secret(KEY_PASSPHRASE).ok()??;
        let file = |path: &str| PathBuf::from(expand_tilde(path, home));
        let opens = |path: &&str| {
            let file = file(path);
            matches!(keys::unlock(&file, None), Err(KeyError::Locked))
                && open_with(&file, &own).is_ok()
        };
        if let Some(path) = paths.into_iter().find(opens) {
            return Some(AtStake::Opens(path.to_string()));
        }
        own_path
            .filter(|path| matches!(keys::inspect(&file(path)), KeyFile::Missing))
            .map(|path| AtStake::MayOpen(path.to_string()))
    }

    /// Make sure that a connect gets `passphrase`: save it if `save`, then
    /// look it up as a connect does. One that is not saved must leave the
    /// connect to ask. What was saved before comes back when the
    /// [`SavedPassphrase`] is undone or dropped, and at once on an error.
    pub(super) fn settle(
        &self,
        passphrase: &Secret,
        save: bool,
    ) -> Result<SavedPassphrase, String> {
        let passphrase = stored(passphrase);
        let saved = if save {
            self.save(&passphrase)?
        } else {
            SavedPassphrase::default()
        };
        let why = match self.lookup_for(&self.session_id, &self.session_name) {
            Some(found) if found == passphrase => return Ok(saved),
            None if !save => return Ok(saved),
            None => {
                "The passphrase was saved, but looking it up again finds nothing. \
                 A connect could not open the key."
            }
            Some(_) if save => {
                "The passphrase was saved, but looking it up again finds another one. \
                 A connect could not open the key."
            }
            Some(_) => {
                "Another passphrase is already saved for this session, in the keyring or \
                 Bitwarden, and a connect would use that one. Save this one to the keyring, \
                 or make a key without a passphrase."
            }
        };
        Err(saved.undo(why))
    }

    fn save(&self, passphrase: &Stored) -> Result<SavedPassphrase, String> {
        let failed = |err: CredentialError| format!("Could not save the passphrase: {err}.");
        let keyring = self.keyring();
        let previous = keyring.own_secret(KEY_PASSPHRASE).map_err(failed)?;
        // Before the store: a failed one may have written something.
        let change = Change {
            keyring,
            saved: passphrase.clone(),
            previous,
        };
        let saved = SavedPassphrase(Some(change));
        let stored = self.keyring().store(
            &self.session_id,
            &self.session_name,
            KEY_PASSPHRASE,
            passphrase,
        );
        match stored {
            Ok(()) => Ok(saved),
            Err(err) => Err(saved.undo(&failed(err))),
        }
    }
}

/// A change to the session's keyring entry; undone on drop unless kept.
#[derive(Default)]
pub(super) struct SavedPassphrase(Option<Change>);

struct Change {
    keyring: KeyringSource,
    saved: Stored,
    previous: Option<Stored>,
}

impl Change {
    /// Why the passphrase from before is lost, if it is.
    fn undo(&self) -> Option<CredentialError> {
        let previous = self.previous.as_ref();
        let undone = self
            .keyring
            .undo_store(KEY_PASSPHRASE, &self.saved, previous);
        let err = undone.err()?;
        tracing::warn!(error = %err, "the passphrase saved before was not put back");
        let left = self.keyring.own_secret(KEY_PASSPHRASE).ok().flatten();
        (previous.is_some() && left.as_ref() != previous).then_some(err)
    }
}

impl SavedPassphrase {
    pub(super) fn keep(mut self) {
        self.0 = None;
    }

    /// Put back what was saved before. Returns `why`, the reason to, and
    /// that the earlier passphrase is lost if it is.
    pub(super) fn undo(mut self, why: &str) -> String {
        match self.0.take().and_then(|change| change.undo()) {
            None => why.to_string(),
            Some(err) => format!(
                "{why} The passphrase that was saved for this session before could not be put \
                 back in the keyring: {err}. A key that it opens may stay locked."
            ),
        }
    }
}

impl Drop for SavedPassphrase {
    fn drop(&mut self) {
        if let Some(change) = self.0.take() {
            change.undo();
        }
    }
}
