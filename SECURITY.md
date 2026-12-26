# Security Policy

## Supported versions

Only the [latest release](https://github.com/AlexEckstein/Wayterm/releases/latest)
is supported. A fix goes to `main` and out in a new release; older
releases get no backports.

If you can, check that the problem is still there in the latest release or
on `main`. A report about an older version is welcome if you cannot tell.

## Reporting a vulnerability

Please do not open a public issue or pull request for a vulnerability.
Report it privately through GitHub:
**[Report a vulnerability](https://github.com/AlexEckstein/Wayterm/security/advisories/new)**
(you need a GitHub account).

Only you and the maintainer can see the report, and the discussion about
it stays there until an advisory is published. An ordinary bug with no
security impact belongs in the
[public issues](https://github.com/AlexEckstein/Wayterm/issues).

### What to include

- What an attacker gains, and what they need for it: a malicious server, a
  position on the network, a crafted import file, another local user.
- The Wayterm version and commit (Settings → About) and how it was
  installed: `.deb`, AppImage, Arch package, RPM, Flatpak or a source
  build.
- The distribution and desktop, Wayland or X11, and for a terminal problem
  the backend (VTE or Ghostty).
- Steps to reproduce, or a proof of concept, ideally against a throwaway
  server.
- Relevant log lines ([doc 16](docs/16-diagnostics-logging.md)). The log
  names hosts and local paths, so remove what you do not want to share,
  and never send real passwords or private keys.

## What to expect

One person maintains Wayterm in their spare time, so these are aims, not
guarantees:

- a first reply within a week;
- after that, an assessment: whether it is accepted as a vulnerability,
  and roughly when a fix can be expected;
- a fix in a new release, with a published advisory that credits you
  unless you would rather not be named.

Please keep the details private until the fix is released, or until we
agree on a date. If you have heard nothing after two weeks, add a comment
to the report. There is no bug bounty.

## Known limits

These are documented behavior, not new findings. A way to make one of them
worse than its document says is worth a report.

- VNC tabs are not encrypted; tunnel them over SSH
  ([doc 08](docs/08-remote-desktop.md#limitations)).
- The `off` host key policy does not verify unknown hosts and is meant for
  labs only ([doc 04](docs/04-ssh.md#host-key-verification)).
- Any program in your desktop session can reach an unlocked keyring, with
  or without Wayterm ([doc 05](docs/05-credentials.md#saved-credentials)).
- With the Ghostty backend, a program in the terminal can write to the
  clipboard without asking ([doc 02](docs/02-terminal.md#limitations)).

Each feature's [design document](README.md#design-documents) lists its
other known gaps in a Limitations section.
