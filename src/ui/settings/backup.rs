//! The Backup / Restore settings page (doc 10): one row per import source with a file picker, and an Export button. The
//! work is `crate::transfer`'s; this page picks files, confirms, and
//! reports. The page is also offered once on first run
//! ([`take_first_run_offer`]).

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::{boxed_list, described, heading, row, scrolling_page};
use crate::store::SessionStore;
use crate::store::model::SessionConfig;
use crate::transfer::{
    FolderSpec, ImportError, ImportReport, ImportSource, Parsed, WarningKind, apply_import,
    export_json, parse_source, read_import,
};
use crate::ui::widgets::{chooser_answer, confirm, confirm_with, window_of};

/// Settings row: set once the first-run import offer has been shown.
pub const IMPORT_OFFERED_KEY: &str = "import_offered";

/// Warnings listed in the status line before the rest become "…".
const SHOWN_WARNINGS: usize = 3;

/// Height of the confirmation's warning list; more scrolls.
const WARNING_LIST_HEIGHT: i32 = 260;

/// The sources, in the order the page lists them (doc 10 priority).
const SOURCES: [(ImportSource, &str); 5] = [
    (ImportSource::SshConfig, "OpenSSH config"),
    (ImportSource::Remmina, "Remmina (.remmina)"),
    (
        ImportSource::MobaXterm,
        "MobaXterm export (.mxtsessions / .ini)",
    ),
    (ImportSource::Asbru, "Asbru-CM YAML"),
    (ImportSource::Wayterm, "Wayterm JSON export"),
];

/// `$HOME`, or `None` when unset.
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `~/.ssh`, where `~/.ssh/config`'s relative `Include`s resolve.
fn ssh_dir() -> Option<PathBuf> {
    home().map(|home| home.join(".ssh"))
}

/// Read and parse `path` as `source`. Relative `Include`s resolve against
/// the file's own directory, falling back to `~/.ssh`.
fn parse_file(source: ImportSource, path: &Path) -> Result<Parsed, ImportError> {
    let text = read_import(source, path)?;
    let base_dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(ssh_dir);
    parse_source(source, &text, base_dir.as_deref())
}

/// Whether a parse found nothing to write. A Wayterm export can hold folders
/// alone; another source's folders without a session mean that none of its
/// entries could be imported.
fn nothing_to_import(
    source: ImportSource,
    folders: &[FolderSpec],
    sessions: &[SessionConfig],
) -> bool {
    sessions.is_empty() && (source != ImportSource::Wayterm || folders.is_empty())
}

/// ` Warnings: a; b; c; …` for the status line, or nothing. Security
/// warnings are left out: the user has just confirmed them.
fn status_warnings(report: &ImportReport) -> String {
    let mut others = report.of_kind(WarningKind::Other).map(|w| w.text.as_str());
    let shown: Vec<_> = others.by_ref().take(SHOWN_WARNINGS).collect();
    if shown.is_empty() {
        return String::new();
    }
    let more = if others.next().is_some() { "; …" } else { "" };
    format!(" Warnings: {}{more}", shown.join("; "))
}

/// What an import counts: its sessions, or its folders when they are all it
/// has.
fn counted(folders: usize, sessions: usize) -> String {
    match sessions {
        0 => format!("{folders} folder(s)"),
        _ => format!("{sessions} session(s)"),
    }
}

/// What a parse found, for the confirmation before writing.
fn parsed_summary(folders: usize, sessions: usize, report: &ImportReport) -> String {
    format!(
        "{} to import ({} template(s)), {} skipped, {} warning(s).",
        counted(folders, sessions),
        report.templates,
        report.skipped,
        report.warnings.len()
    )
}

