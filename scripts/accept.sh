#!/bin/sh
# Local final acceptance on the current platform (`just accept`; CI is off while the repo is
# private). Runs fmt, stylua, test-flag check, clippy, nextest, doctests and cargo-deny, and
# appends one per-platform section to ~/.cache/mare-dev/acceptance/<YYYY-MM-DD>.md.
# Never enables the usage-costing live tests: they are #[ignore]d (`just live` only), and the
# live-model credentials are unset below. The section is also printed between marker lines so
# `just accept-remote` can copy it back over ssh. Exit status: non-zero if any step failed.
set -u
cd "$(dirname "$0")/.." || exit 2

# Keep acceptance on its explicit build disk. The mbx shim otherwise remaps the target
# and can place its cache-agent socket beyond the Unix socket path limit.
export MBX_DISABLE=1

# Arch Linux may resolve cargo through the mbx shim; MBX_DISABLE makes it pass through.
[ -d "$HOME/.local/share/mbx/bin" ] && PATH="$HOME/.local/share/mbx/bin:$PATH"
export PATH
export CARGO_INCREMENTAL=0

# fail early when the build disk is nearly full: a full disk makes rustc crash with misleading
# errors (seen on Windows as STATUS_STACK_BUFFER_OVERRUN). MARE_ACCEPT_MIN_FREE_GB overrides 8.
min_gb=${MARE_ACCEPT_MIN_FREE_GB:-8}
target_dir=${CARGO_TARGET_DIR:-target}
mkdir -p "$target_dir" || exit 2
target_dir=$(cd "$target_dir" && pwd -P) || exit 2
export CARGO_TARGET_DIR="$target_dir"
# Socket fixtures append their own directory/name: keep this independent of potentially
# long Cargo target paths while avoiding the system /tmp filesystem.
temp_root="$HOME/mare-tmp"
(umask 077; mkdir -p "$temp_root") || exit 2
temp_root=$(cd "$temp_root" && pwd -P) || exit 2
free_kb=$(df -Pk "$target_dir" 2>/dev/null | awk 'NR==2 {print $4}')
if [ -n "${free_kb:-}" ] && [ "$free_kb" -lt $((min_gb * 1024 * 1024)) ]; then
	echo "accept: only $((free_kb / 1024 / 1024)) GB free under $target_dir (need $min_gb GB);" \
		"free space or share one CARGO_TARGET_DIR across checkouts" >&2
	exit 3
fi
unset MARE_LIVE_OPENCODE_KEY OPENCODE_API_KEY MARE_LIVE_MODEL MARE_LIVE_CANDY_MODEL MARE_LIVE_CANDY_EFFORT

outdir="$HOME/.cache/mare-dev/acceptance"
mkdir -p "$outdir"
day=$(date +%Y-%m-%d)
report="$outdir/$day.md"
work=$(mktemp -d "$temp_root/mare-accept.XXXXXX") || exit 2
case "$work" in */mare-accept.*) ;; *)
	echo "unexpected temp dir: $work" >&2
	exit 2
	;;
esac
trap 'rm -rf "$work" "${run_tmp:-}"' EXIT
# Own a short namespace: siblings may belong to concurrent acceptance or dev work.
# Keep report bookkeeping outside it so every leftover child resource is a failure.
run_tmp=$(mktemp -d "$temp_root/XXXXXX") || exit 2
export TMPDIR="$run_tmp" TEMP="$run_tmp" TMP="$run_tmp"
trap 'exit 130' INT
trap 'exit 143' TERM

