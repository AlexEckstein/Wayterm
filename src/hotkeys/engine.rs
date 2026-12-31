//! [`HotkeyEngine`]: the action registry plus its SQLite persistence
//! (doc 11 §HotkeyEngine, §Persistence). Once [`HotkeyEngine::install`]
//! ([`crate::hotkeys::dispatch`], the GTK side) has bound it to the main
//! window, every mutation swaps only the triggers it changed. Display-free
//! but for [`focus_within`].
//!
//! Persistence rules: the registry starts from the compiled-in defaults;
//! only `is_default = 0` rows are loaded, onto the *current* binding and
//! through the same conflict check as an override; unknown action ids are
//! skipped, so a database written by another build still loads.

use std::fmt;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::hotkeys::defaults;
use crate::hotkeys::registry::{Action, ActionRegistry, ConflictPolicy, RebindError};
use crate::hotkeys::transfer;
use crate::hotkeys::trigger::ui_key_is_bindable;
use crate::store::db::SessionStore;

/// What [`HotkeyEngine::load_from_db`] did with the stored rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotkeyLoadReport {
    /// Action ids rebound from the database, in load order.
    pub applied: Vec<String>,
    /// Rows not applied: unknown action ids, or keys GTK could never fire.
    pub skipped: Vec<String>,
    /// Actions unbound because a loaded chord collides with theirs under
    /// today's conflict rules.
    pub displaced: Vec<String>,
}

/// Whether the focus of `widget`'s window is `widget` or inside it.
pub fn focus_within(widget: &impl IsA<gtk4::Widget>) -> bool {
    widget
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| focus == *widget.as_ref() || focus.is_ancestor(widget))
}

/// Applies one action's current state to whatever is installed.
pub(super) trait Binder: fmt::Debug {
    fn bind(&self, action: &Action);

    /// Detach whatever [`HotkeyEngine::install`] attached.
    fn uninstall(&self) {}
}

#[derive(Clone, Debug, Default)]
pub struct HotkeyEngine {
    registry: ActionRegistry,
    /// Set by [`Self::install`]; every mutation pushes through it.
    binder: Option<Rc<dyn Binder>>,
}

impl HotkeyEngine {
    /// An engine over doc 11's default table.
    pub fn new() -> Self {
        Self::with_registry(defaults::default_registry())
    }

    pub fn with_registry(registry: ActionRegistry) -> Self {
        Self {
            registry,
            binder: None,
        }
    }

    pub(super) fn install_binder(&mut self, binder: Rc<dyn Binder>) {
        if let Some(previous) = self.binder.take() {
            previous.uninstall();
        }
        for action in self.registry.actions() {
            binder.bind(action);
        }
        self.binder = Some(binder);
    }

