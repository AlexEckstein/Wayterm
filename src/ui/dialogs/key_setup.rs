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
use crate::transport::supervisor::ConnectionSupervisor;
use crate::ui::dialogs::session::collect_peer_sessions;
use crate::ui::main_window::SUPERVISOR_KEY;
use crate::ui::tabs::key_offer::KEY_SETUP_ACTION;
use crate::ui::widgets::{
    Modal, button_row, close_on_escape, confirm, data, set_margins, wrapped_label,
};

mod choices;
mod flow;
mod form;
mod passphrase;
mod progress;
mod report;

use choices::Choices;
pub(crate) use flow::key_in_use;
use flow::{Env, Found, Outcome, Setup, Step, refusal};
use form::{Protect, account_text};
use progress::Progress;
use report::{Adder, Page, Report, show_text};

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
    if let Some(why) = refusal(&session, &collect_peer_sessions(store)) {
        return refuse(why);
    }
    let env = data::<Arc<ConnectionSupervisor>>(parent, SUPERVISOR_KEY).and_then(Env::of_the_user);
    let Some(env) = env else {
        return refuse("There is no home directory to keep a key in.");
    };
    let (parent, store) = (parent.clone(), store.clone());
    glib::MainContext::default().spawn_local(async move {
        if let Some(path) = key_in_use(&session, env.home.as_deref()).await {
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
    adder: Cell<Adder>,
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
            adder: Cell::default(),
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

        close_on_escape(&self.window);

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
        self.adder.set(match form.by_hand {
            true => Adder::User,
            false => Adder::Wayterm,
        });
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
        self.run(steps, async move |setup| setup.start(plan).await);
    }

    /// Show `steps` while `work` takes them, then what came of it.
    fn run(
        self: &Rc<Self>,
        steps: Vec<(Step, String)>,
        work: impl AsyncFnOnce(&Setup) -> Outcome + 'static,
    ) {
        self.show_progress(steps);
        let dialog = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let outcome = work(&dialog.setup).await;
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
        self.adder.set(Adder::Wayterm);
        self.run(self.install_steps(), async |setup| {
            setup.install_again().await
        });
    }

    fn verify(self: &Rc<Self>) {
        self.run(proof_steps().into(), async |setup| setup.prove().await);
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
                    dialog.run(vec![switch], async |setup| setup.switch_unproven().await);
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
        let page = match outcome {
            // The window is gone.
            Outcome::Cancelled => return,
            Outcome::Choose(why) => return self.choose_again(why),
            Outcome::AddByHand(why) => {
                if why.is_some() {
                    self.adder.set(Adder::UserInstead);
                }
                Page::add_by_hand(self.setup.account(), why)
            }
            Outcome::Unproven { reason, hint } => Page::unproven(&path, reason, hint),
            Outcome::NotSwitched(why) => Page::not_switched(&path, why),
            Outcome::Switched => Page::switched(name, &path, self.setup.password_saved().await),
            Outcome::SwitchedUnproven => Page::switched_unproven(name, &path),
        };
        self.end_progress();
        self.choices.clear_secrets();
        let next = self.report.show(page, self.adder.get(), &line);
        self.stack.set_visible_child(&self.report.root);
        self.window.set_default_widget(Some(next));
        next.grab_focus();
        // The label selects its text when the focus passes over it.
        self.report.key.select_region(0, 0);
    }

    fn choose_again(self: &Rc<Self>, why: Option<String>) {
        self.end_progress();
        self.stack.set_visible_child(&self.choices.root);
        self.window.set_default_widget(Some(&self.choices.go_on));
        match why {
            Some(why) => self.choices.fail(&why),
            None => self.look(),
        }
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

#[cfg(test)]
mod tests;

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
