//! Widget checks; they need a display and run from `ui::gtk_tests`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;

use super::open_files::SETTLE;
use super::*;
use crate::sftp::{DirEntry, Progress};

fn entry(name: &str, is_dir: bool) -> DirEntry {
    DirEntry {
        name: name.to_string(),
        size: 2048,
        modified: "2026-10-11 12:00".to_string(),
        permissions: "rw-r--r--".to_string(),
        is_dir,
    }
}

/// The listing shows every row under doc 07's columns; selection feeds
/// the toolbar rules, and a re-render (which clears the selection)
/// does not re-enter the state borrow.
pub(in crate::ui) fn listing_renders_and_selection_drives_toolbar() {
    let sidebar = SftpSidebar::new();
    let inner = &sidebar.inner;
    let titles: Vec<String> = (0..inner.widgets.column_view.columns().n_items())
        .filter_map(|index| inner.widgets.column_view.columns().item(index))
        .filter_map(|column| column.downcast::<gtk4::ColumnViewColumn>().ok())
        .filter_map(|column| column.title().map(|title| title.to_string()))
        .collect();
    assert_eq!(titles, ["Name", "Size", "Modified", "Permissions"]);

    inner.state.borrow_mut().attach();
    inner
        .state
        .borrow_mut()
        .set_listing("/home/u", &[entry("docs", true), entry("a.txt", false)]);
    inner.render();
    assert_eq!(inner.widgets.rows.n_items(), 3, "`..`, docs, a.txt");

    inner.widgets.selection.set_selected(2);
    assert_eq!(
        inner.state.borrow().selected_path().as_deref(),
        Some("/home/u/a.txt")
    );
    assert!(inner.widgets.buttons.download.is_sensitive());

    inner.widgets.selection.set_selected(0);
    assert_eq!(inner.state.borrow().selected_path(), None);
    assert!(!inner.widgets.buttons.download.is_sensitive());

    inner.widgets.selection.set_selected(2);
    inner.render();
    assert_eq!(inner.state.borrow().selected_path(), None);
    assert!(!inner.widgets.buttons.download.is_sensitive());
}

fn visible_columns(sidebar: &SftpSidebar) -> Vec<Column> {
    let columns = &sidebar.inner.widgets.columns;
    let shown = columns.iter().filter(|(_, column, _)| column.is_visible());
    shown.map(|(column, _, _)| *column).collect()
}

/// Every header carries the menu of optional columns. Unticking one
/// hides it, stores the choice, and reaches another tab's sidebar when
/// that is shown.
pub(in crate::ui) fn the_header_menu_picks_the_columns() {
    let saved = Rc::new(RefCell::new(None));
    save_columns_with({
        let saved = saved.clone();
        move |columns| *saved.borrow_mut() = Some(columns.to_setting())
    });
    install_columns(Columns::ALL);
    let sidebar = SftpSidebar::new();
    let other = SftpSidebar::new();
    let inner = &sidebar.inner;
    let view_columns = inner.widgets.column_view.columns();
    for index in 0..view_columns.n_items() {
        let column = view_columns
            .item(index)
            .and_downcast::<gtk4::ColumnViewColumn>();
        let menu = column.and_then(|column| column.header_menu());
        assert_eq!(menu.map(|menu| menu.n_items()), Some(3), "column {index}");
    }
    assert_eq!(visible_columns(&sidebar), Column::ALL);

    let permissions = &inner.widgets.columns[2].2;
    assert_eq!(permissions.name(), "permissions");
    permissions.change_state(&false.to_variant());
    assert_eq!(visible_columns(&sidebar), [Column::Size, Column::Modified]);
    assert_eq!(permissions.state(), Some(false.to_variant()));
    assert_eq!(saved.borrow().as_deref(), Some("size,modified"));

    assert_eq!(visible_columns(&other), Column::ALL, "not in view yet");
    other.show();
    assert_eq!(visible_columns(&other), [Column::Size, Column::Modified]);

    permissions.change_state(&true.to_variant());
    assert_eq!(visible_columns(&sidebar), Column::ALL);
    assert_eq!(saved.borrow().as_deref(), Some("size,modified,permissions"));
    save_columns_with(|_| {});
}

