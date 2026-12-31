use std::io::Write;
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};

use super::*;
use crate::store::model::TMUX_NAME_PREFIX;

/// A channel of the connection that has a terminal.
#[derive(Clone, Copy)]
struct Channel<'a> {
    /// The command name and command line of its own process.
    comm: &'a str,
    command: &'a [&'a str],
    /// The command name of what runs in its foreground, if not itself.
    running: Option<&'a str>,
    cwd: &'a str,
}

const PLAIN: Channel = Channel {
    comm: "bash",
    command: &["-bash"],
    running: None,
    cwd: "/srv/site",
};

/// Run the plain walk over a made-up `/proc`: the probe, this connection's
/// SSH server process, and `channels`, that process's other children.
fn walk(channels: &[Channel]) -> Option<String> {
    let tmp = tempfile::tempdir().unwrap();
    let proc = tmp.path();
    let at = |name: String| {
        let path = proc.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    };
    let file = |name: String, text: &str| std::fs::write(at(name), text).unwrap();
    let link = |name: String, target: &str| symlink(target, at(name)).unwrap();

    file("10/comm".into(), "sh");
    file("10/status".into(), "PPid:\t20\n");
    file("20/comm".into(), "sshd-session");
    let mut children = "10".to_string();
    for (number, channel) in (1..).zip(channels) {
        let pid = number * 100;
        children += &format!(" {pid}");
        let front = pid + i32::from(channel.running.is_some());
        file(format!("{pid}/comm"), channel.comm);
        let command = channel.command.join("\0") + "\0";
        file(format!("{pid}/cmdline"), &command);
        // pid (comm) state ppid pgrp session tty_nr tpgid
        let stat = format!("{pid} ({}) S 20 {pid} {pid} 34816 {front}", channel.comm);
        file(format!("{pid}/stat"), &stat);
        link(format!("{pid}/fd/0"), "/dev/pts/0");
        link(format!("{pid}/cwd"), channel.cwd);
        let mut child = String::new();
        if let Some(comm) = channel.running {
            file(format!("{front}/comm"), comm);
            link(format!("{front}/cwd"), channel.cwd);
            child = front.to_string();
        }
        file(format!("{pid}/task/{pid}/children"), &child);
    }
    file("20/task/20/children".into(), &children);

    let script = SHELL_SCRIPT
        .replace("/proc", proc.to_str().unwrap())
        .replacen("p=$$\n", "p=10\n", 1);
    answer(&script)
}

/// What the probe reads from `sh` running `script`.
fn answer(script: &str) -> Option<String> {
    let mut sh = Command::new("sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sh");
    let mut stdin = sh.stdin.take().expect("stdin");
    stdin.write_all(script.as_bytes()).expect("write");
    drop(stdin);
    parse_probe_output(&sh.wait_with_output().expect("sh exits").stdout)
}

/// Neither a newline nor what ends one may turn the answer into another
/// directory.
#[test]
fn the_plain_walk_answers_a_name_with_a_newline_whole() {
    for cwd in ["/tmp/a\n/etc", "/tmp/a\nb", "/tmp/a\n\n"] {
        let shell = Channel { cwd, ..PLAIN };
        assert_eq!(walk(&[shell]).as_deref(), Some(cwd), "{cwd:?}");
    }
}

#[test]
fn a_tmux_tab_answers_a_name_with_a_newline_whole() {
    for cwd in ["/tmp/a\n/etc", "/tmp/a\nb", "/tmp/a\n\n"] {
        // A function in tmux's place, printing as `display-message -p` does.
        let tmux = format!("tmux() {{ printf '%s\\n' '{cwd}'; }}\n");
        let script = tmux + &probe_script(Some("wayterm-prod"));
        assert_eq!(answer(&script).as_deref(), Some(cwd), "{cwd:?}");
    }
}

/// Wayterm's tmux tabs are not the plain tab, whether or not the login
/// shell stayed above tmux.
#[test]
fn the_plain_walk_passes_over_wayterms_tmux_tabs() {
    let session = format!("{TMUX_NAME_PREFIX}prod");
    let quoted = format!("tmux new -A -s '{TMUX_NAME_PREFIX}a b'");
    let exec = Channel {
        comm: "tmux: client",
        command: &["tmux", "new", "-A", "-s", &session],
        running: None,
        cwd: "/root",
    };
    let under_the_shell = Channel {
        comm: "bash",
        command: &["bash", "-c", &quoted],
        running: Some("tmux: client"),
        cwd: "/root",
    };
    assert_eq!(walk(&[PLAIN]).as_deref(), Some("/srv/site"));
    for tab in [exec, under_the_shell] {
        let answer = walk(&[tab, PLAIN]);
        assert_eq!(answer.as_deref(), Some("/srv/site"), "{:?}", tab.command);
        assert_eq!(walk(&[tab]), None, "{:?}", tab.command);
    }
}

