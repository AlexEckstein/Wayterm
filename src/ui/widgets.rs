//! Small GTK helpers shared by the dialogs, tabs and sidebars.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};

/// The window a widget lives in — the transient parent for its dialogs.
pub fn window_of(widget: &impl IsA<gtk4::Widget>) -> Option<gtk4::Window> {
    widget.root()?.downcast::<gtk4::Window>().ok()
}

/// No widget has focus, or only a container of `widget` (GTK may hand focus
/// to an ancestor when the focused widget is removed, or park it on the tab
/// bar).
pub fn focus_unclaimed(widget: &gtk4::Widget) -> bool {
    match widget.root().and_then(|root| root.focus()) {
        None => true,
        Some(focus) => focus == *widget || widget.is_ancestor(&focus),
    }
}

/// A clone of the value stored on `widget` under `key`, if any. Each key
/// must only ever be stored with one type.
pub fn data<T: Clone + 'static>(widget: &impl IsA<glib::Object>, key: &str) -> Option<T> {
    // SAFETY: every key in the crate is written by `set_data` with a single
    // type, which is the type it is read back with.
    unsafe { widget.data::<T>(key).map(|value| value.as_ref().clone()) }
}

/// Store `value` on `widget` under `key`; it is dropped with the widget.
pub fn set_data<T: 'static>(widget: &impl IsA<glib::Object>, key: &str, value: T) {
    // SAFETY: see `data`.
    unsafe { widget.set_data(key, value) }
}
/// The value under `key`, first storing `T::default()` if there is none.
/// Meant for shared handles (`Rc<Cell<_>>`, `Rc<RefCell<_>>`), where the
/// returned clone and the stored value are the same slot.
pub fn data_or_default<T: Clone + Default + 'static>(
    widget: &impl IsA<glib::Object>,
    key: &str,
) -> T {
    data(widget, key).unwrap_or_else(|| {
        let value = T::default();
        set_data(widget, key, value.clone());
        value
    })
}

pub fn set_margins(widget: &impl IsA<gtk4::Widget>, margin: i32) {
    widget.set_margin_top(margin);
    widget.set_margin_bottom(margin);
    widget.set_margin_start(margin);
    widget.set_margin_end(margin);
}

/// Leave the wheel to the scrolling page around `control`, which would
/// otherwise change its value when the page is scrolled under the pointer.
pub fn release_wheel(control: &impl IsA<gtk4::Widget>) {
    let wheel: Vec<gtk4::EventControllerScroll> = control
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|controller| controller.downcast().ok())
        .collect();
    for controller in &wheel {
        control.remove_controller(controller);
    }
}

/// A label centered in all the space it is given.
pub fn centered_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(text));
    label.set_vexpand(true);
    label.set_hexpand(true);
    label.set_valign(gtk4::Align::Center);
    label.set_halign(gtk4::Align::Center);
    label.set_justify(gtk4::Justification::Center);
    label
}

/// A left-aligned label that wraps at word or character boundaries.
pub fn wrapped_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .build()
}

/// A start-aligned, wrapping note, dimmed.
pub fn dim_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .label(text)
        .halign(gtk4::Align::Start)
        .wrap(true)
        .build();
    label.add_css_class("dim-label");
    label
}

/// An empty start-aligned, wrapping label styled as an error, for inline
/// validation messages.
pub fn error_label() -> gtk4::Label {
    let label = gtk4::Label::builder()
        .halign(gtk4::Align::Start)
        .wrap(true)
        .build();
    label.add_css_class("error");
    label
}

/// Focus `text`, a selectable label in a window, with nothing selected: a
/// label that gets the focus by itself selects all its text. For prompts
/// that may open while the user types: on a button, Space would answer.
pub fn focus_unselected(text: &gtk4::Label) {
    text.grab_focus();
    text.select_region(0, 0);
}

/// `buttons` in a right-aligned row, in the given order.
pub fn button_row(buttons: &[&gtk4::Button]) -> gtk4::Box {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    row.set_halign(gtk4::Align::End);
    for button in buttons {
        row.append(*button);
    }
    row
}