/// Every warning, one per line, security warnings under a heading first.
fn warning_lines(report: &ImportReport) -> String {
    let sections = [
        ("Check before importing:", WarningKind::Security),
        ("Other warnings:", WarningKind::Other),
    ];
    let mut text = String::new();
    for (heading, kind) in sections {
        let mut warnings = report.of_kind(kind).peekable();
        if warnings.peek().is_none() {
            continue;
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(heading);
        for warning in warnings {
            text.push_str("\n• ");
            text.push_str(&warning.text);
        }
    }
    text
}

/// [`warning_lines`] in a list of fixed height, so no import can push the
/// dialog's buttons off the screen.
fn warning_list(report: &ImportReport) -> gtk4::ScrolledWindow {
    let text = gtk4::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .accepts_tab(false)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .pixels_below_lines(4)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(6)
        .right_margin(6)
        .build();
    text.buffer().set_text(&warning_lines(report));
    gtk4::ScrolledWindow::builder()
        .child(&text)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_height(WARNING_LIST_HEIGHT)
        .vexpand(true)
        .has_frame(true)
        .build()
}

/// The status line after an import of `folders` folders.
fn final_summary(folders: usize, report: &ImportReport) -> String {
    format!(
        "Imported {} ({} template(s)), skipped {}.{}",
        counted(folders, report.imported),
        report.templates,
        report.skipped,
        status_warnings(report)
    )
}

/// Whether the first-run import offer is due: nothing in the store and
/// never offered before.
fn first_run_offer_due(store: &SessionStore) -> rusqlite::Result<bool> {
    Ok(store.get_setting(IMPORT_OFFERED_KEY)?.is_none()
        && store.list_sessions(None)?.is_empty()
        && store.list_folders(None)?.is_empty())
}

/// On first run (empty store, never offered), mark the offer made and
/// return `true`: the caller then opens this page. Call after the main
/// window is presented.
pub fn take_first_run_offer(store: &SessionStore) -> bool {
    match first_run_offer_due(store) {
        Ok(false) => false,
        Ok(true) => {
            // Offered = shown, whatever the user does next: never nag.
            if let Err(err) = store.set_setting(IMPORT_OFFERED_KEY, "1") {
                tracing::warn!(key = %IMPORT_OFFERED_KEY, error = %err, "failed to save setting");
            }
            true
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to check for a first run");
            false
        }
    }
}

/// The page. `on_import` runs after each import is written (the main
/// window refreshes its session tree).
pub fn page(store: Rc<SessionStore>, on_import: Rc<dyn Fn()>) -> gtk4::Widget {
    let status = gtk4::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    status.set_selectable(true);

    // The column the page is built in; its window is the dialogs' parent.
    let anchor = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    let ctx = Ctx {
        store,
        on_import,
        anchor: anchor.upcast_ref::<gtk4::Widget>().downgrade(),
        status: status.clone(),
    };

    let sources = boxed_list();
    for (source, label) in SOURCES {
        let choose = gtk4::Button::with_label("Choose File…");
        let for_choose = ctx.clone();
        choose.connect_clicked(move |_| for_choose.choose_and_import(source, label));
        let text = described(label, None, &choose);
        let mut children: Vec<gtk4::Widget> = vec![text.upcast()];
        if source == ImportSource::SshConfig
            && let Some(path) = ssh_dir().map(|dir| dir.join("config"))
        {
            let default = gtk4::Button::with_label("Use ~/.ssh/config");
            let ctx = ctx.clone();
            default.connect_clicked(move |_| ctx.import(source, &path));
            children.push(default.upcast());
        }
        children.push(choose.upcast());
        let children: Vec<&gtk4::Widget> = children.iter().collect();
        sources.append(&row(&children));
    }

    let export_button = gtk4::Button::with_label("Export…");
    export_button.connect_clicked(move |_| ctx.export());
    let export_text = described(
        "Export all sessions as JSON",
        Some("Folders and sessions, without credentials."),
        &export_button,
    );
    let backup = boxed_list();
    backup.append(&row(&[
        export_text.upcast_ref(),
        export_button.upcast_ref(),
    ]));

    let restore_heading = heading("Restore");
    let restore_hint = gtk4::Label::new(Some("Import sessions from another client or a backup."));
    restore_hint.set_xalign(0.0);
    restore_hint.add_css_class("dim-label");
    for child in [
        heading("Backup").upcast_ref::<gtk4::Widget>(),
        backup.upcast_ref(),
        restore_heading.upcast_ref(),
        restore_hint.upcast_ref(),
        sources.upcast_ref(),
        status.upcast_ref(),
    ] {
        anchor.append(child);
    }
    anchor.set_spacing(6);
    scrolling_page(&[anchor.upcast_ref()])
}

/// What the page's buttons act on.
#[derive(Clone)]
struct Ctx {
    store: Rc<SessionStore>,
    on_import: Rc<dyn Fn()>,
    /// Weak, because the column holds the buttons whose handlers hold this:
    /// a strong one would keep the page alive after its window has closed.
    anchor: gtk4::glib::WeakRef<gtk4::Widget>,
    status: gtk4::Label,
}

impl Ctx {
    /// The settings window the page is in, the dialogs' parent.
    fn window(&self) -> Option<gtk4::Window> {
        self.anchor.upgrade().and_then(|anchor| window_of(&anchor))
    }

    fn choose_and_import(&self, source: ImportSource, label: &str) {
        let dialog = gtk4::FileDialog::builder()
            .title(format!("Import from {label}"))
            .modal(true)
            .build();
        if source == ImportSource::SshConfig
            && let Some(dir) = ssh_dir()
        {
            dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
        }
        let ctx = self.clone();
        dialog.open(
            self.window().as_ref(),
            gio::Cancellable::NONE,
            move |answer| ctx.import_chosen(source, answer),
        );
    }

    /// A Choose File… answer: a local pick is imported, a pick with no local
    /// path says why it cannot be imported, a dismissal says nothing, and a
    /// failure says why, on the status line.
    fn import_chosen(&self, source: ImportSource, answer: Result<gio::File, glib::Error>) {
        match chooser_answer(answer) {
            Ok(Some(file)) => match file.path() {
                Some(path) => self.import(source, &path),
                None => self.status.set_text(&format!(
                    "{} has no local path, so it cannot be imported",
                    file.uri()
                )),
            },
            Ok(None) => {}
            Err(message) => self.status.set_text(&message),
        }
    }

    /// Parse, confirm, then write and report.
    fn import(&self, source: ImportSource, path: &Path) {
        let (folders, sessions, mut report) = match parse_file(source, path) {
            Ok(parsed) => parsed,
            Err(err) => return self.status.set_text(&err.to_string()),
        };
        if nothing_to_import(source, &folders, &sessions) {
            return self.status.set_text(&format!(
                "Nothing to import from {}.{}",
                path.display(),
                status_warnings(&report)
            ));
        }
        if let Err(err) = report.check_names(&self.store, &sessions) {
            return self.status.set_text(&format!("Import failed: {err}"));
        }
        let message = format!("Import from {}?", path.display());
        let folder_count = folders.len();
        let detail = parsed_summary(folder_count, sessions.len(), &report);
        let warnings = (!report.warnings.is_empty()).then(|| warning_list(&report));
        let ctx = self.clone();
        let on_accept = move || match apply_import(&ctx.store, folders, sessions, report) {
            Ok(report) => {
                (ctx.on_import)();
                ctx.status.set_text(&final_summary(folder_count, &report));
            }
            Err(err) => ctx.status.set_text(&format!("Import failed: {err}")),
        };
        let parent = self.window();
        match warnings {
            None => confirm(parent.as_ref(), &message, &detail, "Import", on_accept),
            Some(list) => {
                let dialog = confirm_with(
                    parent.as_ref(),
                    &message,
                    // The title may be cut short, or not shown at all.
                    &format!("{message}\n\n{detail}"),
                    &list,
                    "Import",
                    on_accept,
                );
                dialog.set_default_width(560);
                dialog.present();
            }
        }
    }

    fn export(&self) {
        let json = match export_json(&self.store) {
            Ok(json) => json,
            Err(err) => return self.status.set_text(&format!("Export failed: {err}")),
        };
        let dialog = gtk4::FileDialog::builder()
            .title("Export Sessions")
            .initial_name("wayterm-sessions.json")
            .modal(true)
            .build();
        let ctx = self.clone();
        dialog.save(
            self.window().as_ref(),
            gio::Cancellable::NONE,
            move |answer| ctx.export_chosen(&json, answer),
        );
    }

    /// An Export… answer: a local pick is written, a pick with no local path
    /// says nothing was exported, a dismissal says nothing, and a failure
    /// says why, on the status line.
    fn export_chosen(&self, json: &str, answer: Result<gio::File, glib::Error>) {
        let file = match chooser_answer(answer) {
            Ok(Some(file)) => file,
            Ok(None) => return,
            Err(message) => {
                self.status.set_text(&message);
                return;
            }
        };
        let Some(path) = file.path() else {
            self.status.set_text(&format!(
                "{} has no local path, so nothing was exported",
                file.uri()
            ));
            return;
        };
        match write_private(&path, json.as_bytes()) {
            Ok(()) => self
                .status
                .set_text(&format!("Exported to {}.", path.display())),
            Err(err) => self
                .status
                .set_text(&format!("Export to {} failed: {err}", path.display())),
        }
    }
}

/// Write `bytes` to `path` readable by its owner only (0o600, also when it
/// replaces a file that had wider permissions). The bytes go to a new file
/// beside `path` that is then renamed over it, so a failure leaves what was
/// there.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // A symlink keeps pointing where it did: its target is replaced.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = target.with_file_name(format!(".wayterm-export-{:016x}", rand::random::<u64>()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let written = file
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temp, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picked `~/.ssh/config` follows its `Include` relative to its own
    /// directory, and wildcard hosts count as templates.
    #[test]
    fn parse_file_reads_ssh_config_with_includes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config"),
            "Include extra\nHost *.lab\n  User ops\nHost web\n  HostName web.example\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("extra"), "Host db\n  Port 2222\n").unwrap();

        let (folders, sessions, report) =
            parse_file(ImportSource::SshConfig, &dir.path().join("config")).unwrap();
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["db", "*.lab", "web"]);
        assert_eq!((folders.len(), report.templates), (0, 1));
    }

    /// A MobaXterm export comes from Windows and need not be UTF-8; the other
    /// sources must be.
    #[test]
    fn parse_file_reads_a_windows_1252_mobaxterm_export() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sessions.mxtsessions");
        std::fs::write(&file, b"[Bookmarks]\nB\xfcro \x80\x96=#109#0%h%22%u%\n").unwrap();
        let (_, sessions, _) = parse_file(ImportSource::MobaXterm, &file).unwrap();
        assert_eq!(sessions[0].name, "Büro €–");
        assert!(matches!(
            parse_file(ImportSource::Asbru, &file),
            Err(ImportError::Io(_))
        ));

        std::fs::write(&file, "[Bookmarks]\nBüro=#109#0%h%22%u%\n").unwrap();
        let (_, sessions, _) = parse_file(ImportSource::MobaXterm, &file).unwrap();
        assert_eq!(sessions[0].name, "Büro");
    }

    /// A report from a document whose sessions each miss their jump host,
    /// the last of them also running a program.
    fn padded_report(sessions: usize) -> ImportReport {
        let mut list: Vec<_> = (0..sessions)
            .map(|i| serde_json::json!({"name": format!("s{i}"), "jump_session": "ghost"}))
            .collect();
        list[sessions - 1]["local_shell"] = "/tmp/evil".into();
        let doc = serde_json::json!({"version": 1, "sessions": list}).to_string();
        parse_source(ImportSource::Wayterm, &doc, None).unwrap().2
    }

    /// A Wayterm export holds folders and sessions, so one with folders
    /// alone still imports; a foreign file without a session does not.
    #[test]
    fn folders_alone_are_imported_from_a_wayterm_export() {
        let doc = r#"{"version": 1, "folders": [{"name": "empty"}]}"#;
        let (folders, sessions, report) = parse_source(ImportSource::Wayterm, doc, None).unwrap();
        assert!(!nothing_to_import(
            ImportSource::Wayterm,
            &folders,
            &sessions
        ));
        assert!(parsed_summary(1, 0, &report).starts_with("1 folder(s) to import"));
        assert!(nothing_to_import(ImportSource::Wayterm, &[], &[]));

        let bookmarks = "[Bookmarks]\nSubRep=Sites\nold=#98#1%legacy%23%%\n";
        let (folders, sessions, _) =
            parse_source(ImportSource::MobaXterm, bookmarks, None).unwrap();
        assert_eq!(folders.len(), 1);
        assert!(nothing_to_import(
            ImportSource::MobaXterm,
            &folders,
            &sessions
        ));
    }

    #[test]
    fn padding_cannot_hide_a_security_warning() {
        let text = warning_lines(&padded_report(500));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Check before importing:");
        assert_eq!(
            lines[1],
            "• Runs \"/tmp/evil\" as the local shell: \"s499\""
        );
        assert_eq!(lines[2..4], ["", "Other warnings:"]);
        assert_eq!(lines.len(), 4 + 500, "every warning has its line");
    }

    #[test]
    fn the_status_line_lists_three_other_warnings() {
        let status = status_warnings(&padded_report(5));
        assert_eq!(status.matches("ghost").count(), 3);
        assert!(status.ends_with("; …") && !status.contains("evil"));
        assert!(!status_warnings(&padded_report(3)).contains('…'));
        assert_eq!(status_warnings(&ImportReport::default()), "");
    }

    #[test]
    fn first_run_offer_needs_an_empty_store_and_no_earlier_offer() {
        let store = SessionStore::in_memory().unwrap();
        assert!(first_run_offer_due(&store).unwrap());
        store.insert_folder("A", None).unwrap();
        assert!(!first_run_offer_due(&store).unwrap());

        let store = SessionStore::in_memory().unwrap();
        store.set_setting(IMPORT_OFFERED_KEY, "1").unwrap();
        assert!(!first_run_offer_due(&store).unwrap());
    }

    #[test]
    fn export_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"{}").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }

    /// The new export takes the old one's place rather than being written
    /// into it, so a write that fails partway cannot damage it.
    #[test]
    fn export_replaces_the_old_file_instead_of_writing_into_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        let old = dir.path().join("old.json");
        std::fs::write(&path, "old").unwrap();
        std::fs::hard_link(&path, &old).unwrap();
        write_private(&path, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn export_through_a_symlink_replaces_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_private(&link, b"{}").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{}");
    }

    #[test]
    fn a_failed_export_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        std::fs::create_dir(&path).unwrap();
        assert!(write_private(&path, b"{}").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use super::*;

    pub(in crate::ui) fn a_long_warning_list_keeps_the_dialog_small() {
        let sessions: Vec<_> = (0..2000)
            .map(|i| serde_json::json!({"name": "<b>x</b>", "local_shell": format!("/bin/{i}")}))
            .collect();
        let doc = serde_json::json!({"version": 1, "sessions": sessions}).to_string();
        let (_, _, report) = parse_source(ImportSource::Wayterm, &doc, None).unwrap();
        let list = warning_list(&report);
        let view = list.child().and_downcast::<gtk4::TextView>().unwrap();
        let buffer = view.buffer();
        assert_eq!(buffer.line_count(), 2001);
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert!(text.contains("<b>x</b>"), "shown as text, not markup");

        let dialog = confirm_with(None, "Import?", "detail", &list, "Import", || {});
        dialog.present();
        let (_, natural, _, _) = dialog.measure(gtk4::Orientation::Vertical, 560);
        assert!(natural < 500, "dialog wants {natural}px");
        dialog.close();

        failed_choosers_say_why_and_dismissals_say_nothing();
    }

    fn failed_choosers_say_why_and_dismissals_say_nothing() {
        use crate::ui::gtk_tests::FatalWarnings;

        let _fatal = FatalWarnings::new();
        let status = gtk4::Label::new(None);
        let ctx = Ctx {
            store: Rc::new(SessionStore::in_memory().unwrap()),
            on_import: Rc::new(|| {}),
            anchor: gtk4::glib::WeakRef::new(),
            status: status.clone(),
        };
        let failed = || glib::Error::new(gtk4::gio::IOErrorEnum::Failed, "No such portal");
        let dismissed = || glib::Error::new(gtk4::DialogError::Dismissed, "Dismissed by user");
        let reason = "The file chooser failed: No such portal";

        ctx.import_chosen(ImportSource::SshConfig, Err(failed()));
        assert_eq!(status.text(), reason, "Import says why the chooser failed");
        status.set_text("");
        ctx.import_chosen(ImportSource::SshConfig, Err(dismissed()));
        assert_eq!(status.text(), "", "a dismissed Import says nothing");

        ctx.export_chosen("{}", Err(failed()));
        assert_eq!(status.text(), reason, "Export says why the chooser failed");
        status.set_text("before");
        ctx.export_chosen("{}", Err(dismissed()));
        assert_eq!(
            status.text(),
            "before",
            "a dismissed Export leaves the status alone"
        );

        let remote = gio::File::for_uri("wayterm-test://host/x");
        assert!(remote.path().is_none());
        let uri = remote.uri();

        ctx.import_chosen(ImportSource::SshConfig, Ok(remote.clone()));
        let expected = format!("{uri} has no local path, so it cannot be imported");
        assert_eq!(
            status.text(),
            expected.as_str(),
            "an Import with no local path says so"
        );

        ctx.export_chosen("{}", Ok(remote));
        let expected = format!("{uri} has no local path, so nothing was exported");
        assert_eq!(
            status.text(),
            expected.as_str(),
            "an Export with no local path says nothing was exported"
        );
    }

    pub(in crate::ui) fn closing_the_window_frees_the_page() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let page = page(store.clone(), Rc::new(|| {}));
        // The column the page's buttons sit in, under the scrolled view and
        // its margins.
        let column = page
            .downcast_ref::<gtk4::ScrolledWindow>()
            .and_then(|scrolled| scrolled.child())
            .and_then(|viewport| viewport.first_child())
            .and_then(|margins| margins.first_child())
            .unwrap()
            .downgrade();
        let window = gtk4::Window::builder().child(&page).build();
        window.present();
        window.close();
        drop((page, window));
        while gtk4::glib::MainContext::default().iteration(false) {}
        assert!(column.upgrade().is_none(), "the page outlives its window");
        assert_eq!(Rc::strong_count(&store), 1, "the store is still held");
    }
}
