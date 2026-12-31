//! The user's `gtk-4.0/gtk.css`, reloaded when it changes (doc 13 §Window
//! theme): KDE recolors GTK apps by rewriting the `colors.css` it imports,
//! which GTK reads only at startup. Main thread only.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

/// How long the user stylesheet's directory must be quiet before a
/// reload: a theme switch rewrites several files.
const USER_CSS_SETTLE: Duration = Duration::from_millis(200);

/// A user `gtk.css` and what it imports from its directory, reloaded when
/// a `.css` file there changes. GTK loads that file once at startup; this
/// provider, added after GTK's at the same user priority, overrides the
/// stale copy. It is added on the first change only, so an unchanged file
/// is not applied twice, and removed on drop.
pub(in crate::ui) struct UserCss {
    /// Owned here; the monitor holds it weakly.
    _stylesheet: Rc<Stylesheet>,
    _monitor: gio::FileMonitor,
}

struct Stylesheet {
    path: PathBuf,
    provider: gtk4::CssProvider,
    display: gdk::Display,
    installed: Cell<bool>,
    pending: Cell<bool>,
}

impl UserCss {
    /// Follow `dir/gtk.css`; `None` without a display or a directory watch.
    pub(in crate::ui) fn follow(dir: &Path) -> Option<Self> {
        let display = gdk::Display::default()?;
        let monitor = gio::File::for_path(dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            .map_err(|err| {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "not watching the directory for theme changes"
                );
            })
            .ok()?;
        let stylesheet = Rc::new(Stylesheet {
            path: dir.join("gtk.css"),
            provider: gtk4::CssProvider::new(),
            display,
            installed: Cell::new(false),
            pending: Cell::new(false),
        });
        let weak = Rc::downgrade(&stylesheet);
        monitor.connect_changed(move |_, file, other, _| {
            let is_css = |file: &gio::File| {
                file.path()
                    .is_some_and(|path| path.extension().is_some_and(|ext| ext == "css"))
            };
            if !is_css(file) && !other.is_some_and(is_css) {
                return;
            }
            if let Some(stylesheet) = weak.upgrade() {
                stylesheet.schedule();
            }
        });
        Some(Self {
            _stylesheet: stylesheet,
            _monitor: monitor,
        })
    }
}

impl Stylesheet {
    fn schedule(self: &Rc<Self>) {
        if self.pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(USER_CSS_SETTLE, move || {
            if let Some(stylesheet) = weak.upgrade() {
                stylesheet.pending.set(false);
                stylesheet.load();
            }
        });
    }

    fn load(&self) {
        tracing::debug!(path = %self.path.display(), "reloading the user stylesheet");
        if self.path.exists() {
            self.provider.load_from_path(&self.path);
        } else {
            self.provider.load_from_string("");
        }
        if !self.installed.replace(true) {
            gtk4::style_context_add_provider_for_display(
                &self.display,
                &self.provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER,
            );
        }
    }
}

impl Drop for Stylesheet {
    fn drop(&mut self) {
        if self.installed.get() {
            gtk4::style_context_remove_provider_for_display(&self.display, &self.provider);
        }
    }
}