/// Close `window` on Escape, which plain GTK4 windows do not do.
pub fn close_on_escape(window: &(impl IsA<gtk4::Window> + IsA<gtk4::Widget>)) {
    let keys = gtk4::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| match weak.upgrade() {
        Some(window) if key == gtk4::gdk::Key::Escape => {
            window.close();
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    window.add_controller(keys);
}

/// A modal window built by the caller: buttons write their answer into
/// `result` and close the window.
pub struct Modal<T> {
    pub window: gtk4::ApplicationWindow,
    pub result: Rc<RefCell<Option<T>>>,
}

impl<T: 'static> Modal<T> {
    pub fn new(title: &str, parent: Option<&gtk4::Window>) -> Self {
        let window = gtk4::ApplicationWindow::builder()
            .title(title)
            .modal(true)
            .build();
        if let Some(parent) = parent {
            window.set_transient_for(Some(parent));
            window.set_destroy_with_parent(true);
        }
        Self {
            window,
            result: Rc::default(),
        }
    }

    /// A button that stores `answer()` and closes the window.
    pub fn button(&self, label: &str, answer: impl Fn() -> Option<T> + 'static) -> gtk4::Button {
        let button = gtk4::Button::with_label(label);
        let (window, result) = (self.window.clone(), self.result.clone());
        button.connect_clicked(move |_| {
            *result.borrow_mut() = answer();
            window.close();
        });
        button
    }

    /// Present the window and run a nested main loop until it closes, so
    /// the caller stays synchronous. `None` = closed without an answer, by
    /// itself or with its parent.
    pub fn run(self) -> Option<T> {
        let done = Rc::new(std::cell::Cell::new(false));
        let closed = done.clone();
        // A parent takes its dialogs with it, without a request to close.
        self.window.connect_unmap(move |_| closed.set(true));
        self.window.present();
        while !done.get() {
            glib::MainContext::default().iteration(true);
        }
        // The buttons' handlers own the window, which owns the buttons, and
        // the focused widget besides: cut both, or the content outlives the
        // dialog, typed secrets included.
        gtk4::prelude::GtkWindowExt::set_focus(&self.window, gtk4::Widget::NONE);
        // GTK complains about a default button that goes before the window.
        self.window.set_default_widget(gtk4::Widget::NONE);
        self.window.set_child(gtk4::Widget::NONE);
        self.result.take()
    }
}

/// `[Cancel] [OK]`, right-aligned, OK as the default widget.
pub fn ok_cancel_row<T: 'static>(
    modal: &Modal<T>,
    ok: impl Fn() -> Option<T> + 'static,
) -> gtk4::Box {
    let ok = modal.button("OK", ok);
    let cancel = modal.button("Cancel", || None);
    modal.window.set_default_widget(Some(&ok));
    button_row(&[&cancel, &ok])
}

/// Ask for one line of text. Enter confirms, Escape cancels.
pub fn prompt_text(parent: Option<&gtk4::Window>, title: &str, initial: &str) -> Option<String> {
    let modal = Modal::new(title, parent);
    modal.window.set_default_width(320);
    modal.window.set_resizable(false);

    let entry = gtk4::Entry::new();
    entry.set_text(initial);
    entry.set_activates_default(true);
    entry.set_hexpand(true);
    close_on_escape(&modal.window);

    let text = entry.clone();
    let buttons = ok_cancel_row(&modal, move || Some(text.text().to_string()));
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    set_margins(&vbox, 12);
    vbox.append(&entry);
    vbox.append(&buttons);
    modal.window.set_child(Some(&vbox));
    modal.run()
}

/// What a file chooser answered: what was picked, or `None` when the user
/// dismissed it. Any other failure, such as a missing file chooser portal,
/// is logged and comes back as the message to show.
pub(crate) fn chooser_answer<T>(answer: Result<T, glib::Error>) -> Result<Option<T>, String> {
    match answer {
        Ok(picked) => Ok(Some(picked)),
        Err(err) if err.matches(gtk4::DialogError::Dismissed) => Ok(None),
        Err(err) => {
            tracing::warn!(error = %err, "file dialog failed");
            Err(format!("The file chooser failed: {}", err.message()))
        }
    }
}

/// The local path of a file-dialog answer; `None` when cancelled.
pub fn picked_path(file: Result<gio::File, glib::Error>) -> Option<PathBuf> {
    chooser_answer(file)
        .ok()
        .flatten()
        .and_then(|file| file.path())
}

