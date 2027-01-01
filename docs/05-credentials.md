# Credentials

Secrets never touch SQLite, logs, argv or the environment of a child that
does not need them. A session row only records which auth method to use;
at connect time a credential chain finds the secret. Import and export
never include secrets.

Code: `src/transport/credentials.rs` (the source trait, the prompt source,
the chain), `src/transport/credentials/keyring.rs` (the keyring),
`src/transport/credentials/bitwarden.rs` (Bitwarden),
`src/transport/credentials/chain.rs` (chain order, prompt wording),
`src/transport/credentials/saved.rs` (list, change and forget entries),
`src/ui/tabs/credentials.rs` (the chain per tab), `src/ui/settings/credentials.rs`
(the Settings page) and `credentials/saved.rs` under it (the table),
`src/store/credential_settings.rs` (the Bitwarden rows),
`src/ui/dialogs/session/secret.rs` (save and forget on OK),
`src/ui/dialogs/key_setup/passphrase.rs` (the key setup's passphrases),
`src/transport/credentials/forget.rs` (delete with the session).

## Credential chain

`CredentialManager` walks its sources in priority order, first hit wins:

1. **Keyring** — the OS keyring (§Keyring).
2. **Bitwarden** — only when enabled (§Bitwarden).
3. **Prompt** — the challenge dialog with one masked field ("Password: ",
   or "Passphrase: " for a key passphrase), headed as Wayterm's own
   question rather than a server's (doc 04 §Challenges); always last.
   Cancelling it aborts the connect cleanly.

An SSH password session tries keys that need no typing between the saved
sources and the prompt (doc 04 §Password sessions), so
`CredentialManager` walks the chain in two halves: `lookup_saved`, which
remembers the source that answered, and `ask`. A key passphrase uses them
too: the first hit is not the last word when a saved passphrase does not
open the key file (it was changed with `ssh-keygen -p`, say), and the
prompt then asks, once.

The chain is built per connect from the Settings rows, so a toggle applies
to the next connect. Nothing is cached across connects: a secret stays in
memory only for the dial that asked for it (a TTL cache was rejected for
that reason). An SSH password, passphrase or typed answer is wiped from
Wayterm's own memory as soon as it is no longer needed; what libraries keep
is under §Limitations. A jump host's chain is its own session's. When the
keyring cannot be reached, the prompt's instructions line reads "Keyring
unavailable — prompting for credentials.", and when it stays locked
(§Keyring), "Keyring locked — prompting for credentials.", so a prompt that
used to be answered silently is explained.

Every protocol uses the same chain, with a secret type per need:

| Secret type | Asked for by |
|---|---|
| `password` | SSH password sessions (doc 04 §Password sessions) |
| `key_passphrase` | an encrypted SSH key |
| `vnc_password` | VNC (doc 08 §VNC) |
| `rdp_password` | RDP (doc 08 §RDP) |

A corrected password goes back to the source that supplied the old one
(`replace`, §Saving and deleting). Storing walks the same list and uses
the first source that can; a source that cannot store answers
`Unavailable` and the walk moves on. Only the keyring stores.

## Credential sources

### Keyring

Any Secret Service (`org.freedesktop.secrets`) provider through `oo7`:
GNOME Keyring, KWallet's Secret Service bridge, or KeePassXC with its
Secret Service integration enabled — which makes a KeePassXC database a
drop-in store with no KeePass-specific code. Sandboxed (Flatpak), `oo7`
uses the portal-backed file keyring instead.

Items use the libsecret schema `com.alex-eckstein.wayterm.Session` with
the attributes `application` (`com.alex-eckstein.wayterm`), `session_id`,
`session_name` and `secret_type`, labelled "Wayterm — `name` (`type`)".
The application id is baked into the schema and the XDG paths: changing it
orphans stored credentials.

Lookups match attributes exactly (never a substring): by session id
first, then by session name, so items made by other tools for that
session are found. The name search never returns an item stored under
another session's id: sessions may share a name — an import adds a second
"prod" without asking — and a stored item carries its session's name, so
without that rule the namesake would be handed the first session's secret,
and send it to whatever host it points at. Deleting, and asking whether a
secret is saved, follow the same rules; the latter reads attributes only,
never the secret. Storing replaces the session's entry of that type, also
one stored before the session was renamed. An unreachable keyring is a
miss, and the next source answers.

A locked keyring may answer a search with nothing rather than an error, so a
connect asks whether it is locked before it searches, and if it is, unlocks
it: the keyring shows its own prompt. A connect asks once, for its jump host
and itself together. A refused or dismissed unlock is a miss. Of the
lookups, only a connect's unlock: the session dialog's saved marks and the
key setup's passphrase lookups do not ask. Deleting a session unlocks it
too (§Saving and deleting).

### Bitwarden

The `bw` CLI, read-only and off by default:

- A session looks up the item named `wayterm/<session name>` with
  `bw list items --search wayterm/<name> --nointeraction`. Every `bw`
  search matches substrings, `bw get` included, so the results also hold
  items like `wayterm/<name>-db`: Wayterm takes the password only when
  exactly one item's name equals `wayterm/<name>`, letter case included.
- That item's login password is the secret, unchanged, and it answers
  whichever secret type the session's method asks for (a session has one
  method, so one secret).
