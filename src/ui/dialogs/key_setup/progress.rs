//! The second page: the steps, and where the setup is.

use std::cell::RefCell;

use gtk4::prelude::*;

use super::flow::Step;
use super::{page, page_label, titled};

pub(super) struct Progress {
    pub(super) root: gtk4::Box,
    list: gtk4::Box,
    rows: RefCell<Vec<StepRow>>,
    pub(super) cancel: gtk4::Button,
}

struct StepRow {
    step: Step,
    text: String,
    spinner: gtk4::Spinner,
    mark: gtk4::Label,
    label: gtk4::Label,
}

impl Progress {
    pub(super) fn new() -> Self {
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

    pub(super) fn set_steps(&self, steps: Vec<(Step, String)>) {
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
    pub(super) fn show(&self, step: Step) {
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
