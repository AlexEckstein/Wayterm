//! An Asbru-CM YAML export → folders and sessions. Entries live under
//! `environments` (or at the top level), keyed by uuid; `_is_group` marks
//! a folder and `parent` names its parent's uuid (`__PAC__ROOT__` = the
//! root). Any field naming a password or passphrase is never copied, apart
//! from `passphrase user`, which holds the login of a public key entry.

use std::collections::{BTreeSet, HashMap};

use saphyr::{LoadableYamlNode, Scalar, Yaml};
use saphyr_parser::{BufferedInput, Event, Parser};

use super::{FolderSet, ImportError, ImportReport, MAX_FOLDER_DEPTH, Parsed};
use crate::store::model::{AuthMethod, SessionConfig, SessionType};

/// The `parent` of a top-level entry.
const ROOT: &str = "__PAC__ROOT__";

/// The most levels that lists and mappings may nest, an alias counting with
/// the levels of what it names. The YAML reader calls itself for every level
/// with no bound of its own.
pub(super) const MAX_DEPTH: usize = 1024;

/// The most nodes the YAML reader may have to build: every value, list and
/// mapping, keys included. An alias is a copy of all it names, and the reader
/// keeps one more of each anchored node for the aliases to come. 10,000
/// sessions of 60 fields each are some 1.2 million.
pub(super) const MAX_NODES: usize = 3_000_000;

/// The most bytes of values and tags in those nodes, copies included. At both
/// limits, the reader and the sessions made from it take about 1 GB.
pub(super) const MAX_TEXT: usize = 64 << 20;

/// Fields read here (or deliberately structural). `passphrase user` is a
/// user name, whatever its key says.
const KNOWN_FIELDS: [&str; 11] = [
    "_is_group",
    "name",
    "parent",
    "children",
    "method",
    "ip",
    "port",
    "user",
    "auth type",
    "public key",
    "passphrase user",
];

/// What the YAML reader builds for a node, all that is in it included.
#[derive(Clone, Copy, Default)]
struct Extent {
    /// Levels of lists and mappings.
    levels: usize,
    nodes: usize,
    /// Bytes of values and tags.
    text: usize,
}

impl Extent {
    /// One node: a value, or a list or mapping that has just opened.
    fn one(levels: usize, text: usize) -> Self {
        Self {
            levels,
            nodes: 1,
            text,
        }
    }

    /// Count `other` in, stopping at the top: an alias of an alias doubles the
    /// count, and so on with every line.
    fn add(&mut self, other: Self) {
        self.nodes = self.nodes.saturating_add(other.nodes);
        self.text = self.text.saturating_add(other.text);
    }
}

