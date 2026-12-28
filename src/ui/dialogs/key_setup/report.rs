//! The last page: the key to add by hand, what went wrong, or that it is
//! done.

use gtk4::prelude::*;

use super::{TEXT_WIDTH, page, page_label, titled};
use crate::transport::keys::Account;
use crate::ui::widgets::error_label;

const ANOTHER_PASSWORD: &str = "The saved password was removed, but another program saved one under \
     this session's name. Forgetting that too removes it for every session with this name.";

/// A longer key would make the page higher than a screen. An RSA key fits.
const LONGEST_SHOWN: usize = 1000;

/// The start and end of a key that is too long to show, and what to say.
fn shortened(line: &str) -> Option<(String, String)> {
    let length = line.chars().count();
    if length <= LONGEST_SHOWN {
        return None;
    }
    let start: String = line.chars().take(80).collect();
    let end: String = line.chars().skip(length - 40).collect();
    Some((
        format!("{start}…{end}"),
        format!(
            "Only the start and end of its {length} characters are shown. Copy takes all of it."
        ),
    ))
}

/// Who puts the key on the server.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Adder {
    #[default]
    Wayterm,
    /// Wayterm tried and could not. It may try again.
    UserInstead,
    /// The user chose to, and may switch without a proof.
    User,
}

/// What the [`Report`] shows.
#[derive(Default)]
pub(super) struct Page {
    title: String,
    reason: Option<String>,
    hint: Option<&'static str>,
    text: String,
    /// The Verify button's label; `None` once there is nothing left to do.
    verify: Option<&'static str>,
    /// Try Again is the next thing to press, rather than Verify.
    retry_first: bool,
    forget: bool,
}

impl Page {
    /// `failed` is why Wayterm could not add the key, if it tried.
    pub(super) fn add_by_hand(account: &Account, failed: Option<String>) -> Self {
        let (title, add) = match failed {
            Some(_) => (
                "The key setup is not finished",
                "Try again, or add this yourself, as one line",
            ),
            None => ("Add the key to the server", "Add this as one line"),
        };
        Self {
            title: title.into(),
            text: format!(
                "{add} to ~/.ssh/authorized_keys in the home directory of {} on {}, or paste it \
                 where your provider asks for a public key. The session changes only once the \
                 key is verified.",
                account.user, account.host
            ),
            verify: Some("Verify"),
            retry_first: failed.is_some(),
            reason: failed,
            ..Self::default()
        }
    }

    pub(super) fn unproven(path: &str, reason: String, hint: Option<&'static str>) -> Self {
        Self {
            title: "The key does not sign in yet".into(),
            reason: Some(reason),
            hint,
            text: format!("The session is unchanged. The key stays in {path}."),
            verify: Some("Verify Again"),
            ..Self::default()
        }
    }

    pub(super) fn not_switched(path: &str, why: String) -> Self {
        Self {
            title: "The session was not switched".into(),
            reason: Some(why),
            text: format!("The key stays in {path}."),
            ..Self::default()
        }
    }

    /// `forget` offers to remove the saved password.
    pub(super) fn switched(name: &str, path: &str, forget: bool) -> Self {
        Self {
            title: format!("“{name}” now signs in with a key"),
            text: format!(
                "It uses {path}. Wayterm did not change the server's settings: where passwords \
                 signed in before, they still do. Open tabs keep their connection."
            ),
            forget,
            ..Self::default()
        }
    }

    /// The saved password stays: it may be needed yet.
    pub(super) fn switched_unproven(name: &str, path: &str) -> Self {
        Self {
            title: format!("“{name}” is set to sign in with a key"),
            text: format!(
                "It uses {path}, which was not verified. The next connect will show whether it \
                 works. If it does not, set the session's authentication back to what it was."
            ),
            ..Self::default()
        }
    }
}

pub(super) struct Report {
    pub(super) root: gtk4::Box,
    pub(super) title: gtk4::Label,
    pub(super) reason: gtk4::Label,
    pub(super) hint: gtk4::Label,
    text: gtk4::Label,
    pub(super) key_rows: gtk4::Box,
    pub(super) key: gtk4::Label,
    pub(super) key_note: gtk4::Label,
    pub(super) copy: gtk4::Button,
    pub(super) forget: gtk4::Button,
    pub(super) close: gtk4::Button,
    pub(super) retry: gtk4::Button,
    pub(super) trust: gtk4::Button,
    pub(super) verify: gtk4::Button,
}