/// Run the main loop until `rx` has a command (the sidebar sends from
/// idle and reply futures).
fn next_command(rx: &mut mpsc::Receiver<SftpCommand>) -> SftpCommand {
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(command) = rx.try_recv() {
            return command;
        }
        assert!(std::time::Instant::now() < deadline, "no command was sent");
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn settle() {
    let context = glib::MainContext::default();
    while context.iteration(false) {}
}

/// Run the main loop until `done`, or for as long as a save takes to
/// be noticed and looked at several times over.
fn spin(done: impl Fn() -> bool) {
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + SETTLE * 5;
    while !done() && std::time::Instant::now() < deadline {
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A sidebar over a fake task, its opened files' copies under `root`.
fn editing_sidebar(root: &Path) -> (SftpSidebar, mpsc::Receiver<SftpCommand>) {
    let (tx, rx) = mpsc::channel(8);
    let sidebar = SftpSidebar::new();
    let client = SftpClient::from_parts(tx, tokio_util::sync::CancellationToken::new());
    sidebar.attach_client(client);
    let copies = Some(root.join("sftp-edit"));
    sidebar.inner.open_files.root.replace(copies);
    (sidebar, rx)
}

fn expect_download(rx: &mut mpsc::Receiver<SftpCommand>) -> (PathBuf, Reply) {
    match next_command(rx) {
        SftpCommand::Download {
            local_path, reply, ..
        } => (PathBuf::from(local_path), reply),
        _ => panic!("no download was sent"),
    }
}

fn expect_upload(rx: &mut mpsc::Receiver<SftpCommand>) -> (PathBuf, String, Reply) {
    match next_command(rx) {
        SftpCommand::Upload {
            local_path,
            remote_path,
            reply,
            ..
        } => (PathBuf::from(local_path), remote_path, reply),
        _ => panic!("no upload was sent"),
    }
}

type Reply = oneshot::Sender<Result<u64, String>>;

/// Open `/srv/notes.txt` from a listing by activating its row, serve
/// the download with `content`, and return the local copy.
fn open_notes(
    sidebar: &SftpSidebar,
    rx: &mut mpsc::Receiver<SftpCommand>,
    content: &[u8],
) -> PathBuf {
    let inner = &sidebar.inner;
    inner.state.borrow_mut().attach();
    inner
        .state
        .borrow_mut()
        .set_listing("/srv", &[entry("notes.txt", false)]);
    inner.render();
    inner
        .widgets
        .column_view
        .emit_by_name::<()>("activate", &[&1u32]);
    let (staged, reply) = expect_download(rx);
    assert!(
        inner.open_files.launched.borrow().is_empty(),
        "opened before it came"
    );
    std::fs::write(&staged, content).unwrap();
    reply.send(Ok(content.len() as u64)).unwrap();
    settle();
    assert!(!staged.exists(), "the download was not moved to the copy");
    let (local, ask) = inner.open_files.launched.borrow()[0].clone();
    assert!(!ask);
    local
}

/// Activating a file downloads it to a local copy and opens that; a
/// save of the copy is uploaded over the remote file, an untouched
/// copy is not, and the copy goes when the sidebar detaches.
pub(in crate::ui) fn an_opened_file_uploads_each_save() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    let local = open_notes(&sidebar, &mut rx, b"from the server");
    assert!(local.starts_with(tmp.path()) && local.ends_with("notes.txt"));
    assert_eq!(std::fs::read(&local).unwrap(), b"from the server");

    // An editor that saves by renaming a new file over the old one.
    let scratch = local.with_file_name("notes.txt~");
    std::fs::write(&scratch, b"edited in the editor").unwrap();
    std::fs::rename(&scratch, &local).unwrap();
    let (sent, remote, reply) = expect_upload(&mut rx);
    assert_eq!((sent, remote.as_str()), (local.clone(), "/srv/notes.txt"));
    reply.send(Ok(20)).unwrap();
    assert!(
        matches!(next_command(&mut rx), SftpCommand::Cd { .. }),
        "the listing shows the new size"
    );

    // Nothing changed since: the monitor's echoes upload nothing.
    spin(|| false);
    assert!(rx.try_recv().is_err());
    assert_eq!(inner.open_files.launched.borrow().len(), 1);

    sidebar.detach();
    assert!(!local.exists(), "the copy outlived the session");
    settle();
}

/// Opening a file again never loses a save: one not yet uploaded is
/// sent instead of downloaded over, and a download that fails leaves
/// the copy as it was.
pub(in crate::ui) fn opening_again_keeps_an_unsent_save() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    let local = open_notes(&sidebar, &mut rx, b"from the server");

    std::fs::write(&local, b"saved a moment ago").unwrap();
    inner.open_file("/srv/notes.txt".into(), false);
    let (sent, _, reply) = expect_upload(&mut rx);
    assert_eq!(sent, local);
    assert_eq!(std::fs::read(&local).unwrap(), b"saved a moment ago");
    assert_eq!(
        inner.open_files.launched.borrow().len(),
        2,
        "the copy is shown"
    );
    reply.send(Ok(18)).unwrap();
    assert!(matches!(next_command(&mut rx), SftpCommand::Cd { .. }));

    inner.open_file("/srv/notes.txt".into(), false);
    let (staged, reply) = expect_download(&mut rx);
    assert_ne!(staged, local, "downloaded straight into the copy");
    std::fs::write(&staged, b"half of").unwrap();
    reply.send(Err("connection lost".into())).unwrap();
    settle();
    assert_eq!(std::fs::read(&local).unwrap(), b"saved a moment ago");
    assert!(!staged.exists());
    assert_eq!(
        inner.open_files.launched.borrow().len(),
        2,
        "a failed download opens"
    );

    spin(|| false);
    assert!(rx.try_recv().is_err(), "nothing changed, nothing is sent");
    sidebar.detach();
    settle();
}

/// The sidebar replacing one whose session ended keeps its opened
/// files: a save made while there is no session is uploaded once the
/// new sidebar has a task, and the copies go with the new sidebar.
pub(in crate::ui) fn opened_files_survive_a_reconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, mut rx) = editing_sidebar(tmp.path());
    let local = open_notes(&old, &mut rx, b"from the server");

    let next = old.hand_over();
    drop(old);
    assert!(local.exists(), "the copy went with the old session");
    assert!(next.is_shown(), "a shown sidebar's replacement is shown");
    assert!(next.is_following(), "following did not carry over");

    std::fs::write(&local, b"saved while disconnected").unwrap();
    spin(|| next.inner.state.borrow().error.is_some());
    assert_eq!(
        next.inner.state.borrow().error.as_deref(),
        Some(NOT_CONNECTED)
    );

    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = tokio_util::sync::CancellationToken::new();
    next.attach_client(SftpClient::from_parts(tx, shutdown));
    next.inner.send_unsent_edits();
    let (sent, remote, reply) = expect_upload(&mut rx);
    assert_eq!((sent, remote.as_str()), (local.clone(), "/srv/notes.txt"));
    reply.send(Ok(24)).unwrap();
    assert!(matches!(next_command(&mut rx), SftpCommand::Cd { .. }));

    next.detach();
    assert!(!local.exists(), "the copy outlived the tab");
    settle();
}

