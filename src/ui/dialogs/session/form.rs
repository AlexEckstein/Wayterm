//! The session dialog's labelled rows.

use gtk4::prelude::*;

use crate::ui::widgets::{release_wheel, set_margins};

/// Labelled rows in a two-column grid.
pub(super) struct FormGrid {
    pub(super) grid: gtk4::Grid,
    row: i32,
}

impl FormGrid {
    pub(super) fn new(margin: i32) -> Self {
        let grid = gtk4::Grid::builder()
            .row_spacing(6)
            .column_spacing(12)
            .build();
        set_margins(&grid, margin);
        Self { grid, row: 0 }
    }

    pub(super) fn add(&mut self, label: &str, widget: &impl IsA<gtk4::Widget>) {
        let label = gtk4::Label::builder()
            .label(label)
            .halign(gtk4::Align::End)
            .build();
        self.grid.attach(&label, 0, self.row, 1, 1);
        self.grid.attach(widget, 1, self.row, 1, 1);
        self.row += 1;
    }

    pub(super) fn entry(&mut self, label: &str, placeholder: &str) -> gtk4::Entry {
        let entry = gtk4::Entry::builder()
            .hexpand(true)
            .placeholder_text(placeholder)
            .activates_default(true)
            .build();
        self.add(label, &entry);
        entry
    }

    /// The dialog scrolls, so the spin leaves the wheel to it.
    pub(super) fn spin(&mut self, label: &str, min: f64, max: f64) -> gtk4::SpinButton {
        let spin = gtk4::SpinButton::with_range(min, max, 1.0);
        release_wheel(&spin);
        self.add(label, &spin);
        spin
    }

    pub(super) fn dropdown<T: ToString>(&mut self, label: &str, values: &[T]) -> gtk4::DropDown {
        let labels: Vec<String> = values.iter().map(ToString::to_string).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let dropdown = gtk4::DropDown::builder()
            .model(&gtk4::StringList::new(&labels))
            .hexpand(true)
            .build();
        self.add(label, &dropdown);
        dropdown
    }

    /// A widget spanning both columns.
    pub(super) fn span(&mut self, widget: &impl IsA<gtk4::Widget>) {
        self.grid.attach(widget, 0, self.row, 2, 1);
        self.row += 1;
    }

    /// The rows under a title, in a revealer that starts hidden.
    pub(super) fn into_group(self, title: &str) -> gtk4::Revealer {
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let title = gtk4::Label::builder()
            .label(title)
            .halign(gtk4::Align::Start)
            .margin_start(6)
            .margin_top(8)
            .build();
        content.append(&title);
        content.append(&self.grid);
        gtk4::Revealer::builder()
            .child(&content)
            .transition_type(gtk4::RevealerTransitionType::SlideDown)
            .build()
    }
}
