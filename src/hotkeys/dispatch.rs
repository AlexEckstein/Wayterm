//! The GTK side of the shortcuts (doc 11 §Dispatch):
//! [`HotkeyEngine::install`] binds the registry to the main window with one
//! capture-phase shortcut controller, whose shortcuts check their action's
//! context ([`ContextHost`]) at each key press.

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};

use crate::hotkeys::engine::{Binder, HotkeyEngine};
use crate::hotkeys::registry::{Action, ActionContext, ActionRegistry};
use crate::hotkeys::trigger::{parse_trigger, ui_key_to_accel};

/// The dispatcher's controller name, so it can be told from GTK's own.
pub const DISPATCHER_NAME: &str = "wayterm-shortcuts";

/// The accelerator `action` should hold right now; `None` while it is
/// disabled or unbound, which leaves its chord free.
pub fn live_accel(action: &Action) -> Option<String> {
    if action.is_bound() {
        ui_key_to_accel(&action.current_key)
    } else {
        None
    }
}

/// The order the controller tries a chord's shortcuts in: the narrower
/// context first. Conflict checks keep co-firing pairs apart, so this only
/// decides a layout that slipped past them.
pub fn precedence(context: ActionContext) -> u8 {
    match context {
        ActionContext::SessionTree | ActionContext::Sftp => 0,
        ActionContext::Terminal => 1,
        ActionContext::Global => 2,
        ActionContext::RdpTab | ActionContext::VncTab => 3,
    }
}

/// When one context's shortcuts may fire (doc 11 §Dispatch), checked at
/// each key press. The main window gives one per context it hosts; global
/// shortcuts need none, and a context without one stays unbound.
#[derive(Clone)]
pub struct ContextHost {
    context: ActionContext,
    active: Rc<dyn Fn() -> bool>,
}

impl ContextHost {
    /// Active while `active` says so.
    pub fn new(context: ActionContext, active: impl Fn() -> bool + 'static) -> Self {
        Self {
            context,
            active: Rc::new(active),
        }
    }

    /// Active while focus is inside `widget`, but not where the focus owns
    /// its keys ([`focus_owns_keys`]).
    pub fn focus_within(context: ActionContext, widget: &impl IsA<gtk4::Widget>) -> Self {
        let widget = widget.clone().upcast::<gtk4::Widget>();
        Self::new(context, move || {
            focus_within(&widget) && !focus_owns_keys(&widget)
        })
    }

    /// Whether the context is active right now.
    pub fn is_active(&self) -> bool {
        (self.active)()
    }
}

impl fmt::Debug for ContextHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextHost")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

/// Whether the focus of `widget`'s window is `widget` or inside it.
pub fn focus_within(widget: &impl IsA<gtk4::Widget>) -> bool {
    widget
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| focus == *widget.as_ref() || focus.is_ancestor(widget))
}

/// Whether the focus of `widget`'s window is somewhere that owns its
/// keys: a text field (an entry, the search popover, a text view) or a
/// popover (the session tree's menu answers `Return` itself). Context
/// shortcuts stand aside there, so they never steal typing.
pub fn focus_owns_keys(widget: &impl IsA<gtk4::Widget>) -> bool {
    let mut current = widget.root().and_then(|root| root.focus());
    while let Some(widget) = current {
        if widget.is::<gtk4::Editable>()
            || widget.is::<gtk4::TextView>()
            || widget.is::<gtk4::Popover>()
        {
            return true;
        }
        current = widget.parent();
    }
    false
}

/// Activate the window action `id` if it is registered and enabled;
/// `false` — let the key through — otherwise.
fn fire(window: &gtk4::Widget, id: &str) -> bool {
    let Some(actions) = window.dynamic_cast_ref::<gio::ActionGroup>() else {
        return false;
    };
    if !actions.has_action(id) || !actions.is_action_enabled(id) {
        return false;
    }
    actions.activate_action(id, None);
    true
}

/// The GTK side: one capture-phase controller on the window, one shortcut
/// per action of a hosted context, its trigger swapped in place on a
/// rebind.
#[derive(Debug)]
struct GtkBinder {
    window: gtk4::Widget,
    controller: gtk4::ShortcutController,
    shortcuts: HashMap<String, gtk4::Shortcut>,
}

impl GtkBinder {
    fn new(
        window: &gtk4::ApplicationWindow,
        registry: &ActionRegistry,
        hosts: Vec<ContextHost>,
    ) -> Self {
        let mut active: HashMap<ActionContext, Rc<dyn Fn() -> bool>> = hosts
            .into_iter()
            .map(|host| (host.context, host.active))
            .collect();
        active.insert(ActionContext::Global, Rc::new(|| true));

        // Local scope on the window: every key aimed anywhere inside it.
        let controller = gtk4::ShortcutController::new();
        controller.set_name(Some(DISPATCHER_NAME));
        controller.set_scope(gtk4::ShortcutScope::Local);
        controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let mut actions = registry.ordered_actions();
        actions.sort_by_key(|action| precedence(action.context));
        let mut shortcuts = HashMap::new();
        for action in actions {
            let Some(active) = active.get(&action.context).cloned() else {
                continue; // no host was given for this context
            };
            let id = action.id.clone();
            let activate = gtk4::CallbackAction::new(move |window, _| {
                if active() && fire(window, &id) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            let shortcut = gtk4::Shortcut::new(Some(gtk4::NeverTrigger::get()), Some(activate));
            controller.add_shortcut(shortcut.clone());
            shortcuts.insert(action.id.clone(), shortcut);
        }
        window.add_controller(controller.clone());
        Self {
            window: window.clone().upcast(),
            controller,
            shortcuts,
        }
    }
}

impl Binder for GtkBinder {
    fn uninstall(&self) {
        self.window.remove_controller(&self.controller);
    }

    fn bind(&self, action: &Action) {
        let Some(shortcut) = self.shortcuts.get(&action.id) else {
            return;
        };
        match live_accel(action).and(parse_trigger(&action.current_key)) {
            Some(trigger) => shortcut.set_trigger(Some(trigger)),
            None => shortcut.set_trigger(Some(gtk4::NeverTrigger::get())),
        }
    }
}

impl HotkeyEngine {
    /// Bind every action to `window` (doc 11 §Dispatch): one shortcut per
    /// action whose context is global or in `hosts`, each firing the window
    /// action `win.<id>`. Installing again replaces the previous
    /// controller. Returns the ids with no window action registered yet —
    /// their chords would pass through untouched.
    pub fn install(
        &mut self,
        window: &gtk4::ApplicationWindow,
        hosts: Vec<ContextHost>,
    ) -> Vec<String> {
        self.install_binder(Rc::new(GtkBinder::new(window, self.registry(), hosts)));
        self.registry()
            .ordered_actions()
            .into_iter()
            .filter(|action| !window.has_action(&action.id))
            .map(|action| action.id.clone())
            .collect()
    }
}