/// A file whose download fails is not opened, and keeps no copy.
pub(in crate::ui) fn a_failed_open_leaves_no_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    inner.open_file("/srv/secret".into(), true);
    let (staged, reply) = expect_download(&mut rx);
    let dir = staged.with_extension("");
    assert!(dir.is_dir());
    std::fs::write(&staged, b"half of").unwrap();
    reply.send(Err("permission denied".into())).unwrap();
    settle();
    assert!(inner.open_files.launched.borrow().is_empty());
    assert!(inner.open_files.is_empty());
    assert!(!dir.exists() && !staged.exists(), "the failed copy stayed");
    assert!(inner.state.borrow().status.contains("permission denied"));
}

/// "Follow terminal directory" is the bottom row, ticked. Unticked, the
/// shell's moves leave the sidebar where it is; ticking it again
/// catches up with the shell.
pub(in crate::ui) fn follow_checkbox_toggles_following() {
    let sidebar = SftpSidebar::new();
    let inner = &sidebar.inner;
    assert_eq!(
        inner.widgets.container.last_child().as_ref(),
        Some(inner.widgets.follow_check.upcast_ref::<gtk4::Widget>())
    );
    assert!(inner.widgets.follow_check.is_active());
    assert!(sidebar.is_following());

    sidebar.follow_shell("/srv".into());
    assert_eq!(sidebar.path_text(), "/srv");

    inner.widgets.follow_check.set_active(false);
    assert!(!sidebar.is_following());
    sidebar.follow_shell("/var/log".into());
    assert_eq!(sidebar.path_text(), "/srv", "unticked: stays");

    sidebar.set_following(true);
    assert!(inner.widgets.follow_check.is_active());
    assert_eq!(sidebar.path_text(), "/var/log", "ticked: catches up");

    shell_reports_wait_for_one_listing();
}

/// While a listing is on its way, shell reports remember only the newest
/// directory and ask for it when that listing answers. A directory opened
/// by hand is asked for at once and not replaced by an older report.
fn shell_reports_wait_for_one_listing() {
    let (tx, mut rx) = mpsc::channel(8);
    let sidebar = SftpSidebar::new();
    sidebar.attach_client(SftpClient::from_parts(
        tx,
        tokio_util::sync::CancellationToken::new(),
    ));

    sidebar.follow_shell("/one".into());
    sidebar.follow_shell("/two".into());
    sidebar.follow_shell("/three".into());
    settle();
    let (path, first) = expect_listing(&mut rx);
    assert_eq!(path, "/one");
    assert!(rx.try_recv().is_err(), "queued a listing per report");

    first.send(Ok(Vec::new())).unwrap();
    settle();
    let (path, third) = expect_listing(&mut rx);
    assert_eq!(path, "/three", "not the newest directory remembered");
    third.send(Ok(Vec::new())).unwrap();
    settle();
    assert!(rx.try_recv().is_err(), "asked for an older report too");

    // An older report is dropped when the user opens a directory by hand.
    sidebar.follow_shell("/four".into());
    sidebar.follow_shell("/five".into());
    settle();
    let (path, four) = expect_listing(&mut rx);
    assert_eq!(path, "/four");
    assert!(
        rx.try_recv().is_err(),
        "/five asked for while /four is pending"
    );

    sidebar.inner.widgets.path_entry.set_text("/manual");
    sidebar
        .inner
        .widgets
        .path_entry
        .emit_by_name::<()>("activate", &[]);
    let (path, manual) = expect_listing(&mut rx);
    assert_eq!(path, "/manual", "the user's directory waited");

    four.send(Ok(Vec::new())).unwrap();
    manual.send(Ok(Vec::new())).unwrap();
    settle();
    assert!(
        rx.try_recv().is_err(),
        "an older shell report replaced the directory opened by hand"
    );
    sidebar.detach();
    settle();
}

/// A local tab's sidebar reads nothing until it is shown. Then it
/// lists the shell's directory from the real file task, takes a typed
/// path from where it is, opens a file where that is, follows the
/// shell, and says so once no shell is behind it.
pub(in crate::ui) fn a_local_sidebar_browses_this_machines_files() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("docs")).unwrap();
    std::fs::write(tmp.path().join("docs/notes.txt"), b"here").unwrap();
    let start = tmp.path().to_string_lossy().into_owned();
    let docs = format!("{start}/docs");

    let sidebar = SftpSidebar::local(false);
    let inner = &sidebar.inner;
    sidebar.attach_local_on_connect(&start);
    assert!(inner.attached.borrow().is_none(), "browsing unseen");
    assert_eq!(sidebar.path_text(), start);

    let names = || -> Vec<String> {
        let state = inner.state.borrow();
        state.rows.iter().map(|row| row.name.clone()).collect()
    };
    let listed = |path: &str| inner.state.borrow().path == path;
    sidebar.show();
    spin(|| listed(&start));
    assert_eq!(names(), [PARENT_ROW, "docs"]);

    inner.cd("./docs/".into());
    spin(|| listed(&docs));
    assert_eq!(sidebar.path_text(), docs);
    assert_eq!(names(), [PARENT_ROW, "notes.txt"]);

    inner
        .widgets
        .column_view
        .emit_by_name::<()>("activate", &[&1u32]);
    assert_eq!(
        *inner.open_files.launched.borrow(),
        [(tmp.path().join("docs/notes.txt"), false)]
    );
    assert!(inner.open_files.is_empty(), "a copy of a local file");

    inner
        .widgets
        .column_view
        .emit_by_name::<()>("activate", &[&0u32]);
    spin(|| listed(&start));
    assert_eq!(sidebar.path_text(), start);
    sidebar.follow_shell(docs.clone());
    spin(|| listed(&docs));
    assert_eq!(sidebar.path_text(), docs);

    sidebar.detach();
    inner.cd(start);
    assert_eq!(
        inner.state.borrow().error.as_deref(),
        Some(SHELL_NOT_RUNNING)
    );
    settle();
}

