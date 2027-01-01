# SSH

SSH tabs pair a terminal with an SFTP sidebar over one shared,
authenticated connection. This doc covers the connection and its pool,
the terminal channel, keepalives, compression, server uptime,
bandwidth, load and disks, host-key verification,
the authentication chain, key setup, tmux persistence, jump hosts and
port forwarding. Where secrets come from
is doc 05; the sidebar is doc 07.

A connection manager that auto-accepts host keys is a MITM hole: that is
a release blocker, not a feature gap.

Code: `src/transport/` — `connection.rs` (`SshConnection`, the russh
handler), `supervisor.rs` (the pool), `hop.rs` (one hop's dial),
`handshake.rs` (the connect timeout), `ssh.rs` (`SSHTransport`),
`hostkey.rs`, `auth.rs` (the chain; `auth/password.rs`,
`auth/identities.rs`), `jump.rs`, `forward.rs`, `traffic.rs`,
`host_stats.rs`, `bandwidth.rs`, `load.rs`, `disks.rs`, `remote_script.rs`;
`src/ui/tabs/ssh.rs` (the
SSH connect flow), `src/ui/tabs/dial.rs` (a session's hops, their
credentials and host keys, and the dial, for tabs and key setup),
`src/ui/dialogs/` — `hostkey.rs`, `auth.rs`,
`tunnels/`.

## Connection supervisor

A transport owns one channel, never the SSH session. The session is an
`SshConnection`: one authenticated russh handle that opens session
channels (`SSHTransport`), SFTP subsystem and exec channels (doc 07), and
direct-tcpip channels for jump hosts and local forwards. It is a module
boundary (AGENTS.md). Channels open independently of one another: one the
server is slow to answer (a forward to a target that drops packets is
answered only when the server gives up on it) holds up no other use of the
connection. Whoever asked may give up first (a stopped forward, a cancelled
or timed-out dial), so each open runs in a task of its own, which closes a
channel the server confirms after that. The task holds the russh handle,
not the `SshConnection`, and ends when the connection is let go.

`ConnectionSupervisor` (one per window) shares one connection per
(host, port, username), kept apart by whether its host key was checked,
by the host keys its session trusts and by whether it offered
compression (`PoolKey`, §Compression): a session under
`strict` or `accept-new` is never handed a connection that a session
under `off` dialed, and a session is never handed one whose key only
another session's set trusts (§Host key verification). Sessions trusting
the same keys — none, usually — share as before. A dial whose session
accepted a changed key is pooled under the set it ended with, key
included.

- consumers hold `Arc`s; a monitor task disconnects and evicts the
  connection once only the pool's own reference is left (checked every
  250 ms);
- a lookup that finds a closed connection (`SshConnection::is_closed`:
  a server disconnect, or a dead link caught by §Keepalives) evicts it and
  dials fresh, even while other consumers still hold it;
- concurrent dials for one key may race; the loser disconnects its own
  connection and adopts the winner's, unless the winner's has closed by
  then, which the new one replaces;
- each dial belongs to one tab's attempt, and ending the attempt ends only
  that dial (§Connect timeout);
- dialing runs host-key verification and the auth chain. Because prompts
  block until answered, the UI runs the dial on tokio's blocking pool and
  each prompt hops to the GTK main thread; a gone main loop means reject
  or cancel. russh asks about the host key from a task of its own, on a
  runtime worker, so the verifier runs on the blocking pool too: an open
  question holds up no other I/O.

So two tabs to the same user@host share one connection, and the SFTP
sidebar never logs in a second time.

## Connect timeout

A hop has 30 s (`HANDSHAKE_TIMEOUT`, `src/transport/handshake.rs`) to
accept the connection and finish the key exchange, host name lookup
included. A jumped target has its own 30 s, from the request for its
direct-tcpip channel on. When they run out the dial fails with "timed out
after 30 s waiting for `host:port`", a `ConnectionFailed` like a refused
connection, so an automatic reconnect tries again (doc 03 §Reconnect).

A name with several addresses has them tried in order. Each but the last
gets an equal share of the time left when its turn comes, so that a silent
one (a firewalled IPv6 address, say) cannot use up the 30 s.

The clock stops during the host-key check (§Host key verification), which
happens inside the key exchange and may be waiting on the user, and
authentication comes after it, so no prompt counts against the limit.

russh exchanges keys in a task of its own, which outlives a dropped dial
while the server is silent. So the dial's stream fails (`CutStream`) once
the dial times out or is dropped before the keys are exchanged, which ends
that task and closes the socket or channel.

An attempt that is cancelled, superseded or whose tab closes (doc 03
§Connect flow) drops its dial at once. If the user is then being asked
about a host key, the dial is dropped after they answer, so that a key
they accept is still saved. A password prompt, and the desktop's prompt to
unlock the keyring (doc 05 §Keyring), block the dial's own thread, so the
dial ends after the answer too.

## SSHTransport

`connect` opens a session channel, requests an `xterm-256color` PTY with
the terminal's measured grid and UTF-8 input (`IUTF8`, RFC 8160, so that a
Backspace in canonical mode erases a whole character), then starts either
the login shell or tmux (§Tmux session persistence), and splits the
channel: the reader task owns the read half, `write`/`resize` use the write
half. stderr is shown inline with stdout.

The PTY request and the one that starts the shell or tmux each ask for a
reply, which `connect` does not wait for, so a server that never sends one
holds nothing up. Replies come in the order of the requests, which is how
the two are told apart. A refused PTY (a `no-pty` key, say) is noted in
the terminal as it arrives, and the session goes on without one, as
OpenSSH's does. Without its shell, or tmux, there is no session: the
refusal ends the tab with an `Error` that says so, and nothing redials it.

The `sftp` subsystem (doc 07) is asked for before its channel is handed
out: a refusal is an error at once and closes the channel. A server that
sends no reply within 10 s is left to the SFTP handshake.

The reader tells an ending apart from a drop: an exit status or signal
followed by the close is `SessionEnded`; a close without one is
`ConnectionLost`. EOF alone ends nothing, since OpenSSH sends it before
the exit status. `disconnect` cancels the reader and closes the channel
(`SSH_MSG_CHANNEL_CLOSE`), so the server ends the shell and whatever runs
in it; the shared connection stays up for its other consumers. A
transport dropped without `disconnect` sends the close too.

## Keepalives

