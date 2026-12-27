//! "Set Up Key Login…" (doc 04 §Key setup): moves an SSH session from a
//! password to a key of its own. The work and its order are `flow`; this
//! shows its states and collects the choices.
//!
//! The window owns the [`Dialog`] until it closes. The widgets' handlers
//! only point at it: one that owned it would keep typed secrets after that.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gio, glib};

use crate::store::SessionStore;
use crate::store::model::SessionConfig;
use crate::transport::supervisor::ConnectionSupervisor;
use crate::ui::main_window::SUPERVISOR_KEY;
use crate::ui::settings::credentials::on_runtime_pool;
use crate::ui::tabs::key_offer::KEY_SETUP_ACTION;
use crate::ui::widgets::{
    Modal, button_row, confirm, data, error_label, set_margins, wrapped_label,
};

mod choices;
mod flow;
mod form;
mod passphrase;

use choices::Choices;
use flow::{Env, Found, Outcome, Setup, Step, refusal};
pub(crate) use flow::{key_in_use, key_to_check};
use form::{Protect, account_text};

/// Characters a line of text may have before it wraps.
const TEXT_WIDTH: i32 = 60;
const WIDTH: i32 = 560;
/// How long work may take before the steps are shown.
const PROGRESS_AFTER: Duration = Duration::from_millis(150);

/// Add [`KEY_SETUP_ACTION`] to `window`; `switched` runs after a session
/// changed.
pub(crate) fn install_action(
    window: &gtk4::ApplicationWindow,
    store: &Rc<SessionStore>,
    switched: impl Fn() + 'static,
) {
    let action = gio::SimpleAction::new(KEY_SETUP_ACTION, Some(glib::VariantTy::INT64));
    let (parent, store) = (window.downgrade(), store.clone());
    let switched: Rc<dyn Fn()> = Rc::new(switched);
    action.connect_activate(move |_, id| {
        let id = id.and_then(|id| id.get::<i64>());
        if let (Some(parent), Some(id)) = (parent.upgrade(), id) {
            open(&parent, &store, id, switched.clone());
        }
    });
    window.add_action(&action);
}

/// Open the dialog for session `id`, or say why not.
fn open(
    parent: &gtk4::ApplicationWindow,
    store: &Rc<SessionStore>,
    id: i64,
    switched: Rc<dyn Fn()>,
) {
    let session = match store.get_session(id) {
        Ok(session) => session,
        Err(err) => return tracing::warn!(session = id, error = %err, "failed to load session"),
    };
    let refuse = |detail: &str| say_no(parent, &session.name, detail);
    if let Some(why) = refusal(&session) {
        return refuse(why);
    }
    let env = data::<Arc<ConnectionSupervisor>>(parent, SUPERVISOR_KEY).and_then(Env::of_the_user);
    let Some(env) = env else {
        return refuse("There is no home directory to keep a key in.");
    };
    let (parent, store) = (parent.clone(), store.clone());
    glib::MainContext::default().spawn_local(async move {
        if let Some(path) = usable_key(&session, &env).await {
            return say_no(
                &parent,
                &session.name,
                &format!(
                    "It signs in with the key {path} already. To make another one, first \
                     set its authentication to a password."
                ),
            );
        }
        if let Some(setup) = Setup::new(env, store, session) {
            Dialog::new(setup, Some(parent.upcast_ref()), switched).present();
        }
    });
}

/// [`key_in_use`], off the UI thread.
async fn usable_key(session: &SessionConfig, env: &Env) -> Option<String> {
    key_to_check(session)?;
    let (session, home) = (session.clone(), env.home.clone());
    on_runtime_pool(move || key_in_use(&session, home.as_deref())).await?
}

fn say_no(parent: &gtk4::ApplicationWindow, name: &str, detail: &str) {
    gtk4::AlertDialog::builder()
        .message(format!("No key setup for “{name}”"))
        .detail(detail)
        .modal(true)
        .build()
        .show(Some(parent));
}

fn page_label(text: &str) -> gtk4::Label {
    let label = wrapped_label(text);
    label.set_max_width_chars(TEXT_WIDTH);
    label
}

/// `content` over `buttons`, which stay in sight when the window is lower
/// than the content.
fn page(content: &gtk4::Box, buttons: &[&gtk4::Button]) -> gtk4::Box {
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .vexpand(true)
        .child(content)
        .build();
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
    page.append(&scroller);
    page.append(&button_row(buttons));
    page
}

fn titled(text: &str) -> gtk4::Label {
    let label = page_label(text);
    label.add_css_class("heading");
    label
}