    /// Push the current state of `ids` to the installed bindings.
    fn rebuild<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        let Some(binder) = &self.binder else { return };
        for id in ids {
            if let Some(action) = self.registry.action(id) {
                binder.bind(action);
            }
        }
    }

    pub fn registry(&self) -> &ActionRegistry {
        &self.registry
    }

    pub fn action(&self, id: &str) -> Option<&Action> {
        self.registry.action(id)
    }

    /// Rebind, refusing a chord a co-firing action already holds.
    pub fn rebind(&mut self, action_id: &str, new_key: &str) -> Result<Vec<String>, RebindError> {
        self.rebind_with(action_id, new_key, ConflictPolicy::Reject)
    }

    /// Rebind under `policy`; returns the ids an override displaced.
    pub fn rebind_with(
        &mut self,
        action_id: &str,
        new_key: &str,
        policy: ConflictPolicy,
    ) -> Result<Vec<String>, RebindError> {
        let displaced = self.registry.rebind_checked(action_id, new_key, policy)?;
        self.rebuild(std::iter::once(action_id).chain(displaced.iter().map(String::as_str)));
        Ok(displaced)
    }

    /// Reset, refusing a default chord a co-firing action now holds.
    pub fn reset_to_default(&mut self, action_id: &str) -> Result<Vec<String>, RebindError> {
        self.reset_to_default_with(action_id, ConflictPolicy::Reject)
    }

    /// Reset under `policy`; returns the ids an override displaced.
    pub fn reset_to_default_with(
        &mut self,
        action_id: &str,
        policy: ConflictPolicy,
    ) -> Result<Vec<String>, RebindError> {
        let displaced = self.registry.reset_to_default(action_id, policy)?;
        self.rebuild(std::iter::once(action_id).chain(displaced.iter().map(String::as_str)));
        Ok(displaced)
    }

    pub fn set_enabled(&mut self, action_id: &str, enabled: bool) -> Result<(), RebindError> {
        self.registry.set_enabled(action_id, enabled)?;
        self.rebuild([action_id]);
        Ok(())
    }

    /// Actions that would conflict with `action_id` taking `new_key`.
    pub fn conflicts_for(&self, action_id: &str, new_key: &str) -> Vec<&Action> {
        self.registry.conflicts_for(action_id, new_key)
    }

    /// Apply the user's `is_default = 0` rows, oldest first. A bound row
    /// goes through the override check, so a chord that collides under
    /// today's conflict rules takes the chord and unbinds the holder. A
    /// disabled row holds no chord and applies as is; an empty key is kept
    /// too: it is how an override records the action it unbound.
    pub fn load_from_db(
        &mut self,
        store: &SessionStore,
    ) -> Result<HotkeyLoadReport, rusqlite::Error> {
        let mut report = HotkeyLoadReport::default();
        for (action_id, key, enabled) in store.load_custom_hotkeys()? {
            let applied = if key.is_empty() || !enabled {
                (key.is_empty() || ui_key_is_bindable(&key))
                    && self
                        .registry
                        .apply_loaded_binding(&action_id, &key, enabled)
                        .is_ok()
            } else {
                match self
                    .registry
                    .rebind_checked(&action_id, &key, ConflictPolicy::Override)
                {
                    Ok(displaced) => {
                        report.displaced.extend(displaced);
                        true
                    }
                    Err(_) => false,
                }
            };
            if applied {
                report.applied.push(action_id);
            } else {
                report.skipped.push(action_id);
            }
        }
        self.rebuild(
            report
                .applied
                .iter()
                .chain(&report.displaced)
                .map(String::as_str),
        );
        // A displaced action may be one a later row rebound again.
        report.displaced.retain(|id| {
            self.registry
                .action(id)
                .is_some_and(|action| !action.is_bound())
        });
        report.displaced.sort();
        report.displaced.dedup();
        Ok(report)
    }

    /// Persist one row per deviating action and delete the rows of actions
    /// back at their default, in one transaction: when a write fails, the
    /// stored layout stays as it was. Returns the number of rows written.
    pub fn save_to_db(&self, store: &SessionStore) -> Result<usize, rusqlite::Error> {
        store.atomically(|| {
            let mut written = 0;
            for action in self.registry.ordered_actions() {
                if action.is_default && action.enabled {
                    store.delete_custom_hotkey(&action.id)?;
                } else {
                    store.replace_custom_hotkey(
                        &action.id,
                        &action.current_key,
                        action.context.as_str(),
                        action.enabled,
                    )?;
                    written += 1;
                }
            }
            Ok(written)
        })
    }

    /// The deviating bindings as a shareable JSON layout.
    pub fn export_json(&self) -> serde_json::Result<String> {
        transfer::export_json(&self.registry)
    }

    /// Apply a JSON layout, skipping actions this build does not know.
    pub fn import_json(
        &mut self,
        json: &str,
    ) -> Result<transfer::HotkeyImportReport, serde_json::Error> {
        let report = transfer::import_json(&mut self.registry, json)?;
        // An imported chord may displace actions the report does not name.
        let ids: Vec<String> = self.registry.actions().map(|a| a.id.clone()).collect();
        self.rebuild(ids.iter().map(String::as_str));
        Ok(report)
    }
}

#[cfg(test)]
mod tests;