/// A sidebar detached mid-transfer shuts its task down and closes its
/// command channel, though the transfer's futures still hold the
/// sidebar.
pub(in crate::ui) fn detaching_mid_transfer_ends_the_task() {
    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let sidebar = SftpSidebar::new();
    sidebar.attach_client(SftpClient::from_parts(tx, shutdown.clone()));
    sidebar.inner.download("/srv/f".into(), "/tmp/f".into());
    let Ok(SftpCommand::Download { reply, .. }) = rx.try_recv() else {
        panic!("no download sent");
    };

    sidebar.detach();
    drop(sidebar);
    assert!(shutdown.is_cancelled(), "the task was not shut down");
    assert_eq!(
        rx.try_recv().err(),
        Some(mpsc::error::TryRecvError::Disconnected),
        "the transfer keeps the task alive"
    );
    drop(reply);
    let context = glib::MainContext::default();
    while context.iteration(false) {}
}

/// The bar and Cancel show only while a transfer runs, its result
/// replaces them, and neither progress nor the result moves the
/// selection.
pub(in crate::ui) fn the_progress_row_shows_only_while_transferring() {
    let (tx, mut rx) = mpsc::channel(8);
    let sidebar = SftpSidebar::new();
    let inner = &sidebar.inner;
    sidebar.attach_client(SftpClient::from_parts(
        tx,
        tokio_util::sync::CancellationToken::new(),
    ));
    inner.state.borrow_mut().attach();
    inner
        .state
        .borrow_mut()
        .set_listing("/srv", &[entry("a.txt", false)]);
    inner.render();
    settle();
    assert!(
        !inner.widgets.progress_row.is_visible(),
        "idle shows no bar"
    );
    assert!(
        !inner.widgets.status_label.is_visible(),
        "idle shows no status"
    );

    inner.widgets.selection.set_selected(1);
    inner.download("/srv/a.txt".into(), "/tmp/a.txt".into());
    let SftpCommand::Download {
        progress, reply, ..
    } = next_command(&mut rx)
    else {
        panic!("no download sent");
    };
    assert!(inner.widgets.progress_row.is_visible());
    assert!(!inner.widgets.status_label.is_visible());

    progress
        .try_send(Progress {
            transferred: 1024,
            total: 4096,
        })
        .unwrap();
    spin(|| inner.widgets.progress_bar.fraction() > 0.0);
    assert_eq!(
        inner.widgets.progress_bar.text().as_deref(),
        Some("Download a.txt — 1.0 KB / 4.0 KB")
    );
    assert_eq!(
        inner.widgets.selection.selected(),
        1,
        "a sample kept the selection"
    );

    reply.send(Err("permission denied".into())).unwrap();
    spin(|| inner.widgets.status_label.is_visible());
    assert!(
        !inner.widgets.progress_row.is_visible(),
        "the result took its place"
    );
    assert_eq!(
        inner.widgets.status_label.text(),
        "Download a.txt — failed: permission denied"
    );
    assert_eq!(
        inner.widgets.selection.selected(),
        1,
        "the result kept the selection"
    );
    settle();
}

/// Show `entries` as the listing of `path`.
fn show_listing(inner: &SidebarInner, path: &str, entries: &[DirEntry]) {
    inner.state.borrow_mut().set_listing(path, entries);
    inner.render();
}