struct Dialog {
    setup: Setup,
    window: gtk4::ApplicationWindow,
    stack: gtk4::Stack,
    choices: Choices,
    progress: Progress,
    report: Report,
    found: RefCell<Found>,
    /// The user chose to add the key, rather than having to.
    by_hand: Cell<bool>,
    /// The page to come once the running work has lasted a moment.
    waiting: RefCell<Option<glib::SourceId>>,
    switched: Rc<dyn Fn()>,
}

impl Dialog {
    fn new(setup: Setup, parent: Option<&gtk4::Window>, switched: Rc<dyn Fn()>) -> Rc<Self> {
        let window = Modal::<()>::new("Set Up Key Login", parent).window;
        window.set_default_width(WIDTH);
        window.set_resizable(false);
        let choices = Choices::new(setup.session(), setup.account());
        let (progress, report) = (Progress::new(), Report::new());
        let stack = gtk4::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);

        set_margins(&stack, 18);
        for page in [&choices.root, &progress.root, &report.root] {
            stack.add_child(page);
        }
        window.set_child(Some(&stack));
        let dialog = Rc::new(Self {
            setup,
            window,
            stack,
            choices,
            progress,
            report,
            found: RefCell::default(),
            by_hand: Cell::new(false),
            waiting: RefCell::default(),
            switched,
        });
        dialog.connect();
        dialog
    }

    fn connect(self: &Rc<Self>) {
        let on = |button: &gtk4::Button, run: fn(&Rc<Self>)| {
            let dialog = Rc::downgrade(self);
            button.connect_clicked(move |_| with(&dialog, run));
        };
        let close = |dialog: &Rc<Self>| dialog.window.close();
        on(&self.choices.cancel, close);
        on(&self.choices.go_on, Self::go_on);
        on(&self.progress.cancel, close);
        on(&self.report.close, Self::close_report);
        on(&self.report.retry, Self::retry);
        on(&self.report.verify, Self::verify);
        on(&self.report.trust, Self::ask_trust);
        on(&self.report.copy, Self::copy);
        let dialog = Rc::downgrade(self);
        self.choices.connect_changed(move || {
            with(&dialog, |dialog| {
                dialog.keep_height();
                dialog.choices.sync(&dialog.found.borrow());
            });
        });

        // Plain GTK4 windows do not close on Escape.
        let escape = gtk4::EventControllerKey::new();
        let window = self.window.downgrade();
        escape.connect_key_pressed(move |_, key, _, _| match window.upgrade() {
            Some(window) if key == gtk4::gdk::Key::Escape => {
                window.close();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        self.window.add_controller(escape);

        // A check button would take Enter for itself.
        let enter = gtk4::EventControllerKey::new();
        enter.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let dialog = Rc::downgrade(self);
        enter.connect_key_pressed(move |_, key, _, _| {
            use gtk4::gdk::Key;
            let mut taken = glib::Propagation::Proceed;
            with(&dialog, |dialog| {
                let focus = gtk4::prelude::GtkWindowExt::focus(&dialog.window);
                let on_choice = focus.is_some_and(|focus| focus.is::<gtk4::CheckButton>());
                if on_choice && matches!(key, Key::Return | Key::KP_Enter | Key::ISO_Enter) {
                    dialog.go_on();
                    taken = glib::Propagation::Stop;
                }
            });
            taken
        });
        self.choices.root.add_controller(enter);

        // The main window takes this one with it, without a request to close.
        let owner = RefCell::new(Some(self.clone()));
        self.window.connect_unmap(move |_| closed(&owner));

        let mut step = self.setup.step();
        let dialog = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while step.changed().await.is_ok() {
                let step = *step.borrow_and_update();
                with(&dialog, |dialog| dialog.progress.show(step));
            }
        });
    }

    fn present(self: &Rc<Self>) {
        self.window.set_default_widget(Some(&self.choices.go_on));
        self.window.present();
        self.look();
    }

    /// Fill the first page.
    fn look(self: &Rc<Self>) {
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let found = dialog.setup.look().await;
            drawn(&dialog.window).await;
            dialog.found.replace(found);
            dialog.keep_height();
            dialog.choices.fill(&dialog.found.borrow());
        });
    }

    fn go_on(self: &Rc<Self>) {
        let (form, found) = (self.choices.form(), self.found.borrow().clone());
        if !form.check(&found).0 {
            return;
        }
        self.by_hand.set(form.by_hand);
        self.report.asked_by_hand.set(false);
        let plan = form.plan(&found);
        let mut steps = Vec::new();
        let save = match (form.use_existing, form.protect) {
            (true, _) => "Open the key",
            (false, Protect::None) => "Save the key",
            (false, _) => "Save the passphrase and the key",
        };
        if !form.use_existing {
            let make = match self.choices.makes_rsa() {
                true => "Make the key. For RSA this can take a while.",
                false => "Make the key",
            };
            steps.push((Step::MakeKey, make.to_string()));
        }
        steps.push((Step::SaveKey, save.into()));
        if !form.by_hand {
            steps.extend(self.install_steps());
        }
        self.show_progress(steps);
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let outcome = dialog.setup.start(plan).await;
            dialog.show(outcome).await;
        });
    }

    fn install_steps(&self) -> Vec<(Step, String)> {
        let account = account_text(self.setup.account());
        let mut steps = vec![
            (Step::Connect, format!("Connect to {account}")),
            (Step::Install, "Add the key to the server".into()),
        ];
        steps.extend(proof_steps());
        steps
    }

    /// Try to add the key once more, instead of the user.
    fn retry(self: &Rc<Self>) {
        self.report.asked_by_hand.set(false);
        self.show_progress(self.install_steps());
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let outcome = dialog.setup.install_again().await;
            dialog.show(outcome).await;
        });
    }

    fn verify(self: &Rc<Self>) {
        self.show_progress(proof_steps().into());
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let outcome = dialog.setup.prove().await;
            dialog.show(outcome).await;
        });
    }

    fn ask_trust(self: &Rc<Self>) {
        let dialog = Rc::downgrade(self);
        confirm(
            Some(self.window.upcast_ref()),
            "Switch without verifying?",
            "The next connect will show whether the key works. If it does not, set the \
             session's authentication back to what it was.",
            "Switch",
            move || {
                with(&dialog, |dialog| {
                    let [_, switch] = proof_steps();
                    dialog.show_progress(vec![switch]);
                    let dialog = dialog.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let outcome = dialog.setup.switch_unproven().await;
                        dialog.show(outcome).await;
                    });
                });
            },
        );
    }

    fn copy(self: &Rc<Self>) {
        self.window.clipboard().set_text(&self.report.key.text());
        self.report.copy.set_label("Copied");
    }

    /// Keep the window at least as high as it is. One that shrinks and grows
    /// again at once can stay small on X11, with the buttons out of reach.
    fn keep_height(&self) {
        let height = self.stack.height().max(self.stack.height_request());
        self.stack.set_height_request(height);
    }

    /// Show `steps` in place of the page there is, unless they are done in a
    /// moment.
    fn show_progress(self: &Rc<Self>, steps: Vec<(Step, String)>) {
        self.keep_height();
        self.progress.set_steps(steps);
        self.set_busy(true);
        let dialog = Rc::downgrade(self);
        let show = glib::timeout_add_local_once(PROGRESS_AFTER, move || {
            with(&dialog, |dialog| {
                dialog.waiting.take();
                dialog.stack.set_visible_child(&dialog.progress.root);
                dialog.progress.cancel.grab_focus();
            });
        });
        self.waiting.replace(Some(show));
    }

    /// Whether the pages with choices take none, since one is carried out.
    fn set_busy(&self, busy: bool) {
        self.choices.root.set_sensitive(!busy);
        self.report.root.set_sensitive(!busy);
    }

    fn end_progress(&self) {
        if let Some(waiting) = self.waiting.take() {
            waiting.remove();
        }
        self.set_busy(false);
        self.keep_height();
    }

    async fn show(self: &Rc<Self>, outcome: Outcome) {
        if matches!(outcome, Outcome::Switched | Outcome::SwitchedUnproven) {
            (self.switched)();
        }
        let name = &self.setup.session().name;
        let (line, path) = self.setup.key().unwrap_or_default();
        let stays = format!("The session is unchanged. The key stays in {path}.");
        let trust = self.by_hand.get();
        let failed_to_add = matches!(outcome, Outcome::AddByHand(Some(_)));
        let page = match outcome {
            // The window is gone.
            Outcome::Cancelled => return,
            Outcome::Choose(why) => {
                self.end_progress();
                self.stack.set_visible_child(&self.choices.root);
                self.window.set_default_widget(Some(&self.choices.go_on));
                match why {
                    Some(why) => self.choices.fail(&why),
                    None => self.look(),
                }
                return;
            }
            Outcome::AddByHand(why) => {
                self.report.asked_by_hand.set(true);
                Page {
                    title: match why {
                        Some(_) => "The key setup is not finished".into(),
                        None => "Add the key to the server".into(),
                    },
                    text: self.where_it_goes(why.is_some()),
                    reason: why,
                    verify: Some("Verify"),
                    trust,
                    ..Page::default()
                }
            }
            Outcome::Unproven { reason, hint } => Page {
                title: "The key does not sign in yet".into(),
                reason: Some(reason),
                hint,
                text: stays,
                verify: Some("Verify Again"),
                trust,
                ..Page::default()
            },
            Outcome::NotSwitched(why) => Page {
                title: "The session was not switched".into(),
                reason: Some(why),
                text: format!("The key stays in {path}."),
                ..Page::default()
            },
            Outcome::Switched => {
                self.report.asked_by_hand.set(false);
                Page {
                    title: format!("“{name}” now signs in with a key"),
                    text: format!(
                        "It uses {path}. Wayterm did not change the server's settings: where \
                         passwords signed in before, they still do. Open tabs keep their \
                         connection."
                    ),
                    forget: self.setup.password_saved().await,
                    ..Page::default()
                }
            }
            // The saved password stays: it may be needed yet.
            Outcome::SwitchedUnproven => {
                self.report.asked_by_hand.set(false);
                Page {
                    title: format!("“{name}” is set to sign in with a key"),
                    text: format!(
                        "It uses {path}, which was not verified. The next connect will show \
                         whether it works. If it does not, set the session's authentication \
                         back to what it was."
                    ),
                    ..Page::default()
                }
            }
        };
        self.end_progress();
        self.choices.clear_secrets();
        self.report.show(page, &line);
        self.stack.set_visible_child(&self.report.root);
        let report = &self.report;
        let next = if failed_to_add {
            &report.retry
        } else if report.verify.is_visible() {
            &report.verify
        } else {
            &report.close
        };
        self.window.set_default_widget(Some(next));
        next.grab_focus();
        // The label selects its text when the focus passes over it.
        self.report.key.select_region(0, 0);
    }

    fn where_it_goes(&self, failed: bool) -> String {
        let account = self.setup.account();
        let add = match failed {
            true => "Try again, or add this yourself, as one line",
            false => "Add this as one line",
        };
        format!(
            "{add} to ~/.ssh/authorized_keys in the home directory of {} on {}, or paste it where \
             your provider asks for a public key. The session changes only once the key is \
             verified.",
            account.user, account.host
        )
    }

    /// Close, first removing the saved password if that was asked for.
    fn close_report(self: &Rc<Self>) {
        let report = &self.report;
        if !(report.forget.is_visible() && report.forget.is_active()) {
            return self.window.close();
        }
        self.set_busy(true);
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let removed = dialog.setup.forget_password().await;
            let report = &dialog.report;
            dialog.set_busy(false);
            match removed {
                Ok(()) => dialog.window.close(),
                Err(why) => {
                    report.forget.set_active(false);
                    show_text(&report.reason, Some(&why));
                }
            }
        });
    }
}

