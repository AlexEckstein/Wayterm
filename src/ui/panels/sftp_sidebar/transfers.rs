//! Uploads and downloads (doc 07 §Transfers): queueing one, mirroring its
//! progress and result, and the file choosers and drops that start them.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use tokio::sync::{mpsc, oneshot};

use super::{COMMAND_FAILED, SidebarInner, file_name, join_path, parse_uri_list};
use crate::sftp::{Progress, SftpCommand};
use crate::ui::widgets::chooser_answer;

/// How long a finished transfer's line stays; a failure's stays until the
/// next transfer.
const DONE_SHOWS_FOR: Duration = Duration::from_secs(5);

/// The file a transfer writes: whether it is on the server, and its path.
type Target = (bool, String);

/// The files being written, each with the transfers waiting their turn.
pub(super) type Writers = RefCell<HashMap<Target, VecDeque<Queued>>>;

/// What runs when a transfer ends, told whether it succeeded.
type OnDone = Box<dyn FnOnce(&Rc<SidebarInner>, bool)>;

/// A transfer as [`SidebarInner::run_transfer`] was asked for it.
pub(super) struct Queued {
    label: String,
    transfer: Transfer,
    on_done: OnDone,
}

/// A file transfer to queue.
pub(super) enum Transfer {
    Download { remote: String, local: String },
    Upload { local: String, remote: String },
}

impl Transfer {
    fn command(
        self,
        transfer_id: u64,
        progress: mpsc::Sender<Progress>,
        reply: oneshot::Sender<Result<u64, String>>,
    ) -> SftpCommand {
        match self {
            Self::Download { remote, local } => SftpCommand::Download {
                transfer_id,
                remote_path: remote,
                local_path: local,
                progress,
                reply,
            },
            Self::Upload { local, remote } => SftpCommand::Upload {
                transfer_id,
                local_path: local,
                remote_path: remote,
                progress,
                reply,
            },
        }
    }
}

impl SidebarInner {
    /// The local paths of `files`; each file without one is named in the
    /// error line, and the rest are returned to be transferred.
    pub(super) fn local_paths(&self, files: impl IntoIterator<Item = gio::File>) -> Vec<String> {
        let mut paths = Vec::new();
        let mut skipped = Vec::new();
        for file in files {
            if let Some(path) = file.path() {
                paths.push(path.to_string_lossy().into_owned());
            } else {
                skipped.push(format!("{} has no local path", file.uri()));
            }
        }
        if !skipped.is_empty() {
            self.set_error(&skipped.join("; "));
        }
        paths
    }

    /// Uploads from drops, as `GdkFileList` and as `text/uri-list`:
    /// gtk4-rs does not bind the one-target multi-type API.
    pub(super) fn connect_drops(self: &Rc<Self>) {
        self.accept_drops(gdk::FileList::static_type(), |inner, value| {
            value
                .get::<gdk::FileList>()
                .map(|list| inner.local_paths(list.files()))
                .unwrap_or_default()
        });
        self.accept_drops(glib::Type::STRING, |_, value| {
            value
                .get::<String>()
                .map(|text| parse_uri_list(&text))
                .unwrap_or_default()
        });
    }