/// The first widget of type `W` under `root` that `wanted` takes.
fn descendant<W: IsA<gtk4::Widget>>(root: &gtk4::Widget, wanted: &dyn Fn(&W) -> bool) -> Option<W> {
    if let Some(found) = root.downcast_ref::<W>().filter(|found| wanted(found)) {
        return Some(found.clone());
    }
    let mut child = root.first_child();
    while let Some(node) = child {
        if let Some(found) = descendant(&node, wanted) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

/// Once the prompt titled `title` is up, run `meanwhile`, type `typed`
/// into it, if anything, and press OK.
fn answer_prompt(
    title: &'static str,
    typed: Option<&'static str>,
    meanwhile: impl FnOnce() + 'static,
) {
    glib::idle_add_local_once(move || {
        let prompt = gtk4::Window::list_toplevels()
            .into_iter()
            .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
            .find(|window| window.is_visible() && window.title().as_deref() == Some(title))
            .expect("the prompt is up");
        meanwhile();
        let prompt = prompt.upcast_ref::<gtk4::Widget>();
        if let Some(typed) = typed {
            let entry = descendant::<gtk4::Entry>(prompt, &|_| true).expect("an entry");
            entry.set_text(typed);
        }
        let ok = |button: &gtk4::Button| button.label().as_deref() == Some("OK");
        descendant(prompt, &ok).expect("OK").emit_clicked();
    });
}

/// Rename, New folder, Upload and the row menu act in the directory
/// they were started in, though a listing replaces it meanwhile.
pub(in crate::ui) fn an_operation_stays_in_the_directory_it_was_started_in() {
    let (tx, mut rx) = mpsc::channel(8);
    let sidebar = SftpSidebar::new();
    let shutdown = tokio_util::sync::CancellationToken::new();
    sidebar.attach_client(SftpClient::from_parts(tx, shutdown));
    let window = gtk4::Window::new();
    window.set_child(Some(sidebar.widget()));
    window.present();
    let inner = &sidebar.inner;
    inner.state.borrow_mut().attach();
    let in_a = |is_dir| {
        show_listing(inner, "/a", &[entry("x", is_dir)]);
        inner.widgets.selection.set_selected(1);
    };
    let move_to_b = || {
        let inner = Rc::clone(inner);
        move || show_listing(&inner, "/b", &[entry("x", false)])
    };
    let mut sent = Vec::new();

    in_a(false);
    answer_prompt("Rename", Some("y"), move_to_b());
    inner.rename_selected();
    let SftpCommand::Rename { from, to, .. } = next_command(&mut rx) else {
        panic!("no rename was sent");
    };
    sent.push(format!("rename {from} to {to}"));

    in_a(false);
    answer_prompt("New Folder", Some("y"), move_to_b());
    inner.mkdir();
    let SftpCommand::Mkdir { path, .. } = next_command(&mut rx) else {
        panic!("no folder was asked for");
    };
    sent.push(format!("mkdir {path}"));

    in_a(false);
    let picked = inner.upload_answer();
    move_to_b()();
    let files = gio::ListStore::new::<gio::File>();
    files.append(&gio::File::for_path("/local/notes.txt"));
    picked(Ok(files.upcast()));
    let (_, remote, _) = expect_upload(&mut rx);
    sent.push(format!("upload to {remote}"));

    // The menu of a directory: Open lists it.
    // The unanswered commands above render once more, which would drop
    // the selection.
    settle();
    in_a(true);
    inner.show_row_menu(1.0, 1.0);
    move_to_b()();
    // The one that hangs off the listing; the column headers have their own.
    let row_menu = |menu: &gtk4::PopoverMenu| {
        let parent = menu.parent();
        parent.is_some_and(|parent| parent.is::<gtk4::ScrolledWindow>())
    };
    let menu = descendant(sidebar.widget(), &row_menu).expect("the menu");
    menu.activate_action("row.open", None).expect("Open");
    let path = loop {
        // The failed rename and folder above may have asked for listings.
        if let SftpCommand::Cd { path, .. } = next_command(&mut rx) {
            break path;
        }
    };
    sent.push(format!("open {path}"));

    assert_eq!(
        sent,
        [
            "rename /a/x to /a/y",
            "mkdir /a/y",
            "upload to /a/notes.txt",
            "open /a/x",
        ]
    );
    window.destroy();
    sidebar.detach();
    settle();
}

/// The next command that is not a listing.
fn next_transfer(rx: &mut mpsc::Receiver<SftpCommand>) -> SftpCommand {
    loop {
        match next_command(rx) {
            SftpCommand::Cd { .. } => {}
            command => return command,
        }
    }
}

/// A transfer into a file that another one is writing waits for it: two
/// at once would each truncate it and mix their blocks.
pub(in crate::ui) fn one_transfer_at_a_time_writes_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    inner.state.borrow_mut().attach();
    let paths = ["/x/config.yml", "/y/config.yml", "/x/other.yml"].map(String::from);
    inner.queue_uploads("/srv", paths.to_vec());
    inner.download("/srv/a".into(), "/tmp/t".into());
    inner.download("/srv/b".into(), "/tmp/t".into());

    let (first, _, first_reply) = expect_upload(&mut rx);
    assert_eq!(first, Path::new("/x/config.yml"));
    let (second, _, second_reply) = expect_upload(&mut rx);
    assert_eq!(second, Path::new("/x/other.yml"));
    let (_, download_reply) = expect_download(&mut rx);
    assert!(rx.try_recv().is_err(), "a second writer was started");

    // The waiting one goes once the writer ends, however it ends.
    first_reply.send(Ok(1)).unwrap();
    let SftpCommand::Upload {
        local_path,
        remote_path,
        reply: waited_reply,
        ..
    } = next_transfer(&mut rx)
    else {
        panic!("the waiting upload was not sent");
    };
    assert_eq!(
        (local_path.as_str(), remote_path.as_str()),
        ("/y/config.yml", "/srv/config.yml")
    );
    download_reply.send(Err("cancelled".into())).unwrap();
    let SftpCommand::Download {
        remote_path, reply, ..
    } = next_transfer(&mut rx)
    else {
        panic!("the waiting download was not sent");
    };
    assert_eq!(remote_path, "/srv/b");

    // With the session gone, what still waits ends without being sent.
    inner.download("/srv/c".into(), "/tmp/t".into());
    sidebar.detach();
    drop((second_reply, waited_reply, reply));
    settle();
    assert_eq!(inner.state.borrow().error.as_deref(), Some(NOT_CONNECTED));
    assert!(inner.writers.borrow().is_empty(), "a file stayed taken");
}

type Listing = oneshot::Sender<Result<Vec<DirEntry>, String>>;

fn expect_listing(rx: &mut mpsc::Receiver<SftpCommand>) -> (String, Listing) {
    match next_command(rx) {
        SftpCommand::Cd { path, reply } => (path, reply),
        _ => panic!("no listing was asked for"),
    }
}

/// A listing that answers while a path is being typed leaves the path
/// bar alone. Enter, or going by the listing, hands it back.
pub(in crate::ui) fn a_listing_leaves_a_typed_path_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    let bar = &inner.widgets.path_entry;
    let docs = || vec![entry("docs", true)];
    inner.cd("/srv".into());
    expect_listing(&mut rx).1.send(Ok(docs())).unwrap();
    settle();
    assert_eq!(bar.text(), "/srv");

    inner.refresh();
    let (_, pending) = expect_listing(&mut rx);
    bar.set_text("/srv/do");
    pending.send(Ok(docs())).unwrap();
    settle();
    assert_eq!(bar.text(), "/srv/do", "the typed path was replaced");

    bar.emit_by_name::<()>("activate", &[]);
    let (path, reply) = expect_listing(&mut rx);
    assert_eq!(path, "/srv/do");
    reply.send(Err("no such file".into())).unwrap();
    settle();
    assert_eq!(bar.text(), "/srv", "back to the directory shown");

    bar.set_text("/half");
    inner
        .widgets
        .column_view
        .emit_by_name::<()>("activate", &[&1u32]);
    expect_listing(&mut rx).1.send(Ok(docs())).unwrap();
    settle();
    assert_eq!(bar.text(), "/srv/docs");
    sidebar.detach();
    settle();
}

