# Tabs and Connections

Every open session is a tab in the window's notebook. This doc covers what
all tabs share: the byte-stream `Transport` trait, how a terminal tab is
wired to its transport, the connect flow, the lifecycle (close, drop,
reconnect, session end), tab labels, the New Tab picker, restoring tabs,
the status bar and the tray. SSH specifics are in doc 04, local shell and
serial in doc 06, RDP and VNC in doc 08.

Code: `src/transport/types.rs`, `factory.rs`, `reconnect.rs` (display-free);
`src/ui/tabs/` — `mod.rs` (the page core), the per-type connect flows,
`terminal_tab.rs`, `resilience.rs`, `ended.rs`, `key_offer.rs` (doc 04 §The
offer after a password sign-in), `label.rs`, `actions.rs`, `state.rs`,
`restore.rs`, `page_sidebar.rs` (the page's SFTP sidebar and following the
shell's directory); `src/ui/dialogs/host_picker.rs`,
`src/ui/status_bar.rs`, `status_bar/segments.rs` and
`status_bar/settings.rs`, `src/ui/tray.rs`.

## Tab kinds

The notebook does not care what a tab is. Each page holds its session's
area:

| Session type | Page | Connect flow |
|---|---|---|
| SSH | terminal + SFTP sidebar (shown in the side dock, doc 07) | `ui::tabs::ssh`: dial through the supervisor, then the terminal |
| Local shell | terminal + file sidebar over this machine's files (doc 07 §Local tabs) | `ui::tabs::local`: nothing to dial |
| Serial | terminal | `ui::tabs::local`: nothing to dial |
| VNC | framebuffer view | `ui::tabs::vnc` (doc 08 §VNC) |
| RDP | embedded xfreerdp window | `ui::tabs::rdp` (doc 08 §RDP) |

The first page is **Home** ("Welcome to Wayterm"). It is shown only while
it is the sole page, is never closed or renamed, and no tab action counts
it.

Opening a session that already has a tab adds a second, independent tab.
Each page gets a unique tab id, so the resilience registry, reconnects and
disconnects work per tab, not per session. An SSH tab opened while another
of its session uses tmux connects without it (doc 04 §Tmux session
persistence).

## The Transport trait

A transport moves bytes between a remote host (or a local PTY or serial
device) and a terminal backend, and knows nothing about rendering.

```rust
#[async_trait]
pub trait Transport: Send {
    async fn connect(&mut self) -> Result<(), TransportError>;    // channel, PTY, shell/tmux, reader
    async fn disconnect(&mut self) -> Result<(), TransportError>; // idempotent
    fn state(&self) -> TransportState;
    async fn write(&mut self, data: &[u8]) -> Result<(), TransportError>;
    async fn resize(&mut self, rows: u32, cols: u32) -> Result<(), TransportError>;
    fn set_tmux_enabled(&mut self, enabled: bool, session_name: String); // before connect
    fn transport_type(&self) -> TransportType;                    // SSH | LocalPTY | Serial
    fn description(&self) -> String;                              // "user@host:22"
}

pub enum TransportState { Disconnected, Connecting, VerifyingHostKey, Authenticating,
                          Connected, Reconnecting { attempt: u32 }, Error(String) }
pub enum TransportEvent { DataReceived(Vec<u8>), StateChanged(TransportState),
                          Error(String), ConnectionLost, SessionEnded }
pub enum TransportError { ConnectionFailed(String), HostKeyRejected(String),
                          AuthFailed(String), ChannelError(String), IoError(io::Error),
                          Disconnected, Cancelled }
```

- There is no `read()`. Each transport's **reader task** pushes
  `DataReceived` for every chunk and, on close, `SessionEnded` if the
  shell exited or `ConnectionLost` if not. The SSH reader sends `Error`
  instead when the server refuses the shell or tmux (doc 04 §SSHTransport).
- A transport owns one channel, never the SSH session: that is a shared
  `SshConnection` (doc 04 §Connection supervisor).
- `HostKeyRejected` is distinct from `AuthFailed`. `Cancelled` means the
  user dismissed a prompt or closed the tab, and is never retried.
- State changes are announced as `StateChanged`, best effort.

The trait is a module boundary (AGENTS.md). RDP and VNC are not byte
streams and never implement it.

## Transport factory

`create_transport(config, connection, event_tx, rows, cols)`
(`src/transport/factory.rs`) maps a session type to a transport. SSH needs
a connection; local and serial build theirs directly (`connection` is
`None`). RDP/VNC rows are errors, never panics: a malformed row must not
crash the app.

## Wiring

`TerminalTab` (`src/ui/tabs/terminal_tab.rs`) wires one transport to one
backend with three tasks, each crossing the GTK/tokio boundary once
(doc 01 §Threading model):

- **pump** (tokio): connects (reporting a failure as `Error` on the event
  channel), forwards `DataOut` and `SizeChange` to `write`/`resize`, and
  disconnects as its last act;
- **bridge** (tokio): sends output to the drain and every other event to
  the page's state channel;
- **drain** (main context): calls `backend.write`, through a bounded
  channel, so a stalled UI backs up into the transport.

The bridge is separate from the pump on purpose: folded in, a `write`
blocked on a full SSH window would stop output draining, the server's
window would close in turn, and both sides would deadlock under
full-duplex load.

`close()` cancels the tasks and waits, giving the pump 5 s to disconnect
before it is aborted. Dropping the tab cancels them too, which matters
because the tasks keep each other alive (drain → backend → widget signals
→ pump → transport → bridge → drain).

The transport opens with the terminal's **measured** grid: the connect
flow embeds the widget and waits up to about 2 s for it to be allocated
before reading its rows and columns, never a hardcoded 80×24.

## Connect flow

`start_connect` (`src/ui/tabs/mod.rs`) runs for a new tab, Retry, `r`, and
every reconnect:

1. It bumps the page's **generation**. Each attempt is tagged with it, so
   a cancelled or superseded attempt (Cancel, Retry, close) drops its
   result, and an SSH one also ends its dial (doc 04 §Connect timeout).
2. It stops the old forward engine and closes the old terminal.
3. It reads the session's row again and the page keeps that copy, so an
   edit made while the tab was open applies to this connect, and the status
   bar, the alerts and the forwards go by it. A live connection is not
   touched by an edit. A row that was deleted or cannot be read leaves the
   page its copy; the "+" shell has no row. A page is built for its
   session's type, so a session whose type was changed is not connected:
   the error view says to open it again, and a reconnect run ends there.
   The tab's label stays, and a tab opened without tmux stays without it
   (doc 04 §Tmux session persistence).
4. It hands the page to its type's flow (§Tab kinds).

A terminal flow ends in `finish_connect` (`src/ui/tabs/terminal.rs`):
create the backend (doc 02 §Backend selection) and apply its color scheme,
splice the macro input tap between terminal and pump (doc 12
§Recording), wire the `TerminalTab`, register the tab as live with
`tabs::resilience`, start the page's state drain, hand an SSH connection to
the forward engine and the SFTP sidebar, and take focus.

Focus: a connect the user started takes focus; a reconnect only takes it
back if nothing else holds it, so it never pulls focus out of the SFTP
sidebar or the session tree. Moving to a tab with `next_tab`,
`prev_tab` or `goto_tab_N` (doc 11 §Handlers) puts focus in its terminal
too, since the user asked for that tab; left alone, GTK parks it on the
tab bar. On a VNC page it goes to the desktop (doc 08 §Tabs): there, when
closing another tab leaves that one current, and when hiding the side
panel hands the focus back (doc 01 §Side dock).

Every page shows one of the shared status views (`src/ui/tabs/views.rs`):
connecting (with Cancel), disconnected, or an error with Retry and Close
Tab. A view that replaces a terminal takes it off the page, so the
terminal shortcuts and the macro recorder leave it alone (doc 11
§Dispatch).

## Lifecycle

```
Disconnected → Connecting → VerifyingHostKey → Authenticating → Connected
      ▲                 any state: cancel / close                    │
      └──────────────── ConnectionLost ─► Reconnecting { attempt } ◄─┘
                                SessionEnded ─► Disconnected (r / q prompt)
```

One state drain per page feeds the resilience registry, the status bar
and the disconnect alert, and acts on the two endings below.

### Closing a tab

The close button, `close_tab` (doc 11 §Handlers) and closing by any other
path cancel the tab's token: the pump disconnects and any reconnect loop
sharing the token stops. If the transport is live (anything but
`Disconnected` or `Error`) and `confirm_close` is on, the user is asked
first ("Processes may be running — close anyway?") unless they once
ticked that prompt's "Do not show me again" (`confirm_close_notice`,
doc 13 §Settings rows). Removing a page tears down its registry entry and
forward engine and ends its sidebar's SFTP task, cancelling a transfer
still running (doc 07 §Transfers), and focus moves to the tab left
current.

