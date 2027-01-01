//! The display-free half of the session tree: row collection, icons and moves.

use crate::store::SessionStore;
use crate::store::model::{AuthMethod, SessionConfig, SessionHostKey, SessionType};

use super::{
    Dragged, SessionRow, can_move, cloned_session, collect_peer_sessions, collect_rows,
    delete_with_secrets, folder_name, keep_jump_host, move_item,
};

#[test]
fn collect_rows_empty_store() {
    let store = SessionStore::in_memory().unwrap();
    assert!(collect_rows(&store).unwrap().is_empty());
}

#[test]
fn collect_rows_hierarchy_and_order() {
    let store = SessionStore::in_memory().unwrap();

    let folder_a = store.insert_folder("A", None).unwrap();
    let folder_b = store.insert_folder("B", Some(folder_a)).unwrap();
    store
        .update_folder(folder_b, "B", Some("network-server-symbolic"))
        .unwrap();

    let s1 = SessionConfig {
        name: "s1".to_string(),
        session_type: SessionType::SSH,
        folder_id: Some(folder_a),
        ..Default::default()
    };
    let s1_id = store.insert_session(&s1).unwrap();

    let s2 = SessionConfig {
        name: "s2".to_string(),
        session_type: SessionType::VNC,
        icon: Some("wayterm-homelab".to_string()),
        ..Default::default()
    };
    let s2_id = store.insert_session(&s2).unwrap();

    let rows = collect_rows(&store).unwrap();
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, [folder_a, folder_b, s1_id, s2_id]);

    assert_eq!(
        rows,
        vec![
            SessionRow {
                id: folder_a,
                is_folder: true,
                name: "A".to_string(),
                icon: None,
                default_icon: "wayterm-folder-symbolic",
                parent_id: None,
            },
            SessionRow {
                id: folder_b,
                is_folder: true,
                name: "B".to_string(),
                icon: Some("network-server-symbolic".to_string()),
                default_icon: "wayterm-folder-symbolic",
                parent_id: Some(folder_a),
            },
            SessionRow {
                id: s1_id,
                is_folder: false,
                name: "s1".to_string(),
                icon: None,
                default_icon: "wayterm-server-symbolic",
                parent_id: Some(folder_a),
            },
            SessionRow {
                id: s2_id,
                is_folder: false,
                name: "s2".to_string(),
                icon: Some("wayterm-homelab".to_string()),
                default_icon: "wayterm-remote-desktop-symbolic",
                parent_id: None,
            },
        ]
    );
}

#[test]
fn collect_rows_sorts_folders_then_sessions_at_each_level() {
    let store = SessionStore::in_memory().unwrap();

    let root_session = store
        .insert_session(&SessionConfig {
            name: "root-session".to_string(),
            session_type: SessionType::SSH,
            ..Default::default()
        })
        .unwrap();
    let folder_z = store.insert_folder("Z", None).unwrap();
    let folder_a = store.insert_folder("A", None).unwrap();
    let child_session = store
        .insert_session(&SessionConfig {
            name: "child-session".to_string(),
            session_type: SessionType::LocalShell,
            folder_id: Some(folder_a),
            ..Default::default()
        })
        .unwrap();
    let child_folder = store.insert_folder("Child", Some(folder_a)).unwrap();

    let rows = collect_rows(&store).unwrap();
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();

    assert_eq!(
        ids,
        [
            folder_a,
            child_folder,
            child_session,
            folder_z,
            root_session
        ]
    );

    let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    assert_eq!(names, ["A", "Child", "child-session", "Z", "root-session",]);
}

/// A session saved through one connection is there for the next launch.
#[test]
fn session_persists_across_fresh_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("wayterm.db");

    let store_a = SessionStore::open(&db_path).unwrap();
    let folder_id = store_a.insert_folder("Work", None).unwrap();
    let session = SessionConfig {
        name: "prod-db".to_string(),
        session_type: SessionType::SSH,
        folder_id: Some(folder_id),
        host: Some("db.prod.lan".to_string()),
        port: Some(22),
        username: Some("admin".to_string()),
        auth_method: Some(crate::store::model::AuthMethod::Key),
        ..Default::default()
    };
    let id = store_a.insert_session(&session).unwrap();

    let store_b = SessionStore::open(&db_path).unwrap();
    let loaded = store_b.get_session(id).unwrap();
    assert_eq!(loaded.name, "prod-db");
    assert_eq!(loaded.session_type, SessionType::SSH);
    assert_eq!(loaded.folder_id, Some(folder_id));
    assert_eq!(loaded.host, Some("db.prod.lan".to_string()));
    assert_eq!(
        loaded.auth_method,
        Some(crate::store::model::AuthMethod::Key)
    );
}

