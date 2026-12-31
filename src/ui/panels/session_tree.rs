//! The session tree sidebar: folders and saved sessions with a right-click
//! CRUD menu (sessions can also be cloned); sessions and folders drag onto
//! folders to move (doc 09 §Session tree). Rows draw their icon by name
//! from the icon theme (`ui::icons`). [`collect_rows`] is the display-free
//! part.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib, pango};
use rusqlite::OptionalExtension;

use crate::store::SessionStore;
use crate::store::model::{AuthMethod, SessionConfig, SessionType};
use crate::transport::credentials::{
    CredentialError, CredentialSource, KeyringSource, KeyringTrouble, UnlockOnce,
};
use crate::ui::dialogs::folder::FolderDialog;
use crate::ui::dialogs::key_setup;
use crate::ui::dialogs::session::{
    SecretActions, SessionDialog, collect_folders, collect_peer_sessions,
};
use crate::ui::icons::{FOLDER_ICON, resolve_icon, session_type_icon};
use crate::ui::tabs::key_offer::KEY_SETUP_ACTION;
use crate::ui::widgets::{confirm, data, prompt_text, set_data, window_of};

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

/// One item of the list model, boxed in a `glib::BoxedAnyObject`.
struct Node {
    id: i64,
    is_folder: bool,
    name: String,
    parent_id: Option<i64>,
    /// The resolved icon name.
    icon: String,
    /// The folder's contents; `None` for sessions and empty folders, which
    /// then draw no expander.
    children: Option<gio::ListStore>,
}

/// The node behind a model item (a `TreeListRow` or the boxed node itself).
fn node_of(item: &glib::Object) -> Option<glib::BoxedAnyObject> {
    match item.downcast_ref::<gtk4::TreeListRow>() {
        Some(row) => row.item()?.downcast().ok(),
        None => item.clone().downcast().ok(),
    }
}

/// What a tree drag carries. Its own GType, so only drags out of this
/// tree reach its drop targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, glib::Boxed)]
#[boxed_type(name = "WaytermTreeDrag")]
enum Dragged {
    Session(i64),
    Folder(i64),
}

/// The selected row: `(id, is_folder, name)`.
type Selected = (i64, bool, String);

/// Key under which each row widget keeps a weak ref to its `ListItem`, so
/// a click can be traced back to a model position.
const LIST_ITEM_KEY: &str = "wayterm-list-item";

#[derive(Clone)]
pub struct SessionTree {
    store: Rc<SessionStore>,
    list_view: gtk4::ListView,
    /// Top-level folders and sessions; the tree model wraps it.
    root: gio::ListStore,
    tree_model: gtk4::TreeListModel,
    selection: gtk4::SingleSelection,
    scroll: gtk4::ScrolledWindow,
    /// The context menu, reused for every right-click. It hangs off
    /// `scroll`, outside the list view's own widget tree.
    popover: gtk4::PopoverMenu,
}

impl SessionTree {
    /// `on_open_session` runs with the session id when a session row is
    /// activated (double-click / Enter).
    pub fn new(store: Rc<SessionStore>, on_open_session: impl Fn(i64) + 'static) -> Self {
        let root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree_model = gtk4::TreeListModel::new(root.clone(), false, false, |item| {
            let node = node_of(item)?;
            let children = node.borrow::<Node>().children.clone();
            children.map(|store| store.upcast())
        });
        let selection = gtk4::SingleSelection::builder()
            .model(&tree_model)
            .autoselect(false)
            .can_unselect(true)
            .build();
        let list_view = gtk4::ListView::builder()
            .model(&selection)
            .vexpand(true)
            .hexpand(true)
            .build();
        let scroll = gtk4::ScrolledWindow::builder()
            .child(&list_view)
            .vexpand(true)
            .hexpand(true)
            .build();
        let popover = gtk4::PopoverMenu::from_model(None::<&gio::MenuModel>);
        popover.set_parent(&scroll);
        // The scrolled window only unparents the children it knows about.
        scroll.connect_destroy(glib::clone!(
            #[strong]
            popover,
            move |_| popover.unparent()
        ));

        let tree = Self {
            store,
            list_view,
            root,
            tree_model,
            selection,
            scroll,
            popover,
        };

        tree.list_view.set_factory(Some(&row_factory(&tree)));

        // A row dropped below the rows moves to the root. Only there: the
        // padding around a row's content is not part of the row's own target.
        let for_root = tree.clone();
        tree.list_view.add_controller(drop_target(&tree, move |y| {
            for_root.is_below_rows(y).then_some(None)
        }));

        // Activating a session opens it; activating a folder toggles it.
        let for_activate = tree.clone();
        tree.list_view.connect_activate(move |_, position| {
            let Some(row) = for_activate.tree_model.row(position) else {
                return;
            };
            let Some(node) = node_of(row.upcast_ref()) else {
                return;
            };
            let (id, is_folder) = {
                let node = node.borrow::<Node>();
                (node.id, node.is_folder)
            };
            if is_folder {
                row.set_expanded(!row.is_expanded());
            } else {
                on_open_session(id);
            }
        });

        let gesture = gtk4::GestureClick::new();
        gesture.set_button(gdk::BUTTON_SECONDARY);
        let for_menu = tree.clone();
        gesture.connect_pressed(move |_, _, x, y| {
            let position = for_menu.position_at(x, y);
            for_menu
                .selection
                .set_selected(position.unwrap_or(gtk4::INVALID_LIST_POSITION));
            for_menu.show_context_menu(x, y);
        });
        tree.list_view.add_controller(gesture);
        tree
    }

    /// Reload the tree from the store; open folders stay open.
    pub fn refresh(&self) {
        self.rebuild(self.expanded_folders());
    }

    /// Ids of the folders currently expanded.
    fn expanded_folders(&self) -> HashSet<i64> {
        (0..self.tree_model.n_items())
            .filter_map(|position| self.tree_model.row(position))
            .filter(|row| row.is_expanded())
            .filter_map(|row| node_of(row.upcast_ref()))
            .map(|node| node.borrow::<Node>().id)
            .collect()
    }

