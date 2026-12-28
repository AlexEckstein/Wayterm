use super::*;
use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;

fn first_selectable(widget: &gtk4::Widget) -> Option<gtk4::Label> {
    let own = widget.downcast_ref::<gtk4::Label>();
    if let Some(label) = own.filter(|label| label.is_selectable()) {
        return Some(label.clone());
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = first_selectable(&widget) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

/// The dialog `show` runs opens with its `button` focused and none of its
/// text selected, though the text can be. Closes the dialog and returns
/// what `show` made of that.
pub(in crate::ui) fn opens_on_button<T>(button: &str, show: impl FnOnce() -> T) -> T {
    let seen = Rc::new(RefCell::new(None));
    let result = seen.clone();
    // Asserting in the callback would abort instead of failing the test.
    glib::timeout_add_local(std::time::Duration::from_millis(5), move || {
        let Some(dialog) = top_level_parent().filter(|w| w.is_modal() && w.is_mapped()) else {
            return glib::ControlFlow::Continue;
        };
        let focused = gtk4::prelude::GtkWindowExt::focus(&dialog)
            .and_downcast::<gtk4::Button>()
            .and_then(|button| button.label());
        let selection = first_selectable(dialog.upcast_ref()).map(|text| text.selection_bounds());
        *result.borrow_mut() = Some((focused, selection));
        dialog.close();
        glib::ControlFlow::Break
    });
    let answer = show();
    let (focused, selection) = seen.take().expect("the dialog was shown");
    assert_eq!(selection, Some(None), "selectable text, none selected");
    assert_eq!(focused.as_deref(), Some(button));
    answer
}

pub(in crate::ui) fn the_prompts_open_on_their_default_button() {
    let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
    let facts = HostKeyFacts {
        host: "bastion.example.com".into(),
        port: 22,
        key_type: "ssh-ed25519".into(),
        fingerprint_sha256: "SHA256:AnOThErFpRiNtExAMPLE0123456789=".into(),
    };
    let changed = opens_on_button("Deny", || prompt_changed(&facts));
    assert_eq!(changed, HostKeyDecision::Reject);
    let unknown = opens_on_button("Accept", || prompt_unknown(&facts));
    assert_eq!(unknown, HostKeyDecision::Reject);
}
