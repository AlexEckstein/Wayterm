# Building and Packaging

How Wayterm is built, which Cargo features exist, and how the `.deb`,
AppImage, Arch package, RPM and Flatpak are made and released.

## Build

Needs Rust (stable), GTK 4, VTE for GTK 4 (≥ 0.72 at runtime), and
`glib-compile-resources` from the GLib dev tools. On Debian/Ubuntu:
`libgtk-4-dev libvte-2.91-gtk4-dev libsqlite3-dev` (the first pulls in
`libglib2.0-dev-bin`, which has the tool). On Arch: `gtk4 vte4`. On
Fedora: `gtk4-devel vte291-gtk4-devel`.
SQLite is bundled by `rusqlite`, so no system library is linked for it.

```sh
cargo run
cargo build --release
cargo build --release --no-default-features   # without the Ghostty backend
```

The first build on a machine also downloads and builds libghostty-vt,
which takes a minute or two and needs the network, `curl`, `tar` and
`sha256sum`, and `xz` if it has to download Zig; later builds, in any
checkout, link the cached copy (doc 02 §libghostty-vt pin). A
`--no-default-features` build skips all of that.

`build.rs`:

- compiles `assets/tree-icons/` (the session-tree, side-dock and SFTP
  sidebar icons, doc 09 §Icons) and `assets/icons/` (the app icon, and
  the mark the About page draws) into GResource bundles that `ui::icons`
  embeds in the binary;
- sets `WAYTERM_GIT_COMMIT` to the checkout's short commit hash for the
  About page (doc 13 §About); a build outside a git checkout, or without
  git, leaves it unset;
- with the `backend-ghostty` feature, builds the pinned libghostty-vt if
  this machine has not yet, compiles the shim and links the static
  library (doc 02 §libghostty-vt pin).

## Cargo features

| Feature | Default | What |
|---|---|---|
| `backend-ghostty` | on | the libghostty-vt terminal backend (doc 02 §GhosttyBackend), statically linked; `build.rs` fetches and builds the library (doc 02 §libghostty-vt pin); enables the `terminal_parse` benchmark |

It is the only feature, so `--no-default-features` is the minimal build:
VTE alone, nothing downloaded, and no native dependencies beyond GTK 4
and VTE. There the Ghostty check box in Settings is disabled (doc 02
§Backend selection) and the About page says the library is not included
(doc 13 §About).

## App icon

The app icon (`assets/icons/`: an SVG plus 64, 128 and 256 px PNGs) is
installed into the hicolor theme by every package. It is also embedded as
a GResource and set as the default window icon, so the title bar shows it
even when Wayterm is not installed; the tray sends the 64 px PNG as pixels
for the same reason (doc 03 §Tray).

The desktop entry (`packaging/desktop/com.alex-eckstein.wayterm.desktop`)
and AppStream metainfo (`packaging/metainfo/…appdata.xml`) use the app id
`com.alex-eckstein.wayterm`, which is also baked into the keyring schema
and data paths (doc 05 §Keyring).

## Packages

### .deb

`cargo deb` (metadata under `[package.metadata.deb]` in `Cargo.toml`,
output in `target/debian/`) installs the binary, the desktop entry, the
metainfo and the icons. It builds with the default features, so the
binary has the Ghostty backend; libghostty-vt is linked statically and
adds nothing to the package's `Depends`.

### AppImage

`packaging/appimage/build.sh` builds it from the `.deb`, on the Ubuntu
release the `.deb` was built on, and puts it in `target/appimage/out/`:

- pkg2appimage and `AppRun`, the image's entry point, are pinned by
  checksum in the script and checked before use.
- `apt-get` resolves and downloads the runtime libraries (GTK 4, VTE and
  their dependencies) from the running release's archive, with its
  `-updates` and `-security` suites. It checks the archive's signature
  against the Ubuntu keyring and every package against the signed index.
  It runs in a private state directory, needs no root, and leaves out the
  packages an AppImage takes from its host, which pkg2appimage lists.
- pkg2appimage gets those files and nothing else: its downloads go
  through a `wget` stand-in that hands it the checked `AppRun` and
  refuses any other URL. The list of libraries to leave out is the one
  inside the pinned tool.

An input that is missing or does not match fails the build.

The recipe, `packaging/appimage/wayterm.yml`, copies the desktop file and
the 256 px icon to the AppImage root. It also removes the bundled
`libGLESv2`: that library must match the host's `libGLdispatch`, which the
image leaves out like the rest of libglvnd, and a mismatched pair crashes
GTK at startup. The host's copy is used instead.

```sh
packaging/appimage/build.sh target/debian/wayterm_<ver>_amd64.deb
```

### Arch package