/// Run `call` if the dialog is still there.
fn with(dialog: &Weak<Dialog>, call: impl FnOnce(&Rc<Dialog>)) {
    if let Some(dialog) = dialog.upgrade() {
        call(&dialog);
    }
}

/// Until `window` has been on screen for a frame: one that grows before that
/// keeps its first size on X11.
async fn drawn(window: &gtk4::ApplicationWindow) {
    let (done, drawn) = tokio::sync::oneshot::channel();
    let (done, frames) = (Cell::new(Some(done)), Cell::new(0));
    window.add_tick_callback(move |_, _| {
        frames.set(frames.get() + 1);
        if frames.get() < 3 {
            return glib::ControlFlow::Continue;
        }
        if let Some(done) = done.take() {
            let _ = done.send(());
        }
        glib::ControlFlow::Break
    });
    // An error is a window that closed.
    let _ = drawn.await;
}

/// The window closes, once: end the setup and let go of what was typed.
fn closed(owner: &RefCell<Option<Rc<Dialog>>>) {
    let Some(dialog) = owner.take() else {
        return;
    };
    dialog.setup.cancel();
    if let Some(waiting) = dialog.waiting.take() {
        waiting.remove();
    }
    dialog.choices.clear_secrets();
    dialog.window.set_default_widget(gtk4::Widget::NONE);
    gtk4::prelude::GtkWindowExt::set_focus(&dialog.window, gtk4::Widget::NONE);
    dialog.window.set_child(gtk4::Widget::NONE);
}