    /// Reload the tree from the store and expand the folders in `expanded`
    /// (those still present and non-empty).
    fn rebuild(&self, expanded: HashSet<i64>) {
        let rows = match collect_rows(&self.store) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "failed to load the session tree");
                self.root.remove_all();
                return;
            }
        };
        let theme = gtk4::IconTheme::for_display(&self.list_view.display());
        // Folders with contents get a child store; rows arrive parents
        // first, so each folder's store exists before its children.
        let non_empty: HashSet<Option<i64>> = rows.iter().map(|row| row.parent_id).collect();
        let mut stores = HashMap::new();
        let mut top = Vec::new();
        for row in rows {
            let children = (row.is_folder && non_empty.contains(&Some(row.id))).then(|| {
                let store = gio::ListStore::new::<glib::BoxedAnyObject>();
                stores.insert(row.id, store.clone());
                store
            });
            let icon = resolve_icon(row.icon.as_deref(), row.default_icon, |name| {
                theme.has_icon(name)
            });
            let node = glib::BoxedAnyObject::new(Node {
                id: row.id,
                is_folder: row.is_folder,
                name: row.name,
                parent_id: row.parent_id,
                icon: icon.to_string(),
                children,
            });
            match row.parent_id.and_then(|id| stores.get(&id)) {
                Some(store) => store.append(&node),
                None => top.push(node),
            }
        }
        self.root.splice(0, self.root.n_items(), &top);
        // Expanding a row inserts its children right after it, so walking
        // forward also reaches nested folders.
        let mut position = 0;
        while let Some(row) = self.tree_model.row(position) {
            let open = node_of(row.upcast_ref()).is_some_and(|node| {
                let node = node.borrow::<Node>();
                node.is_folder && expanded.contains(&node.id)
            });
            if open {
                row.set_expanded(true);
            }
            position += 1;
        }
    }

    /// Whether moving `dragged` into `folder` (`None` = root) would change
    /// anything: it is elsewhere, and a folder is not going into itself or
    /// one of its sub-folders.
    fn can_move(&self, dragged: Dragged, folder: Option<i64>) -> bool {
        match dragged {
            Dragged::Session(id) => self
                .store
                .get_session(id)
                .is_ok_and(|config| config.folder_id != folder),
            Dragged::Folder(id) => {
                if !self
                    .store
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
                    current = self
                        .store
                        .get_folder(ancestor)
                        .ok()
                        .and_then(|f| f.parent_id);
                }
                true
            }
        }
    }

    /// Move `dragged` into `folder` (`None` = root), keep that folder
    /// open, and refresh once idle — callers are drop handlers on the very
    /// rows the refresh replaces. False if nothing moved.
    fn move_to(&self, dragged: Dragged, folder: Option<i64>) -> bool {
        if !self.can_move(dragged, folder) {
            return false;
        }
        let result = match dragged {
            Dragged::Session(id) => self.store.get_session(id).and_then(|mut config| {
                config.folder_id = folder;
                self.store.update_session(&config).map(|()| true)
            }),
            Dragged::Folder(id) => self.store.move_folder(id, folder),
        };
        match result {
            Ok(true) => {}
            Ok(false) => return false,
            Err(err) => {
                tracing::warn!(item = ?dragged, error = %err, "failed to move a tree item");
                self.alert("Could not move the item", &err);
                return false;
            }
        }
        let mut expanded = self.expanded_folders();
        expanded.extend(folder);
        let tree = self.clone();
        glib::idle_add_local_once(move || tree.rebuild(expanded));
        true
    }

    /// The tree inside its scrolled window.
    pub fn widget(&self) -> gtk4::Widget {
        self.scroll.clone().upcast()
    }

    fn selected(&self) -> Option<Selected> {
        let node = node_of(&self.selection.selected_item()?)?;
        let node = node.borrow::<Node>();
        Some((node.id, node.is_folder, node.name.clone()))
    }

    /// The model position of the row at `(x, y)` in list view coordinates.
    fn position_at(&self, x: f64, y: f64) -> Option<u32> {
        let mut widget = self.list_view.pick(x, y, gtk4::PickFlags::DEFAULT);
        while let Some(current) = widget {
            if let Some(item) = data::<glib::WeakRef<gtk4::ListItem>>(&current, LIST_ITEM_KEY) {
                return item
                    .upgrade()
                    .map(|item| item.position())
                    .filter(|&position| position != gtk4::INVALID_LIST_POSITION);
            }
            if current == *self.list_view.upcast_ref::<gtk4::Widget>() {
                break;
            }
            widget = current.parent();
        }
        None
    }

    /// Whether `y`, in list view coordinates, is below every row.
    fn is_below_rows(&self, y: f64) -> bool {
        std::iter::successors(self.list_view.first_child(), |row| row.next_sibling())
            .filter(|row| row.is_mapped())
            .filter_map(|row| row.compute_bounds(&self.list_view))
            .all(|bounds| y >= f64::from(bounds.y() + bounds.height()))
    }

    /// Log and show a failed mutation, or refresh after a successful one.
    fn finish<T>(&self, what: &str, result: rusqlite::Result<T>) {
        match result {
            Ok(_) => self.refresh(),
            Err(err) => {
                tracing::warn!(error = %err, "failed to {what}");
                self.alert(&format!("Could not {what}"), &err);
            }
        }
    }

    /// Tell the user, over the tree's window, that something failed.
    fn alert(&self, message: &str, err: &rusqlite::Error) {
        gtk4::AlertDialog::builder()
            .message(message)
            .detail(err.to_string())
            .modal(true)
            .build()
            .show(self.parent().as_ref());
    }

    /// The menu at the pointer: items depend on what is selected.
    fn show_context_menu(&self, x: f64, y: f64) {
        let selected = self.selected();
        let folder = selected.clone().filter(|(_, is_folder, _)| *is_folder);
        let session = selected.filter(|(_, is_folder, _)| !is_folder);

        let menu = gio::Menu::new();
        let group = gio::SimpleActionGroup::new();
        let item = |label: &str, name: &str, run: Box<dyn Fn(&SessionTree)>| {
            menu.append(Some(label), Some(&format!("tree.{name}")));
            let action = gio::SimpleAction::new(name, None);
            let tree = self.clone();
            action.connect_activate(move |_, _| run(&tree));
            group.add_action(&action);
        };

        let parent = folder.as_ref().map(|(id, _, _)| *id);
        item(
            "New Folder",
            "new-folder",
            Box::new(move |tree| {
                let typed = prompt_text(tree.parent().as_ref(), "New Folder", "New Folder");
                if let Some(name) = typed.as_deref().and_then(folder_name) {
                    tree.finish("create a folder", tree.store.insert_folder(name, parent));
                }
            }),
        );
        if let Some((id, _, name)) = folder {
            item(
                "Edit Folder",
                "edit-folder",
                Box::new(move |tree| tree.edit_folder(id)),
            );
            item(
                "Delete Folder",
                "delete-folder",
                Box::new(move |tree| tree.delete_folder(id, &name)),
            );
        }
        item(
            "New Session",
            "new-session",
            Box::new(|tree| tree.edit_session(None)),
        );
        if let Some((id, _, name)) = session {
            item(
                "Edit Session",
                "edit-session",
                Box::new(move |tree| tree.edit_session(Some(id))),
            );
            self.offer_key_setup(id, &menu);
            item(
                "Clone Session",
                "clone-session",
                Box::new(move |tree| tree.clone_session(id)),
            );
            item(
                "Delete Session",
                "delete-session",
                Box::new(move |tree| tree.delete_session(id, &name)),
            );
        }

        self.popover.set_menu_model(Some(&menu));
        self.popover.insert_action_group("tree", Some(&group));
        // Anchor at the click (tree coordinates, moved into the popover
        // parent's), not at the sidebar's edge.
        let click = gtk4::graphene::Point::new(x as f32, y as f32);
        let at = self
            .list_view
            .compute_point(&self.scroll, &click)
            .unwrap_or(click);
        self.popover.set_pointing_to(Some(&gdk::Rectangle::new(
            at.x() as i32,
            at.y() as i32,
            0,
            0,
        )));
        self.popover.popup();
    }

    /// Add Set Up Key Login… to the end of `menu` if session `id` can use it.
    /// One with the key method gets it once its file proves unusable, as that
    /// is read off the UI thread.
    fn offer_key_setup(&self, id: i64, menu: &gio::Menu) {
        let session = match self.store.get_session(id) {
            Ok(session) if session.session_type == SessionType::SSH => session,
            _ => return,
        };
        let item = gio::MenuItem::new(Some("Set Up Key Login…"), None);
        let action = format!("win.{KEY_SETUP_ACTION}");
        item.set_action_and_target_value(Some(&action), Some(&id.to_variant()));
        if session.auth_method != Some(AuthMethod::Key) {
            return menu.append_item(&item);
        }
        let (menu, position) = (menu.clone(), menu.n_items());
        glib::MainContext::default().spawn_local(async move {
            let home = std::env::home_dir();
            let in_use = key_setup::key_in_use(&session, home.as_deref()).await;
            if in_use.is_none() {
                menu.insert_item(position, &item);
            }
        });
    }

    /// Register the tree's window actions (doc 11 §Handlers):
    /// `new_session`, and `edit_session`, `duplicate_session`,
    /// `delete_session` and `connect_session` on the selected row. Those
    /// four are enabled only while a row they apply to is selected; a
    /// disabled action lets its key through, so `Return` still reaches the
    /// list, which activates its focused row.
    pub fn install_actions(&self, window: &gtk4::ApplicationWindow) {
        let new_session = gio::SimpleAction::new("new_session", None);
        let tree = self.clone();
        new_session.connect_activate(move |_, _| tree.new_session());
        window.add_action(&new_session);

        type RowAction = (&'static str, fn(&SessionTree), fn(bool) -> bool);
        let any_row = |_: bool| true;
        let row_actions: [RowAction; 4] = [
            ("edit_session", SessionTree::edit_selected, any_row),
            (
                "duplicate_session",
                SessionTree::duplicate_selected,
                |folder| !folder,
            ),
            ("delete_session", SessionTree::delete_selected, any_row),
            ("connect_session", SessionTree::activate_selected, any_row),
        ];
        let mut synced = Vec::new();
        for (id, run, applies) in row_actions {
            let action = gio::SimpleAction::new(id, None);
            let tree = self.clone();
            action.connect_activate(move |_, _| run(&tree));
            window.add_action(&action);
            synced.push((action, applies));
        }
        let sync = {
            let tree = self.clone();
            move || {
                let selected = tree.selected().map(|(_, is_folder, _)| is_folder);
                for (action, applies) in &synced {
                    action.set_enabled(selected.is_some_and(applies));
                }
            }
        };
        sync();
        self.selection.connect_selected_item_notify(move |_| sync());
    }

    /// `new_session` (doc 11): the session dialog for a new session.
    pub fn new_session(&self) {
        self.edit_session(None);
    }

    /// `edit_session`: edit the selected session, or folder.
    pub fn edit_selected(&self) {
        match self.selected() {
            Some((id, true, _)) => self.edit_folder(id),
            Some((id, false, _)) => self.edit_session(Some(id)),
            None => {}
        }
    }

    /// `duplicate_session`: Clone Session on the selected session.
    pub fn duplicate_selected(&self) {
        if let Some((id, false, _)) = self.selected() {
            self.clone_session(id);
        }
    }

    /// `delete_session`: delete the selected session, or folder, once the
    /// user confirms.
    pub fn delete_selected(&self) {
        match self.selected() {
            Some((id, true, name)) => self.delete_folder(id, &name),
            Some((id, false, name)) => self.delete_session(id, &name),
            None => {}
        }
    }

    /// `connect_session`: activate the selected row, as Return or a
    /// double-click does — a session opens, a folder opens or closes.
    pub fn activate_selected(&self) {
        let position = self.selection.selected();
        if position != gtk4::INVALID_LIST_POSITION {
            let _ = self
                .list_view
                .activate_action("list.activate-item", Some(&position.to_variant()));
        }
    }

    /// Move keyboard focus into the tree (`toggle_session_tree`).
    pub fn focus(&self) {
        self.list_view.grab_focus();
    }

    /// Insert a copy of session `id` and open the copy's editor; Cancel
    /// keeps the copy.
    fn clone_session(&self, id: i64) {
        let cloned = self
            .store
            .get_session(id)
            .and_then(|config| self.store.insert_session(&cloned_session(&config)));
        let clone_id = cloned.as_ref().ok().copied();
        self.finish("clone the session", cloned);
        if let Some(clone_id) = clone_id {
            self.edit_session(Some(clone_id));
        }
    }

    /// Delete session `id` and its keyring secrets, once confirmed.
    fn delete_session(&self, id: i64, name: &str) {
        let tree = self.clone();
        confirm(
            self.parent().as_ref(),
            &format!("Delete session '{name}'?"),
            "This cannot be undone.",
            "Delete",
            move || {
                let deleted = delete_with_secrets(&tree.store, id, forget_secrets);
                tree.finish("delete the session", deleted);
            },
        );
    }

    /// Delete folder `id`, once confirmed.
    fn delete_folder(&self, id: i64, name: &str) {
        let tree = self.clone();
        confirm(
            self.parent().as_ref(),
            &format!("Delete folder '{name}'?"),
            "Sub-folders will be deleted. Sessions inside will be moved to the root.",
            "Delete",
            move || tree.finish("delete the folder", tree.store.delete_folder(id)),
        );
    }

    /// Edit a folder's name and icon.
    fn edit_folder(&self, id: i64) {
        let folder = match self.store.get_folder(id) {
            Ok(folder) => folder,
            Err(err) => {
                tracing::warn!(folder = id, error = %err, "failed to load folder");
                return self.alert("Could not load the folder", &err);
            }
        };
        if let Some(edit) = FolderDialog::new(self.parent().as_ref(), &folder).run() {
            self.finish(
                "save the folder",
                self.store
                    .update_folder(id, &edit.name, edit.icon.as_deref()),
            );
        }
    }

    /// Create (`None`) or edit a session through the session dialog.
    fn edit_session(&self, id: Option<i64>) {
        let Some(parent) = self.parent() else {
            return;
        };
        let folders = match collect_folders(&self.store) {
            Ok(folders) => folders,
            Err(err) => {
                tracing::warn!(error = %err, "failed to list folders");
                return self.alert("Could not load the folders", &err);
            }
        };
        let mut peers = collect_peer_sessions(&self.store);
        let dialog = match id {
            None => SessionDialog::new_session(&parent, &folders, &peers),
            Some(id) => match self.store.get_session(id) {
                Ok(config) => {
                    if let Err(err) = keep_jump_host(&self.store, &config, &mut peers) {
                        tracing::warn!(session = id, error = %err, "failed to load the jump host");
                        return self.alert("Could not load the session's jump host", &err);
                    }
                    SessionDialog::edit(&parent, &config, &folders, &peers)
                }
                Err(err) => {
                    tracing::warn!(session = id, error = %err, "failed to load session");
                    return self.alert("Could not load the session", &err);
                }
            },
        };
        let tree = self.clone();
        let save = Box::new(move |config: &SessionConfig| {
            let saved = match id {
                None => tree.store.insert_session(config),
                Some(id) => tree.store.update_session(config).map(|()| id),
            };
            // The dialog shows why a save failed.
            match &saved {
                Ok(_) => tree.refresh(),
                Err(err) => tracing::warn!(error = %err, "failed to save the session"),
            }
            saved.map_err(|err| err.to_string())
        });
        let secrets = SecretActions {
            is_saved: Arc::new(|id, name, secret_type| {
                let id = id.to_string();
                KeyringSource::new(&id, name)
                    .contains(&id, secret_type)
                    .unwrap_or_else(|err| {
                        tracing::debug!(
                            session = %id,
                            secret_type,
                            error = %err,
                            "cannot tell whether a secret is saved"
                        );
                        false
                    })
            }),
            store: Arc::new(|id, name, secret_type, secret| {
                let id = id.to_string();
                KeyringSource::new(&id, name).store(&id, name, secret_type, secret)
            }),
            forget: Arc::new(|id, name, secret_type| {
                let id = id.to_string();
                KeyringSource::new(&id, name).delete_entry(&id, secret_type)
            }),
        };
        dialog.run(save, secrets);
    }

    fn parent(&self) -> Option<gtk4::Window> {
        window_of(&self.list_view)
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

/// The name New Folder creates from what was typed: trimmed, and `None`,
/// which creates nothing, if that leaves it blank.
fn folder_name(typed: &str) -> Option<&str> {
    Some(typed.trim()).filter(|name| !name.is_empty())
}

/// Add the jump host of `config` to `peers` if the listing left it out: the
/// session dialog takes a jump host it is not given for a deleted one, which
/// saving clears. Fails if the host cannot be read.
fn keep_jump_host(
    store: &SessionStore,
    config: &SessionConfig,
    peers: &mut Vec<SessionConfig>,
) -> rusqlite::Result<()> {
    if let Some(jump) = config.jump_session_id
        && !peers.iter().any(|peer| peer.id == jump)
    {
        peers.extend(store.get_session(jump).optional()?);
    }
    Ok(())
}

/// Delete session `id`, then have `forget` remove its keyring secrets on
/// tokio's blocking pool: the keyring may wait for the user to unlock it.
fn delete_with_secrets(
    store: &SessionStore,
    id: i64,
    forget: impl FnOnce(i64) -> usize + Send + 'static,
) -> rusqlite::Result<()> {
    store.delete_session(id)?;
    // `forget` logs what fails, and nothing waits for it.
    tokio::task::spawn_blocking(move || forget(id));
    Ok(())
}

/// Every secret type a session can have in the keyring (doc 05
/// §Keyring).
const SECRET_TYPES: [&str; 4] = ["password", "key_passphrase", "vnc_password", "rdp_password"];

/// Remove a deleted session's keyring entries, one per secret type. A
/// failure is logged and the rest still run: keyring trouble never blocks
/// a delete. Returns how many deletions failed.
fn delete_keyring_entries(
    session_id: i64,
    delete: &dyn Fn(&str, &str) -> Result<(), CredentialError>,
) -> usize {
    let session_id = session_id.to_string();
    SECRET_TYPES
        .iter()
        .filter(|secret_type| match delete(&session_id, secret_type) {
            Ok(()) => false,
            Err(err) => {
                tracing::warn!(
                    session = %session_id,
                    secret_type = %secret_type,
                    error = %err,
                    "failed to delete a keyring entry"
                );
                true
            }
        })
        .count()
}

/// [`delete_keyring_entries`] against the OS keyring.
fn forget_secrets(session_id: i64) -> usize {
    let source = KeyringSource::new(&session_id.to_string(), "");
    forget_secrets_in(source, session_id)
}

/// Delete the session's entries from `source`'s keyring, probed once rather
/// than per secret type. An unreachable keyring has nothing to delete
/// (same semantics as a lookup miss, doc 05). A locked one is unlocked first,
/// asking once; if it stays locked, the entries stay in it. Returns how many
/// secret types may be left behind.
fn forget_secrets_in(source: KeyringSource, session_id: i64) -> usize {
    if !source.available() {
        return 0;
    }
    let source = source.unlocking(UnlockOnce::default());
    // A locked keyring finds nothing and reports nothing, so deleting from it
    // would pass over every entry. Only a lookup asks for the unlock, and one
    // for no secret type reads no secret.
    if source.trouble() == Some(KeyringTrouble::Locked) {
        source.lookup(&session_id.to_string(), "");
        if source.trouble() == Some(KeyringTrouble::Locked) {
            tracing::warn!(
                session = session_id,
                "the keyring stays locked; the session's secrets were left in it"
            );
            return SECRET_TYPES.len();
        }
    }
    delete_keyring_entries(session_id, &|id, secret_type| {
        source.delete_entry(id, secret_type)
    })
}

/// The node shown by a row widget's list item.
fn node_at(item: &glib::WeakRef<gtk4::ListItem>) -> Option<glib::BoxedAnyObject> {
    node_of(&item.upgrade()?.item()?)
}

/// A drop target that moves the dragged row into `folder_of(y)`, asked for
/// the height the pointer is at (`None` inside = root; `None` outside = no
/// target there). It only highlights where the move would do something.
fn drop_target(
    tree: &SessionTree,
    folder_of: impl Fn(f64) -> Option<Option<i64>> + 'static,
) -> gtk4::DropTarget {
    let drop = gtk4::DropTarget::new(Dragged::static_type(), gdk::DragAction::MOVE);
    drop.set_preload(true);
    let folder_of = Rc::new(folder_of);
    let hover = {
        let (tree, folder_of) = (tree.clone(), folder_of.clone());
        move |target: &gtk4::DropTarget, _: f64, y: f64| {
            let dragged = target.value().and_then(|value| value.get::<Dragged>().ok());
            match (dragged, folder_of(y)) {
                (Some(dragged), Some(folder)) if tree.can_move(dragged, folder) => {
                    gdk::DragAction::MOVE
                }
                _ => gdk::DragAction::empty(),
            }
        }
    };
    drop.connect_enter(hover.clone());
    drop.connect_motion(hover);
    let tree = tree.clone();
    drop.connect_drop(
        move |_, value, _, y| match (value.get::<Dragged>(), folder_of(y)) {
            (Ok(dragged), Some(folder)) => tree.move_to(dragged, folder),
            _ => false,
        },
    );
    drop
}

/// Row widgets: an expander (indent and disclosure arrow) around the
/// icon and name. Every row drags itself and is a drop target that moves
/// the dragged row into the row's folder (a folder row's own, a session
/// row's parent).
fn row_factory(tree: &SessionTree) -> gtk4::SignalListItemFactory {
    let factory = gtk4::SignalListItemFactory::new();
    let tree = tree.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else {
            return;
        };
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        content.append(&gtk4::Image::new());
        content.append(
            &gtk4::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .build(),
        );
        let expander = gtk4::TreeExpander::builder().child(&content).build();
        set_data(&expander, LIST_ITEM_KEY, item.downgrade());

        let drag = gtk4::DragSource::new();
        drag.set_actions(gdk::DragAction::MOVE);
        let weak = item.downgrade();
        drag.connect_prepare(move |_, _, _| {
            let node = node_at(&weak)?;
            let node = node.borrow::<Node>();
            let dragged = if node.is_folder {
                Dragged::Folder(node.id)
            } else {
                Dragged::Session(node.id)
            };
            Some(gdk::ContentProvider::for_value(&dragged.to_value()))
        });
        drag.connect_drag_begin(glib::clone!(
            #[weak]
            content,
            move |source, _| {
                let icon = gtk4::WidgetPaintable::new(Some(&content));
                source.set_icon(Some(&icon), 0, 0);
            }
        ));
        expander.add_controller(drag);

        let weak = item.downgrade();
        expander.add_controller(drop_target(&tree, move |_| {
            let node = node_at(&weak)?;
            let node = node.borrow::<Node>();
            Some(if node.is_folder {
                Some(node.id)
            } else {
                node.parent_id
            })
        }));

        item.set_child(Some(&expander));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else {
            return;
        };
        let Some(expander) = item.child().and_downcast::<gtk4::TreeExpander>() else {
            return;
        };
        let row = item.item().and_downcast::<gtk4::TreeListRow>();
        expander.set_list_row(row.as_ref());
        let Some(node) = row.and_then(|row| node_of(row.upcast_ref())) else {
            return;
        };
        let node = node.borrow::<Node>();
        let Some(content) = expander.child() else {
            return;
        };
        if let Some(image) = content.first_child().and_downcast::<gtk4::Image>() {
            image.set_icon_name(Some(&node.icon));
        }
        if let Some(label) = content.last_child().and_downcast::<gtk4::Label>() {
            label.set_text(&node.name);
            label.set_tooltip_text(Some(&node.name));
        }
    });
    factory.connect_unbind(|_, item| {
        if let Some(expander) = item
            .downcast_ref::<gtk4::ListItem>()
            .and_then(|item| item.child())
            .and_downcast::<gtk4::TreeExpander>()
        {
            expander.set_list_row(None);
        }
    });
    factory
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod keyring_cleanup_tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::*;
    use crate::transport::credentials::tests::{FakeKeyring, keyring_for, secret};

    /// `fake` with a password saved for session 42.
    fn holding_a_password(fake: Arc<FakeKeyring>) -> Arc<FakeKeyring> {
        keyring_for(&fake, "42", "web")
            .store("42", "web", "password", &secret(b"test-secret"))
            .unwrap();
        fake
    }

    #[test]
    fn every_secret_type_is_deleted_for_the_session() {
        let calls = RefCell::new(Vec::new());
        let failed = delete_keyring_entries(42, &|id, secret_type| {
            calls.borrow_mut().push(format!("{id}:{secret_type}"));
            Ok(())
        });
        assert_eq!(failed, 0);
        assert_eq!(
            calls.into_inner(),
            [
                "42:password",
                "42:key_passphrase",
                "42:vnc_password",
                "42:rdp_password"
            ]
        );
    }

    #[test]
    fn a_failure_is_counted_and_the_rest_still_run() {
        let calls = RefCell::new(0);
        let failed = delete_keyring_entries(7, &|_, secret_type| {
            *calls.borrow_mut() += 1;
            match secret_type {
                "password" => Err(CredentialError::StoreError("locked".into())),
                "vnc_password" => Err(CredentialError::Unavailable("no keyring".into())),
                _ => Ok(()),
            }
        });
        assert_eq!(failed, 2);
        assert_eq!(calls.into_inner(), SECRET_TYPES.len());
    }

    #[test]
    fn a_failed_keyring_delete_is_logged() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        let failed = delete_keyring_entries(31, &|_, secret_type| match secret_type {
            "key_passphrase" => Err(CredentialError::StoreError("locked".into())),
            _ => Ok(()),
        });
        drop(guard);
        assert_eq!(failed, 1);
        let output = buffer.contents();
        let line = output
            .lines()
            .find(|line| line.contains("failed to delete a keyring entry"))
            .unwrap_or_else(|| panic!("no keyring delete line in: {output}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("session=31"), "{line}");
        assert!(line.contains("secret_type=key_passphrase"), "{line}");
        assert!(line.contains("credential store error: locked"), "{line}");
    }

    #[test]
    fn a_locked_keyring_is_unlocked_before_its_entries_are_deleted() {
        let fake = holding_a_password(Arc::default());
        fake.lock_collection();
        assert_eq!(forget_secrets_in(keyring_for(&fake, "42", ""), 42), 0);
        assert_eq!(fake.unlock_requests(), 1);
        assert_eq!(fake.len(), 0);
    }

    #[test]
    fn a_keyring_that_stays_locked_keeps_the_entries_and_says_so() {
        let fake = holding_a_password(FakeKeyring::stays_locked("prompt dismissed"));
        let (buffer, guard) = crate::logging::tests::capture(None);
        let failed = forget_secrets_in(keyring_for(&fake, "42", ""), 42);
        drop(guard);
        assert_eq!(failed, SECRET_TYPES.len());
        assert_eq!(fake.unlock_requests(), 1);
        assert_eq!(fake.len(), 1);
        let output = buffer.contents();
        let line = output
            .lines()
            .find(|line| line.contains("secrets were left in it"))
            .unwrap_or_else(|| panic!("no warning about the secrets in: {output}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("session=42"), "{line}");
    }

    #[test]
    fn an_unreachable_keyring_is_probed_once_and_left_alone() {
        let fake = FakeKeyring::broken("no Secret Service on the bus");
        assert_eq!(forget_secrets_in(keyring_for(&fake, "42", ""), 42), 0);
        assert_eq!(fake.calls(), 1);
        assert_eq!(fake.unlock_requests(), 0);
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
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Repeated right-clicks reuse one menu, and parenting it raises no GTK
    /// criticals.
    pub(in crate::ui) fn context_menu_is_reused_and_parented_cleanly() {
        let criticals = Arc::new(AtomicUsize::new(0));
        let count = criticals.clone();
        let handler = glib::log_set_handler(
            Some("Gtk"),
            glib::LogLevels::LEVEL_CRITICAL,
            false,
            false,
            move |_, _, message| {
                eprintln!("Gtk-CRITICAL: {message}");
                count.fetch_add(1, Ordering::SeqCst);
            },
        );

        let store = Rc::new(SessionStore::in_memory().unwrap());
        store.insert_folder("A", None).unwrap();
        let tree = SessionTree::new(store, |_| {});
        tree.refresh();
        let window = gtk4::Window::new();
        window.set_child(Some(&tree.widget()));
        window.present();
        for _ in 0..3 {
            tree.show_context_menu(5.0, 5.0);
            glib::MainContext::default().iteration(false);
        }
        glib::log_remove_handler(Some("Gtk"), handler);

        assert_eq!(criticals.load(Ordering::SeqCst), 0);
        let mut child = tree.list_view.first_child();
        while let Some(widget) = child {
            assert!(!widget.is::<gtk4::Popover>(), "popover on the list view");
            child = widget.next_sibling();
        }
        window.destroy();
    }

    pub(in crate::ui) fn the_menu_offers_key_login_where_it_can_be_set_up() {
        use crate::store::model::{AuthMethod, SessionType};
        use crate::transport::keys;

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let account = keys::Account {
            user: "u".into(),
            host: "h".into(),
            port: 22,
            jump: None,
        };
        let key = keys::generate(keys::KeyKind::Ed25519, None, "test").unwrap();
        let key = keys::write(&dir.path().join("ssh"), &account, &key).unwrap();
        let missing = dir.path().join("missing");
        let with_key = |path: &std::path::Path| crate::store::model::SessionConfig {
            auth_method: Some(AuthMethod::Key),
            key_path: Some(path.display().to_string()),
            ..Default::default()
        };
        for (session, offered) in [
            (Default::default(), true),
            (with_key(&missing), true),
            (with_key(&key), false),
            (
                crate::store::model::SessionConfig {
                    session_type: SessionType::VNC,
                    ..Default::default()
                },
                false,
            ),
        ] {
            let store = Rc::new(SessionStore::in_memory().unwrap());
            let id = store.insert_session(&session).unwrap();
            let tree = SessionTree::new(store, |_| {});
            let menu = gio::Menu::new();
            tree.offer_key_setup(id, &menu);
            // The file is read elsewhere.
            for _ in 0..100 {
                glib::MainContext::default().iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(menu.n_items(), i32::from(offered), "{session:?}");
        }
    }

    /// Folders nest their contents, expand on demand, and selection maps
    /// back to the stored row; a refresh rebuilds the model.
    pub(in crate::ui) fn rows_nest_expand_and_select() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let folder = store.insert_folder("A", None).unwrap();
        let empty = store.insert_folder("Empty", None).unwrap();
        let inner = store
            .insert_session(&crate::store::model::SessionConfig {
                name: "inner".to_string(),
                folder_id: Some(folder),
                ..Default::default()
            })
            .unwrap();
        store
            .insert_session(&crate::store::model::SessionConfig {
                name: "outer".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tree = SessionTree::new(store.clone(), |_| {});
        tree.refresh();

        // A, Empty, outer — collapsed; only the non-empty folder expands.
        assert_eq!(tree.tree_model.n_items(), 3);
        let row = tree.tree_model.row(0).unwrap();
        assert!(row.is_expandable());
        assert!(!tree.tree_model.row(1).unwrap().is_expandable());
        row.set_expanded(true);
        assert_eq!(tree.tree_model.n_items(), 4);

        tree.selection.set_selected(1);
        assert_eq!(tree.selected(), Some((inner, false, "inner".to_string())));
        tree.selection.set_selected(2);
        assert_eq!(tree.selected(), Some((empty, true, "Empty".to_string())));

        // A stays open across the refresh: A, inner, outer.
        store.delete_folder(empty).unwrap();
        tree.refresh();
        assert_eq!(tree.tree_model.n_items(), 3);
    }

    /// Moving a session opens its new folder and keeps open folders open;
    /// a move to where it already is changes nothing.
    pub(in crate::ui) fn moving_a_session_keeps_folders_open() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let a = store.insert_folder("A", None).unwrap();
        let b = store.insert_folder("B", None).unwrap();
        let session = |name: &str, folder_id| crate::store::model::SessionConfig {
            name: name.to_string(),
            folder_id,
            ..Default::default()
        };
        store.insert_session(&session("in-a", Some(a))).unwrap();
        let moved = store.insert_session(&session("moved", None)).unwrap();
        let tree = SessionTree::new(store.clone(), |_| {});
        tree.refresh();
        let settle = || while glib::MainContext::default().iteration(false) {};
        let names = || {
            (0..tree.tree_model.n_items())
                .filter_map(|position| node_of(tree.tree_model.row(position)?.upcast_ref()))
                .map(|node| node.borrow::<Node>().name.clone())
                .collect::<Vec<_>>()
        };

        tree.tree_model.row(0).unwrap().set_expanded(true);
        assert_eq!(names(), ["A", "in-a", "B", "moved"]);

        // Into the empty folder B: B opens, A stays open.
        assert!(tree.move_to(Dragged::Session(moved), Some(b)));
        settle();
        assert_eq!(store.get_session(moved).unwrap().folder_id, Some(b));
        assert_eq!(names(), ["A", "in-a", "B", "moved"]);
        assert!(tree.tree_model.row(2).unwrap().is_expanded());

        assert!(!tree.move_to(Dragged::Session(moved), Some(b)));

        // Back to the root; B is empty again and loses its expander.
        assert!(tree.move_to(Dragged::Session(moved), None));
        settle();
        assert_eq!(store.get_session(moved).unwrap().folder_id, None);
        assert_eq!(names(), ["A", "in-a", "B", "moved"]);
        assert!(!tree.tree_model.row(2).unwrap().is_expandable());

        // A plain refresh keeps A open too.
        tree.refresh();
        assert!(tree.tree_model.row(0).unwrap().is_expanded());
    }

    /// Folders move with their contents, never into themselves or their
    /// sub-folders, and only in-tree drags carry the drag type.
    pub(in crate::ui) fn moving_a_folder_refuses_cycles() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let a = store.insert_folder("A", None).unwrap();
        let b = store.insert_folder("B", Some(a)).unwrap();
        let c = store.insert_folder("C", None).unwrap();
        let tree = SessionTree::new(store.clone(), |_| {});
        tree.refresh();
        let settle = || while glib::MainContext::default().iteration(false) {};

        let value = Dragged::Folder(a).to_value();
        assert_eq!(value.get::<Dragged>().ok(), Some(Dragged::Folder(a)));
        assert!(1_i64.to_value().get::<Dragged>().is_err());

        // A into itself or its child B: refused; B already in A: no-op.
        assert!(!tree.can_move(Dragged::Folder(a), Some(a)));
        assert!(!tree.can_move(Dragged::Folder(a), Some(b)));
        assert!(!tree.can_move(Dragged::Folder(b), Some(a)));
        assert!(!tree.move_to(Dragged::Folder(a), Some(b)));
        assert_eq!(store.get_folder(a).unwrap().parent_id, None);

        // A (with B inside) into C: C opens and shows A.
        assert!(tree.move_to(Dragged::Folder(a), Some(c)));
        settle();
        assert_eq!(store.get_folder(a).unwrap().parent_id, Some(c));
        assert_eq!(store.get_folder(b).unwrap().parent_id, Some(a));
        assert_eq!(tree.tree_model.n_items(), 2, "C, A");
        assert!(tree.tree_model.row(0).unwrap().is_expanded());

        // B out to the root.
        assert!(tree.move_to(Dragged::Folder(b), None));
        settle();
        assert_eq!(store.get_folder(b).unwrap().parent_id, None);
    }

    /// The list's own drop target stands for the root, so it takes a drop
    /// only below the rows: not on one, nor in the padding around what a row
    /// shows, which the row's own target does not cover.
    pub(in crate::ui) fn only_a_drop_below_the_rows_moves_to_the_root() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let folder = store.insert_folder("A", None).unwrap();
        let inner = store
            .insert_session(&crate::store::model::SessionConfig {
                folder_id: Some(folder),
                ..Default::default()
            })
            .unwrap();
        let tree = SessionTree::new(store.clone(), |_| {});
        tree.refresh();
        tree.tree_model.row(0).unwrap().set_expanded(true);
        let window = gtk4::Window::new();
        window.set_default_size(300, 300);
        window.set_child(Some(&tree.widget()));
        window.present();
        // Where each row that has been laid out ends.
        let ends = || {
            std::iter::successors(tree.list_view.first_child(), |row| row.next_sibling())
                .filter(|row| row.height() > 0)
                .filter_map(|row| row.compute_bounds(&tree.list_view))
                .map(|bounds| f64::from(bounds.y() + bounds.height()))
                .collect::<Vec<_>>()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ends().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "timed out: laid out");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let root = tree
            .list_view
            .observe_controllers()
            .iter::<glib::Object>()
            .filter_map(Result::ok)
            .find_map(|controller| controller.downcast::<gtk4::DropTarget>().ok())
            .expect("the list takes drops");
        // What releasing the session at height `y` asks of the list's target.
        let drop_at = |y: f64| {
            let value = glib::BoxedValue(Dragged::Session(inner).to_value());
            root.emit_by_name::<bool>("drop", &[&value, &20.0_f64, &y])
        };

        let end = ends().into_iter().fold(0.0, f64::max);
        for y in (0..end as u32).map(|y| f64::from(y) + 0.5) {
            assert!(!drop_at(y), "moved to the root from height {y}");
        }
        assert_eq!(store.get_session(inner).unwrap().folder_id, Some(folder));
        assert!(drop_at(end + 5.0));
        assert_eq!(store.get_session(inner).unwrap().folder_id, None);
        window.destroy();
    }

    /// Close every window showing a label that reads `message`, and count
    /// them: how an alert is told apart in here.
    fn dismiss_alerts(message: &str) -> usize {
        fn reads(widget: &gtk4::Widget, message: &str) -> bool {
            widget
                .downcast_ref::<gtk4::Label>()
                .is_some_and(|label| label.text() == message)
                || std::iter::successors(widget.first_child(), |child| child.next_sibling())
                    .any(|child| reads(&child, message))
        }
        gtk4::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk4::Window>().ok())
            .filter(|window| reads(window.upcast_ref(), message))
            .map(|window| window.destroy())
            .count()
    }

    /// A folder or session change the store refuses is shown, not only
    /// logged.
    pub(in crate::ui) fn a_failed_change_is_shown() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let id = store.insert_session(&Default::default()).unwrap();
        let tree = SessionTree::new(store, |_| {});
        tree.refresh();
        let settle = || while glib::MainContext::default().iteration(false) {};

        // There is no folder 999, so the store's foreign key refuses.
        assert!(!tree.move_to(Dragged::Session(id), Some(999)));
        settle();
        assert_eq!(dismiss_alerts("Could not move the item"), 1);
        tree.finish("create a folder", tree.store.insert_folder("x", Some(999)));
        settle();
        assert_eq!(dismiss_alerts("Could not create a folder"), 1);
    }

    /// Edit and New that cannot load what they need say so instead of doing
    /// nothing.
    pub(in crate::ui) fn a_failed_load_is_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wayterm.db");
        let store = Rc::new(SessionStore::open(&path).unwrap());
        let tree = SessionTree::new(store.clone(), |_| {});
        let window = gtk4::Window::new();
        window.set_child(Some(&tree.widget()));
        let settle = || while glib::MainContext::default().iteration(false) {};

        tree.edit_folder(999);
        settle();
        assert_eq!(dismiss_alerts("Could not load the folder"), 1);
        tree.edit_session(Some(999));
        settle();
        assert_eq!(dismiss_alerts("Could not load the session"), 1);
        let folder = store.insert_folder("A", None).unwrap();
        super::tests::make_folder_unreadable(&path, folder);
        tree.edit_session(None);
        settle();
        assert_eq!(dismiss_alerts("Could not load the folders"), 1);
        window.destroy();
    }

    /// A long name ellipsizes: the rows fit the tree, and the tree stays
    /// as narrow as its window.
    pub(in crate::ui) fn a_long_name_ellipsizes() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        store
            .insert_session(&crate::store::model::SessionConfig {
                name: "long".repeat(40),
                ..Default::default()
            })
            .unwrap();
        let tree = SessionTree::new(store, |_| {});
        tree.refresh();
        let window = gtk4::Window::new();
        window.set_default_size(300, 300);
        window.set_child(Some(&tree.widget()));
        window.present();
        let hadjustment = tree.scroll.hadjustment();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while hadjustment.page_size() == 0.0 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out: tree laid out"
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (rows_width, visible_width) = (hadjustment.upper(), hadjustment.page_size());
        window.destroy();
        assert!(
            rows_width <= visible_width,
            "rows {rows_width}px wide in a {visible_width}px tree"
        );
        assert!(
            visible_width <= 300.0,
            "the long name widened the tree to {visible_width}px"
        );
    }
}