- The output holds whole vault items. It stays in memory that is wiped
  after the lookup, only names and that one password are decoded, and
  neither the output nor a parser's message about it is logged.
- The vault session key is read from `BW_SESSION` in Wayterm's
  environment when the source is built and handed to the child through its
  environment only — never argv, which any local user can read in
  `/proc/<pid>/cmdline`. Wayterm never writes `BW_SESSION` itself.
- Each lookup runs one `bw` with a 10 s timeout (then it is killed);
  nothing is cached between connects. A missing binary, non-zero exit (a
  locked vault), timeout, unreadable output or output over 16 MiB is a
  logged miss that falls through to the prompt; so is no item of that
  name, more than one, or one without a password.
- Storing answers `Unavailable`.

## Settings

The Settings window's Credentials page (doc 13) writes two unseeded rows:

- `bitwarden.enabled` — **off** unless explicitly `1`/`true`/`yes`/`on`.
  Unlike the other boolean rows, running an external CLI on every connect
  is opt-in.
- `bitwarden.bin` — the CLI path; blank or missing means `bw`.

The page also shows whether the keyring and the CLI answer. The CLI probe
runs `bw status --nointeraction` without `BW_SESSION` and keeps only the
`status` field (`unauthenticated`, `locked`, `unlocked`).

## Saved credentials

Under the keyring's status, the Credentials page lists every keyring item
of Wayterm's schema and application id (§Keyring) — what a lookup can
answer from, and nothing else in the keyring. A row shows the session's
current name, the secret's type, and **Change** and **Forget**:

- **Secrets are never shown.** The list is built from the items'
  attributes, and Change writes the new secret without reading the old
  one. There is no reveal or copy; the desktop's keyring manager is the
  place for that.
- **Change** asks for the new secret twice in masked fields without a peek
  icon, and saves once both match.
- **Forget** asks first, then deletes the item.
- **One exact item.** Both reach only the item whose attributes all equal
  the listed one's, so another session's entry, or one that shares the
  name, stays as it is. An item changed or deleted elsewhere in the
  meantime is reported and not created again.
- **Who uses it.** An item with no session id reads "Used by every session
  with this name". One whose session does not exist reads "No matching
  session in Wayterm": its session was deleted while the keyring could not
  be reached or stayed locked, or Wayterm was quit before a locked one
  removed it, or it belongs to another machine that shares the keyring.
- **Listed when in view.** The keyring is read each time the page comes
  into view and after each change, on tokio's blocking pool. Listing never
  asks to unlock it.

**The keyring's password is the only gate.** Both actions unlock the
keyring first, so a locked one asks for its own password, in its own
prompt, and refusing changes nothing. Wayterm does not ask for the sudo or
login password: it would hold a secret worth more than those it protects,
and guard nothing, since any program in the session can reach an unlocked
keyring without going through Wayterm. A Flatpak has no sudo to ask.

## Saving and deleting

- **Save on OK.** For an SSH session the session dialog takes the secret
  its auth method uses — a password (`password`) or a key passphrase
  (`key_passphrase`) — and offers **Save password to keyring** or **Save
  passphrase to keyring** (disabled until one is typed). On OK the session
  is saved first, then the secret goes to the keyring under the saved
  session's id. A refused store is shown inline ("Could not store
  password: …") and the session stays saved. When the secret was stored
  but an entry from before a rename could not be cleared, the line says
  that instead ("Saved the password, but …"). A passphrase is not checked
  against the key file. No other secret type has a save control.
- **Off the UI thread.** The keyring may wait for the user to unlock it, so
  OK in the session dialog and deleting a session call it on tokio's
  blocking pool. The dialog stays open, its buttons disabled, until the
  secret is stored or removed. A delete waits for nothing: the session is
  gone at once and its entries are removed after it, so an entry stays
  behind when Wayterm is quit before a locked keyring answers.
- **Saved secrets show.** Editing a session whose secret the keyring
  already holds, the field reads "saved in the keyring; type to replace".
  The dialog asks on tokio's blocking pool while it is open; until the
  answer, or when the keyring cannot be reached, the field reads as if
  nothing were saved.
- **Forget on OK.** Beside a saved secret, **Forget** marks it for removal
  (**Keep** takes that back). OK deletes the entry after saving the
  session, Cancel leaves it, and typing and saving a new secret replaces it
  instead. A refused removal is shown inline like a refused store.
- **Replace a stale password.** When the keyring supplied an SSH password,
  the server rejected it, and the user typed one that signed in, the entry
  is updated. Its item is overwritten in place, so a session renamed since
  keeps a single entry. An item that was found by session name belongs to
  another tool and stays as it is: the new password is stored under the
  session's id, which wins the next lookup. Only the password the connect
  read is replaced: an entry changed or deleted in the meantime stays as it
  is. A password is never saved this way when none was saved before, when
  Bitwarden supplied it, or when authentication fails. A keyring failure
  is logged and never fails the connect.
