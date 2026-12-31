# Import and Export

Sessions come in from other tools and go out as Wayterm's own JSON.
Secrets never travel in either direction.

Code: `src/transfer/` (one reader per source, `json.rs` for export,
`warnings.rs`, and `apply_import`), `src/ui/settings/backup.rs` (the Settings page).

## Backup / Restore page

Import and export live on the Settings window's **Backup / Restore** page
(doc 13). It lists one row per source, each with a file picker, in this
order:

1. OpenSSH config (`~/.ssh/config`)
2. Remmina (`.remmina`)
3. MobaXterm (`.ini` / `.mxtsessions`)
4. Asbru-CM (YAML)
5. Wayterm JSON

An import asks for confirmation, naming what it found and every warning
(§Warnings), then reports what it did in the page's status line —
imported, skipped, templates, and the first three warnings that are not
security warnings (the rest become "…") — and refreshes the session tree.
A file without a session to import is only reported as such, except a
Wayterm document with folders, which creates them. **Export** writes
the JSON document to a chosen file, readable by its owner only. The
document is written to a new file beside that one and renamed over it, so
a failed export leaves an earlier one as it was.

When the store is empty on first start, Wayterm opens this page once; the
`import_offered` settings row records that it was shown, whatever the user
did next, so it never nags.

## How an import works

- **Readers are pure.** Each source's parser takes text and returns
  folders, sessions and a report — no store access, no network, no exec,
  never a key file. Only `~/.ssh/config`'s `Include` chain is read from
  disk.
- **One writer.** `apply_import` writes a parse result to the store:
  folders parent-first, then sessions. Parsed sessions refer to their
  folder and jump host by position in the parse result; `apply_import`
  remaps both to the ids the store assigns, inserting jump targets first
  (one hop, through an SSH session only, doc 04 §Jump hosts). It writes in
  one transaction: if a write fails, nothing of the import is kept.
- **Nothing is dropped silently.** Secret fields in a source are skipped
  with a warning; unmappable entries (unsupported protocols, missing
  hosts) are warnings and count as skipped.
- **No secrets.** `SessionConfig` holds none, so no import can write one
  and no export can contain one.
- **A key path brings the key method.** When the ssh config or Remmina
  reader finds a key path but no auth method, the session gets `key`:
  left unset, the method would mean password (doc 04 §Authentication)
  and the key would go unused. A method the source names is kept; one
  Wayterm cannot map is a warning and leaves the method unset.
- **Files:** only regular files are read (a symlink to one is fine); a
  FIFO is opened non-blocking and refused, never waited on. They are read as
  UTF-8, but for a MobaXterm export (§MobaXterm).
- **Folder depth.** Imported folders nest at most 61 levels deep. A file
  whose folders nest deeper — a MobaXterm `SubRep`, a Remmina group, an
  Asbru group chain (its parent walk stops at the limit too) or Wayterm
  JSON — is a parse error naming the limit, before the folder paths are
  built. The bound keeps exported JSON inside serde_json's nesting cap (it
  refuses the 128th nested object or array, and 61 folder levels with a
  session's forward rules or host keys reach at most 127), so every tree
  an import accepts survives an export and a new import.

### Warnings

An import file is someone else's word about how to connect, so what it
could abuse is shown before anything is written. A warning is either a
security warning or another one (something skipped, ignored or changed).
Security warnings come first, worst first, and are the same for every
source, though only the JSON reader sets more than a key path:

| Set in the file | The warning shows |
|---|---|
| `local_shell` | the program |
| `host_key_policy` `off` (doc 04 §Policy) | the sessions |
| `host_keys` | the sessions, how many keys each trusts, for which host |
| `forward_rules` | per session, each rule's bind address, port and target, and whether it is off or of a kind that never starts; rules bound beyond loopback get their own line, first |
| `key_path` | the path |
| a name one of your sessions already has | the name and the imported host: a secret found by name alone (Bitwarden, or a keyring item with no session id, doc 05) would answer for that host too |

- **Nothing is cut off.** The confirmation lists every warning in a
  scrolling list of fixed height, so neither padding nor a large import
  hides one or pushes the buttons off the screen. Sessions with the same
  program or key path share a line.
