#!/bin/sh
# Checks scripts/check-server-modules.sh on fixture trees: a standalone module is refused unless listed, and a stale
# list entry is refused.
set -u

root="$(cd "$(dirname "$0")/.." && pwd)" || exit 1
dir=$(mktemp -d) || exit 1
trap 'rm -rf "$dir"' EXIT

src="$dir/src"
list="$dir/list.txt"
mkdir -p "$src/b" || exit 1
printf 'use crate::x;\n' >"$src/a.rs"
printf '#[cfg(not(test))]\n#[cfg_attr(test, derive(Debug))]\nuse super::y;\n' >"$src/b/c.rs"
: >"$src/main.rs"

failed=0
# expect <case> <status> <line>: the check's exit status is <status> and its output holds <line>.
expect() {
	sh "$root/scripts/check-server-modules.sh" "$src" "$list" >"$dir/out" 2>&1
	status=$?
	if [ "$status" -ne "$2" ]; then
		echo "check-server-modules-test: $1: exit status $status, expected $2. Output:" >&2
		cat "$dir/out" >&2
		failed=1
	elif ! grep -Fq -e "$3" "$dir/out"; then
		echo "check-server-modules-test: $1: output lacks \"$3\". Output:" >&2
		cat "$dir/out" >&2
		failed=1
	fi
}

printf '# a comment\n' >"$list"
expect "modules that use the server, empty list" 0 "server-modules: ok (2 modules, 0 listed)"

printf 'pub fn d() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n' >"$src/d.rs"
expect "a standalone module" 1 "server-modules: d.rs uses nothing of the server"

printf '# a comment\nd.rs\n' >"$list"
expect "a listed standalone module" 0 "server-modules: ok (3 modules, 1 listed)"

printf 'a.rs\nd.rs\n' >"$list"
expect "a listed module that uses the server" 1 "lists a.rs, which uses the server now; remove it from the list."

printf 'd.rs\ngone.rs\n' >"$list"
expect "a listed module that does not exist" 1 "lists gone.rs, which does not exist; remove it from the list."

printf 'd.rs\n' >"$list"
printf 'use some_crate::x;\nmacro_rules! m { () => { $crate::x }; }\n\n#[cfg(all(test, unix))]\nmod tests {\n    use super::*;\n}\n' >"$src/e.rs"
expect "a standalone module naming another crate's paths" 1 "server-modules: e.rs uses nothing of the server"

if [ "$failed" -ne 0 ]; then
	exit 1
fi
echo "check-server-modules-test: ok"
