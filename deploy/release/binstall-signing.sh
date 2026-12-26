#!/usr/bin/env bash
# Appends cargo-binstall's signing table, holding one release's minisign public key, to each named crate's manifest.
# release.yml runs it before checking the release's signatures with cargo-binstall and before publishing; the
# repository's manifests carry no key, as each release run makes its own.
#   deploy/release/binstall-signing.sh <public key> <crate>...
set -euo pipefail
if [[ $# -lt 2 ]]; then
  echo "usage: $0 <minisign public key> <crate>..." >&2
  exit 1
fi
pubkey="$1"
shift
if [[ ! "$pubkey" =~ ^RW[A-Za-z0-9+/]{54}$ ]]; then
  echo "error: '$pubkey' is not a minisign public key: expected RW followed by 54 base64 characters, the last line of the .pub file" >&2
  exit 1
fi
root="$(cd "$(dirname "$0")/../.." && pwd)"
# Every manifest is checked before any is written, so a refusal leaves them all as they were.
for crate in "$@"; do
  manifest="$root/crates/$crate/Cargo.toml"
  if [[ ! -f "$manifest" ]]; then
    echo "error: no crate '$crate': $manifest does not exist" >&2
    exit 1
  fi
  if grep -q '^\[package\.metadata\.binstall\.signing\]' "$manifest"; then
    echo "error: $manifest already has [package.metadata.binstall.signing]; run this on a clean checkout" >&2
    exit 1
  fi
done
# A table header at the end of the file is valid TOML whatever tables come before it.
for crate in "$@"; do
  printf '\n[package.metadata.binstall.signing]\nalgorithm = "minisign"\npubkey = "%s"\n' "$pubkey" \
    >> "$root/crates/$crate/Cargo.toml"
done