- **Imported text is quoted as data.** It is never read as markup;
  control, bidi and other invisible characters are spelled out
  (`\u{202e}`); a value over 80 characters keeps its start and end around
  a "…".
- **The name check reads names only.** A stored folder or session that
  cannot be read (doc 09) does not stop an import, and such a session is
  still compared by its name, unless the name itself is not text.

### ssh config

`~/.ssh/config` goes through Wayterm's own read-only block scanner, not
`russh-config`, which cannot enumerate `Host` blocks or follow `Include`:

- each exact alias on a `Host` line is one session; wildcard patterns
  become template sessions; negated patterns never do;
- an alias takes its options from every `Host` block that matches it,
  wildcard patterns and negations included, as `ssh` does; a template
  takes them only from the `Host` lines that name its pattern;
- `Match` blocks and options outside any `Host` are skipped and counted
  in the report;
- like OpenSSH, the first value obtained for an alias wins, except for
  `IdentityFile`: `ssh` tries every one that applies and a session keeps
  one, so it is the first from a block whose `Host` line names the alias
  itself, and the first of all only where no such block has one;
- without `HostName` an alias is its own host, and without `User` it gets
  the local user name, both as `ssh` would take them; a template gets
  neither;
- `Include` is followed where it appears: relative paths resolve against
  the chosen file's directory (else `~/.ssh`), `~/` is expanded, a file
  name may be a glob(7) pattern (`*`, `?` and `[…]`, a set taking ranges
  and `!`, with `^` standing for itself as for `ssh`) that matches files (a
  dot file only if the pattern starts with a dot) while a directory name may
  not, at most 5 levels deep and cycle-safe; non-regular files are skipped
  with a warning; an included file's `Host` lines count only where the
  block holding the `Include` applies, and an alias `ssh` would never apply
  its own block to is a warning;
- mapped: `HostName` (`%h` and `%%` expanded; a value with any other
  token is a warning and kept as written), `Port`, `User` (one with a `%`
  token or a `${…}` variable is a warning and kept as written),
  `IdentityFile` (the key path, and with it the key method unless the path
  holds such a token or variable, §Limitations; `none` ignored),
  `IdentitiesOnly` (`yes` or `true`: the key method), `ServerAliveInterval`
  (the stored keepalive interval, written as a time such as `90` or `1m30s`;
  `none` sets nothing), `Compression yes` (doc 04 §Compression) and
  `ProxyJump` (the jump host, resolved to another imported alias; ignored
  after a `ProxyCommand`, which is not imported, as `ssh` ignores it). A
  `Port`, `IdentitiesOnly`, `ServerAliveInterval` or `Compression` value
  that cannot be read, port 0 among them, is a warning. Key files are never
  read;
- `#` starts a comment at the start of a word, not inside one. A backslash
  before a quote, another backslash or, outside quotes, a space stands for
  that character; before anything else it stays. A line ending in an odd
  number of `\` is joined with the next, which `ssh` itself does not do,
  unless it ends in a comment.

### Remmina

One `.remmina` file is one session. It is a GLib key file, so in a value
`\s`, `\n`, `\t`, `\r` and `\\` are read as the characters they stand for;
any other backslash is kept. `group=` (`/`-nested) is the folder;
`server=` splits as `[user@]host[:port]`, and a profile without a server or
a host is skipped with a warning. Password and passphrase lines are
never copied: each is a "secret skipped" warning. An RDP profile's
`resolution_width` and `resolution_height` are taken when above 0, and its
`colordepth` when it is 16, 24 or 32 (doc 08). Remmina's other kinds of
32-bit color (`0`, `63` to `66`) are taken as 32, and `99`, its Automatic
and the default of a new install, sets no depth; any other, 15 and 8 among
them, is ignored with a warning.

### MobaXterm

A `.ini` / `.mxtsessions` export. It comes from Windows, so a file that is
not UTF-8 is read as Windows-1252. Every `[Bookmarks…]` section is one
folder, its `SubRep=` path (`\`-separated) the nesting; each other line is
a bookmark, `name=#type#field%field%…#…`. A name may start with `#` or `;`:
in these sections a line with `=#` is a bookmark, not a comment. It may also
hold `=`: the name ends at the first `=#`. Fields 1–3 of an SSH, RDP or VNC
bookmark are host, port and user; nothing else is mapped. `[Passwords]` and
`[Credentials]` are never read.