### Reconnect

The reader emits `ConnectionLost` (over SSH, a silently dead link is
caught by keepalives or, during a send, by a limit on the socket, doc 04
§Keepalives) and a tray alert is posted (§Tray). The drop starts a
reconnect run. With `reconnect_on_drop` on
(the default) it retries on its own; off, it asks before each attempt
("Reconnect to `host`? (attempt N)", No / Reconnect), the first time once
the first backoff is over. The question comes unasked, maybe while the user
types, so No is its default button and has the focus: neither Enter nor
Space accepts it, and Escape means No too. The dialog sits over the window
and names where the attempt would go by the session as saved when it asks
(the host, a serial line's `device@baud` or a local shell's path), as
several tabs can drop at once. Every attempt is a fresh connect through the
supervisor, so a tmux session reattaches, and goes by the session as saved
then (§Connect flow).

- **Backoff:** 1 s, 2 s, 5 s, 10 s, then every 60 s, applied before every
  attempt, the first included. Attempts go on while the tab is open, up
  to the limit below; each publishes `Reconnecting { attempt }`, and the
  tab's status stays that while the attempt connects.
- A connect that fails with `Cancelled` or `HostKeyRejected` (denied at
  the prompt or refused by the host key policy, doc 04 §Host key
  verification), a declined prompt, or a cancelled token ends the run. A
  run declined after an attempt, or one a rejected key ended, leaves the
  tab `Disconnected`; one declined before its first attempt leaves it as
  it was.
