//! The Bitwarden source (doc 05 §Bitwarden): the `bw` CLI, read-only, and
//! the status probe the Settings page shows.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::value::RawValue;
use zeroize::Zeroizing;

use super::CredentialSource;

/// How long one `bw` invocation may run before it is killed.
pub const BITWARDEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The most output one `bw` invocation may print; more is a failure.
const BITWARDEN_MAX_OUTPUT: usize = 16 * 1024 * 1024;

/// The Bitwarden item a session resolves: `wayterm/<session_name>`.
pub fn bitwarden_item_name(session_name: &str) -> String {
    format!("wayterm/{session_name}")
}

/// Read-only source backed by the Bitwarden CLI (doc 05
/// §Bitwarden): one `bw list items` per lookup, nothing cached. The vault
/// session key comes from `BW_SESSION` at construction and reaches the
/// child through its environment only — argv is world-readable in
/// `/proc/<pid>/cmdline`.
pub struct BitwardenSource {
    bin: String,
    item: String,
    session_key: Option<Zeroizing<String>>,
    timeout: Duration,
}

impl BitwardenSource {
    /// A source for `session_name`, running `bin`, with the user's
    /// `BW_SESSION` (if any).
    pub fn new(bin: &str, session_name: &str) -> Self {
        let session_key = std::env::var("BW_SESSION").ok().map(Zeroizing::new);
        Self::with_session_key(bin, session_name, session_key)
    }

    /// As [`Self::new`], with the session key given rather than read from
    /// the environment.
    pub fn with_session_key(
        bin: &str,
        session_name: &str,
        session_key: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            bin: bin.to_string(),
            item: bitwarden_item_name(session_name),
            session_key,
            timeout: BITWARDEN_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl CredentialSource for BitwardenSource {
    /// The item's password answers whatever secret the session's method
    /// asks for (a session has one method, so one secret).
    fn lookup(&self, session_id: &str, _secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        let mut cmd = Command::new(&self.bin);
        // Any `bw` search, `bw get` included, matches substrings, so the
        // exact name is picked out of the results here.
        cmd.args(["list", "items", "--search", &self.item, "--nointeraction"]);
        match &self.session_key {
            Some(key) => cmd.env("BW_SESSION", key.as_str()),
            None => cmd.env_remove("BW_SESSION"),
        };
        let found = run_with_timeout(cmd, self.timeout).and_then(|(status, stdout)| {
            if !status.success() {
                return Err(format!("bw failed: {status}"));
            }
            item_password(&stdout, &self.item).map_err(str::to_string)
        });
        match found {
            Ok(secret) => Some(secret),
            Err(err) => {
                // The item name is the session's name: never logged.
                tracing::warn!(
                    provider = "bitwarden",
                    session = %session_id,
                    error = %err,
                    "credential lookup failed"
                );
                None
            }
        }
    }

    // Read-only: the trait's default `store` answers `Unavailable`.
    fn source_name(&self) -> &str {
        "bitwarden"
    }
}

/// The two fields read from a vault item. Raw, because `serde_json` decodes
/// an escaped string through a buffer it does not wipe.
#[derive(Deserialize)]
struct VaultItem<'a> {
    #[serde(borrow)]
    name: Option<&'a RawValue>,
    #[serde(borrow)]
    login: Option<VaultLogin<'a>>,
}

#[derive(Deserialize)]
struct VaultLogin<'a> {
    #[serde(borrow)]
    password: Option<&'a RawValue>,
}

/// The password of the only item in `bw list items` output named exactly
/// `item`. The error never quotes the output; a `serde_json` one could.
fn item_password(json: &[u8], item: &str) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let items: Vec<VaultItem> = serde_json::from_slice(json).map_err(|_| "unreadable bw output")?;
    let mut named = items.iter().filter(|candidate| {
        candidate
            .name
            .and_then(decode_json_string)
            .is_some_and(|name| *name == item.as_bytes())
    });
    let found = named.next().ok_or("no item has the session's exact name")?;
    if named.next().is_some() {
        return Err("several items have the session's exact name");
    }
    found
        .login
        .as_ref()
        .and_then(|login| login.password)
        .and_then(decode_json_string)
        .filter(|password| !password.is_empty())
        .ok_or("the item has no password")
}

