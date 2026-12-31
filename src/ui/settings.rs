//! The Settings window: a sidebar of pages beside the selected one —
//! [`general`], [`customize`], [`credentials`] (doc 05), Keyboard Shortcuts
//! ([`hotkeys`], doc 11), Backup / Restore ([`backup`], doc 10), and
//! [`about`]. Every page saves each change at once and applies it live;
//! there is no Apply button.

pub mod about;
mod apply;
pub mod backup;
pub mod credentials;
pub mod customize;
pub mod general;
pub mod hotkeys;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

use crate::hotkeys::HotkeyEngine;
use crate::store::SessionStore;
use crate::ui::widgets::set_margins;

/// Stack names of the pages, in sidebar order.
pub const GENERAL_PAGE: &str = "general";
pub const CUSTOMIZE_PAGE: &str = "customize";
pub const CREDENTIALS_PAGE: &str = "credentials";
pub const SHORTCUTS_PAGE: &str = "keyboard-shortcuts";
pub const BACKUP_PAGE: &str = "backup-restore";
pub const ABOUT_PAGE: &str = "about";

/// The settings window (unpresented), opened on the page named `page` (a
/// `*_PAGE`). `on_import` runs after the Backup / Restore page writes an
/// import.
pub fn create_settings_window(
    engine: Rc<RefCell<HotkeyEngine>>,
    store: Rc<SessionStore>,
    on_import: Rc<dyn Fn()>,
    page: &str,
) -> gtk4::Window {
    let window = gtk4::Window::builder()
        .title("Settings")
        .default_width(820)
        .default_height(560)
        .modal(false)
        .build();

    let header = gtk4::HeaderBar::new();
    // The Close button is the only way out; no duplicate window X.
    header.set_show_title_buttons(false);
    let close_button = gtk4::Button::with_label("Close");
    {
        let window = window.clone();
        close_button.connect_clicked(move |_| window.close());
    }
    header.pack_end(&close_button);
    window.set_titlebar(Some(&header));

    let stack = pages(engine, store, on_import);
    stack.set_visible_child_name(page);
    let sidebar = gtk4::StackSidebar::new();
    sidebar.set_stack(&stack);

    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    root.append(&sidebar);
    root.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
    root.append(&stack);
    window.set_child(Some(&root));

    window
}

/// Present the settings window: the one `open` still holds, else a new one
/// (see `create_settings_window`), which `open` then holds. An open window
/// switches to `page` when one is named and otherwise keeps the page it
/// shows; a new window opens on `page`, or on General when `page` is `None`.
pub fn show_settings(
    open: &glib::WeakRef<gtk4::Window>,
    engine: Rc<RefCell<HotkeyEngine>>,
    store: Rc<SessionStore>,
    on_import: Rc<dyn Fn()>,
    page: Option<&str>,
    parent: Option<&gtk4::Window>,
) {
    // A closed window can still be referenced; only a shown one is reused.
    if let Some(window) = open.upgrade().filter(|window| window.is_visible()) {
        if let Some(page) = page {
            show_page(&window, page);
        }
        window.present();
        return;
    }
    let window = create_settings_window(engine, store, on_import, page.unwrap_or(GENERAL_PAGE));
    if let Some(parent) = parent {
        window.set_transient_for(Some(parent));
    }
    open.set(Some(&window));
    window.present();
}

/// Switch a window of [`create_settings_window`] to the page named `page`.
fn show_page(window: &gtk4::Window, page: &str) {
    // The pages are the last child of its layout.
    let layout = window.child();
    let stack = layout.and_then(|layout| layout.last_child());
    if let Some(stack) = stack.and_downcast::<gtk4::Stack>() {
        stack.set_visible_child_name(page);
    }
}

