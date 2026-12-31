//! The desktop's light or dark theme (doc 02 §Color schemes, doc 13
//! §Window theme): the window chrome follows it, and so does the `System`
//! scheme of the terminals.
//!
//! The desktop theme is xdg-desktop-portal's `color-scheme`
//! ([`color_scheme::portal_color_scheme`]), read at start and followed
//! through `SettingChanged`. Without a portal answer it falls back to
//! GTK's own settings (`gtk_preference`), weighed with `gtk-theme-name`
//! ([`classify_system_theme`]). Those don't track a live switch on KDE:
//! the theme name stays `Breeze`, and the dark flag comes from
//! `settings.ini`, which GTK reads once.
//!
//! The chrome: the portal's preference picks GTK's theme variant
//! (`apply_chrome`). [`watch`] also follows the user's stylesheet
//! ([`UserCss`]). Main thread only.

use std::cell::RefCell;

use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::refresh;
use super::user_css::UserCss;
use crate::terminal::color_scheme::{self, Brightness, UNKNOWN_THEME, classify_system_theme};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";
const PORTAL_TIMEOUT_MS: i32 = 2_000;

/// GTK 4.20+'s setting, and its `GtkInterfaceColorScheme` values; read and
/// written by name, since the build targets older GTK too.
const INTERFACE_COLOR_SCHEME: &str = "gtk-interface-color-scheme";
const INTERFACE_DARK: i32 = 2;
const INTERFACE_LIGHT: i32 = 3;
const PREFER_DARK: &str = "gtk-application-prefer-dark-theme";

/// What following the desktop's light or dark theme holds.
#[derive(Default)]
struct Theme {
    /// The portal's light/dark preference, when it states one.
    desktop: Option<Brightness>,
    /// The theme watches are connected (once per process).
    watching: bool,
    /// The portal's `SettingChanged` subscription.
    portal_watch: Option<gio::SignalSubscription>,
    /// The user stylesheet, reloaded on change.
    user_css: Option<UserCss>,
}

thread_local! {
    static THEME: RefCell<Theme> = RefCell::default();
}

/// The desktop theme's brightness ([`classify_system_theme`]): the
/// portal's preference, else GTK's (`gtk_preference`), with the GTK
/// theme name. Before GTK is up, the portal's preference or
/// [`UNKNOWN_THEME`].
pub fn system_brightness() -> Brightness {
    let desktop = THEME.with(|state| state.borrow().desktop);
    let settings = gtk4::is_initialized_main_thread()
        .then(gtk4::Settings::default)
        .flatten();
    let Some(settings) = settings else {
        return desktop.unwrap_or(UNKNOWN_THEME);
    };
    classify_system_theme(
        desktop.or_else(|| gtk_preference(&settings)),
        settings.gtk_theme_name().as_deref(),
    )
}

/// The preference GTK's own settings state: `gtk-interface-color-scheme`
/// (GTK 4.20+, kept current from the desktop) when it says dark or light,
/// else a set `gtk-application-prefer-dark-theme`.
pub(super) fn gtk_preference(settings: &gtk4::Settings) -> Option<Brightness> {
    match interface_color_scheme(settings) {
        Some(INTERFACE_DARK) => Some(Brightness::Dark),
        Some(INTERFACE_LIGHT) => Some(Brightness::Light),
        _ => settings
            .is_gtk_application_prefer_dark_theme()
            .then_some(Brightness::Dark),
    }
}

/// `gtk-interface-color-scheme` as its number; `None` before GTK 4.20.
fn interface_color_scheme(settings: &gtk4::Settings) -> Option<i32> {
    settings.find_property(INTERFACE_COLOR_SCHEME)?;
    settings
        .property_value(INTERFACE_COLOR_SCHEME)
        .transform::<i32>()
        .ok()?
        .get()
        .ok()
}

/// The light/dark preference the chrome is drawn with, as GTK's settings
/// hold it.
#[cfg(test)]
pub(in crate::ui) fn chrome_preference() -> Option<Brightness> {
    gtk_preference(&gtk4::Settings::default()?)
}

/// Start the theme watches, once per process.
pub(super) fn watch() {
    let start_watching =
        THEME.with(|state| !std::mem::replace(&mut state.borrow_mut().watching, true));
    if start_watching {
        if let Some(settings) = gtk4::Settings::default() {
            settings.connect_gtk_application_prefer_dark_theme_notify(|_| refresh());
            settings.connect_gtk_theme_name_notify(|_| refresh());
            if settings.find_property(INTERFACE_COLOR_SCHEME).is_some() {
                settings.connect_notify_local(Some(INTERFACE_COLOR_SCHEME), |_, _| refresh());
            }
        }
        // Unit tests drive the preference and the stylesheet directly: the
        // real desktop must not race their assertions.
        if !cfg!(test) {
            watch_portal();
            let user_css = UserCss::follow(&glib::user_config_dir().join("gtk-4.0"));
            THEME.with(|state| state.borrow_mut().user_css = user_css);
        }
    }
}

