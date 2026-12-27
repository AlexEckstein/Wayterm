//! The challenge-response dialog: one generic credential UI for password
//! fallback, key passphrases, and keyboard-interactive rounds (doc 04
//! §Challenges). Its heading says whether Wayterm or a server is asking.
//! Prompts with `echo == false` get a masked entry. Answers are never
//! logged or trimmed.

use std::ffi::CStr;
use std::sync::Arc;

use gtk4::glib;
use gtk4::glib::translate::ToGlibPtr;
use gtk4::prelude::*;
use zeroize::Zeroizing;

pub use crate::transport::auth::{Asker, Challenge, ChallengePrompt, ChallengeResponder};
use crate::ui::widgets::{Modal, ok_cancel_row, set_margins, wrapped_label};

/// Under a server's heading, above its text.
const SERVER_NOTE: &str =
    "The text below comes from the server, not from Wayterm. The server receives your answer.";

/// The tallest the prompts get before they scroll.
const MAX_FORM_HEIGHT: i32 = 420;

/// One dialog row: its label and whether the entry echoes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChallengeField {
    pub label: String,
    pub echo: bool,
}

/// The rows for `prompts`, in order; an empty prompt gets a generic label.
pub fn field_specs(prompts: &[ChallengePrompt]) -> Vec<ChallengeField> {
    prompts
        .iter()
        .map(|p| ChallengeField {
            label: match p.prompt.trim() {
                "" => "Response".to_string(),
                label => label.to_string(),
            },
            echo: p.echo,
        })
        .collect()
}

pub fn window_title(name: &str) -> String {
    format!("Authentication required: {name}")
}

/// Wayterm's own question, for the saved session `name`.
pub fn own_heading(name: &str) -> String {
    format!("Wayterm asks, to sign in to “{name}”:")
}

/// A question of the server at `account` (`user@host`).
pub fn server_heading(account: &str) -> String {
    format!("{account} asks:")
}

/// Exactly one answer per prompt, verbatim: extra values are dropped,
/// missing ones are empty.
pub fn responses_from_fields(
    prompts: &[ChallengePrompt],
    mut fields: Vec<Zeroizing<String>>,
) -> Vec<Zeroizing<String>> {
    fields.resize_with(prompts.len(), Zeroizing::default);
    fields
}