- **Refused sign-ins:** with `reconnect_on_drop` on, a run gives up at its
  third attempt that fails with `AuthFailed`, since one more sign-in a
  minute could lock the account. Other failures neither count nor start
  the count over, so a machine without a network keeps trying; each run
  counts from zero. The tab keeps its error view with Retry, which says
  that Wayterm has stopped trying because the server refused the sign-in.
  `AuthFailed` is every sign-in that did not succeed, so one that failed
  on this machine (an unreadable key file, no agent) counts too; the view
  shows the reason. With the setting off every attempt is asked for, and
  there is no limit.
- A connect the user starts (Retry, `r`) ends the run, even one waiting
  out its backoff, so the run's next attempt never replaces the
  connection the user made. Only the run stops: the tab's token stays.
  The tab counts as disconnected until that connect is through, so closing
  it after one that failed or was cancelled asks nothing.
- The `reconnect` action starts a run on the current tab (a second press
  while one runs does nothing), which publishes the same states as a run
  a drop started. `disconnect` cancels the tab's token.

Disconnect, a lost connection (at once, whatever its run does next), the
shell's exit (§Session end) and a transport that fails to connect
(§Wiring) all release the tab's hold on its connection: the forward
engine stops (doc 04 §Port forwarding), the terminal's transport closes
and the sidebar ends its SFTP task, or a local tab's its file task (doc
07 §Layout). Once no other tab shares the connection, the supervisor
disconnects it (doc 04 §Connection supervisor), and the next attempt
dials fresh.

`transport::reconnect` holds the policy and driver, display-free and
tested against paused time; `ui::tabs::resilience` holds the dialogs, the
window actions and the registry of live tabs.

### Session end

