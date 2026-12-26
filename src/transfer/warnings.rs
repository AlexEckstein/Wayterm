//! What an import tells the user before it is written: the settings that
//! let a file run programs, open ports or choose whom to trust, then
//! everything else. All of it quotes the imported file, so the text is made
//! safe to show here: one line each, nothing invisible, nothing endless.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::net::IpAddr;

use crate::store::SessionStore;
use crate::store::model::{ForwardKind, ForwardRule, HostKeyPolicy, SessionConfig};

/// Longest imported value shown whole.
const MAX_VALUE: usize = 80;
/// Longest [`WarningKind::Other`] text shown whole.
const MAX_OTHER: usize = 400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WarningKind {
    /// A setting to judge before importing; always shown in full.
    Security,
    /// Something skipped, ignored or changed.
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Warning {
    pub kind: WarningKind,
    /// One line of plain text, never markup.
    pub text: String,
}

impl Warning {
    pub(super) fn other(text: &str) -> Self {
        Self {
            kind: WarningKind::Other,
            text: visible(&shorten(text, MAX_OTHER)),
        }
    }

    fn security(text: String) -> Self {
        Self {
            kind: WarningKind::Security,
            text,
        }
    }
}

/// The risky settings in `sessions`, worst first. Sessions that share a
/// value share a line, so a long import stays readable.
pub(super) fn security_warnings(sessions: &[SessionConfig]) -> Vec<Warning> {
    let mut lines = Vec::new();

    let shells = sessions
        .iter()
        .filter_map(|s| Some((set(&s.local_shell)?, s)));
    for (shell, users) in by_value(shells) {
        lines.push(format!(
            "Runs {} as the local shell: {}",
            quoted(shell),
            names(&users)
        ));
    }

    let unverified: Vec<_> = sessions
        .iter()
        .filter(|s| s.host_key_policy == Some(HostKeyPolicy::Off))
        .collect();
    if !unverified.is_empty() {
        lines.push(format!(
            "Host key verification is off: {}",
            names(&unverified)
        ));
    }

    let trusting: Vec<_> = sessions
        .iter()
        .filter_map(|s| {
            let count = s.host_keys.as_ref().filter(|keys| !keys.is_empty())?.len();
            let keys = if count == 1 { "key" } else { "keys" };
            Some(match set(&s.host) {
                Some(host) => format!("{} ({count} {keys} for {})", quoted(&s.name), quoted(host)),
                None => format!("{} ({count} {keys})", quoted(&s.name)),
            })
        })
        .collect();
    if !trusting.is_empty() {
        lines.push(format!(
            "Trusts host keys from this file without asking: {}",
            trusting.join(", ")
        ));
    }

    let (mut exposed, mut private) = (Vec::new(), Vec::new());
    for session in sessions {
        let rules = session.forward_rules.iter().flatten();
        let (open, local): (Vec<_>, Vec<_>) = rules.partition(|rule| reaches_network(rule));
        let name = quoted(&session.name);
        if !open.is_empty() {
            exposed.push(format!(
                "Port forwards other machines can reach, in {name}: {}",
                forwards(&open)
            ));
        }
        if !local.is_empty() {
            private.push(format!("Port forwards in {name}: {}", forwards(&local)));
        }
    }
    lines.append(&mut exposed);
    lines.append(&mut private);

    let key_paths = sessions.iter().filter_map(|s| Some((set(&s.key_path)?, s)));
    for (path, users) in by_value(key_paths) {
        lines.push(format!(
            "Uses the key file {}: {}",
            quoted(path),
            names(&users)
        ));
    }

    lines.into_iter().map(Warning::security).collect()
}

/// Warns when an imported session is named like one in `store`: a secret
/// saved by name alone (doc 05) answers for both, whatever their hosts.
pub(super) fn name_clash(
    store: &SessionStore,
    sessions: &[SessionConfig],
) -> rusqlite::Result<Option<Warning>> {
    let mut existing = HashSet::new();
    let mut parents = vec![None];
    while let Some(parent) = parents.pop() {
        existing.extend(store.list_sessions(parent)?.into_iter().map(|s| s.name));
        parents.extend(store.list_folders(parent)?.iter().map(|f| Some(f.id)));
    }
    let clashes: Vec<_> = sessions
        .iter()
        .filter(|s| existing.contains(&s.name))
        .map(|s| match set(&s.host) {
            Some(host) => format!("{} (host {})", quoted(&s.name), quoted(host)),
            None => quoted(&s.name),
        })
        .collect();
    Ok((!clashes.is_empty()).then(|| {
        Warning::security(format!(
            "Named like a session you already have, so a password saved under that name \
             would be used here too: {}",
            clashes.join(", ")
        ))
    }))
}

/// A field's value; blank text means unset to everything that reads it.
fn set(field: &Option<String>) -> Option<&str> {
    field.as_deref().filter(|value| !value.is_empty())
}

/// `pairs` grouped by value, in the order the values first appear.
fn by_value<'a>(
    pairs: impl Iterator<Item = (&'a str, &'a SessionConfig)>,
) -> Vec<(&'a str, Vec<&'a SessionConfig>)> {
    let mut groups: Vec<(&str, Vec<&SessionConfig>)> = Vec::new();
    let mut index = HashMap::new();
    for (value, session) in pairs {
        let at = *index.entry(value).or_insert(groups.len());
        if at == groups.len() {
            groups.push((value, Vec::new()));
        }
        groups[at].1.push(session);
    }
    groups
}

