//! The app follows the desktop's light or dark theme (doc 02 §Color
//! schemes, doc 13 §Window theme): the window chrome and every live terminal.
//!
//! Terminals get their scheme ([`color_scheme::resolve`]) as they are
//! created ([`apply_to`]); a change of a global scheme row
//! ([`install_schemes`], from the settings page) or of the desktop theme
//! re-resolves every terminal in the tracked notebooks ([`track`]).
//!
//! Font, opacity and scrollback go the same way ([`apply_to`],
//! [`install_terminal_defaults`]), without following the desktop theme. So
//! do each backend's options, through its own install (doc 02 §View
//! options).
//!
//! What is pushed to terminals lives here. `theme` follows the desktop's
//! preference and draws the window chrome with it, and `user_css` reloads
//! the user's `gtk-4.0/gtk.css` when it changes. Main thread only.

use std::cell::RefCell;

use gtk4::glib;
use gtk4::prelude::*;

use crate::store::model::SessionConfig;
use crate::terminal::color_scheme::{
    self, Brightness, DEFAULT_COLOR_SCHEME_SETTING, GHOSTTY_COLOR_SCHEME_SETTING, SchemeChoice,
    VTE_COLOR_SCHEME_SETTING, backend_row,
};
use crate::terminal::{TerminalBackend, TerminalDefaults};
use crate::ui::tabs::SessionTab;

mod theme;
mod user_css;

pub use theme::system_brightness;
#[cfg(test)]
pub(in crate::ui) use theme::{chrome_preference, set_desktop_preference};

#[derive(Default)]
struct Appearance {
    /// The installed `default_color_scheme` row.
    default_scheme: Option<String>,
    /// The installed rows of each backend's own scheme.
    vte_scheme: Option<String>,
    ghostty_scheme: Option<String>,
    /// The installed font, opacity and scrollback rows.
    terminal_defaults: TerminalDefaults,
    /// The windows' tab notebooks.
    notebooks: Vec<glib::WeakRef<gtk4::Notebook>>,
}

thread_local! {
    static APPEARANCE: RefCell<Appearance> = RefCell::default();
}

impl Appearance {
    /// The global scheme row in force for the backend called `backend`.
    fn scheme_row(&self, backend: &str) -> Option<String> {
        let own = match backend {
            "vte" => self.vte_scheme.as_deref(),
            "ghostty" => self.ghostty_scheme.as_deref(),
            _ => None,
        };
        backend_row(own, self.default_scheme.as_deref()).map(str::to_string)
    }
}

/// Record the stored scheme rows and re-apply them to every open terminal.
pub fn install_schemes(default: Option<String>, vte: Option<String>, ghostty: Option<String>) {
    for (key, raw) in [
        (DEFAULT_COLOR_SCHEME_SETTING, &default),
        (VTE_COLOR_SCHEME_SETTING, &vte),
        (GHOSTTY_COLOR_SCHEME_SETTING, &ghostty),
    ] {
        if let Some(raw) = raw.as_deref().filter(|raw| unknown_scheme(raw)) {
            tracing::warn!(key = %key, value = %raw, "unknown color scheme setting; ignoring it");
        }
    }
    APPEARANCE.with(|state| {
        let mut state = state.borrow_mut();
        state.default_scheme = default;
        state.vte_scheme = vte;
        state.ghostty_scheme = ghostty;
    });
    refresh();
}

/// A stored scheme that is neither blank nor a known choice: resolution
/// passes over it.
fn unknown_scheme(raw: &str) -> bool {
    !raw.trim().is_empty() && SchemeChoice::from_setting(raw).is_none()
}

/// [`install_schemes`] with no backend's own row.
#[cfg(test)]
pub(crate) fn install_default_scheme(raw: Option<String>) {
    install_schemes(raw, None, None);
}