/// Refuse `text` if what the reader would build from it nests past
/// [`MAX_DEPTH`] or is larger than [`MAX_NODES`] or [`MAX_TEXT`]. The parser
/// hands out one event at a time, without calling itself or copying what an
/// alias names, so this finds out before the reader starts on the file.
pub(super) fn check_limits(text: &str) -> Result<(), ImportError> {
    let too_deep = || {
        ImportError::Parse(format!(
            "lists and mappings nest more than {MAX_DEPTH} levels deep"
        ))
    };
    // The open lists and mappings: each one's anchor and what it holds so far.
    let mut open: Vec<(usize, Extent)> = Vec::new();
    // What the node each anchor names holds.
    let mut anchored: HashMap<usize, Extent> = HashMap::new();
    // All the reader would hold.
    let mut total = Extent::default();
    for event in Parser::new(BufferedInput::new(text.chars())) {
        let (event, _) = event.map_err(|e| ImportError::Parse(e.to_string()))?;
        // A node that is now complete.
        let (anchor, node) = match event {
            Event::SequenceStart(anchor, tag) | Event::MappingStart(anchor, tag) => {
                // The reader keeps the tag of a list or mapping.
                let tag = tag.map_or(0, |tag| tag.handle.len() + tag.suffix.len());
                let node = Extent::one(1, tag);
                total.add(node);
                open.push((anchor, node));
                if open.len() > MAX_DEPTH {
                    return Err(too_deep());
                }
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => match open.pop() {
                Some(node) => node,
                None => continue,
            },
            Event::Scalar(value, _, anchor, tag) => {
                let tag = tag.map_or(0, |tag| tag.handle.len() + tag.suffix.len());
                let node = Extent::one(0, value.len() + tag);
                total.add(node);
                (anchor, node)
            }
            Event::Alias(id) => {
                // The reader makes one bad value of a node that is still open.
                let open_node = Extent::one(0, 0);
                let node = anchored.get(&id).copied().unwrap_or(open_node);
                if open.len() + node.levels > MAX_DEPTH {
                    return Err(too_deep());
                }
                total.add(node);
                (0, node)
            }
            _ => continue,
        };
        // Anchors are numbered from 1.
        if anchor > 0 {
            anchored.insert(anchor, node);
            total.add(node);
        }
        if let Some((_, parent)) = open.last_mut() {
            parent.levels = parent.levels.max(node.levels + 1);
            parent.add(node);
        }
    }
    if total.nodes > MAX_NODES || total.text > MAX_TEXT {
        return Err(ImportError::Parse(format!(
            "the file holds more than {MAX_NODES} values or {} MiB of text, \
             an alias counting with what it names",
            MAX_TEXT >> 20
        )));
    }
    Ok(())
}

pub fn parse(text: &str) -> Result<Parsed, ImportError> {
    check_limits(text)?;
    let docs = Yaml::load_from_str(text).map_err(|e| ImportError::Parse(e.to_string()))?;
    let top = match docs.as_slice() {
        [doc] if doc.is_mapping() => doc,
        _ => {
            return Err(ImportError::Parse(
                "not an Asbru export (no mapping)".to_string(),
            ));
        }
    };
    let entries = top
        .as_mapping_get("environments")
        .filter(|environments| environments.is_mapping())
        .unwrap_or(top);
    let entries: Vec<(String, &Yaml)> = entries
        .as_mapping()
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.is_mapping())
        .filter_map(|(key, value)| Some((key.as_str()?.to_string(), value)))
        .filter(|(key, _)| !key.starts_with("__"))
        .collect();
    let groups: HashMap<&str, &Yaml> = entries
        .iter()
        .filter(|(_, entry)| truthy(entry.as_mapping_get("_is_group")))
        .map(|(uuid, entry)| (uuid.as_str(), *entry))
        .collect();

    let mut report = ImportReport::default();
    let mut folders = FolderSet::default();
    let mut sessions = Vec::new();
    let mut secrets = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    for (uuid, entry) in &entries {
        let name = text_field(entry, "name").unwrap_or_else(|| uuid.clone());
        let mut path = group_path(&groups, text_field(entry, "parent"));
        if groups.contains_key(uuid.as_str()) {
            // Empty groups are kept too.
            path.push(name);
            folders.ensure(path.iter().map(String::as_str))?;
            continue;
        }
        let folder = folders.ensure(path.iter().map(String::as_str))?;
        for (key, value) in entry.as_mapping().into_iter().flatten() {
            let Some(key) = key.as_str() else { continue };
            let lowered = key.to_ascii_lowercase();
            if KNOWN_FIELDS.contains(&lowered.as_str()) || is_blank(value) {
                continue;
            }
            if lowered.contains("pass") || lowered.contains("secret") {
                secrets.insert(key.to_string());
            } else {
                unknown.insert(key.to_string());
            }
        }
        let method = text_field(entry, "method").unwrap_or_default();
        let session_type = if method.starts_with("SSH") {
            SessionType::SSH
        } else if method.starts_with("RDP") {
            SessionType::RDP
        } else if method.starts_with("VNC") {
            SessionType::VNC
        } else {
            report.skipped += 1;
            report.warn(format!(
                "{name}: method \"{method}\" is not supported, skipped"
            ));
            continue;
        };
        let Some(host) = text_field(entry, "ip") else {
            report.skipped += 1;
            report.warn(format!("{name}: no host, skipped"));
            continue;
        };
        let port = match text_field(entry, "port") {
            Some(port) => match port.parse::<u16>() {
                Ok(port) => Some(port),
                Err(_) => {
                    report.warn(format!("{name}: port \"{port}\" is not a number, ignored"));
                    None
                }
            },
            None => None,
        };
        let mut session = SessionConfig {
            name,
            session_type,
            folder_id: super::folder_ref(folder),
            host: Some(host),
            port,
            username: text_field(entry, "user"),
            ..SessionConfig::default()
        };
        if session.session_type == SessionType::SSH {
            match text_field(entry, "auth type").as_deref() {
                Some("publickey") => {
                    session.auth_method = Some(AuthMethod::Key);
                    session.key_path = text_field(entry, "public key");
                    // Asbru keeps the login of such an entry apart.
                    if let Some(user) = text_field(entry, "passphrase user") {
                        session.username = Some(user);
                    }
                }
                Some("userpass") => session.auth_method = Some(AuthMethod::Password),
                _ => {}
            }
        }
        sessions.push(session);
    }
    if !secrets.is_empty() {
        report.warn(format!(
            "secret skipped: {} (never imported)",
            secrets.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !unknown.is_empty() {
        report.warn(format!(
            "Asbru fields not imported: {}",
            unknown.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok((folders.folders, sessions, report))
}

/// Names of the groups from the root down to `parent`, stopping one group
/// past the folder depth limit so a long chain is not walked whole. A
/// dangling or cyclic parent chain stops where it breaks.
fn group_path(groups: &HashMap<&str, &Yaml>, mut parent: Option<String>) -> Vec<String> {
    let mut path = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(uuid) = parent.filter(|p| p != ROOT) {
        if path.len() > MAX_FOLDER_DEPTH {
            break;
        }
        let Some(group) = groups.get(uuid.as_str()) else {
            break;
        };
        if !seen.insert(uuid.clone()) {
            break;
        }
        path.push(text_field(group, "name").unwrap_or_else(|| uuid.clone()));
        parent = text_field(group, "parent");
    }
    path.reverse();
    path
}

/// A scalar field as text; blank → `None`.
fn text_field(entry: &Yaml, key: &str) -> Option<String> {
    let text = match entry.as_mapping_get(key)? {
        Yaml::Value(Scalar::String(s)) => s.trim().to_string(),
        Yaml::Value(Scalar::Integer(n)) => n.to_string(),
        Yaml::Value(Scalar::FloatingPoint(n)) => n.to_string(),
        Yaml::Value(Scalar::Boolean(b)) => b.to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn truthy(value: Option<&Yaml>) -> bool {
    match value {
        Some(Yaml::Value(Scalar::Boolean(b))) => *b,
        Some(Yaml::Value(Scalar::Integer(n))) => *n != 0,
        Some(Yaml::Value(Scalar::String(s))) => matches!(s.trim(), "1" | "true" | "yes"),
        _ => false,
    }
}

/// Null, empty, zero, or false: a field left at its default.
fn is_blank(value: &Yaml) -> bool {
    match value {
        Yaml::Value(Scalar::Null) => true,
        Yaml::Value(Scalar::Boolean(b)) => !b,
        Yaml::Value(Scalar::Integer(n)) => *n == 0,
        Yaml::Value(Scalar::FloatingPoint(n)) => n.0 == 0.0,
        Yaml::Value(Scalar::String(s)) => s.trim().is_empty(),
        Yaml::Sequence(s) => s.is_empty(),
        Yaml::Mapping(m) => m.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_a_mapping_is_a_parse_error() {
        assert!(matches!(parse("- a\n- b\n"), Err(ImportError::Parse(_))));
        assert!(matches!(parse("a: [b\n"), Err(ImportError::Parse(_))));
    }

    #[test]
    fn group_cycle_terminates() {
        let (folders, sessions, _) = parse(
            "a: {_is_group: 1, name: A, parent: b}\n\
             b: {_is_group: 1, name: B, parent: a}\n\
             s: {name: s, method: SSH, ip: h, parent: a}\n",
        )
        .unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(!folders.is_empty());
    }
}