/// `[Cancel] [accept]` alert; `on_accept` runs only if the user accepts.
pub fn confirm(
    parent: Option<&gtk4::Window>,
    message: &str,
    detail: &str,
    accept: &str,
    on_accept: impl FnOnce() + 'static,
) {
    let dialog = gtk4::AlertDialog::builder()
        .message(message)
        .detail(detail)
        .modal(true)
        .build();
    dialog.set_buttons(&["Cancel", accept]);
    dialog.set_cancel_button(0);
    dialog.set_default_button(1);
    dialog.choose(parent, gio::Cancellable::NONE, move |answer| {
        if matches!(answer, Ok(1)) {
            on_accept();
        }
    });
}

/// [`confirm`] with a "Do not show me again" check box under the detail;
/// `on_accept` runs only if the user accepts, and gets whether the box was
/// ticked. Cancel, Escape or closing the window answers no.
pub fn confirm_with_opt_out(
    parent: Option<&gtk4::Window>,
    message: &str,
    detail: &str,
    accept: &str,
    on_accept: impl FnOnce(bool) + 'static,
) {
    let opt_out = gtk4::CheckButton::with_label("Do not show me again");
    let extra = opt_out.clone();
    let window = confirm_with(parent, message, detail, &extra, accept, move || {
        on_accept(opt_out.is_active());
    });
    window.set_resizable(false);
    window.present();
}

/// [`confirm`] with `extra` under the detail, as a window for the caller to
/// size and present.
pub fn confirm_with(
    parent: Option<&gtk4::Window>,
    message: &str,
    detail: &str,
    extra: &impl IsA<gtk4::Widget>,
    accept: &str,
    on_accept: impl FnOnce() + 'static,
) -> gtk4::Window {
    let window = gtk4::Window::builder()
        .title(message)
        .modal(true)
        .default_width(420)
        .build();
    if let Some(parent) = parent {
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
    }

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    set_margins(&content, 18);
    content.append(&wrapped_label(detail));
    content.append(extra);
    let cancel = gtk4::Button::with_label("Cancel");
    let accept = gtk4::Button::with_label(accept);
    content.append(&button_row(&[&cancel, &accept]));
    window.set_child(Some(&content));
    window.set_default_widget(Some(&accept));

    let for_cancel = window.clone();
    cancel.connect_clicked(move |_| for_cancel.close());
    let for_accept = window.clone();
    let on_accept = std::cell::Cell::new(Some(on_accept));
    accept.connect_clicked(move |_| {
        for_accept.close();
        if let Some(on_accept) = on_accept.take() {
            on_accept();
        }
    });
    close_on_escape(&window);
    window
}

/// Run `call` on tokio's blocking pool: the keyring needs a runtime on its
/// thread, which GLib's pool threads lack. `None` without a runtime, or when
/// `call` panicked.
pub(crate) async fn on_runtime_pool<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    runtime.spawn_blocking(call).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chooser_that_fails_says_why_and_a_dismissed_one_says_nothing() {
        assert_eq!(chooser_answer(Ok(7)), Ok(Some(7)));
        let dismissed = glib::Error::new(gtk4::DialogError::Dismissed, "Dismissed by user");
        assert_eq!(chooser_answer::<u8>(Err(dismissed)), Ok(None));
        let failed = glib::Error::new(gio::IOErrorEnum::Failed, "No such portal");
        assert_eq!(
            chooser_answer::<u8>(Err(failed)),
            Err("The file chooser failed: No such portal".to_string())
        );
    }

    #[test]
    fn picked_path_takes_local_files_and_nothing_else() {
        let file = gio::File::for_path("/tmp/key");
        assert_eq!(picked_path(Ok(file)), Some(PathBuf::from("/tmp/key")));
        let dismissed = glib::Error::new(gtk4::DialogError::Dismissed, "Dismissed by user");
        assert_eq!(picked_path(Err(dismissed)), None);
        let failed = glib::Error::new(gio::IOErrorEnum::Failed, "No such portal");
        assert_eq!(picked_path(Err(failed)), None);
    }

    #[tokio::test]
    async fn the_keyring_probe_runs_inside_the_runtime() {
        let in_runtime = || tokio::runtime::Handle::try_current().is_ok();
        assert_eq!(on_runtime_pool(in_runtime).await, Some(true));
        let panicked: Option<bool> = on_runtime_pool(|| panic!("probe failed")).await;
        assert_eq!(panicked, None);
    }
}