fn proof_steps() -> [(Step, String); 2] {
    [
        (Step::Verify, "Check that the key signs in".into()),
        (Step::Switch, "Switch the session to the key".into()),
    ]
}

/// The second page: the steps, and where the setup is.
struct Progress {
    root: gtk4::Box,
    list: gtk4::Box,
    rows: RefCell<Vec<StepRow>>,
    cancel: gtk4::Button,
}

struct StepRow {
    step: Step,
    text: String,
    spinner: gtk4::Spinner,
    mark: gtk4::Label,
    label: gtk4::Label,
}

impl Progress {
    fn new() -> Self {
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
        content.append(&titled("Setting up key login"));
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        content.append(&list);
        let cancel = gtk4::Button::with_label("Cancel");
        let root = page(&content, &[&cancel]);
        Self {
            root,
            list,
            rows: RefCell::default(),
            cancel,
        }
    }

    fn set_steps(&self, steps: Vec<(Step, String)>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let rows = steps.into_iter().map(|(step, text)| {
            let row = StepRow {
                step,
                spinner: gtk4::Spinner::new(),
                mark: gtk4::Label::new(Some("✓")),
                label: page_label(&text),
                text,
            };
            let state = gtk4::Stack::new();
            state.add_child(&row.spinner);
            state.add_child(&row.mark);
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            line.append(&state);
            line.append(&row.label);
            self.list.append(&line);
            row
        });
        let rows = rows.collect();
        self.rows.replace(rows);
        self.show(Step::Idle);
    }