/// OK on a name left as it was renames nothing, spaces at its ends and
/// all; nor does a name that only gained some.
pub(in crate::ui) fn an_unedited_name_is_not_renamed() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    inner.state.borrow_mut().attach();
    for (name, typed) in [(" notes ", None), ("plain", Some("plain "))] {
        show_listing(inner, "/srv", &[entry(name, false)]);
        inner.widgets.selection.set_selected(1);
        answer_prompt("Rename", typed, || {});
        inner.rename_selected();
        settle();
        if let Ok(SftpCommand::Rename { from, to, .. }) = rx.try_recv() {
            panic!("renamed {from:?} to {to:?}");
        }
    }
    sidebar.detach();
    settle();
}

/// Drop `uris` on the listing as text, as some file managers do.
fn drop_uris(inner: &SidebarInner, uris: &str) -> bool {
    let controllers = inner.widgets.column_view.observe_controllers();
    let takes_text = |target: &gtk4::DropTarget| {
        let formats = target.formats();
        formats.is_some_and(|formats| formats.contains_type(glib::Type::STRING))
    };
    let target = controllers
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|controller| controller.downcast::<gtk4::DropTarget>().ok())
        .find(takes_text)
        .expect("a target for text");
    let value = glib::BoxedValue(uris.to_value());
    target.emit_by_name("drop", &[&value, &0.0_f64, &0.0_f64])
}

/// On a jumped tab the panel keeps saying why there is no SFTP, whatever
/// is typed into its path bar or dropped on it.
pub(in crate::ui) fn a_jumped_tab_keeps_its_notice() {
    let sidebar = SftpSidebar::new();
    let inner = &sidebar.inner;
    sidebar.show_jump_placeholder();
    let notice = || inner.widgets.error_label.text().to_string();
    assert_eq!(notice(), JUMPED_UNAVAILABLE);

    inner.widgets.path_entry.set_text("/srv");
    inner.widgets.path_entry.emit_by_name::<()>("activate", &[]);
    assert_eq!(notice(), JUMPED_UNAVAILABLE, "after a path");

    drop_uris(inner, "file:///x/notes.txt\r\n");
    settle();
    assert_eq!(notice(), JUMPED_UNAVAILABLE, "after a drop");

    jumped_placeholder_keeps_only_unsent_copies();
}

/// A tab that reconnects through a jump host keeps a copy holding edits the
/// server lacks, names it and its copy beside the jump notice, and uploads
/// it once a later session without a jump host gives it a client. A copy
/// with nothing unsent goes.
fn jumped_placeholder_keeps_only_unsent_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, mut old_rx) = editing_sidebar(tmp.path());
    let kept = open_notes(&old, &mut old_rx, b"from the server");

    // A second opened file, with nothing unsent in its copy.
    let inner = &old.inner;
    inner
        .state
        .borrow_mut()
        .set_listing("/srv", &[entry("clean.txt", false)]);
    inner.render();
    inner
        .widgets
        .column_view
        .emit_by_name::<()>("activate", &[&1u32]);
    let (staged, reply) = expect_download(&mut old_rx);
    std::fs::write(&staged, b"clean").unwrap();
    reply.send(Ok(5)).unwrap();
    settle();
    let clean = old
        .inner
        .open_files
        .launched
        .borrow()
        .last()
        .map(|(path, _)| path.clone())
        .expect("the second file launched");
    assert_ne!(clean, kept);

    // The session drops without clearing opened files, and an edit lands.
    old.inner.attached.take();
    std::fs::write(&kept, b"saved with no session").unwrap();

    let next = old.hand_over();
    drop(old);
    next.show_jump_placeholder();
    settle();

    let label = &next.inner.widgets.error_label;
    let notice = label.text().to_string();
    assert!(
        label.is_visible() && notice.contains(JUMPED_UNAVAILABLE),
        "{notice}"
    );
    assert!(notice.contains("notes.txt"), "{notice}");
    assert!(
        notice.contains(&kept.to_string_lossy().into_owned()),
        "the copy's path is not named: {notice}"
    );
    assert!(kept.exists(), "the unsent copy was removed");
    assert!(!clean.exists(), "a copy with nothing unsent stayed");

    // A later session without a jump host attaches and sends the edit.
    let (tx, mut rx) = mpsc::channel(8);
    next.attach_client(SftpClient::from_parts(
        tx,
        tokio_util::sync::CancellationToken::new(),
    ));
    next.inner.state.borrow_mut().attach();
    next.inner.render();
    next.inner.send_unsent_edits();
    let (sent, remote, reply) = expect_upload(&mut rx);
    assert_eq!(sent, kept);
    assert_eq!(remote, "/srv/notes.txt");
    reply.send(Ok(20)).unwrap();
    expect_listing(&mut rx).1.send(Ok(Vec::new())).unwrap();
    settle();
    let notice = next.inner.widgets.error_label.text().to_string();
    assert!(!notice.contains(JUMPED_UNAVAILABLE), "{notice}");
    assert!(!notice.contains("notes.txt"), "{notice}");

    next.detach();
    assert!(!kept.exists(), "the copy outlived the tab");
    settle();
}

