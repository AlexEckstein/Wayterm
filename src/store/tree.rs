//! Walks of the folders and sessions in the store, shared by the session
//! tree, the session dialog and key setup (doc 09).

use crate::store::SessionStore;
use crate::store::model::{Folder, SessionConfig};

/// Every folder in the store, nested ones included, in tree order (each
/// folder directly followed by its subfolders): the folder picker's source.
pub fn collect_folders(store: &SessionStore) -> rusqlite::Result<Vec<Folder>> {
    fn walk(
        store: &SessionStore,
        parent: Option<i64>,
        out: &mut Vec<Folder>,
    ) -> rusqlite::Result<()> {
        for folder in store.list_folders(parent)? {
            let id = folder.id;
            out.push(folder);
            walk(store, Some(id), out)?;
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(store, None, &mut out)?;
    Ok(out)
}

/// Every session in the store that can be read, across folders, in tree
/// order: the jump picker's source. (The store only lists one folder at a
/// time, so this walks the way the session tree does, into unreadable folders
/// too: a session needs only its own row to be connected through.)
pub fn collect_peer_sessions(store: &SessionStore) -> Vec<SessionConfig> {
    fn walk(store: &SessionStore, parent: Option<i64>, out: &mut Vec<SessionConfig>) {
        let failed = |err: rusqlite::Error| {
            tracing::warn!(folder = ?parent, error = %err, "failed to load part of a folder");
        };
        match store.list_folder_ids(parent) {
            Ok(folders) => {
                for folder in folders {
                    walk(store, Some(folder), out);
                }
            }
            Err(err) => failed(err),
        }
        match store.list_readable_sessions(parent) {
            Ok((sessions, _)) => out.extend(sessions),
            Err(err) => failed(err),
        }
    }
    let mut out = Vec::new();
    walk(store, None, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_peer_sessions_walks_every_folder() {
        let store = SessionStore::in_memory().expect("in-memory store");
        let folder = store.insert_folder("ops", None).expect("folder");
        let root = SessionConfig {
            name: "root-box".to_string(),
            ..Default::default()
        };
        store.insert_session(&root).expect("root session");
        let nested = SessionConfig {
            name: "nested-box".to_string(),
            folder_id: Some(folder),
            ..Default::default()
        };
        store.insert_session(&nested).expect("nested session");
        let peers = collect_peer_sessions(&store);
        let names: Vec<&str> = peers.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"root-box"), "root sessions: {names:?}");
        assert!(names.contains(&"nested-box"), "nested sessions: {names:?}");
    }
}
