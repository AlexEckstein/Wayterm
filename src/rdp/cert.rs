//! RDP server-certificate trust, TOFU like SSH host keys (doc 08
//! §Certificates). Known fingerprints live in the `rdp_trust` table, one per
//! `(host, port)`, and reach xfreerdp as `/cert:fingerprint:sha256:<hex>`;
//! in that mode xfreerdp writes nothing to its own store, so the table is
//! the only source of truth. `/cert:ignore` is never emitted.
//!
//! The tab's dial pins the stored fingerprint, or on first contact one the
//! user accepted, and xfreerdp refuses any other certificate at TLS.
//! [`parse_seen_fingerprint`] reads the one it was shown from stderr, and
//! [`changed_fingerprint`] says whether that is not the pinned one.
//! Fingerprints are 64 lowercase hex characters, no colons
//! ([`is_valid_fingerprint`]).

/// Prefix of the xfreerdp argv token carrying a pinned SHA-256 fingerprint.
pub const CERT_ARG_PREFIX: &str = "/cert:fingerprint:sha256:";

/// The fingerprint `stderr` shows the server presented, if it is not the
/// `pinned` one: the certificate changed. `None` when they agree, and when
/// none can be read.
pub fn changed_fingerprint(pinned: &str, stderr: &[String]) -> Option<String> {
    parse_seen_fingerprint(stderr).filter(|seen| seen != pinned)
}

/// True when `s` has the fingerprint shape: 64 lowercase hex chars, no
/// colons. Rejects empty strings, colon-separated forms (`aa:bb:…`), and
/// uppercase — all of which xfreerdp would refuse in fingerprint mode.
pub fn is_valid_fingerprint(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The first-contact probe's pin: no certificate matches the all-zero
/// SHA-256, so xfreerdp refuses at TLS, printing the server's real
/// thumbprint on stderr and storing nothing.
pub const PROBE_FINGERPRINT: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// The fingerprint the server actually presented, parsed from xfreerdp's
/// stderr (as captured on 3.15 and 3.32). Two real line shapes exist —
///
/// ```text
/// [time] [pid:tid] [ERROR][com.freerdp.crypto] - [fn]: The fingerprint for the host key sent by the remote host is 11:1e:94:…
///     Thumbprint:  11:1e:94:…
/// ```
///
/// The value is normalized (colons stripped, lowercased) and shape-checked.
///
/// The server controls text on the same stream (its certificate's names
/// are printed before the fingerprint), so each shape is anchored: the key
/// line must be the whole log message, `Thumbprint:` must start the line,
/// and every match must agree — otherwise `None`, never a guess. xfreerdp,
/// not this parser, enforces the pin; this only decides what the user sees
/// and what is recorded.
pub fn parse_seen_fingerprint(lines: &[String]) -> Option<String> {
    let mut found: Option<String> = None;
    for candidate in lines.iter().filter_map(|line| fingerprint_on(line)) {
        match &found {
            None => found = Some(candidate),
            Some(first) if *first == candidate => {}
            Some(_) => return None,
        }
    }
    found
}

/// The fingerprint one stderr line carries in either FreeRDP shape.
fn fingerprint_on(line: &str) -> Option<String> {
    const KEY_MARK: &str = "The fingerprint for the host key sent by the remote host is ";
    const THUMB_MARK: &str = "Thumbprint:";
    let bare = line.trim_start();
    let value = bare
        .strip_prefix(THUMB_MARK)
        .or_else(|| bare.strip_prefix(KEY_MARK))
        .or_else(|| log_message(line)?.strip_prefix(KEY_MARK))?;
    let compact: String = value
        .split_whitespace()
        .next()?
        .chars()
        .filter(|c| *c != ':')
        .collect::<String>()
        .to_ascii_lowercase();
    is_valid_fingerprint(&compact).then_some(compact)
}

/// The message of a WLog line in FreeRDP's default layout,
/// `[time] [pid:tid] [LEVEL][tag] - [function]: message`. The child's
/// environment is cleared, so no `WLOG_PREFIX` can change the layout. A line
/// that does not start with that `[` is not a log line, whatever it quotes
/// further on.
fn log_message(line: &str) -> Option<&str> {
    let line = line.strip_prefix('[')?;
    let after_tag = &line[line.find(" - [")? + " - [".len()..];
    Some(&after_tag[after_tag.find("]: ")? + "]: ".len()..])
}

#[cfg(test)]
mod tests;
