#!/bin/sh
# The `[[build]]` command from herdr-plugin.toml. SPEC §15.
#
# `herdr plugin install OWNER/REPO` clones this repo and then runs this script,
# on a machine that may well have no Rust toolchain — so the job is to *acquire*
# a binary, not only to compile one. Download the release asset that matches this
# checkout's version, verify it, and fall back to building from source. Never
# half-install: if neither path works, say what was tried and exit non-zero.
set -eu

# 1. The plugin root, from this script's own location rather than from
#    $HERDR_PLUGIN_ROOT. Build commands may not receive the runtime environment,
#    and this is the one context where that variable cannot be relied on.
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/.." && pwd)
cd "$root"

REPO="${PADDOCK_RELEASE_REPO:-agutier6/herdr-paddock}"
out="$root/bin/paddock"

log() { printf 'paddock build: %s\n' "$*" >&2; }
die() { log "$*"; exit 1; }

# Install a binary at $out without ever writing over the existing file in place.
# macOS caches an executable's code signature against its vnode: overwrite one
# and the kernel SIGKILLs every later run of it, so upgrading a plugin would
# leave every command dying with signal 9 and no message at all. Copying to a
# sibling and renaming gives the new binary its own inode. The sibling also has
# to be in `bin/` rather than in $TMPDIR, since `mv` across filesystems degrades
# into exactly the in-place copy this avoids.
install_binary() {
  staged="$root/bin/.paddock.new.$$"
  cp "$1" "$staged" || return 1
  chmod +x "$staged" || return 1
  mv -f "$staged" "$out" || { rm -f "$staged"; return 1; }
}

# 2. The version comes from the manifest, so a checkout always pulls its own
#    matching release tag rather than whatever is newest.
version=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' \
  "$root/herdr-plugin.toml" | head -n 1)
[ -n "$version" ] || die "could not read version from herdr-plugin.toml"

# 3. The host target triple.
os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Darwin) case "$arch" in
            arm64|aarch64) target=aarch64-apple-darwin ;;
            x86_64)        target=x86_64-apple-darwin ;;
            *) target= ;;
          esac ;;
  Linux)  case "$arch" in
            # musl on purpose: static linking sidesteps glibc-version mismatches
            # across whatever distribution a remote server happens to run.
            aarch64|arm64) target=aarch64-unknown-linux-musl ;;
            x86_64)        target=x86_64-unknown-linux-musl ;;
            *) target= ;;
          esac ;;
  *) target= ;;
esac

asset="paddock-$version-$target.tar.gz"
url="https://github.com/$REPO/releases/download/v$version/$asset"

mkdir -p "$root/bin"

fetch() {
  # --retry-all-errors covers the case that cost herdr-reviewr a bug report:
  # GitHub's release-asset CDN is eventually consistent and 404s for minutes
  # after a release publishes, so an install right after a release fails
  # spuriously without retrying *on 404 as well as on 5xx*.
  curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors -o "$2" "$1"
}

download() {
  [ -n "$target" ] || { log "no prebuilt target for $os/$arch"; return 1; }
  command -v curl >/dev/null 2>&1 || { log "curl is not installed"; return 1; }

  tmp=$(mktemp -d) || return 1
  trap 'rm -rf "$tmp"' EXIT

  log "downloading $url"
  fetch "$url" "$tmp/$asset" || { log "download failed"; return 1; }
  fetch "$url.sha256" "$tmp/$asset.sha256" || { log "checksum download failed"; return 1; }

  want=$(awk '{print $1; exit}' "$tmp/$asset.sha256")
  if command -v shasum >/dev/null 2>&1; then
    got=$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')
  elif command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$tmp/$asset" | awk '{print $1}')
  else
    log "no shasum or sha256sum to verify with"
    return 1
  fi
  [ "$want" = "$got" ] || { log "checksum mismatch: expected $want, got $got"; return 1; }

  tar -xzf "$tmp/$asset" -C "$tmp" || { log "could not unpack $asset"; return 1; }
  [ -f "$tmp/paddock" ] || { log "$asset does not contain a paddock binary"; return 1; }
  install_binary "$tmp/paddock" || { log "could not install the downloaded binary"; return 1; }
  return 0
}

build() {
  command -v cargo >/dev/null 2>&1 || { log "cargo is not installed"; return 1; }
  log "building from source with cargo"
  # --bin paddock, because a bare release build also produces the
  # paddock-claim-probe test helper.
  cargo build --release --locked --bin paddock || return 1
  install_binary "$root/target/release/paddock" || return 1
  return 0
}

if download; then
  log "installed $version from the release for $target"
elif build; then
  log "built $version from source"
else
  die "could not install paddock $version.
  Tried to download: $url
  Then tried to build from source, which needs a Rust toolchain (https://rustup.rs).
  Neither worked, so nothing was installed."
fi

# A plugin whose commands cannot exec fails in a way that explains nothing, so
# prove the binary runs before calling this a success.
"$out" --version >/dev/null || die "$out was installed but will not run"
log "ready: $out"