/// A shell running tmux by hand is still a plain tab's: with another, the
/// two cannot be told apart, and on its own, tmux's client is not where the
/// pane is.
#[test]
fn a_shell_running_tmux_by_hand_is_a_plain_shell() {
    let by_hand = Channel {
        running: Some("tmux: client"),
        cwd: "/home/me",
        ..PLAIN
    };
    assert_eq!(walk(&[PLAIN, by_hand]), None);
    assert_eq!(walk(&[by_hand]), None);
}

/// A removed directory's link reads as its old name with " (deleted)" added,
/// which names nothing. A directory really named so is still answered.
#[test]
fn a_removed_directory_is_not_answered() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("odd (deleted)");
    std::fs::create_dir(&real).unwrap();
    let real = real.to_str().unwrap();
    let removed = tmp.path().join("build (deleted)");
    let removed = removed.to_str().unwrap();
    for (cwd, wanted) in [(real, Some(real)), (removed, None)] {
        let shell = Channel { cwd, ..PLAIN };
        assert_eq!(walk(&[shell]).as_deref(), wanted, "plain {cwd:?}");
        let tmux = format!("tmux() {{ printf '%s\\n' '{cwd}'; }}\n");
        let script = tmux + &probe_script(Some("wayterm-prod"));
        assert_eq!(answer(&script).as_deref(), wanted, "tmux {cwd:?}");
    }
}

#[test]
fn the_answer_is_the_last_marked_absolute_path() {
    for (output, wanted) in [
        (&b"\0wayterm-cwd:/srv/my site\0"[..], Some("/srv/my site")),
        // Startup files may print before it.
        (
            b"Welcome!\nwayterm-cwd:/old\n\0wayterm-cwd:/tmp\0",
            Some("/tmp"),
        ),
        (b"wayterm-cwd:/tmp/a\nb\0", Some("/tmp/a\nb")),
        (b"\0wayterm-cwd:relative\0", None),
        (b"\0/tmp\0", None),
        (b"wayterm-cwd:/cut off", None),
        (b"", None),
    ] {
        let parsed = parse_probe_output(output);
        assert_eq!(parsed.as_deref(), wanted, "{}", output.escape_ascii());
    }
}

#[test]
fn a_tmux_tab_asks_tmux_for_its_session_exactly() {
    assert_eq!(
        probe_script(Some("wayterm-prod")),
        "dir=$(tmux -u display-message -p -t '=wayterm-prod:' '#{pane_current_path}' \
         2>/dev/null && echo .) || exit 0\n\
         dir=${dir%??}\n\
         case $dir in *' (deleted)') [ -d \"$dir\" ] || exit 0 ;; esac\n\
         printf '\\0wayterm-cwd:%s\\0' \"$dir\"\n"
    );
    let script = probe_script(Some("wayterm-it's a.b:c"));
    assert!(
        script.contains(r"-t '=wayterm-it'\''s a_b_c:' "),
        "quoted, with tmux's renaming: {script}"
    );
}

#[test]
fn a_plain_tab_walks_proc_and_prints_the_marker() {
    let script = probe_script(None);
    assert_eq!(script, SHELL_SCRIPT);
    assert!(script.contains(&format!("printf '\\0{MARKER}%s\\0'")));
}

/// The walk is POSIX `sh`: it must at least parse there.
#[test]
fn the_plain_shell_walk_parses_as_sh() {
    let mut sh = Command::new("sh")
        .arg("-n")
        .stdin(Stdio::piped())
        .spawn()
        .expect("sh");
    sh.stdin
        .take()
        .expect("stdin")
        .write_all(SHELL_SCRIPT.as_bytes())
        .expect("write");
    assert!(sh.wait().expect("sh exits").success());
}

/// The start directory is answered physically, with `$HOME` as a second
/// name only when it leads to the same directory through a link.
#[test]
fn a_login_tells_where_it_starts() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().canonicalize().unwrap().join("real");
    let link = real.with_file_name("link");
    std::fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    let start = |home: &std::path::Path| {
        let output = Command::new("sh")
            .args(["-c", START_SCRIPT])
            .current_dir(&real)
            .env("HOME", home)
            .output()
            .expect("sh");
        parse_start_output(&output.stdout).expect("an answer")
    };
    let text = |path: &std::path::Path| path.to_str().unwrap().to_string();

    let linked = start(&link);
    assert_eq!(linked.path, text(&real));
    assert_eq!(linked.link, Some(text(&link)));
    assert_eq!(start(&real).link, None, "HOME is the directory itself");
    assert_eq!(start(tmp.path()).link, None, "HOME is another directory");
    assert_eq!(
        parse_start_output(b"banner\n\0wayterm-start:relative\0\0"),
        None
    );
}
