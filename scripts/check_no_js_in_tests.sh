#!/bin/sh
# Tests never bring in a JS mock or a JS runtime (user decision 2026-11-17: aimock and bun are gone
# for good): fail when a package.json, a node_modules directory, a bun lockfile or anything named
# aimock appears under a test directory.
set -eu
root=${1:-.}
found=$(find "$root"/crates/*/tests "$root"/tests 2>/dev/null \
	\( -name package.json -o -name node_modules -o -name 'bun.lock*' -o -iname '*aimock*' \) -print || true)
if [ -n "$found" ]; then
	echo "$found"
	echo "tests: no JS mocks or JS runtimes (package.json / node_modules / bun / aimock); remove the paths above" >&2
	exit 1
fi
