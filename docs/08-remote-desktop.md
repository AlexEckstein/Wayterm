# Remote Desktop: RDP and VNC

RDP and VNC sessions are tabs in the same notebook as SSH, embedded in the
window rather than opened separately. Neither is a byte stream, so neither
implements `Transport` (doc 03 §The Transport trait): each has its own
connect flow, engine and widget, and publishes the same `TransportState`s
to the status bar.

Code: `src/rdp/` (xfreerdp process, certificate trust; display-free),
`src/ui/tabs/rdp.rs` and `src/ui/tabs/rdp/` (embedding, dialogs);
`src/vnc/` (RFB engine, framebuffer; display-free), `src/ui/tabs/vnc.rs`.

## Tabs

The notebook does not care what a tab is. RDP and VNC tabs have no
terminal and no shortcut context of their own. In a VNC tab global
shortcuts still intercept their keys and everything else reaches the
remote desktop (doc 11 §Dispatch); a focused RDP desktop gets every key
(§Keyboard focus). They have no SFTP sidebar and no macro tap. Both go
through the shared connect machinery (generation guard, connecting / error
/ disconnected views, Retry, close, doc 03 §Connect flow); dropped
sessions show the error view with Retry rather than reconnecting
automatically.

## RDP

### Embedding

GTK 4 has no `GtkSocket`/`GtkPlug`, so Wayterm runs `xfreerdp` as a
subprocess and reparents its window into the tab (X11 or XWayland only):

1. The tab realizes an X11-backed `DrawingArea` and polls (every 50 ms)
   until its surface downcasts to `gdk4_x11::X11Surface` and has an XID.
2. Each attempt makes a window of its own in the toplevel, the container,
   over an x11rb connection of its own on the GTK thread. It starts mapped
   just outside the toplevel, where nothing shows, because xfreerdp waits
   for its window to become viewable.
3. xfreerdp is spawned with `/parent-window:<container>` (the flag is
   `/parent-window:`, not `/parent-window-id:`), so only this attempt's
   xfreerdp can open a window there, however many tabs are connecting.
4. A 250 ms poll tracks the window xfreerdp has mapped in the container,
   however long the login takes. Should that window go, the container goes
   back outside the toplevel until xfreerdp maps another.
5. `ConfigureWindow` keeps the container at the area's origin and size with
   the child filling it, on every resize plus that poll; both are unmapped
   while the tab is hidden. X counts device pixels from the toplevel's
   edge, so GTK's logical ones are shifted past any border or shadow the
   window draws itself and multiplied by the scale factor.
6. X input focus moves between the child and GTK (§Keyboard focus).

Only those two windows are configured, and focus moves only between the
child and GTK. Teardown (close, Retry, a superseded attempt) terminates only
our own process group: `SIGTERM`, then `SIGKILL` after 2 s. The server
destroys the container when the attempt's connection closes.

### Keyboard focus

The child is an X window GTK knows nothing about, so its keyboard is X
input focus, which Wayterm moves to match GTK's own focus widget:

- **The desktop has the keyboard** while GTK's focus is on the area, on
  nothing, or on a container around the area (GTK parks it on the tab bar
  after a tab switch). Any other focused widget, such as the session tree,
  has it instead. A connect the user started focuses the area.
- **Where GTK keeps X focus:** not on the toplevel. On `WM_TAKE_FOCUS`
  GTK focuses a 1×1 child of it, named in the toplevel's
  `_NET_WM_USER_TIME_WINDOW`. Focus is taken from either and handed back
  to that child; focus in any other window (a dialog, another application)
  is never touched, nor is anything done while the tab is hidden. X leaves
  focus on the container when xfreerdp's window goes away, so it counts as
  the desktop's and GTK's alike, and is handed back to GTK before the
  container is hidden or put aside.
- **Clicks on the desktop** go to xfreerdp alone, and X lets one client
  select a window's button presses. Wayterm watches XInput 2 raw presses
  instead and focuses the area when one lands on the child; the wheel does
  not count. Raw presses carry no position, so the child's enter and leave
  events, queued in order with them, say where each one landed.
- Clicks act at once; window activation and GTK focus changes are picked
  up by a 150 ms poll.