### Asbru-CM

A YAML export. Entries live under `environments` (or at the top level),
keyed by uuid; `_is_group` marks a folder and `parent` names its parent's
uuid (`__PAC__ROOT__` is the root). Any field naming a password or
passphrase is never copied, apart from `passphrase user`, which holds a
user name: a `publickey` entry takes it as the login, and `user` when it is
empty.

A file is a parse error if its lists and mappings nest more than 1024 levels
deep, or if it holds more than 3,000,000 values (lists, mappings and keys
among them) or 64 MiB of text in values and tags. An alias counts with what
it names, levels, values and text alike, and what an anchor names counts
once more, for the copy the YAML reader keeps of it. The reader calls
itself for every level and copies what an alias names, so all this is
counted off its parser's events, which come one at a time, before the
reader starts.

## JSON export

```json
{"version": 1,
 "folders": [{"name": "prod", "icon": "wayterm-server-rack-symbolic",
              "children": [ … ], "sessions": [ … ]}],
 "sessions": [ … ]}
```

- Folders nest, each holding its `children` and `sessions`; a top-level
  `sessions` array appears only when sessions live outside any folder.
- Sessions are full `SessionConfig` rows without ids; a jump host is named
  by `jump_session`, not numbered. Sessions may share a name, so when more
  than one has it, `jump_session_nth` says which is meant, counting from 0
  in the order an import reads the document: the top-level `sessions`, then
  each folder's `sessions` before its `children`. An import takes a jump
  host only if that leaves one SSH session: the one `jump_session_nth`
  picks, or without it the only SSH session of the name. Any other jump is
  dropped with a warning.
- The host keys a session trusts (`host_keys`, doc 09 §Wire formats;
  doc 04 §Host key verification) travel with it, exactly as stored: they
  are public keys, not secrets. A session without any has no `host_keys`
  field, and an import stores them as the document lists them.
- Icons travel as names, folders and sessions alike; custom SVG files do
  not, so on a machine without the same SVG the item draws its default
  icon (doc 09 §Icons).
- Import accepts `version` ≤ 1 and refuses newer documents, and folders
  deeper than 61 levels (§How an import works). An export → import
  roundtrip is tested.

The JSON import is also how fields the session dialog does not edit
(`ssh_options`, `host_key_policy`, `host_keys`, `font_family`, …, doc 09
§Limitations) get set; the ones a document could abuse are warned about
(§Warnings).

## Limitations

- Importing twice creates duplicates: an import always adds, never
  merges.
- MobaXterm and Remmina field semantics are checked against hand-written
  fixtures only, not real exports.
- `%` tokens and `${…}` variables in `IdentityFile` and `User` are not
  expanded; the value is stored as written. Such a path cannot be loaded,
  so it brings no key method (`IdentitiesOnly yes` still sets one, and that
  session cannot authenticate), and such a user name cannot sign in.
- Options before the first `Host` and in `Match` blocks are not applied,
  so where `ssh` would take a value from one of them, a later one is
  imported instead.
- `ssh` tries every `IdentityFile` that applies to a host; an import keeps
  one (§ssh config), so a server that takes only another of them refuses
  the session.
- A document's `host_keys` are trusted as imported: whoever wrote it
  vouches for those keys, as for the host names. The warning counts them
  but does not show their fingerprints.
- `jump_session_nth` counts places, so adding, removing or moving a session
  of that name in a document by hand can change which one it means.
- An imported name is compared with the sessions in Wayterm, not with the
  items in Bitwarden or the keyring, so one that matches only an item there
  is not warned about.
- `host_key_policy` `accept-new`, a jump host and a local shell's working
  directory bring no warning.
- Macros (doc 12) and hotkey layouts (doc 11 §Persistence, exported
  separately) are not part of the session export.
- An export needs a directory it can create files in, even to replace a
  file that is itself writable.
