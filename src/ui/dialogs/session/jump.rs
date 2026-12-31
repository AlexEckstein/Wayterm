//! The session dialog's jump host picker (doc 04 §Jump hosts).

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;

use super::form::FormGrid;
use super::model::{jump_error, jump_picker_model};
use crate::store::model::SessionConfig;
use crate::ui::widgets::error_label;

/// The dropdown, the id each of its entries stores (`None` = direct), and the
/// line that says why a choice is refused.
#[derive(Clone)]
pub(super) struct JumpField {
    pub(super) dropdown: gtk4::DropDown,
    pub(super) ids: Vec<Option<i64>>,
    pub(super) message: gtk4::Label,
}

impl JumpField {
    /// Add the picker to `form`, for the edited session `self_id` and its
    /// stored jump host.
    pub(super) fn add_to(
        form: &mut FormGrid,
        peers: &[SessionConfig],
        self_id: i64,
        current_jump: Option<i64>,
    ) -> Self {
        // Jump host (doc 04): one ProxyJump hop through another SSH
        // session. Depth>1 choices stay listed but are refused with an
        // inline message; a stale stored id shows the missing entry.
        let (jump_labels, jump_ids, jump_selected) =
            jump_picker_model(peers, self_id, current_jump);
        let jump = form.dropdown("Jump host:", &jump_labels);
        jump.set_selected(jump_selected);
        jump.set_tooltip_text(Some(
            "The SSH session to connect through (one ProxyJump hop). Depth > 1 is refused.",
        ));
        let jump_message = error_label();
        if let Some(message) = jump_error(peers, self_id, current_jump) {
            jump_message.set_text(&message);
        } else {
            jump_message.set_visible(false);
        }
        form.span(&jump_message);
        let last_good = Rc::new(Cell::new(jump_selected));
        let choosing = Rc::new(Cell::new(false));
        {
            let (ids, message, last_good, choosing) = (
                jump_ids.clone(),
                jump_message.clone(),
                last_good.clone(),
                choosing.clone(),
            );
            let peers = peers.to_vec();
            jump.connect_notify_local(Some("selected"), move |dropdown, _| {
                if choosing.get() {
                    return;
                }
                let desired = ids.get(dropdown.selected() as usize).copied().flatten();
                match jump_error(&peers, self_id, desired) {
                    None => {
                        message.set_visible(false);
                        message.set_text("");
                        last_good.set(dropdown.selected());
                    }
                    Some(reason) => {
                        message.set_text(&reason);
                        message.set_visible(true);
                        choosing.set(true);
                        dropdown.set_selected(last_good.get());
                        choosing.set(false);
                    }
                }
            });
        }

        Self {
            dropdown: jump,
            ids: jump_ids,
            message: jump_message,
        }
    }

    /// The id the selected entry stores.
    pub(super) fn selected_id(&self) -> Option<i64> {
        self.ids
            .get(self.dropdown.selected() as usize)
            .copied()
            .flatten()
    }
}
