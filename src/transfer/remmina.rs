//! One Remmina `.remmina` file → one session. `group=` (`/`-nested) is
//! the folder; `server=` splits as `[user@]host[:port]`. Password and
//! passphrase lines are never copied — each is a "secret skipped"
//! warning.

use std::collections::HashMap;

use super::{FolderSet, ImportError, ImportReport, Parsed, split_server};
use crate::store::model::{AuthMethod, RDP_COLOR_DEPTHS, SessionConfig, SessionType};

/// Remmina keys that hold a secret (encrypted or not).
const SECRET_KEYS: [&str; 6] = [
    "password",
    "ssh_password",
    "ssh_passphrase",
    "ssh_tunnel_password",
    "ssh_tunnel_passphrase",
    "gateway_password",
];

/// The value a key file line stands for: Remmina writes GLib key files,
/// whose escapes are `\s`, `\n`, `\t`, `\r` and `\\`. Any other backslash
/// stays as it is written.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            other => {
                out.push('\\');
                out.extend(other);
            }
        }
    }
    out
}

pub fn parse(text: &str) -> Result<Parsed, ImportError> {
    let mut report = ImportReport::default();
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut section: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = Some(name.to_ascii_lowercase());
            continue;
        }
        if section.as_deref().is_some_and(|s| s != "remmina") {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if SECRET_KEYS.contains(&key.as_str()) {
            if !value.is_empty() {
                report.warn(format!("{key}: secret skipped"));
            }
            continue;
        }
        fields.entry(key).or_insert_with(|| unescape(value));
    }

    let get = |key: &str| {
        fields
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    };
    let server = get("server").or(get("ssh_server"));
    let name = get("name")
        .or(server)
        .unwrap_or("Remmina session")
        .to_string();
    let protocol = get("protocol").unwrap_or("").to_ascii_uppercase();
    let session_type = match protocol.as_str() {
        "SSH" | "SFTP" => SessionType::SSH,
        "RDP" => SessionType::RDP,
        "VNC" => SessionType::VNC,
        other => {
            report.skipped += 1;
            report.warn(format!(
                "{name}: protocol \"{other}\" is not supported, skipped"
            ));
            return Ok((Vec::new(), Vec::new(), report));
        }
    };
    if protocol == "SFTP" {
        report.warn(format!("{name}: SFTP profile imported as an SSH session"));
    }
    let Some(server) = server else {
        report.skipped += 1;
        report.warn(format!("{name}: no server, skipped"));
        return Ok((Vec::new(), Vec::new(), report));
    };

    let (server_user, host, port) = split_server(server);
    // `user@` and `:22` name no host.
    if host.trim().is_empty() {
        report.skipped += 1;
        report.warn(format!("{name}: no host, skipped"));
        return Ok((Vec::new(), Vec::new(), report));
    }
    let port = port.unwrap_or_else(|text| {
        report.warn(format!(
            "{name}: port in \"{text}\" is not a number, ignored"
        ));
        None
    });
    let mut folders = FolderSet::default();
    let folder = match get("group").or(get("groups")) {
        Some(g) => folders.ensure(g.split('/'))?,
        None => None,
    };
    let mut session = SessionConfig {
        name: name.clone(),
        session_type: session_type.clone(),
        folder_id: super::folder_ref(folder),
        host: Some(host),
        port,
        username: server_user
            .or(get("username").map(str::to_string))
            .or(get("ssh_username").map(str::to_string)),
        ..SessionConfig::default()
    };
    match session_type {
        SessionType::SSH => {
            session.auth_method = match get("ssh_auth") {
                None => None,
                Some("0") => Some(AuthMethod::Password),
                Some("1") | Some("3") => Some(AuthMethod::Key),
                Some("2") => Some(AuthMethod::Agent),
                Some("5") => Some(AuthMethod::KeyboardInteractive),
                Some(other) => {
                    report.warn(format!(
                        "{name}: ssh_auth {other} has no Wayterm equivalent, ignored"
                    ));
                    None
                }
            };
            session.key_path = get("ssh_privatekey").map(str::to_string);
            if get("ssh_auth").is_none() {
                super::key_method_from_path(&mut session);
            }
        }
        SessionType::RDP => {
            session.rdp_domain = get("domain").map(str::to_string);
            // A size of zero is no size: the session keeps the default one.
            let size = |key: &str| get(key).and_then(|v| v.parse().ok()).filter(|&n| n > 0);
            session.rdp_width = size("resolution_width");
            session.rdp_height = size("resolution_height");
            match get("colordepth") {
                // "Automatic", the default of a new install: no depth is set.
                None | Some("99") => {}
                // Remmina's other kinds of 32-bit color.
                Some("0" | "63" | "64" | "65" | "66") => session.rdp_color_depth = Some(32),
                Some(value) => {
                    session.rdp_color_depth = value
                        .parse()
                        .ok()
                        .filter(|depth| RDP_COLOR_DEPTHS.contains(depth));
                    if session.rdp_color_depth.is_none() {
                        report.warn(format!(
                            "{name}: colordepth {value} has no Wayterm equivalent, ignored"
                        ));
                    }
                }
            }
        }
        _ => {
            session.vnc_color_depth = get("colordepth").and_then(|v| v.parse().ok());
        }
    }
    if get("ssh_tunnel_enabled") == Some("1") {
        report.warn(format!("{name}: SSH tunnel settings not imported"));
    }
    Ok((folders.folders, vec![session], report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_protocol_is_skipped() {
        let (_, sessions, report) = parse("[remmina]\nname=x\nprotocol=SPICE\nserver=h\n").unwrap();
        assert!(sessions.is_empty());
        assert_eq!(report.skipped, 1);
        assert!(report.warnings[0].text.contains("SPICE"));
    }

    #[test]
    fn missing_server_is_skipped() {
        let (_, sessions, report) = parse("[remmina]\nname=x\nprotocol=SSH\n").unwrap();
        assert!(sessions.is_empty());
        assert_eq!(report.skipped, 1);
    }

    #[test]
    fn server_without_a_host_is_skipped() {
        for server in ["user@", ":22"] {
            let (_, sessions, report) = parse(&format!(
                "[remmina]\nname=x\nprotocol=SSH\nserver={server}\n"
            ))
            .unwrap();
            assert!(sessions.is_empty(), "{server}");
            assert_eq!(report.skipped, 1, "{server}");
            assert_eq!(report.warnings[0].text, "x: no host, skipped", "{server}");
        }
    }
}