`packaging/arch/PKGBUILD` builds the commit checked out in the
repository it sits in: `prepare()` clones that commit into `$srcdir`, so
uncommitted changes are left out and the About page still gets the
commit hash. `pkgver()` reads `Cargo.toml`'s version, so a release
bumps no second number. It installs what the `.deb` installs plus the
license, links GTK 4 and VTE from the system (`depends`), and builds
with the default features, so libghostty-vt is linked statically.
`openssh`, `freerdp` and `bitwarden-cli` are optional dependencies, for
jump hosts and key generation, RDP tabs, and the Bitwarden source. It
sets `!lto`, because makepkg's `-flto` in `CFLAGS` compiles the C shim
to GCC bitcode that the link cannot read, leaving every `wt_ghostty_*`
symbol undefined; `!debug` keeps it to one package.

```sh
cd packaging/arch && makepkg -si
```

### RPM

`packaging/rpm/wayterm.spec`, built by `packaging/rpm/build.sh`: the
script clones the checked-out commit, tars it with its `.git` (so the
About page gets the commit hash) as the spec's source, and runs
`rpmbuild` with `Cargo.toml`'s version; the package lands in
`target/rpm/RPMS/`. Like the Arch package it installs what the `.deb`
installs plus the license, builds with the default features, and turns
LTO off (`_lto_cflags`) for the same reason. Library requirements come
from rpm's own scan of the binary; `openssh-clients` is recommended and
`freerdp` suggested. The spec keeps no `%changelog`. The build fetches crates, Zig and libghostty-vt
over the network, so it runs under plain `rpmbuild`, not `mock`.

```sh
sudo dnf builddep -D 'wayterm_version 0' packaging/rpm/wayterm.spec
packaging/rpm/build.sh
```

### Flatpak

`packaging/flatpak/com.alex-eckstein.wayterm.json`: GNOME runtime 51 with
the Rust SDK extension; VTE 0.84 built for GTK 4 and libghostty-vt as
modules, then Wayterm.

```sh
flatpak-builder --user --install build-dir packaging/flatpak/com.alex-eckstein.wayterm.json
```

The Flatpak's id is `com.alex_eckstein.wayterm`: Flatpak allows a hyphen
only in an id's last segment. The app inside keeps its own id (§App
icon). The manifest renames the desktop entry, metainfo and icon to match
the Flatpak's id, and lets the sandbox own the app's bus name.

The build has no network. Everything it uses is a source with a sha256,
which `flatpak-builder` downloads and checks first:

- The `libghostty-vt` module builds the pinned release with the pinned
  Zig, as `build.rs` does elsewhere, and Wayterm's build links it through
  `WAYTERM_GHOSTTY_VT_DIR`; the module's files are not in the finished
  app. The manifest repeats the version, URLs and checksums that
  `build.rs` pins, so a bump changes both (doc 02 §libghostty-vt pin).
- `cargo-sources.json` lists every crate in `Cargo.lock`. It is generated,
  and any change to `Cargo.lock` other than Wayterm's own version makes it
  stale: Cargo then stops the Flatpak build, naming a crate it cannot
  find. Commit a new one with the change:

  ```sh
  commit=9d86d336a39b9af38b86f114b6ce5820fe260f91
  curl -fL -o /tmp/flatpak-cargo-generator.py \
    https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/$commit/cargo/flatpak-cargo-generator.py
  echo "0a2db6be87d75910facef28ab46d4d6460802e8419ab850d0caa6a364d26b380  /tmp/flatpak-cargo-generator.py" | sha256sum -c &&
    pipx run /tmp/flatpak-cargo-generator.py Cargo.lock -o packaging/flatpak/cargo-sources.json
  ```

A GNOME runtime is supported for about a year, and Flathub then marks it
end-of-life: it gets no more security fixes. §Release has the check. A
move to a new runtime takes the newest stable VTE from
<https://download.gnome.org/sources/vte/> with it, checksum from the
`.sha256sum` file beside the tarball, and needs the Rust extension for the
freedesktop release the new SDK is based on.

Sandbox permissions: network, Wayland with X11 fallback (RDP embedding
needs X11, doc 08 §Wayland), DRI, PulseAudio, the Secret Service
(`org.freedesktop.secrets`), and the home directory (SSH keys and config,
file transfers). Inside the sandbox the keyring source uses the portal
(doc 05 §Keyring). The app's data is under
`~/.var/app/com.alex_eckstein.wayterm/`, the diagnostics log in its
`.local/state/wayterm/logs/` (doc 16).

## Release

`.github/workflows/release.yml` runs on a `v*` tag push: it builds the
`.deb` with `cargo-deb` on `ubuntu-latest` (Ubuntu 26.04, as CI uses),
where `build.rs` downloads the pinned Zig and builds libghostty-vt for a
baseline CPU (doc 02 §libghostty-vt pin),
builds the AppImage from it out of verified inputs (§AppImage),
builds the Arch package with `makepkg` in an Arch container and the RPM
with `rpmbuild` in a Fedora one (§Build images), and attaches all four,
with their `SHA256SUMS`, to the GitHub Release for that tag. No job
restores a cache, so nothing an earlier run left behind reaches a
package. A manual run (`workflow_dispatch`) builds the artifacts and
`SHA256SUMS` without attesting or releasing them. The `deb` job fails
before building unless the tag matches `Cargo.toml`'s `version`. The
Release's notes start with how to verify a download, followed by a list
generated from the merged PRs; they are then edited to lead with what the
release is, how to install it, and its limitations.

