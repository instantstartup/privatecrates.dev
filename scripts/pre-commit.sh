#!/bin/sh
# keel runs this before each commit it makes here: each staged Rust file goes through rustfmt and is staged again. A
# file with changes left unstaged is left as it is, as formatting it would stage them too.
set -eu
cd "$(git rev-parse --show-toplevel)"
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
git diff --cached --name-only --diff-filter=ACMR -- '*.rs' | while IFS= read -r f; do
    if ! git diff --quiet -- "$f"; then
        echo "pre-commit: $f has unstaged changes too, so it is committed unformatted" >&2
        continue
    fi
    rustfmt --edition 2024 --emit stdout <"$f" >"$tmp"
    if ! cmp -s "$tmp" "$f"; then
        cat "$tmp" >"$f"
        git add -- "$f"
    fi
done