/// Record the stored font, opacity, scrollback and backend rows, and hand
/// what changed to the open terminals that take it.
pub fn install_terminal_defaults(defaults: TerminalDefaults) {
    let previous = APPEARANCE.with(|state| {
        std::mem::replace(&mut state.borrow_mut().terminal_defaults, defaults.clone())
    });
    if previous.vte != defaults.vte {
        crate::terminal::vte::install_options(&defaults.vte);
    }
    #[cfg(feature = "backend-ghostty")]
    if previous.ghostty != defaults.ghostty {
        crate::terminal::ghostty::install_options(&defaults.ghostty);
    }
    if !previous.same_shared_rows(&defaults) {
        for_each_terminal(apply_settings);
    }
    // After the options: a scheme takes its colors from them.
    if previous.vte.colors != defaults.vte.colors
        || previous.ghostty.colors != defaults.ghostty.colors
    {
        refresh();
    }
}

/// Give `backend` the scheme, font, opacity and scrollback `session`
/// resolves to.
pub fn apply_to(backend: &dyn TerminalBackend, session: &SessionConfig) {
    if let Some(raw) = session
        .color_scheme
        .as_deref()
        .filter(|raw| unknown_scheme(raw))
    {
        tracing::warn!(
            session = session.id,
            value = %raw,
            "unknown color scheme on the session; using the settings' scheme"
        );
    }
    apply_with(backend, session, system_brightness());
    apply_settings(backend, session);
}

fn apply_with(backend: &dyn TerminalBackend, session: &SessionConfig, system: Brightness) {
    let global = APPEARANCE.with(|state| state.borrow().scheme_row(backend.name()));
    let session_override = session.color_scheme.as_deref();
    let scheme = color_scheme::resolve(session_override, global.as_deref(), system);
    tracing::debug!(
        backend = %backend.name(),
        session = session.id,
        scheme = %scheme.name,
        system = ?system,
        "color scheme applied"
    );
    backend.set_color_scheme(scheme.name);
}

fn apply_settings(backend: &dyn TerminalBackend, session: &SessionConfig) {
    let defaults = APPEARANCE.with(|state| state.borrow().terminal_defaults.clone());
    backend.set_font(&defaults.font(session.font_family.as_deref(), session.font_size));
    backend.set_opacity(defaults.opacity(session.opacity));
    backend.set_scrollback_limit(defaults.scrollback_lines);
}

/// Re-apply on theme changes to the terminals in `notebook`, starting the
/// theme watches on first use.
pub fn track(notebook: &gtk4::Notebook) {
    APPEARANCE.with(|state| {
        let mut state = state.borrow_mut();
        state.notebooks.retain(|weak| weak.upgrade().is_some());
        state.notebooks.push(notebook.downgrade());
    });
    theme::watch();
}

/// Re-resolve and push the scheme to every terminal in the tracked
/// notebooks.
pub fn refresh() {
    let system = system_brightness();
    tracing::debug!(system = ?system, "re-applying color schemes to open terminals");
    for_each_terminal(|terminal, session| apply_with(terminal, session, system));
}

