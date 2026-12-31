//! The forward-rule editor both dialogs embed — the Tunnels dialog and the
//! session dialog's SSH group — so they build rows, read drafts back and
//! report bad input the same way. Remove hides a row and marks it, so the
//! others keep their place. A connected row stands for the running forward
//! it describes, which need not be at the same position (see [`bind_rows`]).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;

use super::model::{
    FORWARD_KIND_LABELS, ForwardRuleDraft, KIND_INDEX_LOCAL, NEXT_CONNECT_NOTE, NOT_RUNNING_STATUS,
    SAVED_OTHERWISE_NOTE, V2_NOTE, bind_rows, lookup_status, rules_from_drafts, status_text,
};
use super::status_source::{ForwardEvent, ForwardState, ForwardStatusSource, RuleId};
use crate::store::model::ForwardRule;
use crate::ui::widgets::{dim_label, set_margins};

/// The Tunnels dialog's side of each row: a status cell, the unsupported-kind
/// note, and
/// an Enabled toggle that drives the engine through `source` — `None`
/// offline, which leaves the engine controls insensitive.
#[derive(Clone)]
pub(crate) struct Live {
    pub(crate) source: Option<Arc<dyn ForwardStatusSource>>,
}

/// One editable rule.
pub(crate) struct RuleRow {
    pub(crate) kind: gtk4::DropDown,
    bind: gtk4::Entry,
    pub(crate) bind_port: gtk4::Entry,
    remote: gtk4::Entry,
    remote_port: gtk4::Entry,
    pub(crate) enabled: gtk4::CheckButton,
    /// The live status cell (Tunnels dialog only).
    pub(crate) status: Option<gtk4::Label>,
    removed: Rc<Cell<bool>>,
    /// The running forward the row stands for, which its toggle drives.
    bound: Rc<Cell<Option<RuleId>>>,
    /// Whether the rule is to be saved enabled: as loaded, or as last
    /// clicked. The box of a connected row may show otherwise.
    wanted: Rc<Cell<bool>>,
    /// The box's click handler, blocked while a repaint moves the box.
    toggled: glib::SignalHandlerId,
    /// The rule the row was loaded from, if it was.
    stored: Option<ForwardRule>,
}

impl RuleRow {
    /// The row as typed; `None` once removed.
    fn draft(&self) -> Option<ForwardRuleDraft> {
        if self.removed.get() {
            return None;
        }
        Some(ForwardRuleDraft {
            kind_index: self.kind.selected(),
            bind_addr: self.bind.text().into(),
            bind_port: self.bind_port.text().into(),
            remote_host: self.remote.text().into(),
            remote_port: self.remote_port.text().into(),
            enabled: self.wanted.get(),
            stored: self.stored.clone(),
        })
    }

    /// Stand for the running forward `bound`, `running` or switched off,
    /// and show its state; or say that there is none.
    fn show_rule(&self, bound: Option<RuleId>, running: Option<bool>, states: &[ForwardEvent]) {
        self.bound.set(bound);
        let shown = running.unwrap_or(self.wanted.get());
        self.enabled.block_signal(&self.toggled);
        self.enabled.set_active(shown);
        self.enabled.unblock_signal(&self.toggled);
        let differs = shown != self.wanted.get();
        self.enabled
            .set_tooltip_text(differs.then_some(SAVED_OTHERWISE_NOTE));
        if let Some(status) = &self.status {
            let (text, note) = match bound {
                Some(id) => (status_text(lookup_status(states, id), true), None),
                None => (NOT_RUNNING_STATUS.to_string(), Some(NEXT_CONNECT_NOTE)),
            };
            status.set_text(&text);
            status.set_tooltip_text(note);
        }
    }
}

