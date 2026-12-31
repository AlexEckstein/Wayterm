//! `~/.ssh/config` → sessions: a read-only block scanner (doc 10
//! §ssh config; russh-config cannot enumerate `Host` blocks).
//!
//! Each exact alias on a `Host` line is one session; wildcard patterns
//! become template sessions; negated patterns never do; `Match` blocks are
//! skipped. Like OpenSSH, an alias takes its options from every `Host`
//! block that matches it, the first value obtained winning, and an
//! `Include` is read where it appears. Key files are never read.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};

use super::{ImportReport, Parsed, read_source};
use crate::store::model::{AuthMethod, SessionConfig, SshOptions, expand_tilde};

/// `Include` nesting limit.
const MAX_INCLUDE_DEPTH: usize = 5;

pub fn parse(text: &str, base_dir: Option<&Path>) -> Parsed {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    parse_as(text, base_dir, home, local_user())
}

/// [`parse`] with the home directory and the local user name, which `~/`
/// and a missing `User` stand for.
pub(super) fn parse_as(
    text: &str,
    base_dir: Option<&Path>,
    home: Option<PathBuf>,
    local_user: Option<String>,
) -> Parsed {
    let mut scanner = Scanner {
        base_dir: base_dir.map(Path::to_path_buf),
        home,
        local_user,
        ..Scanner::default()
    };
    scanner.scan(text, Context::Global);
    scanner.finish()
}

/// The user ssh logs in as when the file names none: the password
/// database's name for this process's uid.
fn local_user() -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buffer: Vec<libc::c_char> = vec![0; 16 * 1024];
    // SAFETY: the pointers are to live locals, and `buffer.len()` is the
    // size of `buffer`.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() {
        return None;
    }
    // SAFETY: on success `found` is `entry`, filled in, and its `pw_name`
    // is a NUL-terminated string in `buffer`; both are still alive.
    let name = unsafe { std::ffi::CStr::from_ptr((*found).pw_name) };
    name.to_str().ok().map(str::to_string)
}

/// Which block the lines being read belong to.
#[derive(Clone, Copy)]
enum Context {
    /// Before any `Host`/`Match` line.
    Global,
    /// Inside a `Host` block.
    Host(usize),
    /// Inside a skipped `Match` block.
    Match,
}

/// One `Host` line.
struct Block {
    patterns: Vec<String>,
    /// The block whose `Include` led to this line: ssh applies this one
    /// only where that one applies too.
    within: Option<usize>,
}

/// The first value of each mapped option.
#[derive(Default)]
struct Values {
    host_name: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    identities_only: Option<bool>,
    keepalive_interval: Option<u32>,
    compression: Option<bool>,
    proxy_jump: Option<String>,
}

impl Values {
    /// Take from `later` what nothing earlier has set.
    fn fill(&mut self, later: &Values) {
        fn keep<T: Clone>(slot: &mut Option<T>, later: &Option<T>) {
            if slot.is_none() {
                slot.clone_from(later);
            }
        }
        keep(&mut self.host_name, &later.host_name);
        keep(&mut self.user, &later.user);
        keep(&mut self.port, &later.port);
        keep(&mut self.identity_file, &later.identity_file);
        keep(&mut self.identities_only, &later.identities_only);
        keep(&mut self.keepalive_interval, &later.keepalive_interval);
        keep(&mut self.compression, &later.compression);
        keep(&mut self.proxy_jump, &later.proxy_jump);
    }
}

#[derive(Default)]
struct Scanner {
    base_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    local_user: Option<String>,
    /// Every `Host` line, in the order read.
    blocks: Vec<Block>,
    /// The mapped option lines of the blocks, in the order read.
    options: Vec<(usize, Values)>,
    /// Each exact alias and wildcard pattern once: one session each.
    names: Vec<String>,
    by_name: HashMap<String, usize>,
    /// Canonical paths of the `Include` chain being read.
    include_stack: Vec<PathBuf>,
    match_blocks: usize,
    global_options: usize,
    report: ImportReport,
}

