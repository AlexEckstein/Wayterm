//! The display-free half of the session tree: its rows in display order, the
//! copy a clone inserts, and what a drag carries and may move.

use std::collections::HashSet;

use gtk4::glib;

use crate::store::SessionStore;
use crate::store::model::SessionConfig;
use crate::ui::icons::{FOLDER_ICON, session_type_icon};

/// One row of the tree, in display order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRow {
    pub id: i64,
    pub is_folder: bool,
    pub name: String,
    /// The stored icon name; `None` = `default_icon`.
    pub icon: Option<String>,
    pub default_icon: &'static str,
    pub parent_id: Option<i64>,
}

/// The whole tree depth-first: at each level folders first, then sessions,
/// each by `sort_order` then name. A folder or session that cannot be read is
/// left out, a folder with all it holds; the error is returned only when that
/// leaves nothing to list.
pub fn collect_rows(store: &SessionStore) -> rusqlite::Result<Vec<SessionRow>> {
    /// What a listing of folder `parent` gave, with the first error met
    /// noted in `failed`.
    fn readable<T>(
        listing: rusqlite::Result<(Vec<T>, Option<rusqlite::Error>)>,
        parent: Option<i64>,
        failed: &mut Option<rusqlite::Error>,
    ) -> Vec<T> {
        let (rows, error) = listing.unwrap_or_else(|err| {
            tracing::warn!(folder = ?parent, error = %err, "failed to load part of a folder");
            (Vec::new(), Some(err))
        });
        *failed = failed.take().or(error);
        rows
    }
    fn walk(
        store: &SessionStore,
        parent: Option<i64>,
        rows: &mut Vec<SessionRow>,
        failed: &mut Option<rusqlite::Error>,
    ) {
        for folder in readable(store.list_readable_folders(parent), parent, failed) {
            let id = folder.id;
            rows.push(SessionRow {
                id,
                is_folder: true,
                name: folder.name,
                icon: folder.icon,
                default_icon: FOLDER_ICON,
                parent_id: parent,
            });
            walk(store, Some(id), rows, failed);
        }
        for session in readable(store.list_readable_sessions(parent), parent, failed) {
            rows.push(SessionRow {
                id: session.id,
                is_folder: false,
                default_icon: session_type_icon(&session.session_type),
                name: session.name,
                icon: session.icon,
                parent_id: parent,
            });
        }
    }
    let (mut rows, mut failed) = (Vec::new(), None);
    walk(store, None, &mut rows, &mut failed);
    match failed {
        Some(err) if rows.is_empty() => Err(err),
        _ => Ok(rows),
    }
}

/// A copy of `config` to insert as a new session: same folder and
/// settings, named "`<name> (copy)`", without the id.
/// Keyring secrets are keyed on the session id and stay with the original.
pub fn cloned_session(config: &SessionConfig) -> SessionConfig {
    SessionConfig {
        id: 0,
        name: format!("{} (copy)", config.name),
        ..config.clone()
    }
}

/// What a tree drag carries. Its own GType, so only drags out of this
/// tree reach its drop targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, glib::Boxed)]
#[boxed_type(name = "WaytermTreeDrag")]
pub(super) enum Dragged {
    Session(i64),
    Folder(i64),
}

/// Whether moving `dragged` into `folder` (`None` = root) would change
/// anything: it is elsewhere, and a folder is not going into itself or
/// one of its sub-folders.
pub(super) fn can_move(store: &SessionStore, dragged: Dragged, folder: Option<i64>) -> bool {
    match dragged {
        Dragged::Session(id) => store
            .get_session(id)
            .is_ok_and(|config| config.folder_id != folder),
        Dragged::Folder(id) => {
            if !store
                .get_folder(id)
                .is_ok_and(|moved| moved.parent_id != folder)
            {
                return false;
            }
            // Walk up from the target; meeting `id` means a cycle.
            let mut seen = HashSet::new();
            let mut current = folder;
            while let Some(ancestor) = current {
                if ancestor == id || !seen.insert(ancestor) {
                    return false;
                }
                current = store.get_folder(ancestor).ok().and_then(|f| f.parent_id);
            }
            true
        }
    }
}

/// Move `dragged` into `folder` (`None` = root) in the store. False if the
/// store left a folder where it was: it is gone, or the move would make a
/// cycle.
pub(super) fn move_item(
    store: &SessionStore,
    dragged: Dragged,
    folder: Option<i64>,
) -> rusqlite::Result<bool> {
    match dragged {
        Dragged::Session(id) => store.get_session(id).and_then(|mut config| {
            config.folder_id = folder;
            store.update_session(&config).map(|()| true)
        }),
        Dragged::Folder(id) => store.move_folder(id, folder),
    }
}