/// Match `rows` to the forwards `live` is running and repaint them. Offline
/// there is nothing to match.
fn refresh(rows: &[RuleRow], live: &Live) {
    let Some(source) = &live.source else {
        return;
    };
    let drafts: Vec<_> = rows.iter().map(RuleRow::draft).collect();
    let held: Vec<_> = rows.iter().map(|row| row.bound.get()).collect();
    let states = source.snapshot();
    let running = source.rules();
    for (row, bound) in rows.iter().zip(bind_rows(&drafts, &held, &running)) {
        row.show_rule(bound, bound.map(|id| running[id].enabled), &states);
    }
}

/// The rows of one editor in a `ListBox`. Clones share them.
#[derive(Clone)]
pub(crate) struct RuleEditor {
    list: gtk4::ListBox,
    rows: Rc<RefCell<Vec<RuleRow>>>,
    live: Option<Live>,
}

impl RuleEditor {
    /// An empty editor; `live` adds the Tunnels dialog's cells to each row.
    pub(crate) fn new(live: Option<Live>) -> Self {
        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::None);
        Self {
            list,
            rows: Rc::default(),
            live,
        }
    }

    pub(crate) fn widget(&self) -> &gtk4::ListBox {
        &self.list
    }

    /// Every row ever added, in rule order, removed ones included.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> std::cell::Ref<'_, Vec<RuleRow>> {
        self.rows.borrow()
    }

    /// The rows still listed, as typed.
    pub(crate) fn drafts(&self) -> Vec<ForwardRuleDraft> {
        self.rows
            .borrow()
            .iter()
            .filter_map(RuleRow::draft)
            .collect()
    }

    /// Every listed row as a rule, or the error line: each failing row's
    /// message, prefixed by its 1-based row number.
    pub(crate) fn rules(&self) -> Result<Vec<ForwardRule>, String> {
        rules_from_drafts(&self.drafts()).map_err(|errors| {
            errors
                .iter()
                .enumerate()
                .filter_map(|(index, error)| {
                    error.as_ref().map(|e| format!("Row {}: {e}", index + 1))
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    /// Repaint the connected rows from what the engine runs now.
    pub(crate) fn refresh(&self) {
        if let Some(live) = &self.live {
            refresh(&self.rows.borrow(), live);
        }
    }

    /// Switch off every running forward that no listed row stands for: the
    /// forward of a removed or edited rule, which no toggle can reach.
    pub(crate) fn switch_off_unlisted(&self) {
        let Some(source) = self.live.as_ref().and_then(|live| live.source.as_ref()) else {
            return;
        };
        // Removed rows stand for none.
        let listed: Vec<_> = self
            .rows
            .borrow()
            .iter()
            .filter_map(|row| row.bound.get())
            .collect();
        for rule_id in (0..source.rules().len()).filter(|id| !listed.contains(id)) {
            source.set_rule_enabled(rule_id, false);
        }
    }

    /// [`Self::refresh`] for the rows' own handlers, which must not keep the
    /// rows alive.
    fn refresher(&self) -> impl Fn() + Clone + 'static {
        let rows = Rc::downgrade(&self.rows);
        let live = self.live.clone();
        move || {
            if let (Some(rows), Some(live)) = (rows.upgrade(), &live) {
                refresh(&rows.borrow(), live);
            }
        }
    }

    /// Append a row for `draft`. A live row's status cell starts from
    /// `state`; a connected one then shows the forward the row describes.
    /// Only Local converts on save: Remote and Dynamic stay selectable so
    /// their refusal is visible.
    pub(crate) fn add(&self, draft: &ForwardRuleDraft, state: Option<&ForwardState>) {
        let kind = gtk4::DropDown::builder()
            .model(&gtk4::StringList::new(&FORWARD_KIND_LABELS))
            .tooltip_text(V2_NOTE)
            .width_request(130)
            .build();
        kind.set_selected(draft.kind_index);
        let bind = entry(&draft.bind_addr, "bind addr", 120);
        let bind_port = entry(&draft.bind_port, "bind port", 70);
        let remote = entry(&draft.remote_host, "remote host", 130);
        let remote_port = entry(&draft.remote_port, "remote port", 70);
        let enabled =
            gtk4::CheckButton::with_label(if self.live.is_some() { "Enabled" } else { "On" });
        enabled.set_active(draft.enabled);

        let hbox = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        set_margins(&hbox, 4);
        hbox.append(&kind);
        hbox.append(&bind);
        hbox.append(&bind_port);
        hbox.append(&remote);
        hbox.append(&remote_port);
        hbox.append(&enabled);
        let status = match &self.live {
            Some(live) => Some(live_cells(&hbox, live, &kind, &enabled, state)),
            None => {
                enabled.set_tooltip_text(Some("Enabled rules start at connect (Local only)"));
                None
            }
        };
        let bound = Rc::new(Cell::new(None));
        let wanted = Rc::new(Cell::new(draft.enabled));
        let toggled = {
            let source = self.live.as_ref().and_then(|live| live.source.clone());
            let (bound, wanted) = (bound.clone(), wanted.clone());
            enabled.connect_toggled(move |button| {
                wanted.set(button.is_active());
                // Live application: flipping Enabled starts/stops the bound
                // forward's listener; the resulting state paints through the
                // dialog's subscription.
                if let (Some(source), Some(rule_id)) = (&source, bound.get()) {
                    source.set_rule_enabled(rule_id, button.is_active());
                }
            })
        };
        let remove = gtk4::Button::with_label("Remove");
        hbox.append(&remove);
        let list_row = gtk4::ListBoxRow::builder().child(&hbox).build();
        self.list.append(&list_row);

        let removed = Rc::new(Cell::new(false));
        {
            // Weak: the button lives inside the row.
            let (list_row, removed) = (list_row.downgrade(), removed.clone());
            let rebind = self.refresher();
            remove.connect_clicked(move |_| {
                removed.set(true);
                if let Some(list_row) = list_row.upgrade() {
                    list_row.set_visible(false);
                }
                rebind();
            });
        }
        // An edit can change which forward the row describes.
        let rebind = self.refresher();
        for field in [&bind, &bind_port, &remote, &remote_port] {
            let rebind = rebind.clone();
            field.connect_changed(move |_| rebind());
        }
        kind.connect_selected_notify(move |_| rebind());
        self.rows.borrow_mut().push(RuleRow {
            kind,
            bind,
            bind_port,
            remote,
            remote_port,
            enabled,
            status,
            removed,
            bound,
            wanted,
            toggled,
            stored: draft.stored.clone(),
        });
        self.refresh();
    }
}

/// Append the Tunnels dialog's cells to `hbox` and wire them: the status
/// cell, the unsupported-kind note, and the engine toggle's sensitivity, on
/// only for a Local rule while online — re-armed whenever the kind changes
/// (doc 04).
fn live_cells(
    hbox: &gtk4::Box,
    live: &Live,
    kind: &gtk4::DropDown,
    enabled: &gtk4::CheckButton,
    state: Option<&ForwardState>,
) -> gtk4::Label {
    let online = live.source.is_some();
    let status = gtk4::Label::new(Some(&status_text(state, online)));
    status.set_width_request(150);
    status.set_xalign(0.0);
    let v2_note = dim_label("never starts");
    v2_note.set_tooltip_text(Some(V2_NOTE));
    hbox.append(&status);
    hbox.append(&v2_note);

    let arm = {
        let enabled = enabled.clone();
        move |kind: &gtk4::DropDown| {
            let local = kind.selected() == KIND_INDEX_LOCAL;
            v2_note.set_visible(!local);
            enabled.set_sensitive(online && local);
        }
    };
    arm(kind);
    kind.set_sensitive(online);
    kind.connect_notify_local(Some("selected"), move |kind, _| arm(kind));
    status
}

fn entry(text: &str, placeholder: &str, width: i32) -> gtk4::Entry {
    gtk4::Entry::builder()
        .text(text)
        .placeholder_text(placeholder)
        .width_request(width)
        .build()
}