    fn accept_drops(
        self: &Rc<Self>,
        kind: glib::Type,
        paths: fn(&SidebarInner, &glib::Value) -> Vec<String>,
    ) {
        let target = gtk4::DropTarget::new(kind, gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        target.connect_drop(move |_, value, _, _| {
            let Some(inner) = weak.upgrade() else {
                return false;
            };
            let paths = paths(&inner, value);
            if paths.is_empty() {
                return false;
            }
            inner.queue_uploads(&inner.current_dir(), paths);
            true
        });
        self.widgets.column_view.add_controller(target);
    }

    /// Upload local files into the directory `dir` (toolbar or drag-drop).
    pub(super) fn queue_uploads(self: &Rc<Self>, dir: &str, local_paths: Vec<String>) {
        if self.client().is_none() {
            return self.set_error(self.not_connected());
        }
        for local in local_paths {
            let name = file_name(&local);
            if name.is_empty() {
                continue;
            }
            let remote = join_path(dir, &name);
            self.run_transfer(
                format!("Upload {name}"),
                Transfer::Upload { local, remote },
                Self::refresh_after,
            );
        }
    }

    pub(super) fn download(self: &Rc<Self>, remote: String, local: String) {
        let label = format!("Download {}", file_name(&remote));
        self.run_transfer(
            label,
            Transfer::Download { remote, local },
            Self::refresh_after,
        );
    }

    /// A finished transfer changed what the listing shows. A drop of many
    /// files ends many, and the task answers in order: while a listing is
    /// on its way, only the need for one more is noted.
    pub(super) fn refresh_after(self: &Rc<Self>, succeeded: bool) {
        if !succeeded {
            return;
        }
        if self.listings_pending.get() > 0 {
            self.relist_wanted.set(true);
        } else {
            self.refresh();
        }
    }

    /// Queue a transfer and mirror its progress. One into a file that
    /// another is writing waits for it: two at once would each truncate
    /// the file and mix their blocks. `on_done` runs once, with whether
    /// it succeeded, also when it could not be queued.
    pub(super) fn run_transfer(
        self: &Rc<Self>,
        label: String,
        transfer: Transfer,
        on_done: impl FnOnce(&Rc<Self>, bool) + 'static,
    ) {
        let target = self.writes(&transfer);
        let queued = Queued {
            label,
            transfer,
            on_done: Box::new(on_done),
        };
        let mut writers = self.writers.borrow_mut();
        if let Some(waiting) = writers.get_mut(&target) {
            return waiting.push_back(queued);
        }
        writers.insert(target.clone(), VecDeque::new());
        drop(writers);
        self.start_transfer(target, queued);
    }

    /// The file `transfer` writes. A local tab's uploads write this
    /// machine's files, as downloads do.
    fn writes(&self, transfer: &Transfer) -> Target {
        match transfer {
            Transfer::Upload { remote, .. } => (!self.local, self.key_of(remote)),
            Transfer::Download { local, .. } => (false, local.clone()),
        }
    }

    /// The writer of `target` ended: start the next one waiting for it.
    fn writer_ended(self: &Rc<Self>, target: Target) {
        let next = self
            .writers
            .borrow_mut()
            .get_mut(&target)
            .and_then(VecDeque::pop_front);
        match next {
            Some(queued) => self.start_transfer(target, queued),
            None => _ = self.writers.borrow_mut().remove(&target),
        }
    }

    fn start_transfer(self: &Rc<Self>, target: Target, queued: Queued) {
        let Queued {
            label,
            transfer,
            on_done,
        } = queued;
        let Some(client) = self.client() else {
            self.set_error(self.not_connected());
            on_done(self, false);
            return self.writer_ended(target);
        };
        let id = client.next_transfer_id();
        let (progress, mut samples) = mpsc::channel::<Progress>(64);
        self.state.borrow_mut().begin_transfer(id, label);
        self.render_transfers();

        let unsent = self.request(
            |reply| transfer.command(id, progress, reply),
            move |inner, result: Result<u64, String>| {
                inner.state.borrow_mut().end_transfer(id, &result);
                inner.render_transfers();
                if result.is_ok() {
                    let expire = inner.weakly(move |inner, ()| {
                        inner.state.borrow_mut().expire_status(id);
                        inner.render_transfers();
                    });
                    glib::timeout_add_local_once(DONE_SHOWS_FOR, move || _ = expire(()));
                }
                on_done(inner, result.is_ok());
                inner.writer_ended(target);
            },
        );
        if let Some(ended) = unsent {
            // The command never reached the task: take the display back.
            return ended(self, Err(COMMAND_FAILED.to_string()));
        }

        // Dropped samples are fine; drain as fast as they come.
        let sidebar = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            while let Some(sample) = samples.recv().await {
                let mut state = sidebar.state.borrow_mut();
                state.on_progress(id, sample.transferred, sample.total);
                drop(state);
                sidebar.render_transfers();
            }
        });
    }

    pub(super) fn cancel_transfer(self: &Rc<Self>) {
        let target = self.state.borrow().cancel_target();
        if let Some(transfer_id) = target {
            self.send(SftpCommand::Cancel { transfer_id });
        }
    }

    /// Ask for local files and upload them into the current directory.
    pub(super) fn choose_upload_files(self: &Rc<Self>) {
        let Some(parent) = self.parent_window() else {
            return self.set_error("no window for the file chooser");
        };
        let dialog = gtk4::FileDialog::builder()
            .title("Upload files")
            .accept_label("Upload")
            .modal(true)
            .build();
        dialog.open_multiple(Some(&parent), gio::Cancellable::NONE, self.upload_answer());
    }

    /// What to do with the answer of the upload chooser.
    pub(super) fn upload_answer(
        self: &Rc<Self>,
    ) -> impl FnOnce(Result<gio::ListModel, glib::Error>) + 'static {
        let sidebar = Rc::clone(self);
        // The files go where the chooser was opened.
        let dir = self.current_dir();
        move |result| match chooser_answer(result) {
            Ok(Some(files)) => {
                let files = (0..files.n_items()).filter_map(|index| files.item(index));
                let files = files.filter_map(|object| object.downcast::<gio::File>().ok());
                let paths = sidebar.local_paths(files);
                if !paths.is_empty() {
                    sidebar.queue_uploads(&dir, paths);
                }
            }
            // Dismissed, like any cancel: nothing is uploaded.
            Ok(None) => {}
            Err(message) => sidebar.set_error(&message),
        }
    }

    /// Ask where to save the selected row, then download it.
    pub(super) fn choose_download_target(self: &Rc<Self>) {
        let Some((remote, name)) = self.selected_target() else {
            return;
        };
        let Some(parent) = self.parent_window() else {
            return self.set_error("no window for the file chooser");
        };
        let dialog = gtk4::FileDialog::builder()
            .title("Download")
            .accept_label("Download")
            .initial_name(name.as_str())
            .modal(true)
            .build();
        dialog.save(
            Some(&parent),
            gio::Cancellable::NONE,
            self.download_answer(remote),
        );
    }

    /// What to do with the answer of the download chooser.
    pub(super) fn download_answer(
        self: &Rc<Self>,
        remote: String,
    ) -> impl FnOnce(Result<gio::File, glib::Error>) + 'static {
        let sidebar = Rc::clone(self);
        move |result| match chooser_answer(result) {
            Ok(Some(file)) => {
                if let Some(local) = sidebar.local_paths([file]).into_iter().next() {
                    sidebar.download(remote, local);
                }
            }
            Ok(None) => {}
            Err(message) => sidebar.set_error(&message),
        }
    }
}