impl Report {
    pub(super) fn new() -> Self {
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        let (title, hint, text) = (titled(""), page_label(""), page_label(""));
        let reason = error_label();
        reason.set_max_width_chars(TEXT_WIDTH);
        let key = page_label("");
        key.set_selectable(true);
        key.add_css_class("monospace");
        // Hyphens at the line ends would read as part of the key.
        let plain = gtk4::pango::AttrList::new();
        plain.insert(gtk4::pango::AttrInt::new_insert_hyphens(false));
        key.set_attributes(Some(&plain));
        key.update_property(&[gtk4::accessible::Property::Label("Public key")]);
        let key_note = page_label("");
        key_note.add_css_class("dim-label");
        let copy = gtk4::Button::with_label("Copy");
        copy.set_halign(gtk4::Align::Start);
        copy.set_tooltip_text(Some("Copy the public key"));
        let key_rows = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        key_rows.append(&key);
        key_rows.append(&key_note);
        key_rows.append(&copy);
        let forget = gtk4::Button::with_label("Forget Saved Password");
        forget.set_halign(gtk4::Align::Start);
        let close = gtk4::Button::with_label("Close");
        let retry = gtk4::Button::with_label("Try Again");
        retry.set_tooltip_text(Some("Connect and add the key once more"));
        let trust = gtk4::Button::with_label("Switch Without Verifying…");
        let verify = gtk4::Button::new();
        for row in [
            title.upcast_ref::<gtk4::Widget>(),
            reason.upcast_ref(),
            hint.upcast_ref(),
            text.upcast_ref(),
            key_rows.upcast_ref(),
            forget.upcast_ref(),
        ] {
            content.append(row);
        }
        let root = page(&content, &[&close, &retry, &trust, &verify]);
        Self {
            root,
            title,
            reason,
            hint,
            text,
            key_rows,
            key,
            key_note,
            copy,
            forget,
            close,
            retry,
            trust,
            verify,
        }
    }

    /// Show `page`, with the key while the user has to add it, and return the
    /// button to press next.
    pub(super) fn show(&self, page: Page, adder: Adder, public_line: &str) -> &gtk4::Button {
        self.title.set_text(&page.title);
        show_text(&self.reason, page.reason.as_deref());
        show_text(&self.hint, page.hint);
        show_text(&self.text, Some(&page.text));
        let open = page.verify.is_some();
        self.key_rows.set_visible(open && adder != Adder::Wayterm);
        let (shown, note) = shortened(public_line).unzip();
        self.key.set_text(shown.as_deref().unwrap_or(public_line));
        // Part of a key is no use to copy.
        self.key.set_selectable(shown.is_none());
        show_text(&self.key_note, note.as_deref());
        self.copy.set_label("Copy");
        self.forget.set_visible(page.forget);
        self.retry.set_visible(open && adder == Adder::UserInstead);
        self.trust.set_visible(open && adder == Adder::User);
        self.verify.set_visible(open);
        self.verify.set_label(page.verify.unwrap_or_default());
        match (page.retry_first, open) {
            (true, _) => &self.retry,
            (_, true) => &self.verify,
            _ => &self.close,
        }
    }

    /// What came of removing the saved password: whether another is left.
    pub(super) fn show_forgotten(&self, removed: Result<bool, String>) {
        show_text(&self.reason, removed.as_ref().err().map(String::as_str));
        let Ok(another) = removed else {
            return show_text(&self.hint, None);
        };
        let text = match another {
            true => ANOTHER_PASSWORD,
            false => "The saved password was removed.",
        };
        show_text(&self.hint, Some(text));
        self.close.grab_focus();
        self.forget.set_visible(another);
    }
}

/// `text` in `label`, which is hidden without one.
fn show_text(label: &gtk4::Label, text: Option<&str>) {
    label.set_text(text.unwrap_or_default());
    label.set_visible(text.is_some_and(|text| !text.is_empty()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_key_too_long_for_the_page_is_shortened() {
        let line = |blob: usize| format!("ssh-x {} wayterm@desk", "A".repeat(blob));
        assert_eq!(shortened(&line(700)), None);

        let (shown, note) = shortened(&line(3600)).unwrap();
        assert!(shown.starts_with("ssh-x AAAA") && shown.contains('…'));
        assert!(shown.ends_with("AAAA wayterm@desk"), "{shown}");
        assert_eq!(shown.chars().count(), 121);
        assert!(note.contains("3619 characters"), "{note}");
    }
}