While the desktop has the keyboard, Wayterm sees no keys: its global
shortcuts go to the remote too. xfreerdp also grabs the keyboard while the
pointer is over the desktop, so window manager shortcuts may as well.
Clicking a Wayterm widget that takes focus brings the shortcuts back.

### Resolution

The remote desktop's resolution is fixed at connect time (`rdp_width` ×
`rdp_height`, default 1024×768); resizing the tab moves and resizes the
embedded window but does not change the remote resolution.

### Command line

`rdp::process::build_args` emits, in order: `/v:<host>:<port>` (an IPv6
address in brackets), `/u:<username>`, `/d:<domain>` (if set), `/w:` and
`/h:` (1024×768 where unset or 0), `/bpp:` (if set; 16, 24 or 32),
`/from-stdin:force` and `/sec:rdp:off` (always), the feature toggles,
`/parent-window:<xid>` (when embedded), and the certificate token
(`/cert:fingerprint:sha256:<hex>`, when resolved; a pin that is not a
fingerprint goes out as the all-zero one, which no certificate matches).
`/cert:ignore` and `/p:` are never emitted; a test pins both.

- **Toggles** come from `rdp_options` (default: clipboard, fonts and
  printer on, audio off) and `rdp_compression` (default on). Clipboard,
  fonts and compression are always spelled out (`+x`/`-x`) since they
  default on upstream; `/audio` and `/printer` are passed only when
  enabled.
- **`/sec:rdp:off`** keeps the certificate pin meaningful. Legacy
  "Standard RDP Security" has no TLS handshake, so a pin is never
  consulted: a peer refusing TLS would get a session — and the auto-logon
  password — despite a pin that cannot match. With the flag the client
  refuses (`ERRCONNECT_SECURITY_NEGO_CONNECT_FAILED`); TLS and NLA servers
  are unaffected.
- **Environment:** the child gets only `DISPLAY`, `XAUTHORITY`, `PATH`,
  `HOME` and `XDG_RUNTIME_DIR` (the audio socket) — all paths, no secrets.
- **stderr** goes into a 200-line ring used only for the error view, never
  logged. Bytes that are not UTF-8 are replaced, not an end to the reading.

### Credentials

The password resolves through the credential chain as `rdp_password`
(doc 05) and goes to xfreerdp on **stdin**, never argv (world-readable in
`/proc/<pid>/cmdline`), the environment, or disk:

- The username travels on argv (`/u`, not a secret); with
  `/from-stdin:force`, stdin then carries exactly one line, the password.
  Without `/u`, `:force` reads the password *first*, then the username — a
  trap avoided by always passing `/u`.
- Lines are bare (`\r` or `\n` ends one), so a password is truncated at its
  first newline rather than sending a second line.
- The pipe stays open for the whole session: closing stdin early aborts
  the connect with `ERRCONNECT_CONNECT_CANCELLED`. Only the in-memory copy
  of the password is dropped (zeroized) after the write.
- `FREERDP_ASKPASS` is not used.

### Certificates

Wayterm manages RDP server trust itself, SSH-style (TOFU), in the
`rdp_trust` table (host, port, SHA-256 fingerprint, first seen;
doc 09 §Schema). In fingerprint mode xfreerdp writes nothing to its own
known-hosts store, so the table is the single source of truth.

| Stored | Seen | Outcome |
|---|---|---|
| none | fp | prompt (fingerprint shown); Accept records it and connects |
| fp | same fp | connect with the pinned token; xfreerdp enforces it |
| fp | other | warning dialog: Disconnect (default) or Update and Connect |
| any | none | error: no server certificate to check |

- **First contact** learns the fingerprint without trusting it: a probe
  run pins the all-zero fingerprint, which no certificate can match, so
  xfreerdp refuses at TLS — after printing what it saw on stderr, before
  any credential could leave — and exits. The probe gets an empty password
  regardless, and times out after 5 s.
- **A changed certificate** is caught when a pinned connect ends before it
  connected and stderr shows a different fingerprint. The warning shows
  both fingerprints and the MITM caution; only an explicit Update and
  Connect records the new one and retries.