/// Decode a JSON string without leaving a copy behind; `None` for any other
/// value and for unpaired surrogates.
fn decode_json_string(raw: &RawValue) -> Option<Zeroizing<Vec<u8>>> {
    let mut rest = raw.get().strip_prefix('"')?.strip_suffix('"')?;
    // Decoding never lengthens a string, so this never regrows.
    let mut out = Zeroizing::new(Vec::with_capacity(rest.len()));
    while let Some(at) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        let escape = *rest.as_bytes().get(at + 1)?;
        rest = &rest[at + 2..];
        let decoded = match escape {
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut unit = u32::from(take_hex4(&mut rest)?);
                if (0xD800..0xDC00).contains(&unit) {
                    rest = rest.strip_prefix("\\u")?;
                    let low = u32::from(take_hex4(&mut rest)?);
                    if !(0xDC00..0xE000).contains(&low) {
                        return None;
                    }
                    unit = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                }
                char::from_u32(unit)?
            }
            other => char::from(other),
        };
        out.extend_from_slice(decoded.encode_utf8(&mut [0; 4]).as_bytes());
    }
    out.extend_from_slice(rest.as_bytes());
    Some(out)
}

fn take_hex4(rest: &mut &str) -> Option<u16> {
    let (digits, tail) = rest.split_at_checked(4)?;
    *rest = tail;
    u16::from_str_radix(digits, 16).ok()
}

/// What `bw status` says, reduced to what the Settings page shows. The
/// probe runs without `BW_SESSION`, so it never holds a secret, and only
/// the `status` field of its output is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BitwardenStatus {
    /// The CLI ran; `state` is its `status` field (`unauthenticated`,
    /// `locked`, `unlocked`) when it printed one.
    Detected { state: Option<String> },
    /// The CLI is missing, failed, or timed out; the reason is one line.
    NotDetected(String),
}

/// Run `<bin> status --nointeraction` and classify the result.
pub fn bitwarden_status(bin: &str) -> BitwardenStatus {
    let mut cmd = Command::new(bin);
    cmd.args(["status", "--nointeraction"])
        .env_remove("BW_SESSION");
    match run_with_timeout(cmd, BITWARDEN_TIMEOUT) {
        Ok((status, stdout)) => classify_bitwarden_status(status.success(), &stdout),
        Err(err) => BitwardenStatus::NotDetected(err),
    }
}

/// Classify a finished `bw status` run.
pub fn classify_bitwarden_status(success: bool, stdout: &[u8]) -> BitwardenStatus {
    if !success {
        return BitwardenStatus::NotDetected("bw status failed".into());
    }
    let state = serde_json::from_slice::<serde_json::Value>(stdout)
        .ok()
        .and_then(|json| json.get("status")?.as_str().map(str::to_string));
    BitwardenStatus::Detected { state }
}

/// Spawn `cmd` with stdout captured and wait up to `timeout`; a child still
/// running then is killed. `Err` is a one-line reason with no output in it.
fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|err| format!("cannot run bw: {err}"))?;
    let result = wait_for_output(&mut child, timeout);
    if result.is_err() {
        kill(&mut child);
    }
    result
}

/// Reads while the child runs, or output beyond the pipe's capacity would
/// block it. The read has its own thread, which a process that inherited the
/// pipe and outlives the child cannot make this wait for.
fn wait_for_output(
    child: &mut Child,
    timeout: Duration,
) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), String> {
    let deadline = Instant::now() + timeout;
    let timed_out = || format!("bw timed out after {}s", timeout.as_secs_f32());
    let pipe = child.stdout.take().ok_or("bw has no output pipe")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("bw-output".into())
        .spawn(move || sender.send(read_wiping(pipe, BITWARDEN_MAX_OUTPUT)))
        .map_err(|err| format!("reading bw output failed: {err}"))?;
    let stdout = receiver.recv_timeout(timeout).map_err(|err| match err {
        RecvTimeoutError::Timeout => timed_out(),
        RecvTimeoutError::Disconnected => "reading bw output failed".to_string(),
    })??;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok((status, stdout)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => return Err(timed_out()),
            Err(err) => return Err(format!("waiting for bw failed: {err}")),
        }
    }
}

/// Read to the end, failing once `limit` bytes arrived. The buffer grows by
/// hand: a `Vec` frees its old allocation without wiping it.
fn read_wiping(mut from: impl Read, limit: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut buffer = Zeroizing::new(vec![0; limit.min(16 * 1024)]);
    let mut len = 0;
    loop {
        if len == buffer.len() {
            if len >= limit {
                return Err("bw printed too much output".into());
            }
            let mut larger = Zeroizing::new(vec![0; (len * 2).min(limit)]);
            larger[..len].copy_from_slice(&buffer);
            buffer = larger;
        }
        match from.read(&mut buffer[len..]) {
            Ok(0) => {
                buffer.truncate(len);
                return Ok(buffer);
            }
            Ok(read) => len += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("reading bw output failed: {err}")),
        }
    }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests;