/// Record the desktop's preference (`None`: no portal, or no preference),
/// move the chrome's theme variant to it, and re-color open terminals.
pub(in crate::ui) fn set_desktop_preference(preference: Option<Brightness>) {
    let previous =
        THEME.with(|state| std::mem::replace(&mut state.borrow_mut().desktop, preference));
    if preference != previous {
        let stated = match preference {
            Some(Brightness::Dark) => "dark",
            Some(Brightness::Light) => "light",
            None => "none",
        };
        tracing::info!(preference = %stated, "desktop light/dark preference changed");
        if gtk4::is_initialized_main_thread()
            && let Some(settings) = gtk4::Settings::default()
        {
            apply_chrome(&settings, preference);
        }
    }
    refresh();
}

/// Point the chrome's theme variant at `preference`; `None` hands it back
/// to GTK's own settings. GTK 4.20+ picks the variant from
/// `gtk-interface-color-scheme` but reloads the theme only when the theme
/// name or `gtk-application-prefer-dark-theme` notifies (and warns when the
/// latter is set), so resetting the latter reloads it. Older GTK picks the
/// variant from `gtk-application-prefer-dark-theme` alone.
fn apply_chrome(settings: &gtk4::Settings, preference: Option<Brightness>) {
    let scheme = settings.find_property(INTERFACE_COLOR_SCHEME);
    match (preference, scheme) {
        (Some(preference), Some(scheme)) => {
            let number = match preference {
                Brightness::Dark => INTERFACE_DARK,
                Brightness::Light => INTERFACE_LIGHT,
            };
            let value = glib::EnumClass::with_type(scheme.value_type())
                .and_then(|class| class.to_value(number));
            match value {
                Some(value) => settings.set_property_from_value(INTERFACE_COLOR_SCHEME, &value),
                None => tracing::warn!(
                    "cannot set {INTERFACE_COLOR_SCHEME}; the window keeps its theme variant"
                ),
            }
            settings.reset_property(PREFER_DARK);
        }
        (Some(preference), None) => {
            settings.set_gtk_application_prefer_dark_theme(preference == Brightness::Dark);
        }
        (None, scheme) => {
            if scheme.is_some() {
                settings.reset_property(INTERFACE_COLOR_SCHEME);
            }
            settings.reset_property(PREFER_DARK);
        }
    }
}

/// Read the portal's `color-scheme`, then follow its `SettingChanged`.
fn watch_portal() {
    glib::spawn_future_local(async {
        let bus = match gio::bus_get_future(gio::BusType::Session).await {
            Ok(bus) => bus,
            Err(err) => {
                tracing::info!(error = %err, "no session bus; following the GTK theme settings");
                return;
            }
        };
        let subscription = bus.subscribe_to_signal(
            Some(PORTAL),
            Some(PORTAL_SETTINGS),
            Some("SettingChanged"),
            Some(PORTAL_PATH),
            Some(APPEARANCE_NAMESPACE),
            gio::DBusSignalFlags::NONE,
            |signal| {
                if let Some(preference) = changed_preference(signal.parameters) {
                    set_desktop_preference(preference);
                }
            },
        );
        THEME.with(|state| state.borrow_mut().portal_watch = Some(subscription));

        // Both methods answer one variant; any other reply is an error.
        let reply_type = <(glib::Variant,)>::static_variant_type();
        let read = |method| {
            bus.call_future(
                Some(PORTAL),
                PORTAL_PATH,
                PORTAL_SETTINGS,
                method,
                Some(&(APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY).to_variant()),
                Some(&reply_type),
                gio::DBusCallFlags::NONE,
                PORTAL_TIMEOUT_MS,
            )
        };
        // `ReadOne` is portal version 2; older portals only have `Read`.
        let reply = match read("ReadOne").await {
            Ok(reply) => Ok(reply),
            Err(_) => read("Read").await,
        };
        match reply {
            Ok(reply) => set_desktop_preference(reply_preference(&reply)),
            Err(err) => tracing::info!(
                error = %err,
                "desktop portal unavailable; following the GTK theme settings"
            ),
        }
    });
}

/// A `SettingChanged(namespace, key, value)` for `color-scheme`: the new
/// preference. Other keys are `None`.
fn changed_preference(parameters: &glib::Variant) -> Option<Option<Brightness>> {
    let (namespace, key, value) = parameters.get::<(String, String, glib::Variant)>()?;
    (namespace == APPEARANCE_NAMESPACE && key == COLOR_SCHEME_KEY)
        .then(|| portal_preference(&value))
}