- Both dialogs open with the focus on their text and none of it selected,
  as the host-key dialogs do (doc 04 §Host key verification).
- An unreadable trust store fails the connect: it is not treated as first
  contact, which would let the user re-pin a host whose pin merely failed
  to load.
- An attempt that is cancelled (Cancel, Retry, a closed tab) asks and starts
  nothing more: the password prompt, the probe, these dialogs and the
  session's xfreerdp are each skipped.
- Fingerprints are 64 lowercase hex characters, no colons.

### Connected state

xfreerdp has no machine-readable "connected" signal, so the tab reports
`Connected` once the child has lived 15 s without exiting and stderr holds
no `ERRCONNECT_` line; until then the connecting overlay covers the area.
When the child exits, the error view shows the exit code or signal and the
stderr tail.

### FreeRDP version

The binary is probed once per process, as `xfreerdp3` then `xfreerdp` on
`PATH` (`xfreerdp3` on Debian 13, Ubuntu 24.04+, Arch; `xfreerdp` on
Fedora, openSUSE and older releases).

- The argv speaks FreeRDP 3 only (`/sec:rdp:off`; 2.x spelled it
  `-sec-rdp`), so a 2.x binary — or an unreadable version — is refused
  with an error view naming the version and saying to install FreeRDP 3.
- `/from-stdin` was buggy around 3.5–3.17 (fixed in 3.20). Below 3.20 the
  connecting overlay carries a warning; the connect still proceeds.

### Wayland

Reparenting needs X11. When the area's surface is not an X11 surface (GDK
picked Wayland), the tab offers a choice instead of embedding: relaunch
Wayterm under `GDK_BACKEND=x11`, or open xfreerdp as a separate top-level
window. Wayterm never silently opens a second window.

A relaunch starts the program again with `--relaunched` and a socket as its
stdin, and the running instance quits only once the new one has said over it
that its display is open. The new one then waits for the old to be gone
before it goes on: the old saves the open tabs as it shuts down, and while
it holds the application name a second launch only raises its window and
exits. If the program cannot be started, stops early, or says nothing for
30 s, Wayterm keeps running and the tab says why.

## VNC

VNC renders natively: a `gtk::DrawingArea` paints the framebuffer through
cairo. The client is `vnc-rs` 0.6.0 (pure Rust, tokio-native,
MIT/Apache-2.0), so no FFI.

### Engine

`src/vnc/` is display-free:

- `VncSession::connect` dials, does the RFB handshake and auth, bounded at
  15 s (the crate has no handshake timeout of its own), then `spawn()`
  starts the engine task.
- The engine owns an `Arc<Mutex<VncPixels>>` framebuffer — a plain BGRA32
  `Vec<u32>`, since cairo surfaces are not `Send` — with every pixel forced
  opaque. It drains the input channel, maps the client's events into
  framebuffer writes and UI events (`Dirtied`, `Resolved`, `Bell`,
  `Clipboard`, `Ended`), and closes the client on cancel or error. An
  empty server clipboard is not passed on, so it cannot erase the local
  one.
- The GTK thread never waits to send input. The input channel holds 256
  events; while writes to the server stall and it is full, key and button
  changes are parked behind it and sent in order, so none is lost, and
  pointer motion is dropped.
- The default port is 5900.

### Drawing and input

- The draw handler snapshots `VncPixels` into a cached cairo `RGB24`
  surface, row by row (strides may exceed `width × 4`), and paints it.
  With `vnc_options.scaling` (the default) the picture fits the tab,
  aspect-preserving and centered, padding the source so edge pixels do not
  darken; without it, it is centered 1:1.
- Keys: GDK keyvals are X11 keysyms, so they are forwarded unchanged;
  modifiers are key events of their own. A release carries the keysym the
  press sent, even if the modifiers have changed since and the key now
  stands for another one. Pointer: motion, buttons and the vertical scroll
  wheel build pointer events, mapped back through the placement. A wheel
  notch is one press and release of its button. The small steps of
  touchpads and high-resolution wheels add up to notches, at 50 pixels of
  touchpad travel each.
- Keyboard focus: a connect the user started focuses the desktop, but only
  while its tab is current. One that finishes in the background leaves the
  keyboard where it is.
