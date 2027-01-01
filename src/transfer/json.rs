//! Wayterm's own JSON export (doc 10):
//! `{"version":1,"folders":[{"name","icon","children":[…],"sessions":[…]}]}`.
//! Folders own their sessions by nesting; sessions never carry ids. A
//! jump host is named by `jump_session`, with `jump_session_nth` when more
//! than one session has that name. Root sessions, which have no folder, go
//! in a top-level `sessions` array. No secret is ever in it:
//! `SessionConfig` holds none. The host keys a session trusts
//! (`host_keys`) travel with it: they are public keys.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{FolderSpec, ImportError, ImportReport, Parsed};
use crate::store::SessionStore;
use crate::store::model::SessionConfig;

/// Export document schema version.
pub const EXPORT_VERSION: u32 = 1;

/// Store-local fields a session export leaves out.
const LOCAL_FIELDS: [&str; 3] = ["id", "folder_id", "jump_session_id"];

#[derive(Serialize)]
struct ExportDoc {
    version: u32,
    folders: Vec<ExportFolder>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<Map<String, Value>>,
}

#[derive(Serialize)]
struct ExportFolder {
    name: String,
    icon: Option<String>,
    children: Vec<ExportFolder>,
    sessions: Vec<Map<String, Value>>,
}

/// Every folder and session in `store`, as an export document.
pub fn export_json(store: &SessionStore) -> serde_json::Result<String> {
    let mut all = Vec::new();
    reading_order(store, None, &mut all).map_err(store_error)?;
    let doc = ExportDoc {
        version: EXPORT_VERSION,
        folders: export_folders(store, None, &all)?,
        sessions: export_sessions(None, &all)?,
    };
    serde_json::to_string_pretty(&doc)
}

/// Add the sessions under `parent` to `out` in the order an import reads a
/// document ([`Collector`]): a folder's own before its sub-folders'. That
/// order is what `jump_session_nth` counts in.
fn reading_order(
    store: &SessionStore,
    parent: Option<i64>,
    out: &mut Vec<SessionConfig>,
) -> rusqlite::Result<()> {
    out.extend(store.list_sessions(parent)?);
    for folder in store.list_folders(parent)? {
        reading_order(store, Some(folder.id), out)?;
    }
    Ok(())
}

fn export_folders(
    store: &SessionStore,
    parent: Option<i64>,
    all: &[SessionConfig],
) -> serde_json::Result<Vec<ExportFolder>> {
    store
        .list_folders(parent)
        .map_err(store_error)?
        .into_iter()
        .map(|folder| {
            Ok(ExportFolder {
                children: export_folders(store, Some(folder.id), all)?,
                sessions: export_sessions(Some(folder.id), all)?,
                name: folder.name,
                icon: folder.icon,
            })
        })
        .collect()
}

/// The sessions directly in `folder`, out of `all` of them.
fn export_sessions(
    folder: Option<i64>,
    all: &[SessionConfig],
) -> serde_json::Result<Vec<Map<String, Value>>> {
    all.iter()
        .filter(|session| session.folder_id == folder)
        .map(|session| {
            let Value::Object(mut fields) = serde_json::to_value(session)? else {
                unreachable!("SessionConfig serializes to an object");
            };
            for key in LOCAL_FIELDS {
                fields.remove(key);
            }
            if let Some(jump) = session.jump_session_id {
                name_jump(&mut fields, jump, all);
            }
            Ok(fields)
        })
        .collect()
}

/// Name jump host `id` in `fields`; when other sessions share its name,
/// `jump_session_nth` counts which of them it is, from 0.
fn name_jump(fields: &mut Map<String, Value>, id: i64, all: &[SessionConfig]) {
    let Some(peer) = all.iter().find(|s| s.id == id) else {
        return;
    };
    fields.insert("jump_session".to_string(), peer.name.clone().into());
    let namesakes: Vec<_> = all.iter().filter(|s| s.name == peer.name).collect();
    if namesakes.len() > 1
        && let Some(nth) = namesakes.iter().position(|s| s.id == id)
    {
        fields.insert("jump_session_nth".to_string(), nth.into());
    }
}