The workflow's token is read-only. Two jobs, which run no build, get more:
`provenance` can sign and store attestations, and `release` can write to
the repository.

### Verifying a download

`SHA256SUMS` catches a damaged or incomplete download. It comes from the
same page as the packages, so it does not show where they came from.
Build provenance does: `actions/attest-build-provenance` signs a statement
that this repository's workflow built each file, `SHA256SUMS` included,
from the tag's commit. Checking it needs the GitHub CLI, signed in:

```sh
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify <file> --repo AlexEckstein/Wayterm --source-ref refs/tags/v<version>
```

### Build images

`.github/containers/Dockerfile` pins the Arch and Fedora images by the
digest of their `latest` tag, and the workflow's `images` job reads them
from it. The file is never built: Dependabot does not update a workflow's
`container:` key, but it does update the digest in a `FROM` line, and
proposes one once `latest` has been out for three days.

A pin fixes the image, not what is installed in it: `pacman` and `dnf`
still fetch the distribution's current, signed packages. On an old Arch
image the keyring may not know the keys that sign them, so the `arch` job
creates a local signing key and upgrades `archlinux-keyring` before
anything else.

### Steps

A release goes out like this:

1. main is green on CI for the commit being released, and the Flatpak's
   runtime is supported. This prints an `End-of-life` line if it is not,
   and the manifest then moves to a newer one first (§Flatpak):

   ```sh
   flatpak remote-info flathub org.gnome.Platform//51 | grep -i end-of-life
   ```
2. The release commit sets `version` in `Cargo.toml` (SemVer: minor for
   features, patch for fixes) and adds a `<release>` entry to the
   metainfo with the day's date and a short description.
3. A `workflow_dispatch` run builds the artifacts without releasing, and
   they are smoke-tested before anything is published: the `.deb` is
   checked with `dpkg-deb`, installed into a clean Debian container,
   and its binary launched under Xvfb; the AppImage is extracted and its
   contents inspected, not run — it needs a newer glibc than the smoke
   host (§Limitations); the Arch package's file list and `.PKGINFO` are
   read, and its binary launched under Xvfb on an Arch host; the RPM's
   file list and requirements are read from the `rpm` job's log.
4. `cargo audit` on the release commit reports no vulnerability: an
   advisory can be newer than the last CI run.
5. The annotated tag `v<version>` is pushed; a published tag is never
   moved.
6. The workflow publishes the Release, the notes get their lead
   paragraph, and the assets are downloaded from the published release
   and verified (§Verifying a download). Rerunning the workflow writes the
   notes again, without the edits.

## Limitations

- The release workflow and CI do not build the Flatpak, so nothing
  reports a `cargo-sources.json` older than `Cargo.lock`, or a
  libghostty-vt pin that differs from `build.rs`'s. Its sandbox access to
  SSH keys, the keyring and files is not verified, nor is handing a file
  opened from the SFTP sidebar to another application (doc 07 §Opening
  files). A local shell tab runs the sandbox's shell, not the host's. The
  sandbox does not let the app reach the tray. It is not on Flathub.
- The AppImage, `.deb`, Arch package, RPM and Flatpak target x86_64 only.
- The packages carry no signature of their own, so `apt`, `pacman` and
  `dnf` cannot check them; only the attestation shows where they came
  from. Releases up to 0.3.1 have neither an attestation nor `SHA256SUMS`.
- The pins cover the two build images, not the packages installed in them
  or on the Ubuntu runner, nor the Rust toolchain, which is the current
  stable. No pull request check runs in the pinned images, so a new digest
  is tried by a `workflow_dispatch` run.
- The RPM is built on the newest Fedora. It requires library sonames
  and glibc 2.39 symbols, not Fedora package versions, but it has been
  installed on no system yet, and older Fedora releases, RHEL and
  openSUSE are untried. It is not in a repository (Fedora, COPR), which
  needs an offline build, so nothing updates it.
- The Arch package is built against Arch as it is on the day of the
  release and is not in the AUR: a later soname bump in GTK 4 or VTE
  needs a rebuild, and nothing tells the user one is due.
- The AppImage bundles GTK 4 and GLib from Ubuntu 26.04, which need
  glibc 2.42 (the highest version symbol its bundled libraries ask for;
  the image's name carries it), so it does not run on Ubuntu 24.04 or
  Debian 13. The `.deb` uses the system's libraries and needs only
  what its `Depends` names (libc6 2.39 at 0.1.0).
- `AppRun` and pkg2appimage are published only under `continuous` tags.
  When upstream replaces or removes either file, the AppImage job fails
  until its checksum, or its address, is reviewed and updated.
- The bundled libraries are the archive's versions on the day of the
  build, so two builds of one commit can differ, and a security fix in one
  of them reaches AppImage users only with the next release.