/// Make session `id` in the database at `path` one the store cannot read.
fn make_unreadable(path: &std::path::Path, id: i64) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute("UPDATE sessions SET type = 'floppy' WHERE id = ?1", [id])
        .unwrap();
}

#[test]
fn an_unreadable_row_does_not_empty_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let work = store.insert_folder("Work", None).unwrap();
    let session = |name: &str, folder_id| SessionConfig {
        name: name.to_string(),
        folder_id,
        ..Default::default()
    };
    let bad = store.insert_session(&session("bad", Some(work))).unwrap();
    store.insert_session(&session("home", None)).unwrap();
    make_unreadable(&path, bad);

    let names: Vec<String> = collect_rows(&store)
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(names, ["Work", "home"]);
}

#[test]
fn an_unreadable_folder_does_not_empty_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let work = store.insert_folder("Work", None).unwrap();
    let bad = store.insert_folder("bad", Some(work)).unwrap();
    let home = SessionConfig {
        name: "home".to_string(),
        ..Default::default()
    };
    let home = store.insert_session(&home).unwrap();
    make_folder_unreadable(&path, bad);

    let names: Vec<String> = collect_rows(&store)
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(names, ["Work", "home"]);

    // With nothing left to show, the caller still hears why.
    store.delete_session(home).unwrap();
    make_folder_unreadable(&path, work);
    assert!(collect_rows(&store).is_err());
}

#[test]
fn an_unreadable_row_hides_nothing_beside_it() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let work = store.insert_folder("Work", None).unwrap();
    let broken = store.insert_folder("broken", None).unwrap();
    let session = |name: &str, folder_id| {
        let config = SessionConfig {
            name: name.to_string(),
            folder_id,
            ..Default::default()
        };
        store.insert_session(&config).unwrap()
    };
    session("web", Some(work));
    let in_work = session("damaged", Some(work));
    session("inside", Some(broken));
    session("home", None);
    let at_root = session("damaged too", None);
    make_unreadable(&path, in_work);
    make_unreadable(&path, at_root);
    make_folder_unreadable(&path, broken);

    // The tree cannot show a folder it cannot read, or what is in it.
    let names: Vec<String> = collect_rows(&store)
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(names, ["Work", "web", "home"]);

    // A jump host needs only its own row.
    let peers: Vec<String> = collect_peer_sessions(&store)
        .into_iter()
        .map(|peer| peer.name)
        .collect();
    assert_eq!(peers, ["web", "inside", "home"]);
}

/// Put text where the store expects a number in folder `id`.
pub(super) fn make_folder_unreadable(path: &std::path::Path, id: i64) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute("UPDATE folders SET sort_order = 'last' WHERE id = ?1", [id])
        .unwrap();
}

#[test]
fn a_jump_host_beside_an_unreadable_row_is_still_offered() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wayterm.db");
    let store = SessionStore::open(&path).unwrap();
    let hosts = store.insert_folder("Hosts", None).unwrap();
    let session = |name: &str, folder_id, jump_session_id| SessionConfig {
        name: name.to_string(),
        folder_id,
        jump_session_id,
        ..Default::default()
    };
    let bastion = store
        .insert_session(&session("bastion", Some(hosts), None))
        .unwrap();
    let bad = store
        .insert_session(&session("bad", Some(hosts), None))
        .unwrap();
    let web = session("web", None, Some(bastion));
    make_unreadable(&path, bad);

    let ids = |peers: &[SessionConfig]| peers.iter().map(|peer| peer.id).collect::<Vec<_>>();
    let mut peers = collect_peer_sessions(&store);
    assert_eq!(ids(&peers), [bastion]);
    keep_jump_host(&store, &web, &mut peers).unwrap();
    assert_eq!(ids(&peers), [bastion]);

    // A listing that failed as a whole leaves the jump host to be fetched.
    let mut peers = Vec::new();
    keep_jump_host(&store, &web, &mut peers).unwrap();
    assert_eq!(ids(&peers), [bastion]);

    make_unreadable(&path, bastion);
    assert!(keep_jump_host(&store, &web, &mut Vec::new()).is_err());
}

#[test]
fn a_blank_name_makes_no_folder() {
    for typed in ["", "   ", "\t"] {
        assert_eq!(folder_name(typed), None, "{typed:?}");
    }
    assert_eq!(folder_name("  Work "), Some("Work"));
}

