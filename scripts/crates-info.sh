#!/bin/sh
# Writes what crates.io holds for each named crate to <out-file>, a path under the checkout:
#
#   sh scripts/crates-info.sh crates-info.txt serde tokio
#
# For each crate: its newest version (cargo search), then its rust-version, features and dependencies (cargo info).
# Both run from an empty temporary directory, as cargo info inside a workspace reports the version the workspace has
# locked rather than the newest. Run it as a temporary check step: see docs/agents/dependencies.md.
set -eu
if [ $# -lt 2 ]; then
    echo "usage: sh scripts/crates-info.sh <out-file> <crate>..." >&2
    exit 2
fi
case "$1" in
/* | ../* | */../* | *.. | ..)
    echo "crates-info.sh: <out-file> '$1' must be a relative path under the checkout" >&2
    exit 2
    ;;
esac
root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/$1"
shift
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export CARGO_TERM_COLOR=never
: >"$out"
for crate in "$@"; do
    {
        echo "== $crate"
        cargo search --limit 1 "$crate"
        cargo info --verbose "$crate"
        echo
    } >>"$out"
done
