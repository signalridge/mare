#!/bin/sh
# Every library target runs its unit tests and doctests: fail when `test = false` or
# `doctest = false` appears outside a [[bin]] section. A [[bin]] may opt out only while its source
# has no tests of its own.
set -eu
root=${1:-.}
status=0
for f in "$root"/Cargo.toml "$root"/crates/*/Cargo.toml; do
	[ -f "$f" ] || continue
	out=$(awk -v file="$f" '
		/^\[/ { section = $0 }
		/^[[:space:]]*(test|doctest)[[:space:]]*=[[:space:]]*false/ {
			if (section != "[[bin]]") printf "%s:%d: %s in %s\n", file, NR, $0, (section == "" ? "(top level)" : section)
		}
	' "$f")
	if [ -n "$out" ]; then
		echo "$out"
		status=1
	fi
	bins=$(awk '
		function flush() { if (inbin && off && path != "") print path; inbin = 0; off = 0; path = "" }
		/^\[/ { flush(); if ($0 == "[[bin]]") inbin = 1; next }
		inbin && /^path/ { p = $0; sub(/^[^"]*"/, "", p); sub(/".*/, "", p); path = p }
		inbin && /^[[:space:]]*test[[:space:]]*=[[:space:]]*false/ { off = 1 }
		END { flush() }
	' "$f")
	for bin in $bins; do
		src="$(dirname "$f")/$bin"
		if [ -f "$src" ] && grep -Eq '#\[(test|tokio::test)' "$src"; then
			echo "$src: has tests, so its [[bin]] must not set test = false"
			status=1
		fi
	done
done
if [ "$status" != 0 ]; then
	echo "test flags: every library runs its tests and doctests; remove the flag above" >&2
fi
exit "$status"