Every dial, direct or through a jump host, runs russh keepalives from the
hop's `ssh_options` (`Keepalive::from_options`): after
`keepalive_interval` seconds with nothing from the server the client sends
a probe, and once more than `keepalive_count` probes go unanswered the
session closes. Unset fields default to 15 s and 3, so a link that dies
silently (Wi-Fi gone: no FIN, no RST) is caught within about a minute. An
interval of 0 turns probes off; a count of 0 probes without ever closing.

russh looks to its keepalive timer only between writes, so one waiting for
room in the socket, as in a large upload or paste, sends no probe. Each
socket Wayterm dials therefore also gets `TCP_USER_TIMEOUT` (tcp(7)) of
`keepalive_interval` × (`keepalive_count` + 1): the kernel ends it once what
was sent has made no headway for that long, which also ends a connection to
a server that answers but takes no data for that long. It is left alone
when probes are off or never close. A target behind a jump host has no
socket of its own and ends with the jump host's session.

The closed session ends every channel without an exit status, so each
tab's reader reports `ConnectionLost` and the reconnect policy applies
(doc 03 §Reconnect). A shared connection runs the keepalives of the
session that dialed it.

## Compression

`ssh_options.compression` (the session dialog's **Compress traffic**,
doc 09; `Compression yes` in an ssh_config import, doc 10) decides what
the dial offers (`client_config`). On, it offers `zlib@openssh.com` then
`none`, as OpenSSH's `Compression yes` does; off, only `none`. The
server picks the client's first method it supports, and `none` is
mandatory (RFC 4253), so a server without compression connects
uncompressed and nothing changes on the server. `zlib@openssh.com` starts
only after authentication; plain pre-auth `zlib` is never offered, and
OpenSSH's sshd has refused it since 7.4.

The offer is fixed for a connection's life, so it is part of the pool
key: a compressing session and one that does not never share a
connection, and a changed setting applies to the next dial, while open
tabs keep theirs. One connection carries the terminal, the SFTP sidebar
and the forwards, so they compress together. Each hop of a jumped
connection uses its own session's setting; the jump hop carries the
target's already encrypted stream, which does not compress, so
compression belongs on the target.

### Compression savings

Each dial counts into a `Traffic` (`traffic.rs`), which
`SshConnection::traffic` hands out: `CountingStream` counts the bytes read
off the socket (or, for a jumped target, off its jump channel), and the
handler adds what each incoming channel data message would have cost
uncompressed — its bytes plus 38 bytes of framing (message fields,
packet length, typical padding and a 16-byte AEAD tag; 4 more for
stderr). Counting starts once authentication succeeds. The saving is
`1 − wire ÷ estimate`, never below 0, so a server that declined
compression reads about 0%. It is `None` for a session that did not
offer compression and until 32 KiB have been measured, when the figure is
still noise.

The status bar shows it for the current tab (doc 03 §Status bar). It
covers the whole connection, so the SFTP sidebar's transfers and the
forwards count into the terminal tab's figure.

## Key exchange

A dial offers russh's default key exchanges, in russh's order, plus
`diffie-hellman-group16-sha512` and `diffie-hellman-group18-sha512` just
before `diffie-hellman-group14-sha256` (`key_exchanges`). russh stopped
offering groups 15 to 18 because of what they cost a server, not because
they are weak, and OpenSSH's client still offers 16 and 18. Without them a
server that speaks nothing else could not be reached, and one whose only
other choice is group 14 would fall back to that weaker group.

## Server figures

While an SSH tab is the one shown and connected (doc 03 §Status bar),
`host_stats::stream_server` runs one long-lived script on one exec
channel of the shared connection: `sh`, with the script on stdin so the
login shell never parses it (the SFTP sidebar's shell probe runs the same
way, doc 07 §Following the shell). A local shell tab runs the same script
under this machine's `sh` (doc 06 §Local shell), and both read its output
through one `host_stats::Parser`. Every line is marked (`wayterm-uptime:`,
`wayterm-cpu:`, `wayterm-mem:`, `wayterm-net:`, `wayterm-df:` …), so
startup files that print do not matter, and each is written whole by one
`printf`, so the background `df` jobs' lines never break into another's.

The script reads only the figures whose status bar segments are shown
(doc 13 §Customize): it is written with one flag per figure
(`host_stats::Wanted`), and a hidden figure's files are never read, nor
`df` run for hidden disks. A figure whose files cannot be read is dropped
the same way, and the script ends once none is left; with no host
segment shown no script runs and no channel opens. Showing or hiding a
host segment restarts the shown tab's script with the new flags.

- **Uptime**, first and once: `/proc/uptime` on Linux, else
  `sysctl -n kern.boottime` (macOS and the BSDs) against `date +%s`. The
  page keeps the answer with the instant it arrived, and the bar adds the
  time since. It is read each time the tab is shown, kept while the tab is
  hidden, and cleared on each connect, so a new connection never shows
  the last one's. Without `/proc` the script ends here.
- **CPU**, every 2 s: `wayterm-cpu:<cores> <load averages> <cpu times>`:
  the `cpuN` line count from `/proc/stat` (counted once), the three
  `/proc/loadavg` figures and the aggregate `cpu` line's times. The tab
  turns consecutive times into a busy share (`CpuMeter`): idle and iowait
  count as idle, and the guest fields are already in user and nice.
- **Memory**, every 2 s: `wayterm-mem:<total> <available> <swap total>
  <swap free>`, `MemTotal`, `MemAvailable`, `SwapTotal` and `SwapFree`
  from `/proc/meminfo`, in KiB. Kernels before 3.14 have no
  `MemAvailable`; free plus buffers plus cache stands in. Used memory is
  what is not available.
- **Bandwidth**, every 2 s after the memory: the script finds the default
  route's interface each time, so it follows a route that moves (a laptop
  going from cable to Wi-Fi, a VPN coming up), in `/proc/net/route` (the `00000000`
  destination), or when there is no IPv4 default, in
  `/proc/net/ipv6_route` (`::/0`, skipping the kernel's unreachable
  defaults on `lo`), then prints `wayterm-net:<interface> <rx bytes> <tx
  bytes>` from `/proc/net/dev`. The counters cover both IP versions. The
  tab turns consecutive samples into bytes per second (`RateMeter`),
  timed by when each sample arrives, and the status bar shows them as
  bits per second in the unit that keeps the figure under 1000
  (`800 bit/s`, `16.4 kbit/s`, `250 Mbit/s`). A counter that went
  backwards (the interface was reset) or a changed interface skips one
  figure. The figure counts everything on the server's interface, not
  just this connection, as MobaXterm's monitor does. Without a default
  route there is no bandwidth line until one appears, and the other
  figures carry on.