- When the desktop loses the keyboard, to another widget, tab or window,
  every key and mouse button held on it is released: a global shortcut or
  Alt+Tab does not leave its modifier stuck down on the remote.
- `vnc_options.view_only` suppresses all input.

### No encryption

Wayterm speaks plain RFB: the screen, the keys and the pointer cross the
network readable, and the password only answers a DES challenge that can be
attacked offline. The session dialog's VNC group says so, and the status
bar marks a VNC tab "Unencrypted" (doc 03 §Status bar) unless its host is
this machine, as with the local end of an SSH forward (doc 04).

### Credentials

The VNC password resolves through the credential chain as `vnc_password`
(doc 05) before the engine starts. It stays `Zeroizing` up to the crate
boundary; the crate copies it into a `String` it gives no way to zeroize.

Closing or retrying the tab cancels the attempt. From then on it raises no
password prompt, opens no connection and starts no engine, and a handshake
under way is dropped at once, closing its connection.

### vnc-rs 0.6.0 behavior

Verified from the crate's source (the full list is in `src/vnc/client.rs`;
re-verify before a version bump):

- Updates are **pull-only**: the crate requests one frame after the
  handshake and never again, so the engine sends an incremental refresh
  every 30 ms — without it the screen freezes after the first frame.
- `poll_event` never blocks (a `try_recv` on a 2-slot channel); the engine
  polls rather than holding the client's mutex while waiting. A frame is
  many events, so a drain that finds the channel empty yields a few times
  for the crate's decoder to refill it before the engine sleeps.
- Pseudo-encodings must be requested or their rects are fatal decode
  errors; `DesktopSizePseudo` and `CursorPseudo` are in the default set.
- A server hang-up is silent (the event channel closes); the engine
  reports "server closed". The crate refuses input as soon as its network
  side stops, which can be before the decoder has queued what went wrong,
  so an engine whose input or refresh is refused reads the events out and
  reports the queued error, or "server closed".
- Auth failure is reported inconsistently (RFB 3.8: `General`; 3.3/3.7:
  `WrongPassword`); both map to an auth failure.
- `SetCursor` carries cursor-shape pixels; the engine ignores them rather
  than painting the cursor into the desktop.

## Limitations

- **RDP:** X11/XWayland only; single monitor; no RDP gateway; the remote
  resolution does not follow the tab size; FreeRDP 3 required, with stdin
  credentials reliable from 3.20. "Connected" is a 15 s heuristic. The
  Wayland branch has only been code-reviewed, not run. No shortcut leaves
  a focused desktop: that takes a click on another Wayterm widget.
- **VNC:** plain VNC only (no VeNCrypt/TLS, §No encryption) — tunnel it
  over SSH with a forward of your own: a VNC session cannot name an SSH
  session to go through, and the "Unencrypted" mark also shows for a host
  reached over a VPN or by a name that only resolves to this machine.
  `vnc_options.quality` and `vnc_color_depth` are stored but not applied
  (the crate has no quality knob; the client always requests BGRA32).
  Clipboard is receive-only (server → Wayterm). Its text is read as UTF-8
  (by vnc-rs, which keeps no bytes to read again), although RFC 6143
  §7.6.4 says Latin-1: from a server that follows the protocol, characters
  outside ASCII arrive as U+FFFD. The remote cursor shape is not drawn.
  Bell only rings GTK's error bell. Non-ASCII passwords do not
  authenticate (the crate uses the first 8 UTF-8 bytes as the DES key).
  vnc-rs builds in size limits with no setting for them: a desktop over
  8192 pixels a side or 8,294,400 in all (3840×2160) cannot be shown, so
  the connect fails naming the desktop's size, and a session whose desktop
  grows past the limit ends naming the limit. A server clipboard over
  1 MiB ends the session too. Only vertical scrolling reaches a VNC
  server: horizontal scroll is not sent.
- Neither protocol has a save-to-keyring control (doc 05 §Limitations), a
  macro tap, or automatic reconnect. Their tabs are not registered as
  live (doc 03 §Lifecycle), so closing one never asks first and the
  `reconnect` / `disconnect` actions do nothing on them.