/// Run `f` on the GTK main thread and wait for its result (inline if this
/// thread already owns the main context). `None` means the main loop is
/// gone, which callers must treat as a refusal. Blocks the calling thread,
/// so transport-side callers run on the blocking pool.
pub fn run_on_gtk_main_thread<T, F>(f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let ctx = glib::MainContext::default();
    if ctx.is_owner() {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    ctx.invoke(move || {
        let _ = tx.send(f());
    });
    rx.recv().ok()
}

/// The dialog parent for prompts raised from transport closures, which
/// cannot hold a widget: the newest open modal dialog, which would cover a
/// prompt attached to any other window, else the first toplevel window.
pub fn top_level_parent() -> Option<gtk4::Window> {
    let toplevels = gtk4::Window::toplevels();
    let windows: Vec<gtk4::Window> = (0..toplevels.n_items())
        .filter_map(|i| toplevels.item(i))
        .filter_map(|obj| obj.downcast().ok())
        .collect();
    let modal = windows
        .iter()
        .rfind(|window| window.is_modal() && window.is_visible());
    modal.or(windows.first()).cloned()
}

/// Show the dialog and return the answers. `None` when the user cancels —
/// and for an empty prompt list, so the chain aborts instead of sending
/// nothing.
pub fn run_challenges(
    name: &str,
    heading: &str,
    challenge: &Challenge,
) -> Option<Vec<Zeroizing<String>>> {
    if challenge.prompts.is_empty() {
        return None;
    }
    let modal = Modal::new(&window_title(name), top_level_parent().as_ref());
    modal.window.set_default_width(420);
    modal.window.set_resizable(false);

    let (vbox, entries) = challenge_form(heading, challenge);
    let (for_ok, prompts) = (entries.clone(), challenge.prompts.clone());
    vbox.append(&ok_cancel_row(&modal, move || {
        let values = for_ok.iter().map(typed_secret).collect();
        Some(responses_from_fields(&prompts, values))
    }));
    modal.window.set_child(Some(&vbox));
    if let Some(first) = entries.first() {
        first.grab_focus();
    }
    modal.run()
}

/// What is typed in `entry`. `EditableExt::text` returns a copy that is
/// freed without being wiped.
pub(crate) fn typed_secret(entry: &gtk4::Editable) -> Zeroizing<String> {
    // SAFETY: GTK returns a NUL-terminated string that the entry owns and
    // keeps until its text changes, which cannot happen during the copy.
    let text = unsafe { CStr::from_ptr(gtk4::ffi::gtk_editable_get_text(entry.to_glib_none().0)) };
    Zeroizing::new(text.to_string_lossy().into_owned())
}

/// The dialog's content above the buttons, and its entries in order. The
/// heading stays put while a server's texts scroll.
fn challenge_form(heading: &str, challenge: &Challenge) -> (gtk4::Box, Vec<gtk4::Editable>) {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    set_margins(&vbox, 12);
    let heading = text_label(heading);
    heading.add_css_class("heading");
    vbox.append(&heading);

    let form = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    if let Asker::Server { name } = &challenge.asker {
        let note = text_label(SERVER_NOTE);
        note.add_css_class("dim-label");
        vbox.append(&note);
        vbox.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        if let Some(name) = name {
            form.append(&text_label(name));
        }
    }
    if let Some(instructions) = &challenge.instructions {
        let label = text_label(instructions);
        label.add_css_class("dim-label");
        form.append(&label);
    }

    let mut entries: Vec<gtk4::Editable> = Vec::new();
    for spec in field_specs(&challenge.prompts) {
        let entry: gtk4::Editable = if spec.echo {
            let entry = gtk4::Entry::new();
            entry.set_activates_default(true);
            entry.upcast()
        } else {
            // Masked by default; no peek icon, so a stray click cannot
            // reveal the secret.
            gtk4::PasswordEntry::builder()
                .show_peek_icon(false)
                .activates_default(true)
                .build()
                .upcast()
        };
        form.append(&text_label(&spec.label));
        form.append(&entry);
        entries.push(entry);
    }
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(MAX_FORM_HEIGHT)
        .child(&form)
        .build();
    vbox.append(&scroller);
    (vbox, entries)
}

/// Plain text, never markup, that wraps instead of widening the dialog.
fn text_label(text: &str) -> gtk4::Label {
    let label = wrapped_label(text);
    label.set_max_width_chars(60);
    label
}

/// A [`ChallengeResponder`] that runs `runner(name, heading, challenge)` on
/// the GTK main thread (the runner is injectable for tests), for the session
/// `name` whose server is `account`.
pub fn challenge_responder_with<R>(name: String, account: String, runner: R) -> ChallengeResponder
where
    R: Fn(&str, &str, &Challenge) -> Option<Vec<Zeroizing<String>>> + Send + Sync + 'static,
{
    let runner = Arc::new(runner);
    Arc::new(move |challenge: &Challenge| {
        let heading = match challenge.asker {
            Asker::Wayterm => own_heading(&name),
            Asker::Server { .. } => server_heading(&account),
        };
        let (runner, name, challenge) = (runner.clone(), name.clone(), challenge.clone());
        run_on_gtk_main_thread(move || runner(&name, &heading, &challenge)).flatten()
    })
}

/// The GTK-backed responder for a connect attempt of the session `name`,
/// which signs in to `account` (`user@host`).
pub fn challenge_responder(
    name: impl Into<String>,
    account: impl Into<String>,
) -> ChallengeResponder {
    challenge_responder_with(name.into(), account.into(), run_challenges)
}

#[cfg(test)]
pub(crate) mod tests;

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