- **Disks**, every 30 s: the script prints the mount table
  (`/proc/mounts`) and starts two background jobs, each running
  `df -P -k` on its group's mount points: one for the network
  filesystems (NFS, SMB/CIFS, 9p, Ceph, Gluster, Lustre and the like) and
  the FUSE ones, which hang the same way when their daemon stops
  (`fuseblk` is a local block device), the other for everything else.
  The type lists live in `disks.rs` and are written into the script.
  Mount points the table escapes (`\040` for a space) are unescaped for
  `df`, and skipped types are never given to it, so an autofs mount point
  is not mounted by asking. A job still running when the next round is
  due, a `df` stuck on a hung mount, which no signal ends, is not started
  again: the round prints `wayterm-disks-late:<group>` instead. So stuck
  `df`s never pile up, and the CPU, memory, bandwidth and the other group
  keep updating. `disks::Collector` keeps each group's last finished
  reading and joins them with the latest mount table by mount point and
  device (the table's device when the `df` line came), so a mount point
  remounted with another filesystem drops the old one's figure; a
  late group's figures stay up, and the disk tooltip says which group is
  not up to date and since when (doc 03 §Status bar). Only real storage
  counts: tmpfs, devtmpfs, ramfs, overlays, squashfs and erofs (snap and
  image mounts, always full), ISO and UDF media, autofs and the desktop's
  FUSE bridges are skipped, and so is a zero-sized filesystem. A mount
  point mounted over keeps only its last mount, and a device mounted at
  several points (bind mounts, btrfs subvolumes) counts once, at its
  shortest mount point that `df` listed. Use % is `df`'s: used over used
  plus available, rounded up; a negative available (the reserved blocks
  in use) counts as none, so that filesystem reads full. Every dataset of a ZFS pool reports the
  pool's free space as its own, so a pool's datasets (the `zfs` mounts
  whose device starts with the pool's name) are reckoned together: their
  used space summed and the pool's free space counted once, the largest
  any dataset reports, since a quota only lowers it. Each dataset is as
  full as its pool, and the total counts the pool once.

The host decides how much the script prints and which numbers, so neither
is trusted:

- An unterminated line over 4 KiB is dropped.
- A mount table or one group's `df` holds at most 4096 entries and 1 MiB
  of text (`disks::MAX_ENTRIES`, `MAX_TEXT`), and past either it is
  dropped whole, never cut short: a total over some of the filesystems
  would be wrong. Without its mount table a round has no filesystems, so
  the disk segment hides; without its `df` lines a group keeps its last
  figures and counts as late. The next round starts afresh.
- A line whose size in bytes, or whose CPU times summed, do not fit 64
  bits is dropped like any other malformed one. Sums across filesystems
  saturate, and shares and rates are worked out in 128 bits.

The stream holds the connection only while its channel opens, so it
never keeps a released connection alive. Switching tabs, a drop or a
disconnect drops the receiver; the stream then closes its channel, and
the server's script ends on its next write. Only a write tells it, so
each 2 s tick ends with a `wayterm-tick` line that no parser reads: the
script ends even with nothing else to report, as when only the bandwidth
is wanted and there is no default route. A jumped tab samples the
target.

## Host key verification

### Policy

1. Use `~/.ssh/known_hosts`, one store shared with every other SSH client,
   and beside it the session's own set of trusted keys
   (`sessions.host_keys`, doc 09), which only a changed-key acceptance
   adds to.
2. **Unknown host** — neither names it: an OpenSSH-style prompt with the
   SHA-256 fingerprint. Accepting always records the key in known_hosts,
   so the host is never asked about twice. Hashed entries are read, but
   new entries are appended in plain text (`host` or `[host]:port`, then
   the key), even to a hashed file.
3. **Changed key:** known_hosts names the host, or the session trusts keys
   of its own, and none of those is the presented key, whatever the types
   of the keys involved — the man-in-the-middle signal. A warning
   (`dialogs::hostkey::prompt_changed`) shows the key type, fingerprint and
   host:port and asks **Deny** (the default) or **Accept and add to this
   session**. This dialog and the unknown-host one open with the focus
   on their text, none of it selected: the fingerprint can be copied, Enter
   presses the default button, and a Space typed as the dialog appears
   answers nothing. Accepting connects and adds the key to this session's
   set only: known_hosts is never written, so other sessions and other SSH
   clients still see the change, and `ssh-keygen -R` stays the remedy for a
   stale global entry. A key under an `@revoked` entry fails outright,
   whatever the session trusts.
4. The policy is global (`host_key_policy`, seeded `strict`) with a
   per-session override:
   - `strict`: unknown → prompt; changed → prompt (deny, or trust it for
     the session);
   - `accept-new`: unknown → record silently (OpenSSH's
     `StrictHostKeyChecking=accept-new`); changed → prompt, as `strict`;
   - `off`: no verification, for labs only. It skips the question about
     an unknown host and whatever keeps known_hosts from answering; a
     changed or revoked key still fails, without a prompt.

### Implementation

`AppClientHandler::check_server_key` runs during key exchange, before
authentication, and asks `HostKeyVerifier`, which reads the host's entries
itself (`hostkey/known_hosts.rs`) and holds the session's set
(`SessionKeySet`):

| known_hosts and the session's set hold, for the host | Decision |
|---|---|
| the presented key under `@revoked` (known_hosts) | reject, no prompt, every policy |
| the presented key, in either | accept |
| other keys only, in either | changed: `strict`/`accept-new` ask the changed-key question, `off` rejects |
| nothing | apply the policy (unknown host) |

The verifier's prompt (`HostKeyPrompt`) is told which question it is
asked (`HostKeyQuestion::Unknown` or `Changed`), and each has its own
accepting answer: `AcceptAndSave` records known_hosts, and only answers
an unknown host; `AcceptAndSaveSession` adds the key to the session's set,
and only answers a changed key. Any other answer rejects, so a changed key
can never reach known_hosts.

**The session's set.** The SSH connect flow (`src/ui/tabs/dial.rs`) seeds
each hop's set on the main thread from that hop's row, read fresh from the
store — the tab's copy of the row only when there is no store — so a
redial after an acceptance is not asked again. The set is a shared handle
(`Arc<Mutex<…>>`): the verifier adds to it during key exchange, and once
the dial returns the flow writes what was added back to the row
(`SessionStore::add_session_host_keys`), before anything else: a key
accepted stays accepted even when authentication then fails or the attempt
was cancelled or superseded. The prompt never touches the store, which is
main-thread only. On a jumped connection each hop has its own row's set,
so a key accepted on the jump hop is saved to the jump session and one on
the target to the target.

A later rekey asks nothing: russh ends the connection if the server then
presents any key but the one accepted at first
(`Handler::check_server_key_rekey`, left at its default).

russh's own `check_known_hosts_path` is not used: it compares the
presented key only with recorded keys of its type, so a known host showing
a key of another type reads as unknown — prompted for under `strict`,
recorded silently under `accept-new` — and whoever sits in the middle picks
the type.

- **Reading** follows OpenSSH. Fields split on spaces and tabs; a host is
  named `host`, or `[host]:port` off port 22, compared without case; the
  host field is a comma-separated list of names, hashed names (`|1|…`),
  `*` and `?` patterns and `!` negations, which exclude. `@revoked` entries
  are honored, `@cert-authority` ones skipped (§Limitations). A missing
  file holds no entries; bytes that are not UTF-8 hide only their own
  line.
- **Key types.** Each dial offers the host-key algorithms of the host's
  recorded keys first — in known_hosts or the session's set
  (`HostKeyVerifier::key_preference`, as OpenSSH orders
  `HostKeyAlgorithms`) — so a server that still holds a recorded key
  presents that one. Without this a host recorded by another client under
  one type would be reported as changed for presenting another. An RSA key
  is an `ssh-rsa` one in known_hosts whatever hash signs with it, but the
  offer names only `rsa-sha2-512` and `rsa-sha2-256`: SHA-1 signatures are
  not accepted.
- **Recording.** A new known_hosts entry (an unknown host only) goes in as
  `host` or `[host]:port` and the key, the name as the session spells it,
  on a line of its own. Wayterm writes it itself, unbuffered and synced, so
  that a write that fails (a full disk, a quota) is reported; what part of
  the entry went in is cut off again.
  A name that would read in the file as anything but one plain name is
  never recorded and so never accepted, whatever the session trusts:
  blanks, control characters and any of `,*?!|#@[]`, which would make it a
  second line, a list or a pattern vouching for other hosts. A missing
  `~/.ssh` is created with mode 0700. The session's set records the key
  type and the base64 key without padding.
- **Failing closed.** A known_hosts that cannot be read (anything but a
  missing file), no home directory to find it in, a key that cannot be
  encoded, and a key that should be recorded and cannot be all reject,
  even a key the session trusts: none of them makes a host unknown, and
  an unreadable file could revoke the key.

Every rejection is logged with its reason — a changed key not accepted, a
revoked one, or one of the failures above — and never with key material.

Host certificates are rejected. A rejection surfaces as
`TransportError::HostKeyRejected`, never as an auth failure.

## Authentication

The session row stores which method to use (`password`, `key`, `agent`,
`keyboard-interactive`, `none`; unset means `password`). Secrets come from
the credential chain at connect time (doc 05), never from the row.
Keyboard-interactive matters: 2FA/OTP and many bastions offer nothing
else.

The chain (`authenticate_chain`) runs in a fixed order — **agent → key →
password → keyboard-interactive** — but only the methods the session's
method enables, falling through on failure:

| Stored method | Tried |
|---|---|
| `password` | §Password sessions |
| `key` | the key at `key_path`; a passphrase is looked up only if the key is encrypted |
| `agent` | every key the agent holds (§Keys and agents) |
| `keyboard-interactive` | each `InfoRequest` round goes to the challenge dialog, one field per prompt, masked when `echo` is false, up to 32 rounds (§Challenges); a round with no prompts is answered without a dialog |
| `none` | nothing: authentication fails |

A leading `~/` in `key_path` is resolved against the home directory at
connect time, for a jump host's key too; the row keeps the path as entered,
and `~user/` and `$VARS` are not expanded.

A key file is read only when it is a regular file of at most 1 MiB, far
above any key, since a path (an imported one, say) may name a FIFO, which
would hold the dial, or a device that never ends. Such a `key_path` fails
the key method before anything is sent, and such a default key file
(§Keys and agents) is passed over.

An RSA key never signs with SHA-1 (§RSA signatures).

The result is `Success`, `Cancelled` (any prompt dismissed: the connect
aborts cleanly, no error screen) or `Failed { reason, methods_remaining }`,
where `methods_remaining` lists the methods the session does not use. A
method missing from it did not sign in: the server rejected it or does not
offer it, or it failed before it was sent, such as a key file that cannot
be read. Unreachable host, host key rejected, auth failure and cancel are
distinct outcomes in the UI. Secrets are `Zeroizing`, never logged, never
in SQLite; failure reasons name the method and never contain a credential.

### Challenges

The challenge dialog (`src/ui/dialogs/auth.rs`) is one UI for password
prompts, key passphrases and keyboard-interactive rounds; answers are
never logged or trimmed. Its heading says who asks, since a server words
its prompts as it likes and may ask for a key's passphrase or a vault's
master password:

- **Wayterm** (the credential prompt, doc 05, and "Password (retry): "):
  "Wayterm asks, to sign in to “<session>”:".
- **The server** (a keyboard-interactive round): "user@host asks:", with
  the account of the hop that is asking, a note that the text below is the
  server's and that it receives the answers, then the round's name and
  instructions, if any, and its prompts. The heading and note stay in
  place while the rest scrolls.

It and the host-key prompts belong to the newest modal dialog that is open,
such as the key setup's, else to the main window (`top_level_parent`), so
that no dialog covers them. One whose parent is destroyed counts as
cancelled.

A server's texts are cleaned before they reach GTK
(`Challenge::from_server`, `src/transport/auth/challenge.rs`): control
characters and the bidirectional marks, embeddings, overrides and isolates
(Unicode's Bidi_Control) are removed, though line breaks stay in
instructions and prompts, because servers send menus and notices that way. A name longer than 100 characters,
or instructions or a prompt longer than 1000, lose their middle. A round
with more than 16 prompts fails the method without a dialog. All of it is
shown as plain text, never as markup.

### Password sessions

The chain first sends a `none` request, as OpenSSH does, to learn which
methods the server offers; sshd does not count it as a failed attempt.
Then:

1. **The saved password** (keyring, then Bitwarden, doc 05), if there is
   one, is used directly: no key is offered.
2. **Keys**, only without a saved password: the agent's, then the default
   key files (§Keys and agents). At most 3 offers are made, an RSA key's
   second hash (§RSA signatures) counting as one, and none once the
   server stops listing `publickey`, so that the password and its retry
   still fit in sshd's `MaxAuthTries` (6). A server that wants two keys
   lists it again after the first, and so gets the next one. Encrypted key
   files are skipped, since unlocking one is a prompt too.
3. **The prompt**, only when no key was accepted and the server takes a
   password. Cancelling it cancels the connect.

The password goes to the `password` method if the server offers it. When it
is rejected, the user gets **one** more try, since many servers lock an
account after a few wrong passwords (`pam_faillock`: three by default). It
is the server's own prompt when keyboard-interactive is offered, else a
re-prompt ("Password (retry): "). The re-prompt also comes when
keyboard-interactive fails without having asked anything, as OpenSSH's does
without PAM, if the server still takes a password. A password the server
accepts as the first of several factors is not asked for again. When more
than one was rejected, the failure reason ends with a note that the server
may refuse even the right one for a while. When the server takes the
re-prompt's password as the first of several factors, keyboard-interactive
runs once more.

Keyboard-interactive runs last, if offered, and the password answers its
first round when all of this holds:

- the password has not been sent yet: one the `password` method took or
  rejected is never sent again;
- the round has exactly one prompt, with `echo` false;
- the prompt contains "password" and no word that marks a one-time code or
  a password change ("One-time password", "TOTP password", "Password &
  verification code", "New password"), judged on the text as sent.

Every other round goes to the challenge dialog. When an exchange the
password answered fails, one more runs with the user answering every
round.

**A corrected password replaces the saved one.** When the server rejected
the keyring's password and accepted the one typed instead — at the retry
prompt, or at the only password prompt of a later keyboard-interactive
exchange — the session's keyring entry is updated once authentication has
succeeded (doc 05 §Saving and deleting). A second password prompt within
the same exchange is no rejection: it may ask for a second factor, so
nothing is saved.

### Keys and agents

The agent is the first of these sockets that accepts a connection and
lists at least one key within 5 s:

1. `SSH_AUTH_SOCK`;
2. under `$XDG_RUNTIME_DIR`: `ssh-agent.socket`, `ssh-agent`, `gcr/ssh`,
   `keyring/ssh`, `gnupg/S.gpg-agent.ssh`. A desktop launcher may start
   Wayterm without `SSH_AUTH_SOCK` while an agent is running.

Only sockets owned by the current user are used. Without an agent, an
`agent` session fails with "no SSH agent found", or with "the SSH agent
holds no keys" when one answered empty.

An `agent` session offers the keys one by one until the server signs it in
or stops listing `publickey`. A server that wants two keys lists it again
after the first, and so gets the next one. When the server accepted a key
and the sign-in still fails, the reason is that it wants another factor
too, as for a `key` session.

The default key files are `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa`. A
key the agent holds as well is offered once. Only password sessions use
them: a `key` session tries its own key alone, an `agent` session the
agent alone.

`Identities` holds the sockets and paths. It travels with the session's
`CredentialManager` and is empty by default, so only the app's own
managers reach the user's agent and `~/.ssh`; tests never do.

### RSA signatures

An RSA key signs with SHA-512 or SHA-256, never with SHA-1 (`ssh-rsa`),
as in OpenSSH since 8.8. The server's `server-sig-algs` extension decides
(`plan_offers`), whichever method offers the key:

| `server-sig-algs` | An RSA key is offered with |
|---|---|
| lists a SHA-2 RSA hash | the strongest listed |
| lists only `ssh-rsa` | nothing: it is skipped, and the failure reason says so |
| not sent, or names no RSA hash | `rsa-sha2-512`, then `rsa-sha2-256` |

The second offer of the last row comes after every key has had its first
one, since sshd counts each against `MaxAuthTries`, and the failure reason
then says that the server may want SHA-1.

## Key setup

**Set Up Key Login…** on an SSH session (doc 09 §Session tree) moves it
from a password to a key of its own: Wayterm makes the key, installs it on
the server, proves that it signs in, and only then switches the session.
Until that proof the session keeps its method, so a failure at any step
leaves a session that still connects.

It is offered on a saved SSH session with a host and a username, unless that
session already signs in with a key file that can be read. Closing the
window cancels at any step: a dial under way is dropped, and nothing more is
changed. The steps show only once they take longer than a moment. The window
is always as high as the page it shows, and nothing in it scrolls.

Code: `src/transport/keys.rs` (key files), `src/transport/key_install.rs`
(the server side and the proof), `src/ui/dialogs/key_setup.rs` with
`key_setup/` (the dialog and its flow), `src/ui/tabs/key_offer.rs` (the
offer after a password sign-in).

### Key files

- **One key per account.** A key belongs to one user, host and port, so it
  can be revoked or lost without touching another server's, and servers
  cannot link the user by a shared public key. The jump host's own host and
  port are part of the account, since the same address behind another jump
  host can be another machine.
- **Name.** `~/.ssh/wayterm_<user>@<host>_ed25519` (`_rsa` for RSA), with
  `+<port>` after the host when it is not 22. The host is lowercased.
  Characters outside `A-Z a-z 0-9 . _ -` become `_`, and a name changed
  that way, cut for length, or of an account behind a jump host, gets `+`
  and a short hash of the account. No user or host brings a `+` of its own,
  so two accounts never share a name: `web+2222` is port 2222 of `web`,
  `web-2222` a host.
- **Type.** Ed25519, or RSA with 4096 bits for a server too old for it.
- **Never overwritten.** Both files are created exclusively, the private one
  with mode 0600 and `<name>.pub` with 0644; `~/.ssh` is created with 0700
  when missing. When either name is taken, `_2`, `_3`, … follows.
- **Comment.** `wayterm@<this computer's name>`, so a line in the server's
  `authorized_keys` tells which machine it came from. The line is the same
  whether Wayterm adds it or the user does: a character of the comment that
  could mean something to a shell becomes `_`.
- **The row** stores the path as `~/.ssh/…` (doc 09 §Schema). Passphrases
  are doc 05 §Key passphrases.

**Reuse.** When the account already has a key, the dialog offers that one
first: the key of another session with the same user, host, port and jump
host, else the newest file under one of the account's names. This is also
how a setup that stopped half way is picked up again.

When the passphrase of the chosen key would replace a saved one that opens
another key file Wayterm made, or may open one that is not there, the first
page says so. The files of every account count: a session whose host or jump
host was changed is another account with the same keyring entry.

### Installing

The install runs over an authenticated connection of the session: the
pooled one if a tab holds it, else a fresh dial with the session's own
method, prompts and host-key check, through its jump host if it has one.
A `key` session is here because its key file cannot be read, so it signs in
as a password session (§Password sessions) for this dial alone.
Neither this dial nor the proof's is made when the jump host's address is no
longer the one the setup started with.

A `sh` script on an exec channel (`remote_script.rs`) appends the public
key to `~/.ssh/authorized_keys`:

- it creates the directory (0700) and file (0600) when missing, and takes
  group and world write access from existing ones, which sshd's
  `StrictModes` would refuse;
- it ends an unterminated last line first, so the new key never joins it;
- a key already there, whatever its options or comment, is not added again;
- it runs `restorecon` where there is one;
- it reports its result on a line of its own. Without a shell there is none,
  and the key was not installed. When 30 s pass or the connection is lost,
  the key may be there, and the dialog says so.

It changes nothing else: `sshd_config` is never touched, and the server goes
on accepting passwords, which the last page says.

**By hand.** When the script cannot run (Windows, network gear, SFTP-only
accounts) or reports a failure, the dialog shows the public key to copy and
where it goes, and **Verify** goes on from there. A server that cannot be
reached, or a wrong password, ends here too. **Try Again** repeats the
install with the same key. A cancelled password prompt goes back to the choices
instead, where the key just made is offered. **I'll add it myself**
picks this path from the start, for a server that has no password to sign in
with, such as a cloud machine whose provider takes a public key.

### Verifying and switching

The proof is a new connection, never a pooled one, that offers only this
key: no agent, no password and no prompt. It checks the host key as the
session does and goes through the same jump host. When it signs in, the row
is read afresh and gets `auth_method` `key` and the `key_path`; nothing else
in it changes. A row that was deleted meanwhile, or whose host, port,
username or jump host changed, the jump host's own address included, is not
switched, and the dialog says so.
Before the switch the key's passphrase is saved and looked up once more,
since a setup of the same session in another window may have saved its own.
That one comes back when the row is not switched after all, and the dialog
says so if it cannot (doc 05 §Key passphrases). A failure
shows the reason, with **Verify again**, and changes nothing; the key files,
the saved passphrase and a line already added on the server stay
for the next try. When the server refused the key, a hint names the usual
causes: a home directory that others may write to, or another key file. A
server that may only take RSA keys with SHA-1 signatures is named as such
instead, and so is a jump host whose own sign-in fails.

A server that wants a key **and** another factor fails the proof, so the
session stays as it is.

On the by-hand path, **Switch without verifying** is offered too, since that
session may have no other way to sign in and the server may not exist yet;
its first connect is then the proof. The last page says so and does not
offer to forget the saved password.

The saved password stays in the keyring as the way back. **Forget Saved
Password** on the last page removes it at once, and the page says whether
that worked, and when a password that another tool saved under the session's
name is left (doc 05 §Limitations); closing the window removes nothing. A
tab that is open keeps its connection and method until it next connects;
from then on it uses the key, as new tabs do.

### The offer after a password sign-in

When a connect the user started succeeds on a saved session whose method is
`password`, a bar above the terminal offers the setup: **Set Up…**, **Not
Now**, which never asks for that session again, and **Don't Offer Again**,
which stops it for all of them (doc 13 §Settings rows). It goes with the
answer, or when the connection ends.

Only the first successful connect of a tab the user opened shows it, Retry
after a failed one included: reconnects, a later Reconnect by hand and
restored tabs do not. The row is read afresh, so a session that got a key
or was deleted since the tab opened is not offered one. The bar is there
before the terminal is measured, so the shell starts at its final size. It
takes no focus, and its buttons cannot be reached with the keyboard; **Set
Up Key Login…** in the session tree opens the same setup.

## Tmux session persistence

A per-session toggle (`sessions.tmux_enabled`). When on, `SSHTransport`
runs `tmux new -A -s wayterm-<name>` instead of a shell. `-A` attaches
when the session exists, so a dropped connection reconnects to the same
live session and its programs keep running. The `wayterm-` prefix keeps
clear of the user's own sessions, and the name is shell-quoted (`;` is
legal in tmux names).

`sessions.tmux_session_name` stores the bare suffix (the transport adds
the prefix); NULL means the session's own name. The session dialog shows
the full remote name, as `tmux list-sessions` prints it, strips one
leading `wayterm-` on save, and follows the Name field until the user
edits it. tmux applies to SSH only; local and serial sessions ignore the
flag.

Two tabs attaching to one tmux name would mirror each other, so only one
tab of a session uses tmux at a time: a tab opened while another of the
session uses it connects with a plain shell, and a notice says so ("tmux
disabled for this tab") unless the user ticked its "Do not show me again"
(`duplicate_tmux_notice`). A Retry or reconnect reads the session again
(doc 03 §Connect flow), but a tab opened that way stays without tmux,
whatever the session says by then, and a tab that finds tmux switched on
takes it only while no other tab of the session uses it. Once the tab using
tmux is closed, the next tab opened uses it again. Restored tabs follow the
same rule without the notice.

Disconnecting or closing a tab never kills the tmux session: persistence
is the point, so it is left for the user to end. tmux scrollback persists
on the remote host; that data at rest is out of scope.

## Jump hosts

One level of ProxyJump (`sessions.jump_session_id`, chosen in the session
dialog's SSH group): connect to the jump host, open a direct-tcpip channel
to the target (originator `127.0.0.1:0`, the OpenSSH `-W` convention),
and run the target's SSH session over that stream.

- Each hop authenticates as its own session, with its own method,
  credentials, host-key policy and trusted keys; host keys are verified on
  both hops, and a changed key accepted on either is saved to that hop's
  session.
- Depth > 1 and self-jump are connect errors
  (`transport::jump::check_jump_chain`), and so is a jump host that is not
  an SSH session. The session dialog refuses all three, and also refuses to
  give a session that another jumps through a type other than SSH.
- The jump hop comes from the supervisor like any connection. The target
  connection is never pooled — the pool key describes a TCP endpoint, not
  a connection backed by a jump channel — and the tab holds only the
  target. The target holds the jump hop's `Arc` for its whole life, so the
  supervisor's monitor releases the bastion only after the last target
  over it is dropped.
- A jump host that closes the channel ends the target's session, also while
  the session waits for window to send more. russh tells a waiting writer
  nothing about a close, and the session's keepalives do not run while it
  waits, so the stream over the channel watches for the end itself
  (`transport::jump`).
- Each hop has its own connect timeout (§Connect timeout).
- No SFTP task runs over a jumped connection; the sidebar says so instead
  of attaching.

**`ssh -W` fallback.** With `ssh_options.ssh_w_fallback` set, a target
whose direct-tcpip channel the jump hop refuses (not one it leaves
unanswered, which times out) is reached through
`ssh -W target:port -o BatchMode=yes -- user@jump` as the stream. An IPv6
target goes as `[address]:port`, which `ssh` needs to tell the port off.
OpenSSH never prompts on a tty Wayterm does not own; after `--` a stored
user name is never read as an option. The child carries no secrets,
`BW_SESSION` included (doc 05), and is killed when the connection drops.
The stream does not use the jump hop's connection, so the target does not
hold it. Trust note: on that hop OpenSSH — not Wayterm — verifies the host
key and authenticates (its `known_hosts`, agent and config); the target hop
is still verified and authenticated by Wayterm.

## Port forwarding

Rules live in `sessions.forward_rules` (doc 09 §Schema): kind, bind
address and port, remote host and port, enabled. An empty bind address
means 127.0.0.1, never `0.0.0.0`.

The SSH tab's connect flow owns one `ForwardEngine` per live connection
(`src/transport/forward.rs`):

- `start(rules)` serves every enabled Local rule: one `TcpListener` for
  each address the bind address resolves to, as `ssh -L` does, so
  `localhost` is served on 127.0.0.1 and ::1 alike. A rule is listening
  once one of them is bound, and fails only when none can be. Every
  accepted connection opens one direct-tcpip channel to the rule's remote
  and pipes both directions until both have ended. A server that closes
  the channel ends the connection as soon as what it had sent is written
  to the local socket, so an upload still in progress fails there. A
  refused remote closes only that socket; the listeners keep serving.
- `set_enabled` toggles one rule live; `stop` closes listeners and aborts
  the per-connection tasks. Both close the rule's listening sockets before
  they return and report `Stopped`, so the next engine can bind the same
  port. A stopped engine takes no more toggles, so a Tunnels dialog still
  open over a dropped connection cannot bring a listener back.
- Status flows as `ForwardEvent`s — `Listening`, `Active { conns }`,
  `LastFailed { error }`, `Stopped` — one per transition.
- Listeners close when their tab closes or lets go of its connection
  (Disconnect, a lost connection, the shell's exit, a transport that fails
  to connect: doc 03 §Reconnect). Every (re)connect stops the old engine
  and starts a fresh one on the new connection, so forwards come back
  after a reconnect.

### Tunnels dialog

The header bar's **Tunnels…** button opens the current session tab's
Tunnels dialog (`src/ui/dialogs/tunnels.rs`). It is greyed unless that tab
is an SSH session from the store: on Home, a "+" shell, and local, serial,
VNC and RDP tabs it is off. The dialog has one row per rule with its kind,
bind, remote, Enabled toggle and live status. While the tab is connected, a
row stands for the running forward with its kind, bind and remote, one row
to a forward: the status and the Enabled box show that forward's, and
toggling Enabled applies to it at once. A row that describes none, because
it was added or changed since the connect, reads "Not running"
and its Enabled box reaches no forward: new or changed rules take effect at
the tab's next connect, a reconnect included. OK saves a box's setting only
where it was clicked; otherwise the rule keeps the one it had, which a
tooltip points out where the two differ. Offline, the dialog still opens for
editing and every status reads "no active connection". Add rule and Remove
edit the list; OK validates (ports 1–65535, required fields) and saves the
rules to the session row, and a save that fails keeps the dialog open with
the reason. Once they are saved, OK switches off every running forward that
no row stands for, so the forward of a removed or changed rule stops
listening; Cancel, and a save that fails, stop nothing. A rule whose fields
were left as loaded is saved as it was, so a stored Remote or Dynamic rule,
or an empty bind address, does not hold up a save; newly choosing Remote or
Dynamic is refused. A help popover explains each control. The session
dialog's SSH group embeds the same rule editor, so both accept exactly the
same input. The dialog holds the tab's engine, and so its connection, only
while it is open.

## Version anchors

- **russh 0.64:** keyboard-interactive is client-driven
  (`authenticate_keyboard_interactive_start`/`_respond`, responses
  `Success | Failure | InfoRequest { name, instructions, prompts }`);
  agent auth via `AgentClient::connect_uds` → `request_identities` →
  `authenticate_publickey_with`.
- **russh 0.66:** `AuthResult::Failure` and the keyboard-interactive
  `Failure` carry `remaining_methods` and `partial_success`. A failure
  that lists no method ends the session.
- **russh 0.67:** `client::Config` and `server::Config` are
  `#[non_exhaustive]`, so they are built from `default()` field by field.
  Channels a server opens are refused by default; Wayterm accepts none.
  The receive window refills as a channel is read, so every channel opened
  must be read or dropped.
- **russh 0.65:** `Preferred::DEFAULT.key` is the host-key algorithm list
  that `key_preference` reorders (known_hosts is read and written by
  Wayterm's own code, §Host key verification). `Preferred::compression` is
  the offer, from `russh::compression::{ZLIB_LEGACY, NONE}`; the `flate2`
  default feature provides zlib, and `zlib@openssh.com` waits for
  authentication (`Compression::is_deferred`).
- **russh-sftp 4.0:** doc 07.

Re-verify these when bumping a dependency; these APIs have moved before.

## Limitations

- A session's trusted keys can only be added to, at the changed-key
  prompt (or by a JSON import, doc 10): there is no UI to list or remove
  them, and known_hosts entries are never copied into them. The set
  belongs to the session, not to a host: editing the session's host or
  port keeps it, and a key the new host does not present makes it read as
  changed rather than unknown.
- Key setup handles one session at a time. It cannot replace or revoke a
  key: `authorized_keys` lines and key files are never removed, not with
  their session either.
- Key setup takes one server that is reached both directly and through a jump
  host, or through two of them, for separate accounts with a key each.
- The key setup's window does not scroll: a screen lower than its page cuts
  the buttons off.
- The offer bar's buttons cannot be reached with the keyboard.
- Key setup writes to `~/.ssh/authorized_keys` only. A server that reads
  another file (`AuthorizedKeysFile`, or dropbear's for root) fails the
  proof, and the key goes in by hand.
- Only Wayterm knows a key's account: plain `ssh` needs an `IdentityFile`
  entry to use it.
- A password session that signed in with an agent's or default key is still
  offered a key of its own.
- A denied changed key shows on the tab as a plain host-key rejection.
- Agent certificates are not offered, only plain keys. Of several agents,
  only the first that holds a key is asked, and only the default key
  files are tried: `~/.ssh/config` `IdentityFile` entries are not read at
  connect time.
- A password session that has a saved password offers no key, so a server
  that wants a key **and** a password, or two keys, refuses it.
- An `agent` or `key` session signs in with keys alone, so a server that
  wants a password or a code as well refuses it.
- After a rejected password, a server's own prompt replaces Wayterm's
  re-prompt whatever it asks for: where it wants only a code, a wrong saved
  password cannot be corrected during the connect, only in Settings. Nor
  does that prompt say that the saved password was the wrong one.
- Wayterm gives one more try after a wrong password, but a server may repeat
  its own prompt and so take more. It also counts across connects, so a
  second failed sign-in may still lock the account.
- The password prompt is recognised by its English wording; a localised
  one goes to the challenge dialog.
- RSA over SHA-1 (`ssh-rsa`) is neither made nor accepted, and there is no
  setting to allow it. A server that signs its key exchange with nothing
  else, such as OpenSSH before 7.2 with only an RSA host key or an old
  network device, cannot be connected to: the error lists `ssh-rsa` as all
  it offers. If it also has a host key of another type, that one is
  asked for instead, which reads as changed when known_hosts holds only the
  RSA key. An RSA user key cannot sign in to such a server either.
- The name and instructions of a keyboard-interactive round are shown only
  with its prompts: not when the round has none, nor when the session's
  password answers it.
- Host certificates are rejected; there is no CA support, so
  `@cert-authority` lines in known_hosts are skipped.
- A host that replaced its key with one of another type is reported as
  changed, as in OpenSSH: each session that connects to it asks once and
  then trusts the new key, while known_hosts keeps the stale entry until
  it is removed (`ssh-keygen -R`). Entries for a host's IP address are not
  consulted unless the session names the address, and new entries are
  never hashed.
- The `off` policy has no badge in the UI.
- russh reports neither the negotiated compression nor its byte counts,
  so the saving is an estimate (§Compression savings): framing is
  modelled, not read, so a MAC longer than 16 bytes (`hmac-*-etm`) reads
  low. Incoming traffic only, since russh has no hook for outgoing channel
  data, so uploads are not measured; incoming packets other than channel
  data (keepalive replies, window adjusts, rekeys) count against the
  saving.
- The session dialog edits only `ssh_options.compression`, so keepalives
  can only be set by an import and `ssh_w_fallback` only by a JSON import
  (doc 10).
- The connect timeout is fixed, and ends with the key exchange: a server
  that goes silent during authentication holds the attempt until it is
  cancelled.
- The addresses of a host name are not raced: a silent one costs its share
  of the limit on every connect before the next is tried, and one that
  needs more than its share to accept, the last one aside, is passed over.
- A redial or new tab that starts before keepalives catch a dead link is
  handed that connection and waits on it; once keepalives close it, the
  attempt fails and the next one dials fresh.
- A link that dies during a send can go unnoticed far longer than an idle
  one in two places where Wayterm has no socket to limit: behind a jump
  host, between it and the target, until the jump host gives that connection
  up; and over the `ssh -W` fallback until `ssh` does (its
  `ServerAliveInterval`, else TCP's retransmissions).
- Only Local forwards: Remote (`ssh -R`) and Dynamic (SOCKS, `ssh -D`)
  rules can be stored and are shown marked, but never start. No agent or
  X11 forwarding.
- A forward that could bind only some of its bind address's addresses
  shows as listening, like one that bound them all; only the log names the
  address it skipped.
- Jump depth is one hop. Jumped connections are not deduplicated (two tabs
  to the same target through the same bastion open two target
  connections), and have no SFTP sidebar.
- Tunnels exist only while a tab is open; there are no tunnel-only
  sessions.
- A running forward whose rule was removed or changed since the connect has
  no row in the Tunnels dialog. OK there stops it, on the current tab's
  connection only: saving in the session dialog stops nothing, and another
  tab of the same session keeps its own forwards until its Tunnels dialog is
  saved, or it reconnects or closes.
- A Tunnels dialog left open while the connection drops stays with that
  connection: open it again to see and toggle the forwards of the next one.
- The Tunnels button follows tab switches, not the store: a session deleted
  or given another type while its tab is shown is noticed at the next switch,
  or by a click, which then only greys the button.
- Plain (non-tmux) shells on one shared connection cannot be told apart
  by the SFTP sidebar's directory probe (doc 07 §Limitations).
- Server figures need a POSIX `sh`: a Windows OpenSSH server, or a
  restricted shell that refuses exec channels, shows none. The uptime
  also comes from `sysctl kern.boottime` (macOS, the BSDs); only the Linux
  path has run against a real server, and the `sysctl` path is tested
  against a stand-in `sysctl`. Everything else reads `/proc` and needs
  `grep`, `sed` and `df`, so only Linux servers show it. Showing a tab
  again, or showing or hiding a host segment, starts a new script, so its
  uptime returns after a round trip and its CPU and bandwidth figures
  after one interval.
- When the server has default routes on several interfaces, the first
  listed is measured, IPv4 before IPv6, which may not be the one this
  connection uses. The rate includes this connection's own traffic, the
  sampling's few bytes every 2 s among it.
- A ZFS pool's used space counts only its mounted datasets: snapshots,
  unmounted datasets and reservations are left out, so the pool reads
  emptier than `zpool list` says. When every dataset has a quota, the
  pool's free space reads as the largest quota's room. LVM thin pools and
  other overcommitted storage are not recognised.
- Filesystems are grouped by type: a network filesystem of a type not in
  the list counts as local, so a hung one stalls the local group too, and
  one hung mount stalls its whole group. A `df` stuck on a hung mount
  stays on the host until the mount answers, one per group each time the
  tab is shown while it hangs. A group never read since the tab was shown
  shows no filesystems until its `df` finishes.
- A host with more than 4096 mounts, or 1 MiB of mount points and device
  names, shows no disk segment. A group whose `df` alone passes the limits
  reads in the tooltip as one whose `df` has not finished.
- The shown SSH tab holds one exec channel for its figures, on top of its
  shell and SFTP, which counts against the server's `MaxSessions` (10 by
  default).
