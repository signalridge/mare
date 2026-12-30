#!/usr/bin/env bash
# Run cordis-lua's test suite on mare's mlua executor (`mare test`) against the vendored copy in
# crates/mare-kernel/lua/cordis/. Needs a cordis-lua checkout
# ($CORDIS_LUA_REPO or ../cordis-lua) for the specs at the VENDOR commit, so it is not part of
# `just test`. Usage: scripts/cordis-suite.sh [mare binary] (default: target/debug/mare)
set -euo pipefail
repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=suite-common.sh
source "$repo_root/scripts/suite-common.sh"

mare_bin="$(resolve_mare_bin "$repo_root" "${1:-}")"
src="$(resolve_companion_repo "$repo_root" CORDIS_LUA_REPO "${CORDIS_LUA_REPO:-}" cordis-lua)"
commit="$(sed -n 's/^commit //p' "$repo_root/crates/mare-kernel/lua/cordis/VENDOR")"
tmp_root="${MARE_TMPDIR:-${TMPDIR:-${TEMP:-${TMP:-/tmp}}}}"
tmp="$(mktemp -d "$tmp_root/mare-cordis-suite.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT INT TERM
git -C "$src" archive "$commit" test | tar -x -C "$tmp"
mkdir -p "$tmp/home/config" "$tmp/run"
cp "$repo_root/scripts/cordis-suite/cordis_suite_spec.lua" "$tmp/run/"
cd "$tmp/run"
MARE_HOME="$tmp/home" CORDIS_SUITE_TESTS="$tmp/test" CORDIS_SUITE_DIR="$repo_root/scripts/cordis-suite" \
	CORDIS_SUITE_REPORT="${CORDIS_SUITE_REPORT:-$tmp/report.txt}" "$mare_bin" test --clean cordis_suite_spec.lua