/// Every terminal in the tracked notebooks, with its session.
fn for_each_terminal(apply: impl Fn(&dyn TerminalBackend, &SessionConfig)) {
    let notebooks: Vec<gtk4::Notebook> = APPEARANCE.with(|state| {
        state
            .borrow()
            .notebooks
            .iter()
            .filter_map(glib::WeakRef::upgrade)
            .collect()
    });
    for notebook in notebooks {
        for page_num in 0..notebook.n_pages() {
            let Some(page) = notebook.nth_page(Some(page_num)) else {
                continue;
            };
            if let Some((terminal, session)) = SessionTab::terminal_and_session(&page) {
                apply(&*terminal, &session);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::FakeBackend;
    use crate::terminal::fake::Interaction;

    fn pushed(backend: &FakeBackend) -> Vec<String> {
        backend
            .interactions()
            .into_iter()
            .filter_map(|call| match call {
                Interaction::SetColorScheme(name) => Some(name),
                _ => None,
            })
            .collect()
    }

    /// Global rows reach a new terminal, under a session's overrides.
    #[test]
    fn apply_pushes_the_resolved_font_opacity_and_scrollback() {
        install_terminal_defaults(TerminalDefaults {
            font_family: "Hack".into(),
            font_size: 10.0,
            opacity: 0.8,
            scrollback_lines: 500,
            ..Default::default()
        });
        let settings = |session: &SessionConfig| {
            let backend = FakeBackend::new();
            apply_to(&backend, session);
            backend
                .interactions()
                .into_iter()
                .filter(|call| !matches!(call, Interaction::SetColorScheme(_)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            settings(&SessionConfig::default()),
            [
                Interaction::SetFont("Hack 10".into()),
                Interaction::SetOpacity(0.8),
                Interaction::SetScrollbackLimit(500),
            ]
        );
        let session = SessionConfig {
            font_family: Some("Fira Code".into()),
            font_size: Some(14.0),
            opacity: Some(1.0),
            ..Default::default()
        };
        assert_eq!(
            settings(&session),
            [
                Interaction::SetFont("Fira Code 14".into()),
                Interaction::SetOpacity(1.0),
                Interaction::SetScrollbackLimit(500),
            ]
        );
        install_terminal_defaults(TerminalDefaults::default());
    }

    /// The installed global row, the session override and the system theme
    /// decide the palette name the backend gets.
    #[test]
    fn apply_pushes_the_resolved_palette_name() {
        let backend = FakeBackend::new();
        let session = |scheme: Option<&str>| SessionConfig {
            color_scheme: scheme.map(str::to_string),
            ..Default::default()
        };
        install_default_scheme(Some("System".into()));
        apply_with(&backend, &session(None), Brightness::Light);
        apply_with(&backend, &session(None), Brightness::Dark);
        apply_with(&backend, &session(Some("Light")), Brightness::Dark);
        install_default_scheme(Some("Light".into()));
        apply_with(&backend, &session(None), Brightness::Dark);
        install_default_scheme(None);
        apply_with(&backend, &session(Some("")), Brightness::Light);
        assert_eq!(
            pushed(&backend),
            ["Light", "Dark", "Light", "Light", "Light"]
        );
    }

    fn lines_with<'a>(output: &'a str, message: &str) -> Vec<&'a str> {
        output
            .lines()
            .filter(|line| line.contains(message))
            .collect()
    }

    /// A scheme row naming no scheme is a warning with its key; a blank or
    /// known one is not.
    #[test]
    fn an_unknown_scheme_row_is_logged_with_its_key() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        install_schemes(
            Some("System".into()),
            Some("Solarized".into()),
            Some(" ".into()),
        );
        drop(guard);
        install_schemes(None, None, None);
        let output = buffer.contents();

        let lines = lines_with(&output, "unknown color scheme setting");
        assert_eq!(lines.len(), 1, "{output}");
        assert!(lines[0].contains("WARN"), "{}", lines[0]);
        assert!(lines[0].contains("key=vte.color_scheme"), "{}", lines[0]);
        assert!(lines[0].contains("value=Solarized"), "{}", lines[0]);
    }

    /// A session override naming no scheme is a warning with the session's
    /// id when its terminal is set up, and the debug line names the scheme
    /// it got instead.
    #[test]
    fn an_unknown_session_scheme_is_logged_with_the_session() {
        let (buffer, guard) = crate::logging::tests::capture(Some("debug"));
        install_default_scheme(Some("Light".into()));
        let session = SessionConfig {
            id: 42,
            color_scheme: Some("Nord".into()),
            ..Default::default()
        };
        apply_to(&FakeBackend::new(), &session);
        apply_to(&FakeBackend::new(), &SessionConfig::default());
        drop(guard);
        install_default_scheme(None);
        let output = buffer.contents();

        let warned = lines_with(&output, "unknown color scheme on the session");
        assert_eq!(warned.len(), 1, "{output}");
        assert!(warned[0].contains("WARN"), "{}", warned[0]);
        assert!(warned[0].contains("session=42"), "{}", warned[0]);
        assert!(warned[0].contains("value=Nord"), "{}", warned[0]);
        let applied = lines_with(&output, "color scheme applied");
        assert_eq!(applied.len(), 2, "{output}");
        assert!(applied[0].contains("DEBUG"), "{}", applied[0]);
        assert!(applied[0].contains("session=42"), "{}", applied[0]);
        assert!(applied[0].contains("scheme=Light"), "{}", applied[0]);
    }

    /// Each backend resolves through its own row, then the shared one; a
    /// backend with no row of its own, as in tests, takes the shared one.
    #[test]
    fn each_backend_has_its_own_scheme_row() {
        let state = Appearance {
            default_scheme: Some("Dark".into()),
            vte_scheme: Some("Light".into()),
            ghostty_scheme: Some("Solarized".into()),
            ..Default::default()
        };
        assert_eq!(state.scheme_row("vte").as_deref(), Some("Light"));
        assert_eq!(state.scheme_row("ghostty").as_deref(), Some("Dark"));
        assert_eq!(state.scheme_row("fake").as_deref(), Some("Dark"));
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(super) mod gtk_tests {
    use std::time::Duration;

    use super::theme::gtk_preference;
    use super::user_css::UserCss;
    use super::*;
    use crate::terminal::color_scheme::classify_system_theme;

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The desktop's preference re-draws the window chrome in the theme's
    /// dark or light variant, and withdrawing it hands back to GTK.
    pub(in crate::ui) fn the_chrome_follows_the_desktop_preference() {
        let settings = gtk4::Settings::default().expect("GTK settings");
        let theme_before = settings.gtk_theme_name();
        // GTK's built-in theme has both variants on every GTK 4.
        settings.set_gtk_theme_name(Some("Default"));
        let window = gtk4::Window::new();
        window.present();
        // A fresh label per check: its style is computed from the current
        // theme once the window lays it out.
        let text_is_light = || {
            let label = gtk4::Label::new(Some("chrome"));
            window.set_child(Some(&label));
            let context = glib::MainContext::default();
            for _ in 0..20 {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            label.color().red() > 0.5
        };

        set_desktop_preference(Some(Brightness::Dark));
        assert!(text_is_light(), "dark variant: light text");
        set_desktop_preference(Some(Brightness::Light));
        assert!(!text_is_light(), "light variant: dark text");
        set_desktop_preference(Some(Brightness::Dark));
        assert!(text_is_light(), "and back");

        set_desktop_preference(None);
        assert_eq!(system_brightness(), {
            let preference = gtk_preference(&settings);
            classify_system_theme(preference, Some("Default"))
        });
        settings.set_gtk_theme_name(theme_before.as_deref());
        window.destroy();
    }

    /// Rewriting the imported `colors.css`, as KDE does on a light/dark
    /// switch, re-styles open widgets; dropping the watch takes the
    /// stylesheet away again.
    pub(in crate::ui) fn user_css_reloads_when_its_files_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let colors = dir.path().join("colors.css");
        std::fs::write(dir.path().join("gtk.css"), "@import 'colors.css';").unwrap();
        std::fs::write(&colors, ".wayterm-probe { color: #102030; }").unwrap();

        let window = gtk4::Window::new();
        let probe = gtk4::Label::new(Some("probe"));
        probe.add_css_class("wayterm-probe");
        window.set_child(Some(&probe));
        // Styles only re-validate on a mapped window's frame clock.
        window.present();
        let color = || {
            let color = probe.color();
            let channel = |c: f32| (c * 255.0).round() as u8;
            (
                channel(color.red()),
                channel(color.green()),
                channel(color.blue()),
            )
        };
        let initial = color();

        let user_css = UserCss::follow(dir.path()).expect("directory watch");
        assert_eq!(color(), initial, "not applied before a change");
        std::fs::write(&colors, ".wayterm-probe { color: #102030; }\n").unwrap();
        wait_for("first reload", || color() == (0x10, 0x20, 0x30));

        // An atomic replace (write, then rename over) is a change too.
        let staged = dir.path().join("colors.css.new");
        std::fs::write(&staged, ".wayterm-probe { color: #c0d0e0; }").unwrap();
        std::fs::rename(&staged, &colors).unwrap();
        wait_for("rename reload", || color() == (0xc0, 0xd0, 0xe0));

        drop(user_css);
        wait_for("provider removed", || color() == initial);
        window.destroy();
    }
}
