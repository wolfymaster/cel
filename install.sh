#!/bin/sh
# Installs the cel, cel-server and cel-mcp binaries from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/wolfymaster/cel/master/install.sh | sh
#
# Environment:
#   CEL_VERSION        release to install, e.g. v0.1.0 (default: the latest release)
#   CEL_INSTALL_DIR    where the binaries go (default: $HOME/.local/bin)
#   GITHUB_TOKEN / GH_TOKEN
#                      sent to GitHub, which a private repository needs
#   CEL_DOWNLOAD_BASE  directory or URL holding the release files, used instead of GitHub
#                      (needs CEL_VERSION); this is how scripts/test-install runs offline
set -eu

REPO="wolfymaster/cel"
API="https://api.github.com/repos/$REPO"

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

for tool in curl tar; do
  command -v "$tool" >/dev/null 2>&1 || fail "$tool is required but not on the PATH"
done
if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
  fail "sha256sum or shasum is required but neither is on the PATH"
fi

os=$(uname -s)
arch=$(uname -m)
case "$os-$arch" in
  Linux-x86_64) target="x86_64-unknown-linux-gnu" ;;
  *) fail "unsupported platform $os $arch; only Linux x86_64 has release binaries (build from source: see the README)" ;;
esac

token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
# curl reads the header from stdin so the token never shows up in the process list.
fetch() { # fetch <url> <output file> [accept]
  if [ -n "$token" ]; then
    printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | curl -fsSL --config - -H "Accept: ${3:-*/*}" -o "$2" "$1"
  else
    curl -fsSL -H "Accept: ${3:-*/*}" -o "$2" "$1"
  fi
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ -n "${CEL_DOWNLOAD_BASE:-}" ]; then
  [ -n "${CEL_VERSION:-}" ] || fail "CEL_DOWNLOAD_BASE needs CEL_VERSION"
  tag="v${CEL_VERSION#v}"
  base="${CEL_DOWNLOAD_BASE%/}"
  get() {
    case "$base" in
      http://* | https://* | file://*) fetch "$base/$1" "$work/$1" ;;
      *) cp "$base/$1" "$work/$1" ;;
    esac
  }
else
  if [ -n "${CEL_VERSION:-}" ]; then
    release_url="$API/releases/tags/v${CEL_VERSION#v}"
  else
    release_url="$API/releases/latest"
  fi
  fetch "$release_url" "$work/release.json" "application/vnd.github+json" \
    || fail "could not read the release from $release_url (does it exist? a private repository needs GITHUB_TOKEN)"
  tag=$(sed -n 's/^ *"tag_name": *"\([^"]*\)".*/\1/p' "$work/release.json" | head -n 1)
  [ -n "$tag" ] || fail "no tag_name in the release from $release_url"
  # Assets are downloaded through the API, the only route that also serves private repositories.
  get() {
    asset_url=$(awk -v want="$1" '
      /"url": *"[^"]*\/releases\/assets\/[0-9]+"/ { match($0, /https:[^"]*/); url = substr($0, RSTART, RLENGTH) }
      $0 ~ "\"name\": *\"" want "\"" { print url; exit }
    ' "$work/release.json")
    [ -n "$asset_url" ] || fail "release $tag has no asset named $1"
    fetch "$asset_url" "$work/$1" "application/octet-stream"
  }
fi

version="${tag#v}"
name="cel-$version-$target"
echo "installing cel $version ($target)"
get "$name.tar.gz" || fail "could not download $name.tar.gz"
get "$name.tar.gz.sha256" || fail "could not download $name.tar.gz.sha256"

expected=$(cut -d ' ' -f 1 "$work/$name.tar.gz.sha256")
actual=$(sha256 "$work/$name.tar.gz")
[ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "checksum mismatch for $name.tar.gz (expected $expected, got $actual)"

tar -xzf "$work/$name.tar.gz" -C "$work"
dir="${CEL_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dir"
for bin in cel cel-server cel-mcp; do
  [ -f "$work/$name/$bin" ] || fail "the tarball has no $bin"
  cp "$work/$name/$bin" "$dir/$bin.new"
  chmod 755 "$dir/$bin.new"
  mv -f "$dir/$bin.new" "$dir/$bin"
  echo "installed $dir/$bin"
done

case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "warning: $dir is not on your PATH; add it, e.g. export PATH=\"$dir:\$PATH\"" >&2 ;;
esac
echo "check it with: $dir/cel --version"