/// A store read failing mid-export surfaces as a serialization error.
fn store_error(e: rusqlite::Error) -> serde_json::Error {
    serde::ser::Error::custom(e)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ImportDoc {
    version: u32,
    folders: Vec<ImportFolder>,
    sessions: Vec<ImportSession>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ImportFolder {
    name: String,
    icon: Option<String>,
    children: Vec<ImportFolder>,
    sessions: Vec<ImportSession>,
}

#[derive(Deserialize)]
struct ImportSession {
    #[serde(flatten)]
    config: SessionConfig,
    #[serde(default)]
    jump_session: Option<String>,
    #[serde(default)]
    jump_session_nth: Option<usize>,
}

/// Parse an export document. A version above [`EXPORT_VERSION`] is an
/// error; unknown fields are ignored.
pub fn parse(text: &str) -> Result<Parsed, ImportError> {
    let doc: ImportDoc =
        serde_json::from_str(text).map_err(|e| ImportError::Parse(e.to_string()))?;
    if doc.version > EXPORT_VERSION {
        return Err(ImportError::UnsupportedVersion(doc.version));
    }
    let mut out = Collector::default();
    out.sessions(doc.sessions, None);
    for folder in doc.folders {
        out.folder(folder, None, 1)?;
    }
    Ok(out.finish())
}

#[derive(Default)]
struct Collector {
    folders: Vec<FolderSpec>,
    sessions: Vec<SessionConfig>,
    /// Each session's `jump_session` and `jump_session_nth`.
    jumps: Vec<Option<(String, Option<usize>)>>,
}

impl Collector {
    fn folder(
        &mut self,
        folder: ImportFolder,
        parent: Option<String>,
        depth: usize,
    ) -> Result<(), ImportError> {
        super::check_folder_depth(depth)?;
        let spec = FolderSpec {
            name: folder.name,
            parent,
            icon: folder.icon,
        };
        let path = spec.path();
        self.folders.push(spec);
        self.sessions(folder.sessions, Some(self.folders.len() - 1));
        for child in folder.children {
            self.folder(child, Some(path.clone()), depth + 1)?;
        }
        Ok(())
    }

    fn sessions(&mut self, sessions: Vec<ImportSession>, folder: Option<usize>) {
        for ImportSession {
            mut config,
            jump_session,
            jump_session_nth,
        } in sessions
        {
            config.id = 0;
            config.folder_id = super::folder_ref(folder);
            config.jump_session_id = None;
            self.sessions.push(config);
            self.jumps
                .push(jump_session.map(|name| (name, jump_session_nth)));
        }
    }

    /// Resolve each `jump_session` to a position ([`jump_target`]); one it
    /// cannot place is dropped with a warning.
    fn finish(mut self) -> Parsed {
        let mut report = ImportReport::default();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, session) in self.sessions.iter().enumerate() {
            by_name.entry(session.name.clone()).or_default().push(index);
        }
        for (index, jump) in self.jumps.into_iter().enumerate() {
            let Some((jump, nth)) = jump else { continue };
            let namesakes = by_name.get(&jump).map_or(&[][..], Vec::as_slice);
            match jump_target(&self.sessions, namesakes, nth) {
                Ok(peer) => self.sessions[index].jump_session_id = Some(peer as i64),
                Err(why) => report.warn(format!(
                    "{}: jump session \"{jump}\" {why}, dropped",
                    self.sessions[index].name
                )),
            }
        }
        (self.folders, self.sessions, report)
    }
}

/// The SSH session a `jump_session` means, among `namesakes` (the positions
/// of the sessions with that name, in reading order): the one
/// `jump_session_nth` picks, or else the only SSH session among them. `Err`
/// says why there is none.
fn jump_target(
    sessions: &[SessionConfig],
    namesakes: &[usize],
    nth: Option<usize>,
) -> Result<usize, String> {
    if namesakes.is_empty() {
        return Err("is not in this import".to_string());
    }
    let is_ssh = |&at: &usize| sessions[at].session_type.can_be_jump_host();
    let not_ssh = || "is not an SSH session".to_string();
    match nth {
        Some(nth) => {
            let at = namesakes
                .get(nth)
                .ok_or_else(|| format!("has no jump_session_nth {nth}"))?;
            Some(*at).filter(is_ssh).ok_or_else(not_ssh)
        }
        None => {
            let ssh: Vec<usize> = namesakes.iter().copied().filter(is_ssh).collect();
            match ssh[..] {
                [only] => Ok(only),
                [] => Err(not_ssh()),
                _ => Err(format!("names {} SSH sessions", ssh.len())),
            }
        }
    }
}