/// Once the panel knows where `.` is, a file opened under a second
/// spelling of its path goes into the copy it has, and saves go to the
/// spelling the copy was last read from.
pub(in crate::ui) fn one_file_has_one_copy_however_it_is_spelled() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    inner.start_dir.replace(Some(StartDir {
        path: "/home/u".into(),
        link: None,
    }));
    let serve = |rx: &mut mpsc::Receiver<SftpCommand>, content: &str| {
        let (staged, reply) = expect_download(rx);
        std::fs::write(&staged, content).unwrap();
        reply.send(Ok(content.len() as u64)).unwrap();
        settle();
        staged
    };
    inner.open_file("./a".into(), false);
    let first = serve(&mut rx, "one");
    inner.open_file("/home/u/a".into(), false);
    let second = serve(&mut rx, "two");
    assert_eq!(second, first, "a second copy was made");

    let local = inner.open_files.launched.borrow()[1].0.clone();
    assert_eq!(std::fs::read_to_string(&local).unwrap(), "two");
    std::fs::write(&local, "edited").unwrap();
    let (_, remote, reply) = expect_upload(&mut rx);
    assert_eq!(remote, "/home/u/a");
    drop(reply);

    // Nor do two transfers write one file under two spellings.
    settle();
    inner.queue_uploads(".", vec!["/x/b".into()]);
    inner.queue_uploads("/home/u", vec!["/y/b".into()]);
    let (sent, _, _reply) = expect_upload(&mut rx);
    assert_eq!(sent, Path::new("/x/b"));
    assert!(rx.try_recv().is_err(), "a second writer of b");
    sidebar.detach();
    settle();
}

/// A server that starts SFTP elsewhere than the login's directory has two
/// files where the names alone say one.
pub(in crate::ui) fn the_server_says_where_relative_paths_start() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    inner.start_dir.replace(Some(StartDir {
        path: "/home/u".into(),
        link: None,
    }));
    inner.client().unwrap().tell_start_dir("/srv/data");
    let mut open = |path: &str| {
        inner.open_file(path.into(), false);
        let (staged, reply) = expect_download(&mut rx);
        std::fs::write(&staged, "text").unwrap();
        reply.send(Ok(4)).unwrap();
        settle();
        staged
    };
    let relative = open("./a");
    assert_ne!(open("/home/u/a"), relative, "two files share a copy");
    assert_eq!(open("/srv/data/a"), relative, "one file got a second copy");
    sidebar.detach();
    settle();
}

/// A copy that cannot be watched once a new sidebar takes it over is
/// kept, and the panel says its saves are no longer uploaded until the
/// file is opened again and can be watched.
pub(in crate::ui) fn a_copy_that_cannot_be_watched_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, mut rx) = editing_sidebar(tmp.path());
    let local = open_notes(&old, &mut rx, b"from the server");
    std::fs::write(&local, b"not yet uploaded").unwrap();
    // Two reconnects in a row, neither able to watch.
    let takes_over = |old: &SftpSidebar| {
        let next = SftpSidebar::new();
        next.inner.open_files.unwatchable.set(true);
        next.inner.adopt_open_files(&old.inner);
        old.detach();
        assert!(local.exists(), "the copy was removed");
        next
    };
    let next = takes_over(&takes_over(&old));
    let inner = &next.inner;
    let said = || {
        let label = &inner.widgets.error_label;
        let text = label.text();
        label.is_visible() && text.contains("notes.txt") && text.contains("no longer uploaded")
    };
    assert!(said(), "nothing says the saves are not uploaded");

    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = tokio_util::sync::CancellationToken::new();
    next.attach_client(SftpClient::from_parts(tx, shutdown));
    let listed = |rx: &mut mpsc::Receiver<SftpCommand>| {
        let entries = vec![entry("notes.txt", false)];
        expect_listing(rx).1.send(Ok(entries)).unwrap();
        settle();
    };
    // What was saved before is still sent, and the notice stays.
    inner.send_unsent_edits();
    let (_, remote, reply) = expect_upload(&mut rx);
    assert_eq!(remote, "/srv/notes.txt");
    reply.send(Ok(16)).unwrap();
    listed(&mut rx);
    assert!(said());

    // Opened again, a save that lands during the download is sent, and
    // the copy stays though it still cannot be watched.
    inner.open_file("/srv/notes.txt".into(), false);
    let (staged, reply) = expect_download(&mut rx);
    std::fs::write(&staged, b"from the server").unwrap();
    std::fs::write(&local, b"saved meanwhile").unwrap();
    reply.send(Ok(15)).unwrap();
    let (sent, _, reply) = expect_upload(&mut rx);
    assert_eq!(std::fs::read(&sent).unwrap(), b"saved meanwhile");
    reply.send(Ok(15)).unwrap();
    listed(&mut rx);
    assert!(said());

    // Once it can be watched, saves are uploaded again.
    inner.open_files.unwatchable.set(false);
    inner.open_file("/srv/notes.txt".into(), false);
    let (staged, reply) = expect_download(&mut rx);
    std::fs::write(&staged, b"from the server").unwrap();
    reply.send(Ok(15)).unwrap();
    settle();
    assert!(!inner.widgets.error_label.is_visible());
    std::fs::write(&local, b"saved and watched").unwrap();
    let (_, _, reply) = expect_upload(&mut rx);
    drop(reply);

    next.detach();
    assert!(!local.exists(), "the copy outlived the tab");
    settle();
}