impl Scanner {
    /// Scan one file's text starting in `context`.
    fn scan(&mut self, text: &str, mut context: Context) {
        // An included file's `Host` lines count only within the block that
        // holds the `Include`.
        let within = match context {
            Context::Host(block) => Some(block),
            _ => None,
        };
        for line in logical_lines(text) {
            let Some((key, args)) = split_line(&line) else {
                continue;
            };
            match key.as_str() {
                "host" => context = Context::Host(self.host_line(args, within)),
                "match" => {
                    self.match_blocks += 1;
                    context = Context::Match;
                }
                _ => match context {
                    Context::Match => {}
                    _ if key == "include" => self.include(&args, context),
                    Context::Global => {
                        if MAPPED_KEYS.contains(&key.as_str()) {
                            self.global_options += 1;
                        }
                    }
                    Context::Host(block) => self.option(block, &key, &args),
                },
            }
        }
    }

    /// Record a `Host` line and the sessions it names; returns its block.
    fn host_line(&mut self, patterns: Vec<String>, within: Option<usize>) -> usize {
        if patterns.is_empty() {
            self.report.warn("a Host line with no pattern was ignored");
        }
        for pattern in &patterns {
            if pattern.starts_with('!') {
                self.report.skipped += 1;
            } else if !self.by_name.contains_key(pattern) {
                if is_wildcard(pattern) {
                    self.report.templates += 1;
                }
                self.by_name.insert(pattern.clone(), self.names.len());
                self.names.push(pattern.clone());
            }
        }
        self.blocks.push(Block { patterns, within });
        self.blocks.len() - 1
    }

    /// Record one option line of `block`.
    fn option(&mut self, block: usize, key: &str, args: &[String]) {
        let Some(value) = args.first() else {
            return;
        };
        let mut values = Values::default();
        match key {
            "hostname" => values.host_name = Some(value.clone()),
            "user" => values.user = Some(value.clone()),
            "port" => match value.parse::<u16>() {
                Ok(port) if port > 0 => values.port = Some(port),
                _ => self.ignored(block, format!("Port \"{value}\" is not a port number")),
            },
            "identityfile" if !value.eq_ignore_ascii_case("none") => {
                values.identity_file = Some(expand_tilde(value, self.home.as_deref()));
            }
            "identitiesonly" => match value.to_ascii_lowercase().as_str() {
                "yes" | "true" => values.identities_only = Some(true),
                "no" | "false" => values.identities_only = Some(false),
                _ => self.ignored(
                    block,
                    format!("IdentitiesOnly \"{value}\" is not yes or no"),
                ),
            },
            // `none` sets nothing, so a later line still counts.
            "serveraliveinterval" if value != "none" => match parse_time(value) {
                Some(seconds) => values.keepalive_interval = Some(seconds),
                None => self.ignored(
                    block,
                    format!("ServerAliveInterval \"{value}\" is not a time"),
                ),
            },
            "compression" => match value.to_ascii_lowercase().as_str() {
                "yes" => values.compression = Some(true),
                "no" => values.compression = Some(false),
                _ => self.ignored(block, format!("Compression \"{value}\" is not yes or no")),
            },
            "proxyjump" => values.proxy_jump = Some(value.clone()),
            // Not imported, but ssh ignores a `ProxyJump` that follows it.
            "proxycommand" => values.proxy_jump = Some("none".to_string()),
            _ => return,
        }
        self.options.push((block, values));
    }

    /// Warn once about an option line of `block` that was not taken.
    fn ignored(&mut self, block: usize, what: String) {
        let hosts = self.blocks[block].patterns.join(" ");
        self.report.warn(format!("{hosts}: {what}, ignored"));
    }