snapshot_tmp() {
	for entry in /tmp/mare-*; do
		[ -e "$entry" ] || [ -L "$entry" ] || continue
		printf '%s\n' "$entry"
	done
}
snapshot_tmp >"$work/tmp-before"
# Invoked through step below.
# shellcheck disable=SC2329
check_tmp_leaks() {
	leaked=0
	owned_leaked=0
	for entry in "$run_tmp"/* "$run_tmp"/.[!.]* "$run_tmp"/..?*; do
		[ -e "$entry" ] || [ -L "$entry" ] || continue
		echo "accept: owned temporary residue: $entry" >&2
		leaked=1
		owned_leaked=1
	done
	if [ "$owned_leaked" -eq 1 ]; then
		# The EXIT trap removes our namespace: retain bounded names/modes first,
		# never file contents or symlink targets outside the owned root.
		python3 - "$run_tmp" <<'PYMETA' >&2 || echo "accept: residue metadata unavailable" >&2
import os
import stat
import sys

pending = [(sys.argv[1], 0)]
seen = 0
while pending and seen < 80:
    path, depth = pending.pop()
    try:
        info = os.lstat(path)
        print("accept: residue metadata:", stat.filemode(info.st_mode), repr(path))
        seen += 1
        if stat.S_ISDIR(info.st_mode) and depth < 3:
            with os.scandir(path) as entries:
                for index, entry in enumerate(entries):
                    if index >= 80:
                        break
                    pending.append((entry.path, depth + 1))
    except OSError as error:
        print("accept: residue metadata error:", repr(path), str(error))
PYMETA
	fi
	for entry in /tmp/mare-*; do
		[ -e "$entry" ] || [ -L "$entry" ] || continue
		if ! grep -Fqx -- "$entry" "$work/tmp-before"; then
			echo "accept: new /tmp residue: $entry" >&2
			leaked=1
		fi
	done
	return "$leaked"
}

# a tree shipped as an archive (remote acceptance) has no .git: it carries .shipped-sha instead
sha=$(git rev-parse --short HEAD 2>/dev/null || head -c 12 .shipped-sha 2>/dev/null || echo unknown)
dirty=""
[ -n "$(git status --porcelain 2>/dev/null)" ] && dirty=" (dirty tree)"
host=$(uname -n 2>/dev/null || echo unknown)
platform="$(uname -s) $(uname -m)"
started=$(date '+%Y-%m-%d %H:%M:%S %z')
t_all=$(date +%s)

table="$work/table"
: >"$table"
failed=0
nextest_line=""
doc_line=""

have() { command -v "$1" >/dev/null 2>&1; }

# step NAME CMD...: stream output, record status and duration in the table
step() {
	name=$1
	shift
	echo "==> $name: $*"
	t0=$(date +%s)
	{
		"$@"
		echo $? >"$work/rc"
	} 2>&1 | tee "$work/last"
	rc=$(cat "$work/rc")
	dur=$(($(date +%s) - t0))
	if [ "$rc" -eq 0 ]; then status=pass; else
		status=FAIL
		failed=1
	fi
	printf '| %s | %s | %ss |\n' "$name" "$status" "$dur" >>"$table"
}

skip() {
	echo "==> $1: skipped ($2)"
	printf '| %s | skip (%s) | - |\n' "$1" "$2" >>"$table"
}

# missing NAME REASON: a required step that could not run fails the acceptance
missing() {
	echo "==> $1: FAILED ($2)"
	printf '| %s | FAIL (%s) | - |\n' "$1" "$2" >>"$table"
	failed=1
}

sum_results() {
	awk '/^test result:/ { p += $4; f += $6; i += $8 } END { printf "%d passed, %d failed, %d ignored", p, f, i }' "$work/last"
}

step "cargo fmt --check" cargo fmt --all --check
if have stylua; then
	step "stylua --check" stylua --check crates/mare-plugin/preset
else
	skip "stylua --check" "stylua not installed"
fi
if have lua-language-server && have ast-grep; then
	step "lua public API selftest" python3 scripts/check_lua_public_api.py --self-test
	step "lua public API lint" python3 scripts/check_lua_public_api.py
else
	skip "lua public API lint" "lua-language-server or ast-grep not installed"
fi
step "acceptance selftests" python3 scripts/test_accept.py
step "gen_docs selftests" python3 scripts/test_gen_docs.py
case "$(uname -s)" in
	MINGW*|MSYS*|CYGWIN*|Windows_NT) skip "PTY cleanup selftests" "Unix PTY only" ;;
	*) step "PTY cleanup selftests" python3 crates/mare-cli/tests/test_pty_cleanup.py ;;
esac
step "check_test_flags" sh scripts/check_test_flags.sh
step "clippy -D warnings" cargo clippy --workspace --all-targets -- -D warnings
# SPEC 5.8.1 part four, on its own line: contracts, mare rpc schema, the runtime catalog, LuaLS
# service types and primitive types agree; schema snapshots (protocol and contract) are current
if have cargo-nextest; then
	step "API parity" cargo nextest run --workspace --no-fail-fast -E 'test(/api_parity::/) | test(contract_schema_snapshot) | test(schema_snapshot) | test(protocol_roots_are_reserved_or_owned_by_a_builtin_contract)'
fi
if have cargo-nextest; then
	step "nextest" cargo nextest run --workspace --no-fail-fast
	nextest_line=$(grep -E 'Summary \[' "$work/last" | tail -n 1 | sed 's/^ *//')
else
	step "cargo test (nextest missing)" cargo test --workspace --no-fail-fast
	nextest_line="cargo test: $(sum_results)"
fi
step "doctests" cargo test --workspace --doc
# read now: every later step overwrites $work/last
doc_line=$(sum_results)
# generated reference pages are current (SPEC 5.8.1 part four), made with this tree's own binary.
# Cargo reports where it put the binary (CARGO_BUILD_TARGET adds a triple directory), so a guess
# never picks up a stale `mare` elsewhere in a shared target directory; no binary fails the step.
step "build mare" sh -c 'cargo build -p mare-cli --bin mare --message-format=json >"$1"' - "$work/build.json"
mare_bin=$(grep '"reason":"compiler-artifact"' "$work/build.json" 2>/dev/null | grep '"name":"mare"' |
	grep '"kind":\["bin"\]' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | sed 's/\\\\/\\/g' | tail -n 1)
if [ -n "$mare_bin" ] && [ -x "$mare_bin" ]; then
	step "generated docs current" python3 scripts/gen_docs.py --mare "$mare_bin" --check
else
	missing "generated docs current" "cargo reported no mare executable"
fi
if have cargo-deny; then
	step "cargo deny check" cargo deny check
else
	skip "cargo deny check" "cargo-deny not installed"
fi

step "temporary-file cleanup" check_tmp_leaks

total=$(($(date +%s) - t_all))
if [ "$failed" -eq 0 ]; then verdict=PASS; else verdict=FAIL; fi
{
	echo "<!-- accept-section-begin -->"
	echo "## $platform @ $host: $verdict"
	echo
	echo "- git: \`$sha\`$dirty"
	echo "- started: $started, total ${total}s"
	echo "- tests: ${nextest_line:-n/a}"
	echo "- doctests: ${doc_line:-n/a}"
	echo
	echo "| step | result | duration |"
	echo "|---|---|---|"
	cat "$table"
	echo
	echo "<!-- accept-section-end -->"
} >"$work/section"

cat "$work/section" >>"$report"
echo
cat "$work/section"
echo "appended to $report"
exit "$failed"