When the shell exits on its own (`exit`, logout, a detached tmux) the
reader emits `SessionEnded`. Nothing reconnects and no alert is posted.
The tab reads as disconnected (closing it does not ask), its forwards stop
and its SFTP sidebar ends its SFTP task (§Reconnect), and the terminal
keeps its scrollback and adds a notice: `r` reconnects (a fresh connect,
as Retry), `q` closes the tab (`ui::tabs::ended`).

## Tab labels

A label is the session name plus a close button (`src/ui/tabs/label.rs`).
It does not follow the terminal's window title (OSC 0/2): only the user
changes it. Double-clicking the name, or `rename_tab`, opens a "Rename
Tab" prompt; an empty name is ignored, and OK on the name as it was does
not make it one the user gave (§Restoring tabs). An open tab keeps its
name when its session is renamed.

## Tab bar

The tab bar itself is part of the window layout (doc 01 §Tab bar): a "+"
tab after the last tab opens a local shell, and overflowing tabs scroll.
The tab actions (`src/ui/tabs/actions.rs`, doc 11 §Handlers) are
`new_tab`, `close_tab`, `next_tab`/`prev_tab` (wrapping round),
`goto_tab_1` … `goto_tab_9`, and `rename_tab`; Home never counts.

## New Tab

`new_tab` opens a modal host picker (`src/ui/dialogs/host_picker.rs`). "Local
shell" comes first and is selected; every saved session follows in the
session tree's order, under its folders, all expanded, with the tree's
icons. Up and Down move between hosts (folders are headings, never
selected), Return or a double-click opens the host in a new tab, Escape
cancels. Folders with no session below them are left out.

"Local shell" is an unsaved local session: the login shell (`$SHELL`) in
the home directory. Its tab is saved under session id 0, which SQLite
never assigns, and restores as a local shell.

The tab bar's "+" skips the picker and opens a local shell at once.

## Restoring tabs

The open tabs are saved as one JSON array in the `open_tabs` settings row
(`src/store/open_tabs.rs` for the stored type and JSON,
`src/ui/tabs/state.rs` for the ordering): per tab its session id (or none), label,
whether the user gave it that name, creation time and position. Only
identity is stored, never a credential or connection detail. Missing
fields default and unknown ones are ignored, so lists from older and newer
builds both restore.

`TabPersistence` (`src/ui/tabs/restore.rs`) saves on tab open, close and
rename, debounced by 2 s so a rename is one write, and once more on exit:
as the window closes and, since the tray's Quit and the relaunch under X11
close no window, as the application shuts down.
At launch it reopens the saved tabs in order (by position, then age, then
session id) and focuses the last one. A name the user gave a tab with
Rename Tab survives the restart; any other tab comes back under its
session's name as it is by then, or under its saved label if there is no
session to read it from. Restored session tabs connect as they open, like
new ones but without the duplicate-tmux notice and the key login
offer (doc 04 §The offer after a password sign-in); a tab whose session no
longer exists reopens detached (label and close button only). One whose
session is there but cannot be read, as after a downgrade from a version
that wrote a new kind of value, reopens detached too, but keeps its session
id, and connects again at a launch that can read the row. A corrupt list
costs one launch's layout, never the launch.

## Status bar

`src/ui/status_bar.rs` shows the current tab in segments, divided by
separators, each with a tooltip that adds detail. What each segment
shows is decided display-free in `status_bar/segments.rs`, one `Item`
per segment; the bar only renders the items in order, then the
unencrypted mark, which is no `Item` as it has no switch:

| Segment | Shows | Tooltip |
|---|---|---|
| State | a colored dot (green connected, yellow connecting/verifying/authenticating/reconnecting, red disconnected or failed) and the state ("Connected", "Reconnecting (attempt 2)…", an error's message) | the state with the endpoint ("Connected to example.com:22"); an error's whole message, which the bar may cut short |
| Endpoint | `host:port`; a local or serial tab's transport description (shell path, `device@baud`) | the session's name and type, then host, port, user and jump host, or the shell or serial line |
| Unencrypted | an open padlock and "Unencrypted", in amber, on a VNC tab in any state, unless its host is this machine: `localhost`, `127.0.0.0/8`, `::1` or an IPv4-mapped loopback address, as written in the session and never looked up (doc 08 §No encryption) | that VNC encrypts neither the screen nor what is typed, and to tunnel it over SSH |
| Time connected | `m:ss`, `h:mm:ss` from an hour on, while connected | the local time the connection came up |
| CPU | how busy the host's CPUs were over the last 2 s ("CPU 12%"): an SSH tab's server (doc 04 §Server figures) or a local shell's machine (doc 06 §Local shell) | the core count and the 1, 5 and 15 minute load averages |
| RAM | the share of the host's memory in use, what is not available ("RAM 41%") | the memory used, total and available, and the swap used |
| Disk | the total used and size across the host's real filesystems ("Disk 66.4 GB / 96.0 GB"), coloured by the fullest one: amber from 80 %, red from 90 % | a line per filesystem (mount point, use %, used, free, size), each coloured by its own fullness, then the total; a ZFS dataset shows its used space and its pool's free space, and is as full as its pool; when a group's `df` has not finished by the next round (a hung mount), which group, local or network, is not up to date and since when |
| Bandwidth | the traffic on the host's default-route interface, received and sent, in bits per second scaled to fit ("↓ 1.5 Mbit/s ↑ 200 bit/s"): an SSH tab's server (doc 04 §Server figures) or a local shell's machine (doc 06 §Local shell) | the interface, the rates received and sent, and that it counts all traffic on the interface |
| Uptime | how long an SSH tab's server has been up once it answered (doc 04 §Server figures), or a local shell's machine (doc 06 §Local shell): "Up 12d 4h", `5h 12m`, `42m` | the full duration ("Uptime: 12 days, 4 hours, 7 minutes") and the local time it booted |
| Compression | what compression saves on an SSH connection once measured ("Compression saves 53%", doc 04 §Compression savings) | the bytes received and the uncompressed estimate |

The state, the endpoint and the unencrypted mark sit on the left, the
CPU, RAM, disk, bandwidth, uptime, time and saving on the right. A
segment with nothing to show is hidden, and a separator shows only
between two shown segments on the same side. The host figures' tooltips (CPU, RAM, disk, bandwidth,
uptime) open with the machine in bold, the server's host name or "This
computer", over `Label: value` lines, and do not wrap, so the disk table
keeps one filesystem per line; only the state's tooltip, which may carry
a long error message, wraps.