- **One change at a time.** Storing, replacing and removing hold one
  process-wide lock across their keyring calls, the Settings table's
  included, so a save in the dialog and a correction from a running connect
  cannot undo each other.
- **Delete with the session.** Deleting a session deletes its keyring
  entries for every secret type. A locked keyring is unlocked first, asking
  once; if that is refused, the entries stay in it, a warning says so, and
  Settings lists them (§Saved credentials). A keyring failure is logged and
  never blocks the delete.
- **Clone.** A cloned session gets a new id, so the original's keyring
  entries stay with the original.

## Key passphrases

A key made by the key setup (doc 04 §Key setup) is encrypted with one of:

- **A generated passphrase**, the default: 160 random bits, saved in the
  keyring as the session's `key_passphrase` and shown nowhere. It protects
  a copied file or backup, and costs no typing. The desktop's keyring
  manager can show it.
- **A typed passphrase**, entered twice, saved to the keyring unless the
  box is cleared. It is the default when the keyring cannot be reached,
  which rules out a generated one.
- **None**, after a warning that anyone who copies the file can sign in with
  it. This is the one secret Wayterm writes to a plain file, only when the
  user picks it.

The passphrase is saved before the key file is written, and then looked up
the way a connect will, the prompt and the unlock aside. The setup goes on
only when that finds the same passphrase, or nothing if it was not to be
saved: no key reaches a server that the session could not unlock, whether
for a failed save or because another source answers first. When the setup
ends before the key file is written, the session's own entry is put back as
it was (`KeyringSource::undo_store`); another tool's item is never touched.
If that fails and the earlier passphrase is lost, the reason the dialog
gives says so; when the window was closed meanwhile, only the log does.

A key that another session already uses comes with a passphrase saved under
that session's id. The setup copies it to this session's entry without
showing it, and asks when there is none; a passphrase that does not open the
key is refused.

## Session identity

Each chain is built for a saved session's row id, and lookups key on it.
A manager with no saved session uses the placeholder id `_live_connect`,
which the keyring never stores or serves, so id-less connects cannot share
one entry. The Bitwarden source keys on the session name instead.

## Limitations

- An SSH secret can outlive its sign-in in memory that Wayterm cannot wipe.
  russh wipes the password it is given, but not keyboard-interactive answers,
  a PuTTY key's passphrase, or the packets it assembles before encrypting
  them. GTK holds what is typed in a dialog until that closes, and can leave
  copies behind; the fields that save or change a secret (§Saving and
  deleting, §Saved credentials) are also read through a copy that is not
  wiped. A core dump, swap, or a process that may read Wayterm's memory can
  reveal such a remnant.
- Wayterm does not mark itself undumpable (`PR_SET_DUMPABLE`), which would
  keep these remnants out of core dumps and away from the user's other
  processes. xdg-desktop-portal identifies an unsandboxed caller through
  `/proc/<pid>/root`, which that hides, and then refuses the call: no
  light/dark preference, and no other portal either. It would also leave no
  core dump of a crash.
- Only SSH passwords and key passphrases can be saved from the UI. VNC and
  RDP prompt on every connect unless the keyring already holds the secret
  (stored by another tool under the session's id or name) or Bitwarden
  answers. The Settings table changes and forgets such an item, but cannot
  add one.
- While the keyring is unlocked, anyone at the desktop can change or forget
  an entry in Settings, though not read it.
- A locked keyring does not say what it holds, so a connect that needs a
  secret asks to unlock it even when nothing is stored for the session.
  Every attempt is a connect of its own and asks again, a reconnect
  included. So does deleting a session, whatever its type.
- Where no unlock is asked for (§Keyring), a keyring that hides its items
  while locked reads as holding nothing.
- Bitwarden is read-only and matches one exact item name, so sessions
  that share a name resolve the same item, whatever host each points at.
  Two items with that name are a miss, not a choice.
- A keyring lost or reset takes generated passphrases with it. The key is
  then useless; the session signs in again once its method is set back to
  password and a new key is set up.
- Bitwarden answers a key passphrase with the item's login password (§Bitwarden),
  so with it enabled the key setup refuses a typed passphrase that is not
  saved to the keyring when such an item exists.
- A secret typed at the prompt is not offered for saving; it only replaces
  a saved SSH password the server rejected. So a saved key passphrase that
  no longer opens its key is asked for on every connect, until it is
  changed in the session dialog or in Settings.
- Deleting a session whose corrected password was stored beside another
  tool's item removes Wayterm's entry and leaves that item. **Forget**
  does too; the item then shows as saved the next time the dialog opens,
  and a second Forget removes it.
- A saved password belongs to the session, not to its host: it stays when
  the host or user is edited, and the next password sign-in, the key
  setup's (doc 04 §Installing) included, sends it to the new one.
- An item that carries only a session name serves every session of that
  name, so Forget in one of them removes it for all.
