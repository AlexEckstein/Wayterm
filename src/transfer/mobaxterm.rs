//! A MobaXterm `.ini` / `.mxtsessions` export → sessions. Every
//! `[Bookmarks…]` section is one folder, its `SubRep=` path
//! (`\`-separated) the nesting; each other line is a bookmark,
//! `name=#type#field%field%…#…`. Fields 1–3 of an SSH, RDP, or VNC
//! bookmark are host, port, and user; nothing else is mapped.
//! `[Passwords]` and `[Credentials]` are never read.

use super::{FolderSet, ImportError, ImportReport, Parsed};
use crate::store::model::{SessionConfig, SessionType};

/// Sections that hold saved secrets.
const SECRET_SECTIONS: [&str; 2] = ["passwords", "credentials"];

/// Bookmark keys that describe the section, not a session.
const SECTION_KEYS: [&str; 2] = ["subrep", "imgnum"];

pub fn parse(text: &str) -> Result<Parsed, ImportError> {
    let mut report = ImportReport::default();
    let mut folders = FolderSet::default();
    let mut sessions = Vec::new();
    let mut ssh_partial = 0;
    for section in sections(text) {
        let lowered = section.name.to_ascii_lowercase();
        if SECRET_SECTIONS.contains(&lowered.as_str()) {
            report.warn(format!(
                "[{}] section skipped: secrets are never imported",
                section.name
            ));
            continue;
        }
        if !is_bookmarks(&section.name) {
            continue;
        }
        let folder = match section
            .entries
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("subrep"))
        {
            Some((_, path)) => folders.ensure(path.split('\\'))?,
            None => None,
        };
        for (name, value) in &section.entries {
            if SECTION_KEYS.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            match bookmark(name, value, folder) {
                Ok(session) => {
                    if session.session_type == SessionType::SSH {
                        ssh_partial += 1;
                    }
                    sessions.push(session);
                }
                Err(reason) => {
                    report.skipped += 1;
                    report.warn(format!("{name}: {reason}, skipped"));
                }
            }
        }
    }
    if ssh_partial > 0 {
        report.warn(format!(
            "{ssh_partial} MobaXterm SSH session(s): only host, port and user imported \
             (key, agent, gateway and terminal settings are not)"
        ));
    }
    Ok((folders.folders, sessions, report))
}

/// One bookmark line → a session, or why not.
fn bookmark(name: &str, value: &str, folder: Option<usize>) -> Result<SessionConfig, String> {
    let mut parts = value.split('#');
    let (Some(""), Some(kind), Some(fields)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("not a MobaXterm bookmark".to_string());
    };
    let session_type = match kind {
        "109" => SessionType::SSH,
        "91" => SessionType::RDP,
        "128" => SessionType::VNC,
        other => return Err(format!("session type {other} is not supported")),
    };
    let fields: Vec<&str> = fields.split('%').collect();
    let field = |i: usize| fields.get(i).map(|f| f.trim()).filter(|f| !f.is_empty());
    let host = field(1).ok_or("no host")?;
    let port = match field(2) {
        Some(port) => Some(
            port.parse::<u16>()
                .map_err(|_| format!("port \"{port}\" is not a number"))?,
        ),
        None => None,
    };
    Ok(SessionConfig {
        name: name.to_string(),
        session_type,
        folder_id: super::folder_ref(folder),
        host: Some(host.to_string()),
        port,
        username: field(3).map(str::to_string),
        ..SessionConfig::default()
    })
}

struct Section {
    name: String,
    entries: Vec<(String, String)>,
}

fn is_bookmarks(section: &str) -> bool {
    section.to_ascii_lowercase().starts_with("bookmarks")
}

/// A minimal ini reader: `[name]` headers, `key=value` lines, `;`/`#`
/// comments. Lines before the first header are dropped.
///
/// A bookmark's value starts with `#`, so in a bookmarks section a line with
/// `=#` is one even where its name starts like a comment, and its name, which
/// may hold `=`, ends there.
fn sections(text: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for line in text.lines().map(str::trim) {
        let bookmark = line.contains("=#")
            && sections
                .last()
                .is_some_and(|section| is_bookmarks(&section.name));
        if line.is_empty() || !bookmark && (line.starts_with(';') || line.starts_with('#')) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            sections.push(Section {
                name: name.trim().to_string(),
                entries: Vec::new(),
            });
            continue;
        }
        let split = line.split_once('=').map(|(key, value)| {
            let section_key = SECTION_KEYS.contains(&key.trim().to_ascii_lowercase().as_str());
            match line.find("=#") {
                Some(at) if bookmark && !section_key => (&line[..at], &line[at + 1..]),
                _ => (key, value),
            }
        });
        if let (Some(section), Some((key, value))) = (sections.last_mut(), split) {
            section
                .entries
                .push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_rejects_unsupported_and_malformed() {
        assert!(
            bookmark("t", "#98#0%host%23%%", None)
                .unwrap_err()
                .contains("98")
        );
        assert!(bookmark("t", "plain", None).is_err());
        assert!(bookmark("t", "#109#0%%22%", None).is_err());
        assert!(bookmark("t", "#109#0%h%notaport%", None).is_err());
    }

    /// A session name may start with what opens an ini comment.
    #[test]
    fn bookmark_named_like_a_comment_is_read() {
        let (_, sessions, report) = parse(
            "[Bookmarks]\n\
             #1 web=#109#0%h%22%u%\n\
             ;2 db=#109#0%h%22%u%\n\
             # a comment\n",
        )
        .unwrap();
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["#1 web", ";2 db"]);
        assert_eq!(report.skipped, 0);
    }

    /// A session name may hold `=`: it ends at the `=#` that starts the
    /// value. A section's own lines still split at their first `=`.
    #[test]
    fn bookmark_name_may_hold_an_equals_sign() {
        let (folders, sessions, report) = parse(
            "[Bookmarks]\n\
             SubRep=a=#b\n\
             a=b=#109#0%h%22%u%\n\
             #x=1=#109#0%h%22%u%\n",
        )
        .unwrap();
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a=b", "#x=1"]);
        assert_eq!(report.skipped, 0);
        assert_eq!(folders[0].name, "a=#b");
    }

    #[test]
    fn ini_reader_keeps_section_order() {
        let got = sections("junk=1\n[A]\nk = v\n; c\n[B]\n");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].entries, vec![("k".to_string(), "v".to_string())]);
        assert!(got[1].entries.is_empty());
    }
}
