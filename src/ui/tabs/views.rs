//! The page's status views, shared by every tab type: connecting,
//! disconnected and the error view with Retry and Close Tab.

use std::rc::Rc;

use gtk4::prelude::*;

use super::terminal::{close_terminal, existing_terminal_state};
use super::{bump_gen, close_tab, publish_status, settle_redial, start_connect};
use crate::store::model::SessionConfig;
use crate::transport::types::{TransportError, TransportState};
use crate::ui::widgets::{centered_label, set_margins};

/// Make `child` the page's only child, filling it. A terminal it replaces is
/// no longer the page's: the terminal shortcuts and the macro recorder must
/// not reach a widget that is gone (doc 11 §Dispatch). A connect stores its
/// new terminal afterwards.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn set_terminal_area(page: &gtk4::Widget, child: &impl IsA<gtk4::Widget>) {
    if let Some(state) = existing_terminal_state(page) {
        state.retire_terminal();
    }
    let Some(page) = page.downcast_ref::<gtk4::Box>() else {
        return;
    };
    while let Some(old) = page.first_child() {
        page.remove(&old);
    }
    child.set_hexpand(true);
    child.set_vexpand(true);
    page.append(child);
}

/// A centered column: the layout of every status view.
fn status_column() -> gtk4::Box {
    let view = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    view.set_vexpand(true);
    view.set_hexpand(true);
    view.set_valign(gtk4::Align::Center);
    view.set_halign(gtk4::Align::Center);
    view
}

/// `text` over a Cancel button that runs `on_cancel`: a dial in progress.
/// The button lives inside the page, so `on_cancel` must hold the page
/// weakly, or a tab closed while connecting is never freed.
// used by ui::tabs::rdp
pub(crate) fn connecting_view(text: &str, on_cancel: impl Fn() + 'static) -> gtk4::Widget {
    let view = status_column();
    view.append(&centered_label(text));
    let cancel = gtk4::Button::with_label("Cancel");
    cancel.set_halign(gtk4::Align::Center);
    cancel.connect_clicked(move |_| on_cancel());
    view.append(&cancel);
    view.upcast()
}

/// A heading over a wrapped, selectable `detail`, then `buttons`, centered:
/// side by side where they fit, else below each other. Handlers on the buttons
/// must hold the page weakly (see [`connecting_view`]).
// used by ui::tabs::rdp
pub(crate) fn notice_view(heading: &str, detail: &str, buttons: &[gtk4::Button]) -> gtk4::Widget {
    let view = status_column();
    set_margins(&view, 24);
    let title = gtk4::Label::new(Some(heading));
    title.add_css_class("heading");
    let text = gtk4::Label::new(Some(detail));
    text.set_wrap(true);
    text.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    text.set_selectable(true);
    text.set_justify(gtk4::Justification::Center);
    view.append(&title);
    view.append(&text);
    view.append(&notice_buttons::NoticeButtons::new(buttons));
    view.upcast()
}

/// "Connecting to host:port…" with a Cancel that drops the attempt.
// used by ui::tabs::vnc
pub(crate) fn show_connecting_view(page: &gtk4::Widget, host: &str, port: u16) {
    let (weak, host_for_cancel) = (page.downgrade(), host.to_string());
    let view = connecting_view(&format!("Connecting to {host}:{port}…"), move || {
        if let Some(page) = weak.upgrade() {
            bump_gen(&page);
            close_terminal(&page);
            show_disconnected(&page, &host_for_cancel, port);
        }
    });
    set_terminal_area(page, &view);
}

/// The attempt ended cleanly (a cancelled prompt, Cancel): "Disconnected".
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn show_disconnected(page: &gtk4::Widget, host: &str, port: u16) {
    set_terminal_area(page, &centered_label("Disconnected"));
    publish_status(page, TransportState::Disconnected, host, port);
}

/// The attempt failed: the error view, and the error on the status bar.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn show_failure(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    message: &str,
    host: &str,
    port: u16,
) {
    show_error_view(notebook, page, session, message);
    publish_status(page, TransportState::Error(message.to_string()), host, port);
}