/// One stack page per sidebar entry; the first added is shown.
fn pages(
    engine: Rc<RefCell<HotkeyEngine>>,
    store: Rc<SessionStore>,
    on_import: Rc<dyn Fn()>,
) -> gtk4::Stack {
    let stack = gtk4::Stack::new();
    stack.set_hexpand(true);
    stack.add_titled(&general::page(store.clone()), Some(GENERAL_PAGE), "General");
    stack.add_titled(
        &customize::page(store.clone()),
        Some(CUSTOMIZE_PAGE),
        "Customize",
    );
    stack.add_titled(
        &credentials::page(store.clone()),
        Some(CREDENTIALS_PAGE),
        "Credentials",
    );
    stack.add_titled(
        &hotkeys::page(engine, store.clone()),
        Some(SHORTCUTS_PAGE),
        "Keyboard Shortcuts",
    );
    stack.add_titled(
        &backup::page(store, on_import),
        Some(BACKUP_PAGE),
        "Backup / Restore",
    );
    stack.add_titled(&about::page(), Some(ABOUT_PAGE), "About");
    stack
}

/// A page: `children` stacked in a margined column that scrolls vertically.
fn scrolling_page(children: &[&gtk4::Widget]) -> gtk4::Widget {
    let column = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    set_margins(&column, 18);
    for child in children {
        column.append(*child);
    }
    let scrolled = gtk4::ScrolledWindow::builder()
        .child(&column)
        .vexpand(true)
        .hexpand(true)
        .build();
    scrolled.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    scrolled.upcast()
}

/// A section heading.
fn heading(text: &str) -> gtk4::Label {
    let heading = gtk4::Label::new(Some(text));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    heading
}

/// The boxed list a section's rows go in.
fn boxed_list() -> gtk4::ListBox {
    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .build();
    list.add_css_class("boxed-list");
    list
}

/// One list row: `children` side by side.
fn row(children: &[&gtk4::Widget]) -> gtk4::ListBoxRow {
    let hbox = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    set_margins(&hbox, 12);
    for child in children {
        hbox.append(*child);
    }
    gtk4::ListBoxRow::builder()
        .child(&hbox)
        .activatable(false)
        .build()
}

/// title over subtitle | switch, initially `on`; `flipped` runs on each
/// change with the switch's new state.
fn switch_list_row(
    title: &str,
    subtitle: &str,
    on: bool,
    flipped: impl Fn(bool) + 'static,
) -> gtk4::ListBoxRow {
    let switch = gtk4::Switch::builder()
        .active(on)
        .valign(gtk4::Align::Center)
        .build();
    let text = described(title, Some(subtitle), &switch);
    switch.connect_active_notify(move |switch| flipped(switch.is_active()));
    row(&[text.upcast_ref(), switch.upcast_ref()])
}

