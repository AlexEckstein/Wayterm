//! The first page's rules and wording, display-free: what is offered, what
//! must be filled in, and the [`Plan`] the choices make.

use super::flow::{Existing, Found, KeyChoice, Plan, Protection};
use super::passphrase::{AtStake, Secret};
use crate::transport::keys::{Account, KeyKind};
use crate::ui::settings::credentials::saved::check_typed;

pub(super) const KINDS: [(KeyKind, &str); 4] = [
    (KeyKind::Ed25519, "Ed25519"),
    (
        KeyKind::MlDsa44Ed25519,
        "ML-DSA-44 + Ed25519, post-quantum, needs OpenSSH 10.6",
    ),
    (
        KeyKind::MlDsa87P384,
        "ML-DSA-87 + P-384, post-quantum, needs OpenSSH 10.7",
    ),
    (KeyKind::Rsa4096, "RSA 4096, for old servers"),
];

pub(super) const NO_KEYRING: &str =
    "The keyring cannot be reached, so Wayterm cannot save a passphrase.";
pub(super) const NO_PASSPHRASE_WARNING: &str =
    "Anyone who gets a copy of the key file can sign in with it.";

/// How a new key is protected, as the radio buttons have it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Protect {
    Generated,
    Typed,
    None,
}

/// What the first page's controls hold.
#[derive(Clone)]
pub(super) struct Form {
    pub(super) use_existing: bool,
    pub(super) existing_passphrase: Secret,
    pub(super) save_existing: bool,
    pub(super) kind: usize,
    pub(super) protect: Protect,
    pub(super) typed: Secret,
    pub(super) repeated: Secret,
    pub(super) save_typed: bool,
    pub(super) by_hand: bool,
}

impl Form {
    /// The choices a page built from `found` starts with.
    pub(super) fn first(found: &Found) -> Self {
        Self {
            use_existing: found.existing.is_some(),
            existing_passphrase: Secret::default(),
            save_existing: found.keyring,
            kind: 0,
            protect: if found.keyring {
                Protect::Generated
            } else {
                Protect::Typed
            },
            typed: Secret::default(),
            repeated: Secret::default(),
            save_typed: found.keyring,
            by_hand: false,
        }
    }

    /// Whether Continue has what it needs, and what to say when the typed
    /// passphrases do not match.
    pub(super) fn check(&self, found: &Found) -> (bool, &'static str) {
        match self.existing(found) {
            Some(existing) => (!existing.ask || !self.existing_passphrase.is_empty(), ""),
            None if self.protect == Protect::Typed => check_typed(&self.typed, &self.repeated),
            None => (true, ""),
        }
    }

    pub(super) fn plan(&self, found: &Found) -> Plan {
        let key = match self.existing(found) {
            Some(existing) => KeyChoice::Existing {
                key: existing.key.clone(),
                typed: existing
                    .ask
                    .then(|| (self.existing_passphrase.clone(), self.save_existing)),
            },
            None => KeyChoice::New {
                kind: KINDS[self.kind.min(KINDS.len() - 1)].0,
                protection: match self.protect {
                    Protect::Generated => Protection::Generated,
                    Protect::Typed => Protection::Typed {
                        passphrase: self.typed.clone(),
                        save: self.save_typed,
                    },
                    Protect::None => Protection::None,
                },
            },
        };
        Plan {
            key,
            by_hand: self.by_hand,
        }
    }

    /// The warning about the saved passphrase that the choices replace.
    pub(super) fn at_stake(&self, found: &Found) -> Option<String> {
        let replaces = match (self.existing(found), self.protect) {
            (Some(existing), _) if existing.ask => self.save_existing,
            (Some(existing), _) => existing.copies,
            (None, Protect::Generated) => true,
            (None, Protect::Typed) => self.save_typed,
            (None, Protect::None) => false,
        };
        if !replaces {
            return None;
        }
        Some(match found.at_stake.as_ref()? {
            AtStake::Opens(path) => format!(
                "This replaces the passphrase saved for this session, which opens {path}. \
                 Without that passphrase the key in it is lost."
            ),
            AtStake::MayOpen(path) => format!(
                "This replaces the passphrase saved for this session. {path} is missing now; \
                 if it comes back, it may need that passphrase."
            ),
        })
    }

    fn existing<'a>(&self, found: &'a Found) -> Option<&'a Existing> {
        found.existing.as_ref().filter(|_| self.use_existing)
    }
}

/// `user@host` and the jump host, each with its port when it is not 22.
pub(super) fn account_text(account: &Account) -> String {
    let with_port = |host: &str, port| match port {
        22 => host.to_string(),
        port => format!("{host}, port {port}"),
    };
    let target = format!(
        "{}@{}",
        account.user,
        with_port(&account.host, account.port)
    );
    match &account.jump {
        Some((host, port)) => format!("{target} through {}", with_port(host, *port)),
        None => target,
    }
}

/// Where the existing key is and who uses it.
pub(super) fn existing_text(existing: &Existing) -> String {
    match &existing.key.session {
        Some((_, name)) => format!("{}, used by “{name}”", existing.key.path),
        None => existing.key.path.clone(),
    }
}