/// The error message with Retry and Close Tab. Callers that also publish
/// the failure to the status bar go through [`show_failure`], which calls
/// this.
pub(crate) fn show_error_view(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    message: &str,
) {
    settle_redial(
        page,
        Err(TransportError::ConnectionFailed(message.to_string())),
    );
    // An error can arrive after the terminal was built.
    close_terminal(page);

    let retry = gtk4::Button::with_label("Retry");
    retry.add_css_class("suggested-action");
    {
        let (notebook, page, session) = (notebook.clone(), page.downgrade(), session.clone());
        retry.connect_clicked(move |_| {
            if let Some(page) = page.upgrade() {
                start_connect(&notebook, &page, &session);
            }
        });
    }
    let close = gtk4::Button::with_label("Close Tab");
    {
        let (notebook, page) = (notebook.clone(), page.downgrade());
        close.connect_clicked(move |_| {
            if let Some(page) = page.upgrade() {
                close_tab(&notebook, &page);
            }
        });
    }
    let view = notice_view("Connection failed", message, &[retry, close]);
    set_terminal_area(page, &view);
}

/// A row of buttons that can be as narrow as its widest one: GTK's box never
/// gets narrower than all of them together.
mod notice_buttons {
    use gtk4::glib;
    use gtk4::prelude::*;
    use gtk4::subclass::prelude::*;

    /// Between two buttons, either way.
    const GAP: i32 = 12;

    glib::wrapper! {
        /// The buttons are its own children: one stop each for Tab, and one
        /// parent to make them all insensitive.
        pub struct NoticeButtons(ObjectSubclass<Imp>)
            @extends gtk4::Widget,
            @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
    }

    impl NoticeButtons {
        pub fn new(buttons: &[gtk4::Button]) -> Self {
            let row: Self = glib::Object::new();
            for button in buttons {
                button.set_parent(&row);
            }
            row
        }

        /// The buttons to lay out, each with its natural width, and the width
        /// they need side by side.
        fn buttons(&self) -> (Vec<(gtk4::Widget, i32)>, i32) {
            let mut buttons = Vec::new();
            let mut next = self.first_child();
            while let Some(child) = next {
                next = child.next_sibling();
                if child.should_layout() {
                    let width = child.measure(gtk4::Orientation::Horizontal, -1).1;
                    buttons.push((child, width));
                }
            }
            let total: i32 = buttons.iter().map(|(_, width)| width + GAP).sum();
            (buttons, (total - GAP).max(0))
        }
    }

    #[derive(Default)]
    pub struct Imp;

    #[glib::object_subclass]
    impl ObjectSubclass for Imp {
        const NAME: &'static str = "WaytermNoticeButtons";
        type Type = NoticeButtons;
        type ParentType = gtk4::Widget;
    }

    impl ObjectImpl for Imp {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Imp {
        fn request_mode(&self) -> gtk4::SizeRequestMode {
            gtk4::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk4::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let (buttons, side_by_side) = self.obj().buttons();
            if orientation == gtk4::Orientation::Horizontal {
                let widest = buttons
                    .iter()
                    .map(|(button, _)| button.measure(orientation, -1).0)
                    .max();
                return (widest.unwrap_or(0), side_by_side, -1, -1);
            }
            // A `for_size` of -1: no width yet.
            let one_row = for_size < 0 || for_size >= side_by_side;
            let (mut minimum, mut natural) = (0, 0);
            for (index, (button, width)) in buttons.iter().enumerate() {
                let width = if one_row {
                    *width
                } else {
                    for_size.min(*width)
                };
                let (button_minimum, button_natural, ..) = button.measure(orientation, width);
                if one_row {
                    minimum = minimum.max(button_minimum);
                    natural = natural.max(button_natural);
                } else {
                    let gap = if index == 0 { 0 } else { GAP };
                    minimum += gap + button_minimum;
                    natural += gap + button_natural;
                }
            }
            (minimum, natural, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let (buttons, side_by_side) = self.obj().buttons();
            if width >= side_by_side {
                let right_to_left = self.obj().direction() == gtk4::TextDirection::Rtl;
                let mut start = (width - side_by_side) / 2;
                for (button, natural) in buttons {
                    let x = if right_to_left {
                        width - start - natural
                    } else {
                        start
                    };
                    button.size_allocate(&gtk4::Allocation::new(x, 0, natural, height), -1);
                    start += natural + GAP;
                }
                return;
            }
            let mut y = 0;
            for (button, natural) in buttons {
                let wide = width.min(natural);
                let tall = button.measure(gtk4::Orientation::Vertical, wide).1;
                let place = gtk4::Allocation::new((width - wide) / 2, y, wide, tall);
                button.size_allocate(&place, -1);
                y += tall + GAP;
            }
        }
    }
}