/// The transfers of a drop end one by one. While a listing is on its way
/// they ask for no more than one more between them.
pub(in crate::ui) fn finished_transfers_share_a_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    show_listing(inner, "/srv", &[]);
    inner.refresh();
    let (_, pending) = expect_listing(&mut rx);
    // Upload `count` files and answer each; what was listed meanwhile.
    let upload = |count: usize, rx: &mut mpsc::Receiver<SftpCommand>| {
        let files = (0..count).map(|n| format!("/local/f{n}")).collect();
        inner.queue_uploads("/srv", files);
        let mut listings = Vec::new();
        let mut uploaded = 0;
        while uploaded < count {
            match next_command(rx) {
                SftpCommand::Upload { reply, .. } => {
                    reply.send(Ok(1)).unwrap();
                    uploaded += 1;
                }
                SftpCommand::Cd { path, reply } => listings.push((path, reply)),
                _ => panic!("neither an upload nor a listing"),
            }
            settle();
        }
        while let Ok(command) = rx.try_recv() {
            match command {
                SftpCommand::Cd { path, reply } => listings.push((path, reply)),
                _ => panic!("not a listing"),
            }
            settle();
        }
        listings
    };

    let asked = upload(20, &mut rx).len();
    assert_eq!(asked, 0, "listings asked for while one was pending");
    pending.send(Ok(Vec::new())).unwrap();
    let (path, pending) = expect_listing(&mut rx);
    assert_eq!(path, "/srv");
    // Transfers that end while that one is pending need one more after it.
    let asked = upload(2, &mut rx).len();
    assert_eq!(asked, 0, "listings asked for while one was pending");
    pending.send(Ok(Vec::new())).unwrap();
    let (_, pending) = expect_listing(&mut rx);
    pending.send(Ok(Vec::new())).unwrap();
    settle();
    assert!(rx.try_recv().is_err(), "nothing ended since that listing");
    // With none pending, a transfer that ends is listed at once.
    assert_eq!(upload(1, &mut rx).len(), 1);

    chosen_files_without_a_local_path();
}

/// A chosen file with no local path (a network location) is named in the
/// panel's error line, and the chosen files that have one are uploaded.
fn chosen_files_without_a_local_path() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let local = tmp.path().join("kept.txt");
    std::fs::write(&local, b"contents").unwrap();

    let model = gio::ListStore::new::<gio::File>();
    let pathless = gio::File::for_uri("wayterm-test://host/x");
    assert!(pathless.path().is_none());
    model.append(&pathless);
    model.append(&gio::File::for_path(&local));

    sidebar.inner.upload_answer()(Ok(model.upcast()));
    settle();

    let (sent, _, reply) = expect_upload(&mut rx);
    assert_eq!(sent, local, "the file with a path was not uploaded");
    drop(reply);
    let label = &sidebar.inner.widgets.error_label;
    let said = label.text().to_string();
    assert!(label.is_visible(), "no error line for the skipped file");
    assert!(
        said.contains("wayterm-test://host/x") && said.contains("no local path"),
        "the error line does not name the file and why: {said}"
    );

    // A download to a file with no local path is skipped and named too.
    sidebar.inner.download_answer("/srv/remote.txt".into())(Ok(pathless));
    settle();
    let said = label.text().to_string();
    assert!(
        said.contains("wayterm-test://host/x") && said.contains("no local path"),
        "download: {said}"
    );
    assert!(
        rx.try_recv().is_err(),
        "a download went ahead without a path"
    );

    sidebar.detach();
    settle();
}

/// With several transfers running, Cancel stops the one the bar names.
pub(in crate::ui) fn cancel_stops_the_transfer_the_bar_names() {
    let tmp = tempfile::tempdir().unwrap();
    let (sidebar, mut rx) = editing_sidebar(tmp.path());
    let inner = &sidebar.inner;
    show_listing(inner, "/srv", &[]);
    inner.queue_uploads("/srv", vec!["/local/a".into(), "/local/b".into()]);
    let mut upload = || match next_transfer(&mut rx) {
        SftpCommand::Upload {
            transfer_id,
            progress,
            reply,
            ..
        } => (transfer_id, progress, reply),
        _ => panic!("not an upload"),
    };
    let (a, b) = (upload(), upload());
    // Samples from each in turn, as two running together send them.
    for progress in [&a.1, &b.1, &a.1] {
        let sample = Progress {
            transferred: 1,
            total: 2,
        };
        progress.try_send(sample).expect("room for a sample");
        settle();
    }

    let shown = inner.widgets.progress_bar.text().expect("a bar");
    assert!(shown.starts_with("Upload a"), "the bar says {shown}");
    inner.widgets.buttons.cancel.emit_clicked();
    match next_command(&mut rx) {
        SftpCommand::Cancel { transfer_id } => {
            assert_eq!(transfer_id, a.0, "not the one the bar names");
        }
        _ => panic!("no cancel"),
    }
    assert!(a.0 < b.0, "it is not the newest");
}

/// Dropping the last handle frees the sidebar, and with it the SFTP
/// task's command sender, so the task ends (doc 07 §Connection model).
pub(in crate::ui) fn a_dropped_sidebar_is_freed() {
    let local = SftpSidebar::local(false);
    local.attach_local_on_connect("/");
    for sidebar in [SftpSidebar::new(), SftpSidebar::hidden(), local] {
        let inner = Rc::downgrade(&sidebar.inner);
        drop(sidebar);
        assert!(
            inner.upgrade().is_none(),
            "the sidebar outlived its handles"
        );
    }
}