    /// Follow an `Include` line: each argument is a path or a file-name
    /// glob, read in place with the including block's context.
    fn include(&mut self, args: &[String], context: Context) {
        for arg in args {
            let Some(path) = self.resolve_include(arg) else {
                continue;
            };
            for file in self.expand_glob(arg, &path) {
                self.include_file(&file, context);
            }
        }
    }

    fn resolve_include(&mut self, arg: &str) -> Option<PathBuf> {
        if let Some(rest) = arg.strip_prefix("~/") {
            match &self.home {
                // `~//x` would otherwise leave `/x`, which `join` takes
                // instead of `home`.
                Some(home) => return Some(home.join(rest.trim_start_matches('/'))),
                None => {
                    self.report
                        .warn(format!("Include {arg}: HOME is not set, skipped"));
                    return None;
                }
            }
        }
        let path = Path::new(arg);
        if path.is_absolute() {
            return Some(path.to_path_buf());
        }
        match &self.base_dir {
            Some(base) => Some(base.join(path)),
            None => {
                self.report.warn(format!(
                    "Include {arg}: relative path with no base directory, skipped"
                ));
                None
            }
        }
    }

    /// The files `path`, written as `arg` in an `Include`, names: itself, or
    /// — when its file name holds `*`, `?` or `[` — the matching entries of
    /// its directory, sorted. As in OpenSSH, a matchless glob names nothing
    /// and a dot file only matches a pattern that starts with a dot.
    fn expand_glob(&mut self, arg: &str, path: &Path) -> Vec<PathBuf> {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !file_name.contains(['*', '?', '[']) {
            return vec![path.to_path_buf()];
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        // Only a directory the line itself names can be a pattern: the folder
        // a relative one starts in is a name, whatever it holds.
        let named = Path::new(arg).parent().unwrap_or(Path::new(""));
        if is_glob(&named.to_string_lossy()) {
            self.report.warn(format!(
                "Include {}: wildcards in directory names are not supported, skipped",
                path.display()
            ));
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut matches: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| file_name_matches(file_name, n))
            })
            .map(|e| e.path())
            .collect();
        matches.sort();
        matches
    }

    fn include_file(&mut self, path: &Path, context: Context) {
        let shown = path.display();
        if self.include_stack.len() >= MAX_INCLUDE_DEPTH {
            self.report.warn(format!(
                "Include {shown}: nested deeper than {MAX_INCLUDE_DEPTH}, skipped"
            ));
            return;
        }
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(_) => {
                self.report
                    .warn(format!("Include {shown}: file not found, skipped"));
                return;
            }
        };
        if self.include_stack.contains(&canonical) {
            self.report
                .warn(format!("Include {shown}: include cycle, skipped"));
            return;
        }
        let text = match read_source(&canonical) {
            Ok(text) => text,
            Err(e) => {
                self.report.warn(format!("Include: {e}, skipped"));
                return;
            }
        };
        self.include_stack.push(canonical);
        // The included file's Host lines end at its end; the including
        // block resumes afterwards.
        self.scan(&text, context);
        self.include_stack.pop();
    }

    /// Which blocks give `name` its options: for an alias those that match
    /// it, for a wildcard pattern's template those whose line names it.
    fn blocks_for(&self, name: &str) -> Vec<bool> {
        let template = is_wildcard(name);
        let mut applies: Vec<bool> = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            applies.push(if template {
                block.patterns.iter().any(|pattern| pattern == name)
            } else {
                // `within` is an earlier block, so it is decided already.
                block.within.is_none_or(|outer| applies[outer])
                    && host_matches(&block.patterns, name)
            });
        }
        applies
    }

    /// The session for one alias or wildcard pattern, and its `ProxyJump`.
    fn session(&mut self, name: &str) -> (SessionConfig, Option<String>) {
        let template = is_wildcard(name);
        let applies = self.blocks_for(name);
        let own_block_applies = self.blocks.iter().zip(&applies).any(|(block, &applies)| {
            applies && block.patterns.iter().any(|pattern| pattern == name)
        });
        if !own_block_applies {
            self.report.warn(format!(
                "{name}: ssh never applies the Host block that names it, so that block's \
                 options are not imported"
            ));
        }
        let mut values = Values::default();
        // ssh tries every `IdentityFile` that applies, and a session keeps
        // one: the host's own, if a block that names it has one.
        let mut own_identity_file = None;
        for (block, line) in &self.options {
            if applies[*block] {
                values.fill(line);
                if own_identity_file.is_none()
                    && self.blocks[*block].patterns.iter().any(|p| p == name)
                {
                    own_identity_file.clone_from(&line.identity_file);
                }
            }
        }

        if let Some(user) = values.user.as_deref().filter(|user| unexpanded(user)) {
            self.report.warn(format!(
                "{name}: User \"{user}\" holds a token or variable, kept as written"
            ));
        }

        // As ssh does, an alias is its own host and logs in as the local
        // user unless the file says otherwise. A template has no host, its
        // `HostName` usually holding %h tokens, and only the user it names.
        let (host, username) = if template {
            (None, values.user)
        } else {
            let host = match values.host_name {
                Some(value) => expand_host_name(&value, name).unwrap_or_else(|| {
                    self.report.warn(format!(
                        "{name}: HostName \"{value}\" holds a token other than %h and %%, \
                         kept as written"
                    ));
                    value
                }),
                None => name.to_string(),
            };
            (Some(host), values.user.or_else(|| self.local_user.clone()))
        };
        let mut session = SessionConfig {
            name: name.to_string(),
            host,
            username,
            port: values.port,
            key_path: own_identity_file.or(values.identity_file),
            auth_method: (values.identities_only == Some(true)).then_some(AuthMethod::Key),
            ..SessionConfig::default()
        };
        if !session.key_path.as_deref().is_some_and(unexpanded) {
            super::key_method_from_path(&mut session);
        }
        if values.compression == Some(true) || values.keepalive_interval.is_some() {
            session.ssh_options = Some(SshOptions {
                compression: values.compression.unwrap_or(false),
                keepalive_interval: values.keepalive_interval,
                ..SshOptions::default()
            });
        }
        (session, values.proxy_jump)
    }

    fn finish(mut self) -> Parsed {
        let names = std::mem::take(&mut self.names);
        let (mut sessions, jumps): (Vec<_>, Vec<_>) =
            names.iter().map(|name| self.session(name)).unzip();
        for (index, target) in jumps.into_iter().enumerate() {
            let Some(target) = target else {
                continue;
            };
            if target.eq_ignore_ascii_case("none") {
                continue;
            }
            let name = &sessions[index].name;
            if target.contains(',') {
                self.report.warn(format!(
                    "{name}: ProxyJump {target} has several hops (one is supported), dropped"
                ));
                continue;
            }
            match self.by_name.get(&target) {
                Some(&peer) if peer == index => self.report.warn(format!(
                    "{name}: ProxyJump {target} is the session itself, dropped"
                )),
                Some(&peer) if !is_wildcard(&target) => {
                    sessions[index].jump_session_id = Some(peer as i64);
                }
                _ => self.report.warn(format!(
                    "{name}: ProxyJump {target} is not a Host in this import, dropped"
                )),
            }
        }
        if self.match_blocks > 0 {
            self.report
                .warn(format!("{} Match blocks skipped", self.match_blocks));
        }
        if self.global_options > 0 {
            self.report.warn(format!(
                "{} option(s) outside any Host block not imported",
                self.global_options
            ));
        }
        (Vec::new(), sessions, self.report)
    }
}

