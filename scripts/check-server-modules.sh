#!/bin/sh
# Refuses a server source file that uses nothing of the server: pure logic the server needs goes in a root-workspace
# crate the server depends on by path, as crates/privatecrates-crate-file does, so the root workspace's checks reach
# it. A file uses the server when `crate::` or `super::`, as a whole path segment (not `$crate::` or `some_crate::`),
# appears before its first line starting `#[cfg(test` or `#[cfg(all(test`, a test module's gate such as
# `#[cfg(test)]` or `#[cfg(all(test, unix))]` (test modules all start with `use super::*`). A doc link such as
# [`crate::X`] counts as a use. src/main.rs is the binary's root, reaching the library as `privatecrates_server::`,
# so it is exempt.
#
# The files that used nothing of the server when this check came in are listed in
# scripts/server-standalone-modules.txt. That list only shrinks: every entry must exist and still use nothing of the
# server.
#
# Usage: check-server-modules.sh [src-dir] [list-file]
set -u

root="$(cd "$(dirname "$0")/.." && pwd)" || exit 1
src="${1:-$root/crates/privatecrates-server/src}"
list="${2:-$root/scripts/server-standalone-modules.txt}"

if [ ! -d "$src" ]; then
	echo "server-modules: $src is not a directory." >&2
	exit 1
fi
if [ ! -f "$list" ]; then
	echo "server-modules: the list $list does not exist." >&2
	exit 1
fi

listed=$(grep -v -e '^#' -e '^[[:space:]]*$' "$list")
files=$(cd "$src" && find . -type f -name '*.rs' | sed 's|^\./||' | LC_ALL=C sort) || exit 1

problems=0
report() {
	echo "server-modules: $*" >&2
	problems=$((problems + 1))
}

uses_server() {
	awk '
		BEGIN { r = 1 }
		/^[[:space:]]*#\[cfg\((all\()?test[,)]/ { exit }
		/(^|[^[:alnum:]_$])(crate|super)::/ { r = 0; exit }
		END { exit r }
	' "$1"
}

is_listed() {
	printf '%s\n' "$listed" | grep -Fqx -e "$1"
}

modules=0
while IFS= read -r rel; do
	if [ -z "$rel" ] || [ "$rel" = main.rs ]; then
		continue
	fi
	modules=$((modules + 1))
	if uses_server "$src/$rel"; then
		if is_listed "$rel"; then
			report "$list lists $rel, which uses the server now; remove it from the list."
		fi
	elif ! is_listed "$rel"; then
		report "$rel uses nothing of the server (no crate:: or super:: before its #[cfg(test)] module). Put it in a root-workspace crate the server depends on by path, as crates/privatecrates-crate-file does."
	fi
done <<EOF
$files
EOF

count=0
while IFS= read -r rel; do
	if [ -z "$rel" ]; then
		continue
	fi
	count=$((count + 1))
	if [ ! -f "$src/$rel" ]; then
		report "$list lists $rel, which does not exist; remove it from the list."
	fi
done <<EOF
$listed
EOF

if [ "$problems" -ne 0 ]; then
	exit 1
fi
echo "server-modules: ok ($modules modules, $count listed)"
