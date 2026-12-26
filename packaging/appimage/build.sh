#!/usr/bin/env bash
# Build the AppImage from a finished .deb (doc 14 §AppImage). Runs on the
# Ubuntu release the .deb was built on. Output: target/appimage/out/.
#
#   packaging/appimage/build.sh target/debian/wayterm_<ver>_amd64.deb
set -euo pipefail

# Both projects publish under a `continuous` tag whose assets can be
# replaced, so the checksums are what pins these.
PKG2APPIMAGE_URL=https://github.com/AppImageCommunity/pkg2appimage/releases/download/continuous/pkg2appimage-1eceb30-x86_64.AppImage
PKG2APPIMAGE_SHA256=6f74ec26ba14d2d8f1857d150704f9d585dae30b1ca30ce46f375c157b71d07d
APPRUN_URL=https://github.com/AppImage/AppImageKit/releases/download/continuous/AppRun-x86_64
APPRUN_SHA256=f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f

[ $# -eq 1 ] || { echo "usage: $0 <wayterm .deb>" >&2; exit 2; }
deb=$(readlink -e "$1")
recipe=$(readlink -e "$(dirname "$0")/wayterm.yml")
top=$(readlink -e "$(dirname "$0")/../..")/target/appimage

rm -rf "$top"
mkdir -p "$top"/{static,shim,debs,apt/state/lists/partial,apt/cache/archives/partial}
: > "$top/apt/status"

fetch() { # url sha256 destination
  curl -fsSL --retry 3 -o "$3.unverified" "$1"
  echo "$2  $3.unverified" | sha256sum -c -
  mv "$3.unverified" "$3"
}

fetch "$PKG2APPIMAGE_URL" "$PKG2APPIMAGE_SHA256" "$top/pkg2appimage"
fetch "$APPRUN_URL" "$APPRUN_SHA256" "$top/static/AppRun-x86_64"
chmod +x "$top/pkg2appimage"
(cd "$top" && ./pkg2appimage --appimage-extract >/dev/null)
tool="$top/squashfs-root"
cp "$tool/usr/share/pkg2appimage/excludelist" "$top/static/"

codename=$(. /etc/os-release && echo "$VERSION_CODENAME")
for suite in "$codename" "$codename-updates" "$codename-security"; do
  echo "deb [signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] http://archive.ubuntu.com/ubuntu $suite main universe"
done > "$top/apt/sources.list"

# A private state directory, so this needs no root and ignores the machine's
# other repositories. The machine's apt.conf still applies, hence the
# explicit refusals.
apt=(
  -o Dir::Etc::sourcelist="$top/apt/sources.list"
  -o Dir::Etc::sourceparts=-
  -o Dir::State="$top/apt/state"
  -o Dir::State::status="$top/apt/status"
  -o Dir::Cache="$top/apt/cache"
  -o Acquire::Languages=none
  -o Acquire::AllowInsecureRepositories=false
  -o Acquire::AllowWeakRepositories=false
  -o Acquire::AllowDowngradeToInsecureRepositories=false
  -o APT::Get::AllowUnauthenticated=false
  -o APT::Update::Error-Mode=any)
apt-get "${apt[@]}" update

# Resolve the runtime libraries as if on a system that has only what an
# AppImage takes from its host: the packages in pkg2appimage's list, at the
# versions the archive has, and a D-Bus session bus.
apt-cache "${apt[@]}" dumpavail > "$top/apt/available"
awk '
  NR == FNR { sub(/#.*/, ""); if (NF) host[$1]; next }
  /^Package: / { keep = ($2 in host); if (keep) print $0 "\nStatus: hold ok installed" }
  keep && /^(Version|Architecture|Multi-Arch|Provides): /
  keep && /^$/
' "$tool/usr/share/pkg2appimage/excludedeblist" "$top/apt/available" > "$top/apt/status"
printf 'Package: %s\nStatus: install ok installed\nArchitecture: all\nVersion: 1\n\n' \
  default-dbus-session-bus >> "$top/apt/status"

apt-get "${apt[@]}" install -y --download-only --no-install-recommends "$deb"
cp "$deb" "$top"/apt/cache/archives/*.deb "$top/debs/"

# pkg2appimage downloads with wget alone: hand it the verified AppRun and
# refuse anything else.
cat > "$top/shim/wget" <<'SHIM'
#!/bin/sh
if [ "$#" = 4 ] && [ "$4" = AppRun ] && [ "${2##*/}" = AppRun-x86_64 ]; then
  exec cp "$STATIC_FILES/AppRun-x86_64" AppRun
fi
echo "refusing an unverified download: wget $*" >&2
exit 1
SHIM
# pkg2appimage exports LD_LIBRARY_PATH for its own older libraries, and the
# host's glib-compile-schemas cannot load against them.
cat > "$top/shim/glib-compile-schemas" <<'SHIM'
#!/bin/sh
exec env -u LD_LIBRARY_PATH /usr/bin/glib-compile-schemas "$@"
SHIM
chmod +x "$top"/shim/*

cd "$top"
PATH="$top/shim:$PATH" STATIC_FILES="$top/static" WAYTERM_DEBS="$top/debs" \
  "$tool/AppRun" "$recipe"