fn names(sessions: &[&SessionConfig]) -> String {
    let names: Vec<_> = sessions.iter().map(|s| quoted(&s.name)).collect();
    names.join(", ")
}

/// Whether the rule listens beyond loopback. A host name other than
/// `localhost` counts as reachable: only a lookup could tell.
fn reaches_network(rule: &ForwardRule) -> bool {
    let addr = rule.bind_addr.trim();
    rule.kind == ForwardKind::Local
        && !addr.is_empty()
        && !addr.eq_ignore_ascii_case("localhost")
        && !addr.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn forwards(rules: &[&ForwardRule]) -> String {
    let rules: Vec<_> = rules
        .iter()
        .map(|rule| {
            let bind = match rule.bind_addr.trim() {
                "" => "127.0.0.1",
                addr => addr,
            };
            let note = match (&rule.kind, rule.enabled) {
                (ForwardKind::Local, true) => "",
                (ForwardKind::Local, false) => " (off)",
                (ForwardKind::Remote, _) => " (remote, never started)",
                (ForwardKind::Dynamic, _) => " (dynamic, never started)",
            };
            format!(
                "{} to {}{note}",
                endpoint(bind, rule.bind_port),
                endpoint(&rule.remote_host, rule.remote_port)
            )
        })
        .collect();
    rules.join(", ")
}

/// `"host:port"`, the port never shortened away.
fn endpoint(host: &str, port: u16) -> String {
    let host = shorten(host, MAX_VALUE);
    if host.contains(':') {
        quote(&format!("[{host}]:{port}"))
    } else {
        quote(&format!("{host}:{port}"))
    }
}

/// An imported value in quotes, which it cannot close early.
fn quoted(value: &str) -> String {
    quote(&shorten(value, MAX_VALUE))
}

fn quote(value: &str) -> String {
    let value = visible(value).replace('"', "\\\"");
    format!("\"{value}\"")
}

/// `text`, or its start and end around "…" when longer than `max`: a path
/// says what it is at its end.
fn shorten(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let half = max / 2;
    let head = text.chars().take(half);
    let tail = text.chars().skip(count - half);
    head.chain(['…']).chain(tail).collect()
}

/// `text` with characters that have no visible form (controls, line breaks,
/// bidi overrides, zero-width) spelled out as `\u{…}`.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_hidden(c) {
            let _ = write!(out, "{}", c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'                       // soft hyphen
                | '\u{34f}'                // combining grapheme joiner
                | '\u{61c}'                // Arabic letter mark
                | '\u{115f}'..='\u{1160}'  // Hangul fillers
                | '\u{17b4}'..='\u{17b5}'  // Khmer inherent vowels
                | '\u{180b}'..='\u{180f}'  // Mongolian selectors
                | '\u{200b}'..='\u{200f}'  // zero-width, direction marks
                | '\u{2028}'..='\u{202e}'  // line separators, bidi
                | '\u{2060}'..='\u{206f}'  // invisible operators, bidi isolates
                | '\u{2800}'               // blank Braille pattern
                | '\u{3164}'               // Hangul filler
                | '\u{feff}'               // byte order mark
                | '\u{ffa0}'               // halfwidth Hangul filler
                | '\u{fff0}'..='\u{fffb}'  // interlinear annotation
                | '\u{e0000}'..='\u{e0fff}' // tags, variation selectors
        )
}

#[cfg(test)]
mod tests;