/// The keywords [`Scanner::option`] maps.
const MAPPED_KEYS: [&str; 8] = [
    "hostname",
    "user",
    "port",
    "identityfile",
    "identitiesonly",
    "serveraliveinterval",
    "compression",
    "proxyjump",
];

/// Physical lines with backslash continuations joined. A backslash at the
/// end of a comment belongs to the comment and continues nothing.
fn logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        pending.push_str(raw.trim_end());
        let backslashes = pending.len() - pending.trim_end_matches('\\').len();
        if backslashes % 2 == 1 && !split_args(&pending).1 {
            pending.pop();
            pending.push(' ');
        } else {
            lines.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        lines.push(pending);
    }
    lines
}

/// `Key value…` or `Key=value…` → (lowercased key, arguments). `None` for
/// blank and comment lines.
fn split_line(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim_start();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let key_end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let (key, rest) = line.split_at(key_end);
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    Some((key.to_ascii_lowercase(), split_args(rest).0))
}

/// Whitespace-separated arguments, and whether a comment ends them. `"…"`
/// or `'…'` quote spaces; a `#` outside quotes that starts a word starts a
/// comment. As in ssh, a backslash escapes a quote, a backslash and, outside
/// quotes, a space; before anything else it stands for itself.
fn split_args(text: &str) -> (Vec<String>, bool) {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut comment = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let escaped =
            |next: &char| matches!(next, '"' | '\'' | '\\') || (*next == ' ' && quote.is_none());
        if c == '\\'
            && let Some(next) = chars.next_if(escaped)
        {
            current.push(next);
            in_arg = true;
            continue;
        }
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_arg = true;
            }
            None if c == '#' && !in_arg => {
                comment = true;
                break;
            }
            None if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            None => {
                current.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    (args, comment)
}