    /// `step` runs, and those before it are done.
    fn show(&self, step: Step) {
        for row in &*self.rows.borrow() {
            let (done, runs) = (row.step < step, row.step == step);
            if let Some(state) = row.mark.parent().and_downcast::<gtk4::Stack>() {
                state.set_visible_child(match done {
                    true => row.mark.upcast_ref::<gtk4::Widget>(),
                    false => row.spinner.upcast_ref(),
                });
            }
            row.spinner.set_spinning(runs);
            match done || runs {
                true => row.label.remove_css_class("dim-label"),
                false => row.label.add_css_class("dim-label"),
            }
            let state = match (done, runs) {
                (true, _) => "done",
                (_, true) => "running",
                _ => "waiting",
            };
            let name = format!("{}: {state}", row.text);
            row.label
                .update_property(&[gtk4::accessible::Property::Label(&name)]);
        }
    }
}

/// What the [`Report`] page shows.
#[derive(Default)]
struct Page {
    title: String,
    reason: Option<String>,
    hint: Option<&'static str>,
    text: String,
    /// The Verify button's label.
    verify: Option<&'static str>,
    trust: bool,
    forget: bool,
}

/// The last page: the key to add by hand, what went wrong, or that it is
/// done.
struct Report {
    root: gtk4::Box,
    title: gtk4::Label,
    reason: gtk4::Label,
    hint: gtk4::Label,
    text: gtk4::Label,
    /// The user adds the key, so a failed proof shows it again.
    asked_by_hand: Cell<bool>,
    key_rows: gtk4::Box,
    key: gtk4::Label,
    copy: gtk4::Button,
    forget: gtk4::CheckButton,
    close: gtk4::Button,
    /// Only after a try, and never beside `trust`.
    retry: gtk4::Button,
    trust: gtk4::Button,
    verify: gtk4::Button,
}

impl Report {
    fn new() -> Self {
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
        let copy = gtk4::Button::with_label("Copy");
        copy.set_halign(gtk4::Align::Start);
        copy.set_tooltip_text(Some("Copy the public key"));
        let key_rows = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        key_rows.append(&key);
        key_rows.append(&copy);
        let forget = gtk4::CheckButton::with_label("Forget the saved password");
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
            asked_by_hand: Cell::new(false),
            key_rows,
            key,
            copy,
            forget,
            close,
            retry,
            trust,
            verify,
        }
    }

    fn show(&self, page: Page, public_line: &str) {
        self.title.set_text(&page.title);
        show_text(&self.reason, page.reason.as_deref());
        show_text(&self.hint, page.hint);
        show_text(&self.text, Some(&page.text));
        let verify = page.verify;
        let by_hand = self.asked_by_hand.get() && verify.is_some();
        self.key_rows.set_visible(by_hand);
        self.retry.set_visible(by_hand && !page.trust);
        self.key.set_text(public_line);
        self.copy.set_label("Copy");
        self.forget.set_visible(page.forget);
        self.trust.set_visible(page.trust && verify.is_some());
        self.verify.set_visible(verify.is_some());
        self.verify.set_label(verify.unwrap_or_default());
    }
}

/// `text` in `label`, which is hidden without one.
fn show_text(label: &gtk4::Label, text: Option<&str>) {
    label.set_text(text.unwrap_or_default());
    label.set_visible(text.is_some_and(|text| !text.is_empty()));
}

#[cfg(test)]
mod tests;

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
