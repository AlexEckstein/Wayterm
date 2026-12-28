//! The key file field: a path, typed or picked, over a line that says what
//! is there (doc 09 §Session dialog).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use russh::keys::{Algorithm, PublicKey};

use crate::store::model::{collapse_tilde, expand_tilde};
use crate::transport::keys::{KeyFile, inspect};
use crate::ui::widgets::{picked_path, window_of, wrapped_label};

/// A path is looked at once it has stopped changing for this long.
const SETTLE: Duration = Duration::from_millis(300);

type CheckedFn = Box<dyn Fn(Option<&KeyFile>)>;

#[derive(Clone)]
pub(in crate::ui) struct KeyFileField {
    root: gtk4::Box,
    entry: gtk4::Entry,
    check: Rc<Check>,
}

impl KeyFileField {
    pub(in crate::ui) fn new() -> Self {
        // A connect resolves `~/` against the same directory.
        Self::with_home(std::env::home_dir())
    }

    fn with_home(home: Option<PathBuf>) -> Self {
        let entry = gtk4::Entry::builder()
            .placeholder_text("~/.ssh/id_ed25519")
            .hexpand(true)
            .activates_default(true)
            .build();
        let label = gtk4::Label::builder()
            .label("Key file:")
            .halign(gtk4::Align::End)
            .build();
        let browse = gtk4::Button::with_label("Browse…");
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        line.append(&label);
        line.append(&entry);
        line.append(&browse);
        let status = wrapped_label("");
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        root.append(&line);
        root.append(&status);

        let check = Rc::new(Check {
            status,
            home,
            pending: RefCell::default(),
            on_checked: RefCell::default(),
        });
        check.show(None);
        let for_entry = Rc::clone(&check);
        entry.connect_changed(move |entry| for_entry.start(entry.text().trim()));
        let (for_browse, home) = (entry.downgrade(), check.home.clone());
        browse.connect_clicked(move |_| {
            if let Some(entry) = for_browse.upgrade() {
                choose(&entry, home.clone());
            }
        });
        Self { root, entry, check }
    }

    pub(in crate::ui) fn widget(&self) -> &gtk4::Box {
        &self.root
    }

    pub(in crate::ui) fn set_path(&self, path: &str) {
        self.entry.set_text(path);
    }

    /// The path as a session row holds it, a leading `~/` included; empty
    /// when none is chosen.
    pub(in crate::ui) fn path(&self) -> String {
        self.entry.text().trim().to_string()
    }

    /// Call `f` with what is at the path each time that has been found out,
    /// and with `None` while it is not known or no file is chosen.
    pub(in crate::ui) fn connect_checked(&self, f: impl Fn(Option<&KeyFile>) + 'static) {
        self.check.on_checked.replace(Some(Box::new(f)));
    }
}

/// The look at the current path; a new one replaces it.
struct Check {
    status: gtk4::Label,
    home: Option<PathBuf>,
    pending: RefCell<Option<glib::JoinHandle<()>>>,
    on_checked: RefCell<Option<CheckedFn>>,
}

impl Check {
    /// Look at `path` off the UI thread and show what is there. Without a
    /// tokio runtime the line stays empty.
    fn start(self: &Rc<Self>, path: &str) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
        self.status.set_text("");
        self.tell(None);
        let path = Some(path)
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(expand_tilde(path, self.home.as_deref())));
        let runtime = tokio::runtime::Handle::try_current();
        // Not the check itself: a file system may never answer.
        let check = Rc::downgrade(self);
        // Even an empty path waits for the main loop: replacing the entry's
        // text empties it first.
        let look = async move {
            let file = match path {
                None => None,
                Some(path) => {
                    let Ok(runtime) = runtime else { return };
                    glib::timeout_future(SETTLE).await;
                    let answer = runtime.spawn_blocking(move || inspect(&path));
                    let Ok(file) = answer.await else { return };
                    Some(file)
                }
            };
            if let Some(check) = check.upgrade() {
                check.show(file.as_ref());
            }
        };
        let look = glib::MainContext::default().spawn_local(look);
        self.pending.replace(Some(look));
    }

    fn show(&self, file: Option<&KeyFile>) {
        let (text, problem) = describe(file);
        self.status.set_text(&text);
        let (class, other) = match problem {
            true => ("error", "dim-label"),
            false => ("dim-label", "error"),
        };
        self.status.add_css_class(class);
        self.status.remove_css_class(other);
        self.tell(file);
    }

    fn tell(&self, file: Option<&KeyFile>) {
        if let Some(on_checked) = self.on_checked.borrow().as_ref() {
            on_checked(file);
        }
    }
}

/// What the line says, and whether it is a problem.
pub(super) fn describe(file: Option<&KeyFile>) -> (String, bool) {
    let Some(file) = file else {
        return ("No key file chosen.".into(), false);
    };
    let problem = match file {
        KeyFile::Key { encrypted, public } => {
            let kind = public.as_ref().map_or("Private".into(), key_type);
            let passphrase = match encrypted {
                true => "with a passphrase",
                false => "without a passphrase",
            };
            return (format!("{kind} key {passphrase}."), false);
        }
        KeyFile::Missing => "There is no such file.".into(),
        KeyFile::Unreadable(reason) => format!("Could not read a key: {reason}"),
        KeyFile::PublicKey => {
            "This is a public key. Choose the private one, usually the same name without .pub."
                .into()
        }
        KeyFile::NotAKey => "This is not a private key.".into(),
    };
    (problem, true)
}

fn key_type(key: &PublicKey) -> String {
    match key.algorithm() {
        Algorithm::Ed25519 => "Ed25519".into(),
        Algorithm::Ecdsa { .. } => "ECDSA".into(),
        Algorithm::MlDsa44Ed25519 => "ML-DSA-44 + Ed25519".into(),
        Algorithm::MlDsa87P384 => "ML-DSA-87 + P-384".into(),
        Algorithm::Rsa { .. } => match key.key_data().rsa() {
            Some(rsa) => format!("{}-bit RSA", rsa.key_size()),
            None => "RSA".into(),
        },
        other => other.as_str().into(),
    }
}

fn choose(entry: &gtk4::Entry, home: Option<PathBuf>) {
    let dialog = gtk4::FileDialog::builder()
        .title("Choose Key File")
        .modal(true)
        .build();
    if let Some(folder) = start_folder(entry.text().trim(), home.as_deref()) {
        dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
    }
    let weak = entry.downgrade();
    dialog.open(
        window_of(entry).as_ref(),
        gio::Cancellable::NONE,
        move |file| {
            if let (Some(path), Some(entry)) = (picked_path(file), weak.upgrade()) {
                entry.set_text(&collapse_tilde(&path, home.as_deref()));
            }
        },
    );
}

/// The folder of the current key, else `~/.ssh`, whichever exists.
pub(super) fn start_folder(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    let current = PathBuf::from(expand_tilde(path, home));
    let beside = current.parent().filter(|dir| dir.is_absolute());
    beside
        .map(Path::to_path_buf)
        .into_iter()
        .chain(home.map(|home| home.join(".ssh")))
        .find(|dir| dir.is_dir())
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