/// Seconds in an ssh_config(5) time: numbers, each with an optional unit
/// `s`, `m`, `h`, `d` or `w`, added up; at most `i32::MAX`.
fn parse_time(text: &str) -> Option<u32> {
    let mut total = 0u32;
    let mut rest = text;
    loop {
        let digits = rest.find(|c: char| !c.is_ascii_digit());
        let (number, tail) = rest.split_at(digits.unwrap_or(rest.len()));
        let mut tail = tail.chars();
        let unit = match tail.next().map(|c| c.to_ascii_lowercase()) {
            None | Some('s') => 1,
            Some('m') => 60,
            Some('h') => 60 * 60,
            Some('d') => 24 * 60 * 60,
            Some('w') => 7 * 24 * 60 * 60,
            Some(_) => return None,
        };
        let seconds = number.parse::<u32>().ok()?.checked_mul(unit)?;
        total = total.checked_add(seconds)?;
        rest = tail.as_str();
        if rest.is_empty() {
            return (total <= i32::MAX as u32).then_some(total);
        }
    }
}

/// A `HostName` with `%h` as `alias` and `%%` as `%`, or `None` if it holds
/// any other token, which ssh refuses.
fn expand_host_name(value: &str, alias: &str) -> Option<String> {
    let mut host = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            host.push(c);
            continue;
        }
        match chars.next()? {
            'h' => host.push_str(alias),
            '%' => host.push('%'),
            _ => return None,
        }
    }
    Some(host)
}

/// Whether a value holds an OpenSSH `%` token or `${…}` variable: neither is
/// expanded, so an `IdentityFile` cannot be loaded and a `User` is no name.
fn unexpanded(value: &str) -> bool {
    value.contains('%') || value.contains("${")
}

/// Whether ssh applies a `Host` line with these patterns to `name`: one of
/// them matches it and no negated one does.
fn host_matches(patterns: &[String], name: &str) -> bool {
    let mut matched = false;
    for pattern in patterns {
        match pattern.strip_prefix('!') {
            Some(negated) if wildcard_match(negated, name) => return false,
            Some(_) => {}
            None => matched |= wildcard_match(pattern, name),
        }
    }
    matched
}

/// Whether a `Host` pattern or file name is a glob.
fn is_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

/// Glob match of `*` and `?` against a whole name.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    if !is_wildcard(pattern) {
        return pattern == name;
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Whether glob(7) reads `path` as a pattern rather than as a name.
fn is_glob(path: &str) -> bool {
    let set = path
        .split_once('[')
        .is_some_and(|(_, rest)| rest.contains(']'));
    set || path.contains(['*', '?'])
}

