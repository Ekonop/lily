#!/usr/bin/env bash
# Rebuilds vendor/<crate> from crates.io with patches/<crate>.patch applied.
# Linux/macOS port of scripts/vendor-patched.ps1.
# Usage: scripts/vendor-patched.sh [DESTINATION]
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="${1:-$root/vendor}"
lock="$root/Cargo.lock"

locked_version() { # $1 = crate name
  grep -A2 "^name = \"$1\"$" "$lock" | grep -m1 '^version = ' | sed -E 's/^version = "(.*)"$/\1/'
}

slint_version="$(locked_version i-slint-core-macros)"
mkv_version="$(locked_version symphonia-format-mkv)"
[ -n "$slint_version" ] || { echo "i-slint-core-macros is not in Cargo.lock" >&2; exit 1; }
[ -n "$mkv_version" ] || { echo "symphonia-format-mkv is not in Cargo.lock" >&2; exit 1; }

# name:version pairs, in the same order as the PowerShell script
crates=(
  "i-slint-common:$slint_version"
  "i-slint-core:$slint_version"
  "i-slint-backend-winit:$slint_version"
  "i-slint-renderer-skia:$slint_version"
  "symphonia-format-mkv:$mkv_version"
)

index_entry() { # $1 name, $2 version -> index JSON line
  local name="$1" ver="$2" a b
  a="${name:0:2}"; b="${name:2:2}"
  curl -fsSL "https://index.crates.io/$a/$b/$name" |
    grep -F "\"vers\":\"$ver\"" | tail -n1
}
index_cksum() { sed -E 's/.*"cksum":"([0-9a-f]{64})".*/\1/'; }

mkdir -p "$dest"
for entry in "${crates[@]}"; do
  name="${entry%%:*}"
  version="${entry##*:}"
  vendor="$dest/$name"
  patch="$root/patches/$name.patch"
  [ -f "$patch" ] || { echo "missing $patch" >&2; exit 1; }

  staging="$(mktemp -d)"
  trap 'rm -rf "$staging"' RETURN
  echo "Fetching $name $version"
  crate="$staging/crate.tar.gz"
  curl -fsSL "https://static.crates.io/crates/$name/$name-$version.crate" -o "$crate"
  # Path patches get no checksum in Cargo.lock, so check the index's as Cargo would.
  want="$(index_entry "$name" "$version" | index_cksum)"
  [ -n "$want" ] || { echo "$name $version is not in the crates.io index" >&2; exit 1; }
  got="$(sha256sum "$crate" | cut -d' ' -f1)"
  [ "$want" = "$got" ] || { echo "$name $version does not match its crates.io checksum" >&2; exit 1; }
  tar -xzf "$crate" -C "$staging"
  src="$staging/$name-$version"
  rm -f "$src/.cargo_vcs_info.json" "$src/.cargo-ok" "$src/Cargo.toml.orig" "$src/Cargo.lock"

  if ! ( cd "$src" && git apply --check "$patch" ); then
    echo "patches/$name.patch no longer applies to $name $version" >&2
    exit 1
  fi
  ( cd "$src" && git apply "$patch" )

  rm -rf "$vendor"
  mv "$src" "$vendor"
  # build.rs compares this copy with patches/ to catch a vendor/ left from older patches.
  cp "$patch" "$dest/$name.patch"
  echo "Vendored $name $version with its patch"
  rm -rf "$staging"
done