A segment whose figure changes holds its width, so a changing figure
never moves its neighbours: `Item::widest` lists the widest texts each
field can show (the formatters' output at their widest, such as "CPU
100%" or "↓ 99.9 Mbit/s"), and the bar measures them in its own font and
reserves that width, measuring again when the font changes. Their digits
are tabular, so any figure of the same shape is as wide. The bandwidth's
received and sent rates are each a field of their own, so neither arrow
moves; the state, the endpoint and the unencrypted mark take their own
width. Held text sits at the start of its width, except the disk's and the
uptime's, which are centred between their separators. The disk segment's colour follows
its fullest filesystem rather than the total, so one filling filesystem
warns even when the total has room. While connected the bar ticks every second, reading the time from
when the page published Connected, and the uptime and saving from the
page's last connection, so none restarts on a tab switch. Each page keeps
its last published state, replayed when it becomes current; the window's
status router shows only the current page's updates.

Which segments show is one global setting, a switch per segment on the
Settings window's Customize page (doc 13 §Customize), the same for every
tab and session; all show by default. A hidden segment is never shown,
and the separators close up around it. The unencrypted mark is a warning,
so it has no switch and shows whatever is hidden.
`status_bar/settings.rs` holds the shown `Items`, and each window's status
router follows a change at once.

The host figures are sampled only for the shown tab, and only those whose
segments are shown. When the router shows a connected page it starts that
page's `HostMonitor` (`src/ui/tabs/monitor.rs`): one script for all of
them, on one exec channel for an SSH tab and under this machine's `sh`
for a local shell (doc 04 §Server figures). With CPU, RAM, disk,
bandwidth and uptime all hidden it starts none, and a change of which of
those show restarts it, so a hidden figure stops being read. It drops it
when another page is shown or the page leaves Connected; dropping it stops the script and clears the CPU,
memory, disk and bandwidth figures, while the uptime stays and counts on.
The uptime comes back a round trip after the tab is shown, memory and
disks with their first sample; the bandwidth and CPU figures appear one
sample interval (2 s) after, since each needs two samples.

## Tray

`src/ui/tray.rs` and `src/ui/tray/sni.rs`: a StatusNotifierItem
(`org.kde.StatusNotifierItem` at `/StatusNotifierItem`) and its menu
(`com.canonical.dbusmenu` at `/MenuBar`) over gio's D-Bus, with the app
icon sent as pixels so it shows even when Wayterm is not installed. gio
answers the host's calls on the GTK main context, so clicks run there
with no queue or runtime of their own. Left-click restores the window;
the menu offers Open Wayterm, New Session and Quit. The item and the
menu never change, so no change signal is sent.

The item owns `org.kde.StatusNotifierItem-<pid>-1` and registers with
`org.kde.StatusNotifierWatcher` in the background, never auto-starting
one; it counts as available once the watcher has taken it and reports a
host (`IsStatusNotifierHostRegistered`). A watcher that appears later,
as when the panel restarts, gets the item again.

When the main window closes, the tray is available and
`minimize_to_tray` is on (the default), it hides instead of quitting;
both are read at each close. Without a session bus the tray fails to
start; without a watcher or a host (headless, GNOME without the
AppIndicator extension) it never becomes available, and goes back to
unavailable when the watcher leaves. Neither is fatal: closing the
window quits.

A dropped connection posts a desktop notification through
`gio::Notification`: "Wayterm" / "`session` connection lost".

Wayterm has one window. A notification has no action of its own, so
clicking it activates the application, as launching Wayterm again does;
both show the window of the running instance, out of the tray too, and
build no other.

A program's own notifications reach the tray too (doc 02:
`TerminalEvent::Notification`): OSC 9 and OSC 777 (`notify`) from a
remote shell arrive as `(title, body)`, raised as engine effects like
any other, and a bounded queue hands them from the tab's pump to a
drain on the main context. The drain keeps one alert a second at
most (`NOTIFICATION_INTERVAL`), a refused one pushing the window
back; an alert is dropped when its body says nothing to say, when
the tab is the one in view, and when the queue has shed it. The
text arrives from the remote side: control characters — a NUL would
cut GDK's string short — are stripped, so titles and bodies are
single lines of text, and the bidirectional controls, which would
change the order it is shown in, go too (Unicode's Bidi_Control, the
same ones a server's challenges lose, doc 04 §Challenges); a blank
title falls back to the session's name. The id is stable per tab, in the pattern of the disconnect
alert's, so repeated alerts replace each other.

## Limitations

- Only global shortcuts work in RDP and VNC tabs; there is no per-tab
  shortcut context for them (doc 11 §Dispatch). A focused RDP desktop
  takes those too (doc 08 §Keyboard focus).
- Reconnect is never automatic after `SessionEnded`, by design.
- A process that ends without shutting the application down, as on a
  signal or a lost display server, makes no final save: tab changes from its
  last 2 s are lost.
- The tray answers `ProvideXdgActivationToken` but does not use the
  token, so on Wayland a restored window may not take focus.
- A host that registers after the item was registered does not make the
  tray available; only a new watcher does.
- The Ghostty backend's grid is not measured before connecting: its
  transport opens at 24×80 and resizes on the first allocation.
- The status bar's segments can be hidden (all but the unencrypted mark)
  but not reordered or moved to the other side, and the choice is global:
  a session cannot show its own.
- The status bar's tooltips need a pointer: its segments take no
  keyboard focus, so their detail is not reachable from the keyboard.
- A figure past its segment's widest text (100 hours connected, 1000
  days up) still widens the segment and moves its neighbours.