/// Whether the file `name` matches `pattern` as for ssh's `Include`, which is
/// glob(7): `*`, `?` and `[…]`, a leading dot only matching a dot.
fn file_name_matches(pattern: &str, name: &str) -> bool {
    // To glibc `[^` starts a set of all other characters; ssh's glob takes
    // `^` for itself.
    let pattern = pattern.replace("[^", "[\\^");
    let (Ok(pattern), Ok(name)) = (CString::new(pattern), CString::new(name)) else {
        return false;
    };
    // SAFETY: both are NUL-terminated strings that outlive the call.
    unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), libc::FNM_PERIOD) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_line_handles_separators_quotes_and_comments() {
        type Case<'a> = (&'a str, Option<(&'a str, &'a [&'a str])>);
        let cases: &[Case] = &[
            ("", None),
            ("   # a comment", None),
            ("HostName example.com", Some(("hostname", &["example.com"]))),
            ("Port=2222", Some(("port", &["2222"]))),
            ("Port = 2222", Some(("port", &["2222"]))),
            ("  USER\tadmin # trailing", Some(("user", &["admin"]))),
            (
                "IdentityFile \"/keys/my key\"",
                Some(("identityfile", &["/keys/my key"])),
            ),
            ("Host a b  c", Some(("host", &["a", "b", "c"]))),
            ("User 'x # y'", Some(("user", &["x # y"]))),
            ("User ada#1 # trailing", Some(("user", &["ada#1"]))),
            ("User \"a\"#b", Some(("user", &["a#b"]))),
            ("User \"\"#b", Some(("user", &["#b"]))),
            ("User #none", Some(("user", &[]))),
            ("Host", Some(("host", &[]))),
        ];
        for (line, want) in cases {
            let got = split_line(line);
            let want = want.map(|(k, a)| {
                (
                    k.to_string(),
                    a.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                )
            });
            assert_eq!(got, want, "line {line:?}");
        }
    }

    #[test]
    fn continuation_lines_join() {
        assert_eq!(
            logical_lines("Host a \\\n  b\nUser x\n"),
            vec!["Host a    b".to_string(), "User x".to_string()]
        );
        assert_eq!(
            logical_lines("# a \\\nb\nUser x # c \\\nd\nUser \"#\" \\\ne\n"),
            ["# a \\", "b", "User x # c \\", "d", "User \"#\"  e"]
        );
    }

    #[test]
    fn parse_time_table() {
        let cases = [
            ("0", Some(0)),
            ("30", Some(30)),
            ("90s", Some(90)),
            ("1m", Some(60)),
            ("1m30", Some(90)),
            ("1h30m", Some(5400)),
            ("1H", Some(3600)),
            ("2d", Some(172_800)),
            ("1w", Some(604_800)),
            ("2m1h", Some(3720)),
            ("1m1m", Some(120)),
            ("2147483647", Some(2_147_483_647)),
            ("2147483648", None),
            ("4000000000", None),
            ("9999999w", None),
            ("", None),
            ("m", None),
            ("1.5m", None),
            ("5x", None),
            ("-1", None),
            ("+5", None),
            ("1 m", None),
        ];
        for (text, want) in cases {
            assert_eq!(parse_time(text), want, "{text:?}");
        }
    }

    #[test]
    fn wildcard_match_table() {
        let cases = [
            ("*", "anything", true),
            ("*.conf", "a.conf", true),
            ("*.conf", "a.conf.bak", false),
            ("h?st", "host", true),
            ("h?st", "hst", false),
            ("a*b*c", "aXXbYYc", true),
            ("a*b*c", "aXXbYY", false),
            ("*", "*s", true),
            ("*.conf", "*s.conf", true),
        ];
        for (pattern, name, want) in cases {
            assert_eq!(wildcard_match(pattern, name), want, "{pattern} vs {name}");
        }
    }
}