/// The preference in a reply to `ReadOne` or `Read`.
fn reply_preference(reply: &glib::Variant) -> Option<Brightness> {
    let (value,) = reply.get::<(glib::Variant,)>()?;
    portal_preference(&value)
}

/// The portal's `color-scheme` out of however many variants carry it
/// (`ReadOne` answers `v`, the older `Read` a `v` inside a `v`).
fn portal_preference(value: &glib::Variant) -> Option<Brightness> {
    let mut value = value.clone();
    while value.type_() == glib::VariantTy::VARIANT {
        value = value.as_variant()?;
    }
    color_scheme::portal_color_scheme(value.get()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without GTK, the theme is the defined default (no panic).
    #[test]
    fn system_brightness_before_gtk_is_the_default() {
        if !gtk4::is_initialized() {
            assert_eq!(system_brightness(), UNKNOWN_THEME);
        }
    }

    /// The desktop's preference decides the system theme until it is
    /// withdrawn.
    #[test]
    fn the_desktop_preference_wins_until_withdrawn() {
        if gtk4::is_initialized() {
            return;
        }
        set_desktop_preference(Some(Brightness::Light));
        assert_eq!(system_brightness(), Brightness::Light);
        set_desktop_preference(Some(Brightness::Dark));
        assert_eq!(system_brightness(), Brightness::Dark);
        set_desktop_preference(None);
        assert_eq!(system_brightness(), UNKNOWN_THEME);
    }

    fn lines_with<'a>(output: &'a str, message: &str) -> Vec<&'a str> {
        output
            .lines()
            .filter(|line| line.contains(message))
            .collect()
    }

    /// A change of the desktop's preference is one info line; restating
    /// it is none.
    #[test]
    fn a_desktop_preference_change_is_logged_once() {
        if gtk4::is_initialized() {
            return;
        }
        let (buffer, guard) = crate::logging::tests::capture(None);
        set_desktop_preference(Some(Brightness::Dark));
        set_desktop_preference(Some(Brightness::Dark));
        set_desktop_preference(None);
        drop(guard);
        let output = buffer.contents();

        let lines = lines_with(&output, "desktop light/dark preference changed");
        assert_eq!(lines.len(), 2, "{output}");
        assert!(lines[0].contains("INFO"), "{}", lines[0]);
        assert!(lines[0].contains("preference=dark"), "{}", lines[0]);
        assert!(lines[1].contains("preference=none"), "{}", lines[1]);
    }

    /// `ReadOne`'s `v`, `Read`'s `v` in `v`, and a bare value all carry
    /// the preference; other types carry none.
    #[test]
    fn portal_replies_unwrap_to_a_preference() {
        let wrap = |value: glib::Variant| glib::Variant::from_variant(&value);
        assert_eq!(
            portal_preference(&1u32.to_variant()),
            Some(Brightness::Dark)
        );
        assert_eq!(
            portal_preference(&wrap(2u32.to_variant())),
            Some(Brightness::Light)
        );
        assert_eq!(
            portal_preference(&wrap(wrap(1u32.to_variant()))),
            Some(Brightness::Dark)
        );
        assert_eq!(portal_preference(&wrap(0u32.to_variant())), None);
        assert_eq!(portal_preference(&"dark".to_variant()), None);
    }

    /// A reply that holds no value states no preference.
    #[test]
    fn a_portal_reply_without_a_value_states_no_preference() {
        // `ReadOne` answers `(v)`; `Read` puts another `v` inside that one.
        let read_one = (1u32.to_variant(),).to_variant();
        let read = (glib::Variant::from_variant(&2u32.to_variant()),).to_variant();
        assert_eq!(reply_preference(&read_one), Some(Brightness::Dark));
        assert_eq!(reply_preference(&read), Some(Brightness::Light));
        assert_eq!(reply_preference(&().to_variant()), None);
    }

    /// Only the appearance namespace's `color-scheme` key changes the
    /// preference.
    #[test]
    fn setting_changed_reads_only_the_color_scheme() {
        let signal = |namespace: &str, key: &str, value: u32| {
            (namespace, key, value.to_variant()).to_variant()
        };
        assert_eq!(
            changed_preference(&signal(APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, 1)),
            Some(Some(Brightness::Dark))
        );
        assert_eq!(
            changed_preference(&signal(APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, 0)),
            Some(None)
        );
        assert_eq!(
            changed_preference(&signal(APPEARANCE_NAMESPACE, "accent-color", 1)),
            None
        );
        assert_eq!(
            changed_preference(&signal("org.gnome.desktop.interface", COLOR_SCHEME_KEY, 1)),
            None
        );
        assert_eq!(changed_preference(&"x".to_variant()), None);
    }
}