#[test]
fn cloned_session_is_a_new_copy_in_the_same_folder() {
    let store = SessionStore::in_memory().unwrap();
    let folder = store.insert_folder("F", None).unwrap();
    let original = SessionConfig {
        name: "web".to_string(),
        session_type: SessionType::SSH,
        folder_id: Some(folder),
        host: Some("example.test".to_string()),
        port: Some(2222),
        username: Some("admin".to_string()),
        ..Default::default()
    };
    let original_id = store.insert_session(&original).unwrap();

    let source = store.get_session(original_id).unwrap();
    let clone_id = store.insert_session(&cloned_session(&source)).unwrap();
    assert_ne!(clone_id, original_id);

    let clone = store.get_session(clone_id).unwrap();
    assert_eq!(clone.name, "web (copy)");
    assert_eq!(clone.folder_id, Some(folder));
    assert_eq!(clone.host.as_deref(), Some("example.test"));
    assert_eq!(clone.port, Some(2222));
    assert_eq!(clone.username.as_deref(), Some("admin"));
    // The original is untouched.
    assert_eq!(store.get_session(original_id).unwrap().name, "web");
}

#[test]
fn a_slow_keyring_does_not_hold_up_a_delete() {
    use std::sync::mpsc;
    use std::time::Duration;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let store = SessionStore::in_memory().unwrap();
    let id = store.insert_session(&SessionConfig::default()).unwrap();
    let (unlock, locked) = mpsc::channel::<()>();
    let (answer, answered) = mpsc::channel();
    delete_with_secrets(&store, id, move |id| {
        // A keyring that waits to be unlocked, which the test only gets
        // to do once the delete has returned.
        let unlocked = locked.recv_timeout(Duration::from_secs(5)).is_ok();
        answer.send((id, unlocked)).unwrap();
        0
    })
    .unwrap();
    assert!(store.get_session(id).is_err());
    // Nobody is left to receive this if the keyring already gave up.
    let _ = unlock.send(());
    assert_eq!(
        answered.recv_timeout(Duration::from_secs(10)),
        Ok((id, true))
    );
}

#[test]
fn a_folder_is_not_moved_into_itself_or_below() {
    let store = SessionStore::in_memory().unwrap();
    let a = store.insert_folder("A", None).unwrap();
    let b = store.insert_folder("B", Some(a)).unwrap();
    let c = store.insert_folder("C", Some(b)).unwrap();

    for target in [a, b, c] {
        assert!(!can_move(&store, Dragged::Folder(a), Some(target)));
        assert!(!move_item(&store, Dragged::Folder(a), Some(target)).unwrap());
    }
    assert_eq!(store.get_folder(a).unwrap().parent_id, None);
    // A sub-folder may move up, or out to the root.
    assert!(can_move(&store, Dragged::Folder(c), Some(a)));
    assert!(can_move(&store, Dragged::Folder(c), None));
}

#[test]
fn a_move_to_where_it_already_is_would_change_nothing() {
    let store = SessionStore::in_memory().unwrap();
    let outer = store.insert_folder("Outer", None).unwrap();
    let inner = store.insert_folder("Inner", Some(outer)).unwrap();
    let session = |folder_id| {
        let config = SessionConfig {
            folder_id,
            ..Default::default()
        };
        store.insert_session(&config).unwrap()
    };
    let (at_root, filed) = (session(None), session(Some(outer)));

    assert!(!can_move(&store, Dragged::Session(at_root), None));
    assert!(!can_move(&store, Dragged::Session(filed), Some(outer)));
    assert!(!can_move(&store, Dragged::Folder(outer), None));
    assert!(!can_move(&store, Dragged::Folder(inner), Some(outer)));
    // Nor can what is gone be moved.
    assert!(!can_move(&store, Dragged::Session(999), Some(outer)));
    assert!(!can_move(&store, Dragged::Folder(999), Some(outer)));
}

#[test]
fn moving_a_session_changes_its_folder_and_nothing_else() {
    let store = SessionStore::in_memory().unwrap();
    let folder = store.insert_folder("A", None).unwrap();
    let id = store
        .insert_session(&SessionConfig {
            name: "web".to_string(),
            host: Some("web.example".to_string()),
            port: Some(2222),
            username: Some("admin".to_string()),
            auth_method: Some(AuthMethod::Key),
            key_path: Some("/keys/web".to_string()),
            tmux_enabled: true,
            tmux_session_name: Some("work".to_string()),
            icon: Some("wayterm-homelab".to_string()),
            host_keys: Some(vec![SessionHostKey {
                key_type: "ssh-ed25519".to_string(),
                key: "AAAA".to_string(),
            }]),
            ..Default::default()
        })
        .unwrap();
    let before = store.get_session(id).unwrap();
    assert!(before.host_keys.is_some());

    assert!(can_move(&store, Dragged::Session(id), Some(folder)));
    assert!(move_item(&store, Dragged::Session(id), Some(folder)).unwrap());

    let mut expected = serde_json::to_value(&before).unwrap();
    expected["folder_id"] = folder.into();
    let after = store.get_session(id).unwrap();
    assert_eq!(serde_json::to_value(&after).unwrap(), expected);
}