/// `title` over a dimmed `subtitle` (when given), labelling and describing
/// `control` for assistive technology.
fn described(title: &str, subtitle: Option<&str>, control: &impl IsA<gtk4::Widget>) -> gtk4::Box {
    use gtk4::accessible::Relation;
    let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let title = gtk4::Label::new(Some(title));
    title.set_xalign(0.0);
    text.append(&title);
    let title: [&gtk4::Accessible; 1] = [title.upcast_ref()];
    let control = control.upcast_ref::<gtk4::Widget>();
    match subtitle {
        Some(subtitle) => {
            let subtitle = gtk4::Label::new(Some(subtitle));
            subtitle.set_xalign(0.0);
            subtitle.set_wrap(true);
            subtitle.add_css_class("dim-label");
            text.append(&subtitle);
            let subtitle: [&gtk4::Accessible; 1] = [subtitle.upcast_ref()];
            control.update_relation(&[
                Relation::LabelledBy(&title),
                Relation::DescribedBy(&subtitle),
            ]);
        }
        None => control.update_relation(&[Relation::LabelledBy(&title)]),
    }
    text
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(super) mod gtk_tests {
    use super::*;

    /// Every descendant of type `W`, in tree order.
    pub(super) fn descendants<W: IsA<gtk4::Widget>>(widget: &gtk4::Widget, found: &mut Vec<W>) {
        if let Some(hit) = widget.downcast_ref::<W>() {
            found.push(hit.clone());
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            descendants(&widget, found);
            child = widget.next_sibling();
        }
    }

    fn switches(widget: &gtk4::Widget, found: &mut Vec<gtk4::Switch>) {
        descendants(widget, found);
    }

    /// The sidebar lists General, Customize, Credentials, Keyboard
    /// Shortcuts, Backup / Restore, then About, and opens on General; each General
    /// switch shows and saves its own row.
    pub(in crate::ui) fn pages_and_general_switches() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        store
            .set_setting(crate::ui::tray::MINIMIZE_TO_TRAY_KEY, "0")
            .unwrap();
        let engine = Rc::new(RefCell::new(HotkeyEngine::new()));
        let stack = pages(engine, store.clone(), Rc::new(|| {}));

        let model = stack.pages();
        let listed: Vec<(String, String)> = (0..model.n_items())
            .filter_map(|index| model.item(index))
            .filter_map(|item| item.downcast::<gtk4::StackPage>().ok())
            .map(|page| {
                let name = page.name().unwrap_or_default().to_string();
                let title = page.title().unwrap_or_default().to_string();
                (name, title)
            })
            .collect();
        assert_eq!(
            listed,
            vec![
                (GENERAL_PAGE.to_string(), "General".to_string()),
                (CUSTOMIZE_PAGE.to_string(), "Customize".to_string()),
                (CREDENTIALS_PAGE.to_string(), "Credentials".to_string()),
                (SHORTCUTS_PAGE.to_string(), "Keyboard Shortcuts".to_string()),
                (BACKUP_PAGE.to_string(), "Backup / Restore".to_string()),
                (ABOUT_PAGE.to_string(), "About".to_string()),
            ]
        );
        assert_eq!(stack.visible_child_name().as_deref(), Some(GENERAL_PAGE));

        let general = stack.child_by_name(GENERAL_PAGE).unwrap();
        let mut found = Vec::new();
        switches(&general, &mut found);
        assert_eq!(found.len(), general::TOGGLES.len());
        let shown: Vec<bool> = found.iter().map(|switch| switch.is_active()).collect();
        assert_eq!(shown, vec![true, true, true, false]);

        // Flipping a switch saves its row; the tray row needs no tray.
        let tray_index = general::TOGGLES
            .iter()
            .position(|toggle| toggle.key == crate::ui::tray::MINIMIZE_TO_TRAY_KEY)
            .unwrap();
        found[tray_index].set_active(true);
        assert!(crate::ui::tray::minimize_to_tray_enabled(&store));
        assert_eq!(
            store
                .get_setting(crate::ui::tray::MINIMIZE_TO_TRAY_KEY)
                .unwrap()
                .as_deref(),
            Some("1")
        );

        // The Ghostty check box: off (VTE) by default; usable only in a
        // build with the backend, otherwise disabled with its tooltip.
        let mut checks: Vec<gtk4::CheckButton> = Vec::new();
        descendants(&general, &mut checks);
        assert_eq!(checks.len(), 1);
        let check = &checks[0];
        assert!(!check.is_active());
        assert_eq!(check.is_sensitive(), crate::terminal::GHOSTTY_COMPILED);
        let tooltip = check.parent().and_then(|row| row.tooltip_text());
        if crate::terminal::GHOSTTY_COMPILED {
            assert_eq!(tooltip, None);
            check.set_active(true);
            assert_eq!(
                general::backend(&store),
                crate::terminal::BackendKind::Ghostty
            );
            check.set_active(false);
            assert_eq!(general::backend(&store), crate::terminal::BackendKind::Vte);
        } else {
            assert_eq!(tooltip.as_deref(), Some(general::GHOSTTY_UNAVAILABLE));
        }

        // The VTE section's scheme drop-down, the page's first: opens on the
        // seeded System and saves each pick to its own row.
        use crate::terminal::{SchemeChoice, VTE_COLOR_SCHEME_SETTING as VTE};
        let customize_page = stack.child_by_name(CUSTOMIZE_PAGE).unwrap();
        let mut dropdowns: Vec<gtk4::DropDown> = Vec::new();
        descendants(&customize_page, &mut dropdowns);
        let dropdown = &dropdowns[0];
        let position = |choice| SchemeChoice::ALL.iter().position(|c| *c == choice).unwrap();
        assert_eq!(dropdown.selected() as usize, position(SchemeChoice::System));
        dropdown.set_selected(position(SchemeChoice::Light) as u32);
        assert_eq!(customize::color_scheme(&store, VTE), SchemeChoice::Light);
        dropdown.set_selected(position(SchemeChoice::System) as u32);
        assert_eq!(customize::color_scheme(&store, VTE), SchemeChoice::System);

        terminal_appearance_controls();
        backend_sections();
        status_bar_section();
        about_page(&stack);
    }

    /// The mark resolves from the built-in icons, and every version shows
    /// beside its title.
    fn about_page(stack: &gtk4::Stack) {
        let page = stack.child_by_name(ABOUT_PAGE).unwrap();
        let mut images: Vec<gtk4::Image> = Vec::new();
        descendants(&page, &mut images);
        let name = images[0].icon_name().unwrap();
        assert_eq!(name, about::MARK_ICON);
        crate::ui::icons::register_builtin_icons(&page.display());
        let theme = gtk4::IconTheme::for_display(&page.display());
        assert!(theme.has_icon(&name), "the mark is not registered");

        let mut labels: Vec<gtk4::Label> = Vec::new();
        descendants(&page, &mut labels);
        let texts: Vec<String> = labels.iter().map(|l| l.text().to_string()).collect();
        // Past the name label, which also reads "Wayterm".
        let start = texts.iter().position(|t| t == "Versions").unwrap();
        let texts = &texts[start..];
        for (title, value) in about::versions() {
            let at = texts.iter().position(|t| t == title).unwrap();
            assert_eq!(texts[at + 1], value, "{title}");
        }
    }

    /// The offer to import at a first start and every later press of
    /// Settings share one window, which the button and shortcut present as
    /// it is; once it is closed, the next press builds a new one on General.
    pub(in crate::ui) fn settings_opens_once() {
        use gtk4::gio;

        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.settings-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        // An empty store: the first start, which offers to import.
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let engine = Rc::new(RefCell::new(HotkeyEngine::new()));
        let main = crate::ui::MainWindow::new(&app, store, engine);
        let window = main.window().clone();
        let press = || gio::prelude::ActionGroupExt::activate_action(&window, "settings", None);
        let open = || -> Vec<gtk4::Window> {
            gtk4::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk4::Window>().ok())
                .filter(|w| w.is_visible() && w.title().as_deref() == Some("Settings"))
                .collect()
        };
        let page = |settings: &gtk4::Window| {
            let layout = settings.child().unwrap();
            let stack = layout.last_child().and_downcast::<gtk4::Stack>().unwrap();
            stack.visible_child_name().unwrap().to_string()
        };

        let first = open();
        assert_eq!(first.len(), 1, "the offer");
        assert_eq!(page(&first[0]), BACKUP_PAGE);
        press();
        assert_eq!(open(), first, "a second Settings window");
        assert_eq!(
            page(&first[0]),
            BACKUP_PAGE,
            "a press leaves the open window on its page"
        );
        show_page(&first[0], CUSTOMIZE_PAGE);
        press();
        assert_eq!(open(), first, "still one Settings window");
        assert_eq!(page(&first[0]), CUSTOMIZE_PAGE, "keeps another page too");

        // The import offer still asks for Backup / Restore in an open window.
        show_settings(
            &first[0].downgrade(),
            Rc::new(RefCell::new(HotkeyEngine::new())),
            Rc::new(SessionStore::in_memory().unwrap()),
            Rc::new(|| {}),
            Some(BACKUP_PAGE),
            None,
        );
        assert_eq!(page(&first[0]), BACKUP_PAGE, "the offer names its page");

        first[0].close();
        press();
        let second = open();
        assert_eq!(second.len(), 1);
        assert_ne!(second, first, "the closed window came back");
        assert_eq!(
            page(&second[0]),
            GENERAL_PAGE,
            "a new window starts on General"
        );

        second[0].destroy();
        window.destroy();
    }

    /// Show `page` in a window, close that, and check that every widget of
    /// the page went with it.
    pub(super) fn freed_with_its_window(page: gtk4::Widget) {
        // Weak handles only: a strong one here would keep its widget.
        let widgets: Vec<_> = {
            let mut widgets: Vec<gtk4::Widget> = Vec::new();
            descendants(&page, &mut widgets);
            widgets.iter().map(|widget| widget.downgrade()).collect()
        };
        let window = gtk4::Window::builder().child(&page).build();
        window.present();
        let context = gtk4::glib::MainContext::default();
        while context.iteration(false) {}
        window.close();
        drop((page, window));
        while context.iteration(false) {}
        let left: Vec<_> = widgets
            .iter()
            .filter_map(|widget| widget.upgrade())
            .map(|widget| widget.type_().name())
            .collect();
        assert!(left.is_empty(), "outlives its window: {left:?}");
    }

    /// Spin the main loop until `done`; numeric controls save on a timer.
    pub(super) fn wait_for(done: impl Fn() -> bool) {
        let context = gtk4::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out");
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The controls open on the stored rows without writing them, save
    /// what they are set to, and collapse a burst into one save. The font
    /// picker offers monospace families only.
    fn terminal_appearance_controls() {
        use crate::terminal::defaults::{DEFAULT_OPACITY_SETTING, SCROLLBACK_LIMIT_SETTING};

        let store = Rc::new(SessionStore::in_memory().unwrap());
        store.set_setting(DEFAULT_OPACITY_SETTING, "0.8").unwrap();
        let page = customize::page(store.clone());

        let mut fonts: Vec<gtk4::FontDialogButton> = Vec::new();
        descendants(&page, &mut fonts);
        assert_eq!(fonts.len(), 1);
        let font = &fonts[0];
        let family = |font: &gtk4::FontDialogButton| {
            font.font_desc()
                .and_then(|desc| desc.family())
                .map(|family| family.to_string())
        };
        assert_eq!(family(font).as_deref(), Some("Monospace"));

        let filter = font.dialog().and_then(|dialog| dialog.filter()).unwrap();
        let context = page.pango_context();
        let families = context.list_families();
        let named = |name: &str| families.iter().find(|family| family.name() == name);
        let mono = named("Monospace").expect("fontconfig provides Monospace");
        assert!(filter.match_(mono));
        assert!(filter.match_(&mono.face(None).expect("a default face")));
        if let Some(sans) = named("Sans") {
            assert!(!filter.match_(sans));
        }

        let mut spins: Vec<gtk4::SpinButton> = Vec::new();
        descendants(&page, &mut spins);
        let backend_spins = if crate::terminal::GHOSTTY_COMPILED {
            5
        } else {
            1
        };
        assert_eq!(spins.len(), 2 + backend_spins);
        let (size, scrollback) = (&spins[0], &spins[1]);
        let mut scales: Vec<gtk4::Scale> = Vec::new();
        descendants(&page, &mut scales);
        assert_eq!(scales.len(), 1);
        let opacity = &scales[0];

        let takes_wheel = |control: &gtk4::Widget| {
            control
                .observe_controllers()
                .iter::<gtk4::glib::Object>()
                .flatten()
                .any(|controller| controller.is::<gtk4::EventControllerScroll>())
        };
        assert!(!takes_wheel(opacity.upcast_ref()));
        for spin in &spins {
            assert!(!takes_wheel(spin.upcast_ref()));
        }

        assert_eq!(size.value(), 12.0);
        assert_eq!(opacity.value(), 80.0);
        assert_eq!(scrollback.value(), 10_000.0);

        let row = |key: &str| store.get_setting(key).unwrap();
        assert_eq!(row(DEFAULT_OPACITY_SETTING).as_deref(), Some("0.8"));

        let mut desc = font.font_desc().unwrap();
        desc.set_family("Hack");
        font.set_font_desc(&desc);
        assert_eq!(customize::terminal_defaults(&store).font_family, "Hack");

        for points in [13.0, 14.0, 14.5] {
            size.set_value(points);
        }
        assert_eq!(
            customize::terminal_defaults(&store).font_size,
            12.0,
            "settling"
        );
        opacity.set_value(55.0);
        scrollback.set_value(f64::from(u32::MAX));
        wait_for(|| {
            let saved = customize::terminal_defaults(&store);
            saved.font_size == 14.5 && saved.opacity == 0.55 && saved.scrollback_lines == u32::MAX
        });
        assert_eq!(
            row(SCROLLBACK_LIMIT_SETTING).as_deref(),
            Some(u32::MAX.to_string().as_str())
        );

        // A save still waiting when the page goes away lands.
        size.set_value(9.0);
        drop(spins);
        drop(scales);
        drop(page);
        wait_for(|| customize::terminal_defaults(&store).font_size == 9.0);

        // `apply` installed these for the whole thread.
        general::apply(&SessionStore::in_memory().unwrap());
    }

    /// Each section's controls open on its rows, write only those rows, and
    /// reach `apply`; Reset blanks a color row without saving the color it
    /// shows, and the color reads as unset again.
    /// A switch per status bar item, after every terminal row: all on
    /// for a fresh store, each saving the row and reaching the bar.
    fn status_bar_section() {
        use crate::ui::status_bar::{Item, Items, STATUS_BAR_ITEMS_SETTING, shown_items};

        let store = Rc::new(SessionStore::in_memory().unwrap());
        let page = customize::page(store.clone());
        let mut found: Vec<gtk4::Switch> = Vec::new();
        descendants(&page, &mut found);
        let items = &found[found.len() - Item::ALL.len()..];
        assert!(items.iter().all(|switch| switch.is_active()));

        let disk = Item::ALL
            .iter()
            .position(|item| *item == Item::Disk)
            .unwrap();
        items[disk].set_active(false);
        let without_disk = Items::ALL.with(Item::Disk, false);
        assert_eq!(
            store.get_setting(STATUS_BAR_ITEMS_SETTING).unwrap(),
            Some(without_disk.to_setting())
        );
        assert_eq!(shown_items(), without_disk);
        assert!(!shown_items().wanted().disks, "df stops");
        items[disk].set_active(true);
        assert_eq!(shown_items(), Items::ALL);
    }

    fn backend_sections() {
        use crate::terminal::options::{
            VTE_AUDIBLE_BELL_SETTING, VTE_BACKGROUND_SETTING, VTE_CURSOR_SHAPE_SETTING,
            VTE_LINE_HEIGHT_SETTING, VTE_SELECTION_BG_SETTING, VteCursor,
        };

        let store = Rc::new(SessionStore::in_memory().unwrap());
        store
            .set_setting(VTE_CURSOR_SHAPE_SETTING, "I-beam")
            .unwrap();
        store
            .set_setting(VTE_SELECTION_BG_SETTING, "#102030")
            .unwrap();
        let page = customize::page(store.clone());
        let vte = || customize::terminal_defaults(&store).vte;

        let mut dropdowns: Vec<gtk4::DropDown> = Vec::new();
        descendants(&page, &mut dropdowns);
        let shape = &dropdowns[1];
        assert_eq!(shape.selected(), 1, "opens on the stored row");
        shape.set_selected(2);
        assert_eq!(vte().cursor_shape, VteCursor::Underline);

        let mut toggles: Vec<gtk4::Switch> = Vec::new();
        descendants(&page, &mut toggles);
        assert!(toggles[0].is_active(), "the bell starts on");
        toggles[0].set_active(false);
        assert!(!vte().audible_bell);
        let row = |key: &str| store.get_setting(key).unwrap();
        assert_eq!(row(VTE_AUDIBLE_BELL_SETTING).as_deref(), Some("0"));

        let mut colors: Vec<gtk4::ColorDialogButton> = Vec::new();
        descendants(&page, &mut colors);
        let mut buttons: Vec<gtk4::Button> = Vec::new();
        descendants(&page, &mut buttons);
        let resets: Vec<&gtk4::Button> = buttons
            .iter()
            .filter(|button| button.label().as_deref() == Some("Reset"))
            .collect();
        assert_eq!(resets.len(), colors.len());
        assert!(resets[2].is_sensitive(), "a stored color can go");
        assert!(!resets[3].is_sensitive(), "an unset one cannot");
        assert_eq!(vte().selection.bg, Some([0x10, 0x20, 0x30]));

        resets[2].emit_clicked();
        assert_eq!(row(VTE_SELECTION_BG_SETTING).as_deref(), Some(""));
        assert_eq!(vte().selection.bg, None);
        assert!(!resets[2].is_sensitive());

        colors[2].set_rgba(&gtk4::gdk::RGBA::new(1.0, 0.0, 0.0, 1.0));
        assert_eq!(vte().selection.bg, Some([0xff, 0, 0]));
        assert!(resets[2].is_sensitive());

        assert!(!resets[0].is_sensitive(), "the scheme's until one is set");
        colors[0].set_rgba(&gtk4::gdk::RGBA::new(0.0, 1.0, 0.0, 1.0));
        assert_eq!(vte().colors.bg, Some([0, 0xff, 0]));
        assert_eq!(vte().colors.fg, None);
        resets[0].emit_clicked();
        assert_eq!(row(VTE_BACKGROUND_SETTING).as_deref(), Some(""));
        assert_eq!(vte().colors.bg, None);

        let mut spins: Vec<gtk4::SpinButton> = Vec::new();
        descendants(&page, &mut spins);
        spins[2].set_value(1.3);
        wait_for(|| vte().line_height == 1.3);
        assert_eq!(row(VTE_LINE_HEIGHT_SETTING).as_deref(), Some("1.3"));

        // Each backend has its own Audible bell switch, with the same title,
        // subtitle and place, and writes only its own row.
        let mut rows: Vec<gtk4::ListBoxRow> = Vec::new();
        descendants(&page, &mut rows);
        let title_of = |row: &gtk4::ListBoxRow| {
            let mut labels: Vec<gtk4::Label> = Vec::new();
            descendants(row.upcast_ref(), &mut labels);
            labels.first().map(|label| label.text().to_string())
        };
        let bell_rows: Vec<&gtk4::ListBoxRow> = rows
            .iter()
            .filter(|row| title_of(row).as_deref() == Some("Audible bell"))
            .collect();
        assert_eq!(
            bell_rows.len(),
            if crate::terminal::GHOSTTY_COMPILED {
                2
            } else {
                1
            }
        );
        for bell_row in &bell_rows {
            let mut labels: Vec<gtk4::Label> = Vec::new();
            descendants(bell_row.upcast_ref(), &mut labels);
            assert_eq!(
                labels.get(1).map(|label| label.text()),
                Some("Sound the bell when a program rings it.".into())
            );
            let next = bell_row.next_sibling().expect("a row after the bell");
            let mut labels: Vec<gtk4::Label> = Vec::new();
            descendants(&next, &mut labels);
            assert!(
                labels
                    .first()
                    .is_some_and(|label| label.text() == "Selection color")
            );
        }
        assert_eq!(
            row("ghostty.audible_bell").as_deref(),
            None,
            "the VTE switch leaves the Ghostty row alone"
        );

        if crate::terminal::GHOSTTY_COMPILED {
            let ghostty = || customize::terminal_defaults(&store).ghostty;
            let ghostty_bell = || {
                let mut switches: Vec<gtk4::Switch> = Vec::new();
                descendants(bell_rows[1].upcast_ref(), &mut switches);
                switches.into_iter().next().expect("bell switch")
            };
            let switch = ghostty_bell();
            assert!(switch.is_active(), "the Ghostty bell starts on");
            switch.set_active(false);
            assert!(!switch.is_active());
            assert_eq!(row("ghostty.audible_bell").as_deref(), Some("0"));
            assert_eq!(
                row(VTE_AUDIBLE_BELL_SETTING).as_deref(),
                Some("0"),
                "the Ghostty switch leaves the VTE row alone"
            );
            toggles[0].set_active(true);
            assert_eq!(row(VTE_AUDIBLE_BELL_SETTING).as_deref(), Some("1"));
            assert_eq!(row("ghostty.audible_bell").as_deref(), Some("0"));
            switch.set_active(true);
            assert_eq!(row("ghostty.audible_bell").as_deref(), Some("1"));

            spins[3].set_value(250.0);
            wait_for(|| ghostty().cursor_blink.as_millis() == 250);
            let kitty = spins.last().unwrap();
            assert_eq!(kitty.value(), 320.0);
            kitty.set_value(0.0);
            wait_for(|| ghostty().image_limit_mb == 0);
            assert_eq!(vte().line_height, 1.3, "its own rows only");
        }

        general::apply(&SessionStore::in_memory().unwrap());
    }
}
