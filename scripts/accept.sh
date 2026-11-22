#!/bin/sh
# Local final acceptance on the current platform (`just accept`; CI is off while the repo is
# private). Runs fmt, stylua, test-flag check, clippy, nextest, doctests and cargo-deny, and
# appends one per-platform section to ~/.cache/mare-dev/acceptance/<YYYY-MM-DD>.md.
# Never enables the usage-costing live tests: they are #[ignore]d (`just live` only), and the
# live-model credentials are unset below. The section is also printed between marker lines so
# `just accept-remote` can copy it back over ssh. Exit status: non-zero if any step failed.
set -u
cd "$(dirname "$0")/.." || exit 2

if [ -n "${MARE_ACCEPT_LEGACY_TMP_DIR+x}" ]; then
	echo "accept: MARE_ACCEPT_LEGACY_TMP_DIR env var is not permitted; use --selftest-legacy-tmp-dir" >&2
	exit 2
fi

# Required tools checked upfront (never silently skipped).
REQUIRED_TOOLS_COMMON="cargo-nextest cargo-deny stylua python3"
REQUIRED_TOOLS_UNIX="lua-language-server ast-grep lua"

accept_mode="standard"
steps_filter=""
no_git=0
allow_no_git=0
sandbox_degraded=0
sleep_base_arg=${MARE_SLEEP_BASE:-}
legacy_tmp_dir="/tmp"
while [ "$#" -gt 0 ]; do
	case "$1" in
		--release)
			accept_mode="release"
			shift
			;;
		--steps)
			[ "$#" -ge 2 ] || { echo "accept: --steps requires an argument" >&2; exit 2; }
			steps_filter=$2
			shift 2
			;;
		--steps=*)
			steps_filter=${1#--steps=}
			shift
			;;
		--no-git)
			no_git=1
			shift
			;;
		--allow-no-git)
			allow_no_git=1
			shift
			;;
		--sandbox-degraded)
			sandbox_degraded=1
			shift
			;;
		--sleep-base)
			[ "$#" -ge 2 ] || { echo "accept: --sleep-base requires an argument" >&2; exit 2; }
			sleep_base_arg=$2
			shift 2
			;;
		--sleep-base=*)
			sleep_base_arg=${1#--sleep-base=}
			[ -n "$sleep_base_arg" ] || { echo "accept: --sleep-base requires a non-empty argument" >&2; exit 2; }
			shift
			;;
		--selftest-legacy-tmp-dir)
			[ "$#" -ge 2 ] || { echo "accept: --selftest-legacy-tmp-dir requires an argument" >&2; exit 2; }
			[ -n "$2" ] || { echo "accept: --selftest-legacy-tmp-dir requires a non-empty argument" >&2; exit 2; }
			legacy_tmp_dir=$2
			shift 2
			;;
		--selftest-legacy-tmp-dir=*)
			legacy_tmp_dir=${1#--selftest-legacy-tmp-dir=}
			[ -n "$legacy_tmp_dir" ] || { echo "accept: --selftest-legacy-tmp-dir requires a non-empty argument" >&2; exit 2; }
			shift
			;;
		-h|--help)
			echo "usage: $0 [--release] [--steps STEP1,STEP2,...] [--sleep-base REV] [--no-git] [--allow-no-git] [--sandbox-degraded]"
			exit 0
			;;
		*)
			echo "accept: unknown argument: $1" >&2
			exit 2
			;;
	esac
done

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
# Socket fixtures append their own directory/name: keep their root short and on tmpfs.
if [ "${MARE_ACCEPT_TMPDIR+x}" = x ]; then
	[ -n "$MARE_ACCEPT_TMPDIR" ] || { echo 'accept: MARE_ACCEPT_TMPDIR is empty' >&2; exit 2; }
	temp_root=$MARE_ACCEPT_TMPDIR
elif [ -n "${TMPDIR:-}" ]; then
	temp_root=$TMPDIR
elif [ "$(uname -s)" = Linux ]; then
	temp_root=/mnt/riku-tmp
else
	temp_root=${TEMP:-${TMP:-/tmp}}
fi
case "$(uname -s)" in
	MINGW*|MSYS*|CYGWIN*|Windows_NT) temp_root=$(cygpath -u "$temp_root") || exit 2 ;;
esac
case "$temp_root" in /*) ;; *) echo 'accept: temporary root must be absolute' >&2; exit 2 ;; esac
[ -d "$temp_root" ] && [ -w "$temp_root" ] || { echo 'accept: temporary root is not a writable directory' >&2; exit 2; }
temp_root=$(cd "$temp_root" && pwd -P) || exit 2
case "$temp_root" in /dev|/dev/*) echo 'accept: /dev is not a test temporary root' >&2; exit 2 ;; esac
check_temp_ancestors() (
	ancestor=$1
	while :; do
		if [ -e "$ancestor/.git" ] || [ -L "$ancestor/.git" ]; then
			echo "accept: .git at or above temporary root: $ancestor/.git" >&2
			exit 2
		fi
		[ "$ancestor" = / ] && break
		ancestor=${ancestor%/*}
		[ -n "$ancestor" ] || ancestor=/
	done
)
check_temp_ancestors "$temp_root" || exit 2
if [ "$(uname -s)" = Linux ]; then
	fs_type=$(stat -f -c %T "$temp_root") || exit 2
	[ "$fs_type" = tmpfs ] || { echo "accept: temporary root is not tmpfs: $temp_root ($fs_type)" >&2; exit 2; }
fi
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
temp_identity() {
	case "$(uname -s)" in
		Darwin|*BSD) stat -f '%d:%i' "$1" ;;
		*) stat -c '%d:%i' "$1" ;;
	esac
}
work=$(mktemp -d "$temp_root/mare-accept.XXXXXX") || exit 2
case "$work" in "$temp_root"/mare-accept.??????) ;; *)
	echo "unexpected temp dir: $work" >&2
	exit 2
	;;
esac
run_tmp=
work_identity=
run_identity=
# Invoked through EXIT trap below.
# shellcheck disable=SC2329
cleanup_accept() {
	rc=$?
	if [ -n "$work_identity" ] && [ ! -L "$work" ] && [ "$(temp_identity "$work" 2>/dev/null || :)" = "$work_identity" ]; then
		if [ -f "$work/faux_target" ]; then
			faux_path=$(cat "$work/faux_target" 2>/dev/null || true)
			if [ -n "$faux_path" ] && ! rm -rf "$faux_path"; then
				echo "accept: failed to remove faux target dir: $faux_path" >&2
				[ "$rc" -eq 0 ] && rc=1
			fi
		fi
		if ! rm -rf "$work"; then
			echo "accept: failed to remove temporary directory: $work" >&2
			[ "$rc" -eq 0 ] && rc=1
		fi
	elif [ -e "$work" ] || [ -L "$work" ]; then
		echo "accept: temporary directory changed; left untouched: $work" >&2
		[ "$rc" -eq 0 ] && rc=1
	fi
	if [ -n "$run_tmp" ]; then
		if [ -n "$run_identity" ] && [ ! -L "$run_tmp" ] && [ "$(temp_identity "$run_tmp" 2>/dev/null || :)" = "$run_identity" ]; then
			if ! rm -rf "$run_tmp"; then
				echo "accept: failed to remove temporary directory: $run_tmp" >&2
				[ "$rc" -eq 0 ] && rc=1
			fi
		elif [ -e "$run_tmp" ] || [ -L "$run_tmp" ]; then
			echo "accept: temporary directory changed; left untouched: $run_tmp" >&2
			[ "$rc" -eq 0 ] && rc=1
		fi
	fi
	exit "$rc"
}
trap cleanup_accept EXIT
verify_owned_temp() {
	[ -d "$1" ] && [ ! -L "$1" ] || { echo "accept: temporary directory changed: $1" >&2; return 2; }
	[ "$(temp_identity "$1")" = "$2" ] || { echo "accept: temporary directory changed: $1" >&2; return 2; }
	physical=$(cd "$1" && pwd -P) || return 2
	parent=${physical%/*}
	[ -n "$parent" ] || parent=/
	[ "$physical" = "$1" ] && [ "$parent" = "$temp_root" ] || {
		echo "accept: temporary directory escaped its root: $1" >&2
		return 2
	}
	check_temp_ancestors "$physical"
}
work_identity=$(temp_identity "$work") || exit 2
verify_owned_temp "$work" "$work_identity" || exit 2
# Own a short namespace: siblings may belong to concurrent acceptance or dev work.
# Keep report bookkeeping outside it so every leftover child resource is a failure.
created_tmp=$(mktemp -d "$temp_root/XXXXXX") || exit 2
case "$created_tmp" in "$temp_root"/??????) run_tmp=$created_tmp ;; *)
	echo "unexpected temp dir: $created_tmp" >&2
	exit 2
	;;
esac
[ "$work" != "$run_tmp" ] || { echo 'accept: temporary directories are not distinct' >&2; exit 2; }
run_identity=$(temp_identity "$run_tmp") || exit 2
verify_owned_temp "$work" "$work_identity" && verify_owned_temp "$run_tmp" "$run_identity" || exit 2
export MARE_TMPDIR="$run_tmp" TMPDIR="$run_tmp" TEMP="$run_tmp" TMP="$run_tmp"
trap 'exit 130' INT
trap 'exit 143' TERM

snapshot_tmp() {
	for entry in "$legacy_tmp_dir"/mare-*; do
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
	for entry in "$legacy_tmp_dir"/mare-*; do
		[ -e "$entry" ] || [ -L "$entry" ] || continue
		if ! grep -Fqx -- "$entry" "$work/tmp-before"; then
			echo "accept: new $legacy_tmp_dir residue: $entry" >&2
			leaked=1
		fi
	done
	return "$leaked"
}

# a tree shipped as an archive (remote acceptance) has no .git: it carries .shipped-sha instead
if [ "$no_git" -eq 0 ] && [ -e .git ]; then
	sha=$(git rev-parse --short HEAD 2>/dev/null || head -c 12 .shipped-sha 2>/dev/null || echo unknown)
	dirty=""
	[ -n "$(git status --porcelain 2>/dev/null)" ] && dirty=" (dirty tree)"
else
	sha=$(head -c 12 .shipped-sha 2>/dev/null || echo unknown)
	dirty=""
fi
host=$(uname -n 2>/dev/null || echo unknown)
platform="$(uname -s) $(uname -m)"
started=$(date '+%Y-%m-%d %H:%M:%S %z')
t_all=$(date +%s)

table="$work/table"
: >"$table"
failed=0
nextest_line=""
doc_line=""
tools_line=""

have() { command -v "$1" >/dev/null 2>&1; }

is_windows=0
case "$(uname -s)" in
	MINGW*|MSYS*|CYGWIN*|Windows_NT) is_windows=1 ;;
esac

should_run() {
	[ -z "$steps_filter" ] && return 0
	case ",$steps_filter," in
		*",$1,"*) return 0 ;;
		*) return 1 ;;
	esac
}

check_required_tools() {
	tools=$REQUIRED_TOOLS_COMMON
	if [ "$is_windows" -eq 0 ]; then
		tools="$tools $REQUIRED_TOOLS_UNIX"
	fi
	missing=0
	versions=""
	for tool in $tools; do
		if ! have "$tool"; then
			echo "accept: missing required tool: $tool (install $tool and ensure it is on PATH)" >&2
			missing=1
			continue
		fi
		if [ "$tool" = "lua" ]; then
			ver=$("$tool" -v 2>&1 | head -n 1)
		else
			ver=$("$tool" --version 2>&1 | head -n 1)
		fi
		echo "$tool: $ver"
		if [ -z "$versions" ]; then
			versions="$ver"
		else
			versions="$versions; $ver"
		fi
	done
	printf '%s' "$versions" >"$work/tools"
	return "$missing"
}

partial=$sandbox_degraded

# run_step BLOCKING NAME CMD...: stream output, record status and duration in the table
run_step() {
	blocking=$1
	name=$2
	shift 2
	should_run "$name" || return 0
	echo "==> $name: $*"
	t0=$(date +%s)
	{
		"$@"
		echo $? >"$work/rc"
	} 2>&1 | tee "$work/last"
	rc=$(cat "$work/rc")
	dur=$(($(date +%s) - t0))
	if [ "$rc" -eq 0 ]; then
		status=pass
	elif [ "$blocking" -eq 1 ]; then
		status=FAIL
		failed=1
	else
		status=warn
		echo "accept: WARNING: advisory step '$name' failed (exit $rc); $name reported issues (advisory only; not blocking)" >&2
	fi
	printf '| %s | %s | %ss |\n' "$name" "$status" "$dur" >>"$table"
}

# step NAME CMD...: blocking step that fails acceptance on non-zero exit
step() { run_step 1 "$@"; }

# advisory_step NAME CMD...: report-only step that never blocks acceptance exit status
advisory_step() { run_step 0 "$@"; }

na() {
	should_run "$1" || return 0
	echo "==> $1: n/a ($2)"
	printf '| %s | n/a (%s) | - |\n' "$1" "$2" >>"$table"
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

step "required tools" check_required_tools
[ -f "$work/tools" ] && tools_line=$(cat "$work/tools")
step "cargo fmt --check" cargo fmt --all --check
step "stylua --check" stylua --check crates/mare-plugin/preset
resolve_ratchet_base() {
	[ "$no_git" -eq 0 ] && [ -e .git ] && have git || return 1
	head_sha=$(git rev-parse --verify HEAD 2>/dev/null) || return 1
	if [ -n "$sleep_base_arg" ]; then
		if git rev-parse --verify "${sleep_base_arg}^{commit}" >/dev/null 2>&1; then
			mb=$(git merge-base "$sleep_base_arg" "$head_sha" 2>/dev/null || true)
			printf '%s\n' "${mb:-$sleep_base_arg}"
			return 0
		fi
		return 1
	fi
	upstream=$(git rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' 2>/dev/null || true)
	for ref in main "$upstream" origin/main; do
		[ -n "$ref" ] || continue
		git rev-parse --verify "${ref}^{commit}" >/dev/null 2>&1 || continue
		mb=$(git merge-base "$ref" "$head_sha" 2>/dev/null || true)
		if [ -n "$mb" ] && [ "$mb" != "$head_sha" ]; then
			printf '%s\n' "$mb"
			return 0
		fi
	done
	if prev_sha=$(git rev-parse --verify HEAD~1 2>/dev/null); then
		printf '%s\n' "$prev_sha"
	else
		printf '%s\n' "$head_sha"
	fi
}

if [ "$is_windows" -eq 1 ]; then
	na "lua public API selftest" "Linux/macOS only"
	na "lua public API lint" "Linux/macOS only"
	na "core service literals selftest" "Linux/macOS only"
	na "core service literals" "Linux/macOS only"
else
	ratchet_base=""
	if ratchet_base=$(resolve_ratchet_base); then
		:
	else
		ratchet_base=""
	fi
	step "lua public API selftest" python3 scripts/check_lua_public_api.py --self-test
	step "core service literals selftest" python3 scripts/check_core_literals.py --self-test
	if [ -n "$ratchet_base" ]; then
		step "lua public API lint" python3 scripts/check_lua_public_api.py --base "$ratchet_base"
		step "core service literals" python3 scripts/check_core_literals.py --base "$ratchet_base"
	else
		step "lua public API lint" python3 scripts/check_lua_public_api.py
		step "core service literals" python3 scripts/check_core_literals.py
	fi
fi
resolve_evidence_range() {
	have git || return 1
	git rev-parse --is-inside-work-tree >/dev/null 2>&1 || return 1
	head_sha=$(git rev-parse --verify HEAD 2>/dev/null) || return 1
	merge_base=""
	if [ -n "${MARE_EVIDENCE_BASE:-}" ]; then
		if ! git rev-parse --verify "${MARE_EVIDENCE_BASE}^{commit}" >/dev/null 2>&1; then
			echo "accept: invalid MARE_EVIDENCE_BASE '${MARE_EVIDENCE_BASE}': not a valid commit" >&2
			return 2
		fi
		merge_base=$(git merge-base "$MARE_EVIDENCE_BASE" "$head_sha" 2>/dev/null) || {
			echo "accept: cannot find merge-base between MARE_EVIDENCE_BASE '${MARE_EVIDENCE_BASE}' and HEAD" >&2
			return 2
		}
	else
		upstream=$(git rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' 2>/dev/null || true)
		for candidate in main "$upstream" origin/main; do
			[ -n "$candidate" ] || continue
			git rev-parse --verify "${candidate}^{commit}" >/dev/null 2>&1 || continue
			mb=$(git merge-base "$candidate" "$head_sha" 2>/dev/null) || continue
			if [ "$mb" != "$head_sha" ]; then
				merge_base=$mb
				break
			fi
		done
		[ -n "$merge_base" ] || return 1
	fi
	[ "$merge_base" != "$head_sha" ] || return 1
	count=$(git rev-list --count "$merge_base..$head_sha" 2>/dev/null) || return 1
	[ "${count:-0}" -gt 1 ] || return 1
	printf '%s..HEAD\n' "$merge_base"
}

case "$(uname -s)" in
	MINGW*|MSYS*|CYGWIN*|Windows_NT)
		spec_platform="windows"
		mare_bin_name="mare.exe"
		;;
	Darwin)
		spec_platform="macos"
		mare_bin_name="mare"
		;;
	*)
		spec_platform="linux"
		mare_bin_name="mare"
		;;
esac

case "$spec_platform" in
	linux|macos)
		step "seam inventory" sh -c 'python3 scripts/check_seams.py --self-test && python3 scripts/check_seams.py'
		step "projection boundaries" sh -c 'python3 scripts/check_projection_boundaries.py --self-test && python3 scripts/check_projection_boundaries.py'
		step "file size" sh -c 'python3 scripts/check_file_size.py --self-test && python3 scripts/check_file_size.py'
		;;
	*)
		na "seam inventory" "linux/macos only"
		na "projection boundaries" "linux/macos only"
		na "file size" "linux/macos only"
		;;
esac

step "acceptance selftests" python3 scripts/test_accept.py
step "test home selftests" python3 scripts/test_nextest_test_home.py
step "gen_docs selftests" python3 scripts/test_gen_docs.py
step "commit evidence selftest" python3 scripts/check_commit_evidence.py --self-test
evidence_rc=0
evidence_range=$(resolve_evidence_range) || evidence_rc=$?
if [ "$evidence_rc" -eq 0 ]; then
	advisory_step "commit evidence" python3 scripts/check_commit_evidence.py --range "$evidence_range"
elif [ "$evidence_rc" -eq 1 ]; then
	# Stays advisory until integration commits on main satisfy --rev HEAD (SPEC §3.7.1 row 16).
	advisory_step "commit evidence" python3 scripts/check_commit_evidence.py
else
	# shellcheck disable=SC2016
	advisory_step "commit evidence" sh -c 'printf "accept: failed to resolve commit evidence range (MARE_EVIDENCE_BASE=%s)\n" "$1" >&2; exit 2' - "${MARE_EVIDENCE_BASE:-}"
fi
step "exec ctx ratchet selftest" python3 scripts/check_exec_ctx_ratchet.py --self-test
step "exec ctx ratchet" python3 scripts/check_exec_ctx_ratchet.py
step "persist lint selftest" python3 scripts/check_persist.py --self-test
step "persist lint" python3 scripts/check_persist.py
step "ui ratchet selftest" python3 scripts/check_ui_ratchet.py --self-test
if should_run "ui ratchet lint"; then
	if [ "$no_git" -eq 0 ] && [ -e .git ]; then
		if [ -n "${MARE_UI_RATCHET_BASE:-}" ]; then
			step "ui ratchet lint" python3 scripts/check_ui_ratchet.py --base "$MARE_UI_RATCHET_BASE"
		elif have git && {
			git rev-parse --verify "main^{commit}" >/dev/null 2>&1 ||
			git rev-parse --verify "origin/main^{commit}" >/dev/null 2>&1
		}; then
			step "ui ratchet lint" python3 scripts/check_ui_ratchet.py
		else
			partial=1
			na "ui ratchet lint" "unable to resolve main or origin/main; set MARE_UI_RATCHET_BASE"
		fi
	elif [ "$allow_no_git" -eq 1 ]; then
		partial=1
		if [ "$no_git" -eq 1 ]; then
			na "ui ratchet lint" "no-git mode (--allow-no-git)"
		else
			na "ui ratchet lint" "no .git (--allow-no-git)"
		fi
	else
		echo "accept: ui ratchet lint gate requires .git (pass --allow-no-git to mark PARTIAL)" >&2
		failed=1
		if [ "$no_git" -eq 1 ]; then
			printf '| %s | FAIL (no-git) | 0s |\n' "ui ratchet lint" >>"$table"
		else
			printf '| %s | FAIL (no .git) | 0s |\n' "ui ratchet lint" >>"$table"
		fi
	fi
fi
step "m8 concurrency selftest" python3 scripts/check_concurrency_ratchet.py --self-test
step "m8 concurrency" python3 scripts/check_concurrency_ratchet.py
if [ "$is_windows" -eq 1 ]; then
	na "generated options" "Linux/macOS only"
else
	step "generated options" python3 scripts/gen_options.py --check
fi
step "check_test_flags" sh scripts/check_test_flags.sh
step "check_no_js_in_tests" sh scripts/check_no_js_in_tests.sh
step "clippy -D warnings" cargo clippy --workspace --all-targets -- -D warnings
# SPEC 5.8.1 part four, on its own line: contracts, mare rpc schema, the runtime catalog, LuaLS
# service types and primitive types agree; schema snapshots (protocol and contract) are current
step "API parity" cargo nextest run --workspace --no-fail-fast -E 'test(/api_parity::/) | test(contract_schema_snapshot) | test(schema_snapshot) | test(protocol_roots_are_reserved_or_owned_by_a_builtin_contract)'
# only this run's report may be triaged: the gate run writes its JUnit under a name of its own (a
# per-run copy of the nextest config), so accept runs sharing a target directory never read or
# overwrite each other's report; triage also checks the report's run id
gate_junit_name="junit-accept-$$.xml"
gate_junit="$target_dir/nextest/gate/$gate_junit_name"
gate_config="$work/nextest.toml"
if [ -f .config/nextest.toml ]; then
	sed "s|^path = \"junit.xml\"\$|path = \"$gate_junit_name\"|" .config/nextest.toml >"$gate_config"
else
	: >"$gate_config"
fi
if should_run "nextest"; then rm -f "$gate_junit"; fi
if [ "$sandbox_degraded" -eq 1 ]; then
	unset MARE_TEST_EXPECT_BACKEND
	sandbox_line="degraded — no expected backend, skips allowed (not a complete acceptance)"
else
	case "$spec_platform" in
		linux) MARE_TEST_EXPECT_BACKEND=bwrap ;;
		macos) MARE_TEST_EXPECT_BACKEND=seatbelt ;;
		windows) MARE_TEST_EXPECT_BACKEND=windows-acl ;;
	esac
	export MARE_TEST_EXPECT_BACKEND
	sandbox_line="expected $MARE_TEST_EXPECT_BACKEND"
fi
# Invoked through step below.
# shellcheck disable=SC2329
check_pending_snapshots() {
	pending=$(find . -path './target' -prune -o -path './.git' -prune -o -name '*.snap.new' -print 2>/dev/null || true)
	if [ -n "$pending" ]; then
		echo "accept: pending snapshot files (*.snap.new) left in tree:" >&2
		printf '%s\n' "$pending" >&2
		return 1
	fi
}

INSTA_UPDATE=no
MARE_UPDATE_SNAPSHOTS=no
export INSTA_UPDATE MARE_UPDATE_SNAPSHOTS
step "nextest" cargo nextest run --workspace --no-fail-fast --profile gate --config-file "$gate_config"
nextest_run_id=
if should_run "nextest"; then
	nextest_line=$(grep -E 'Summary \[' "$work/last" | tail -n 1 | sed 's/^ *//')
	# the report this run wrote carries this id as its root uuid; triage refuses any other report
	# (another run sharing the target directory, or one left over)
	nextest_run_id=$(grep -o 'Nextest run ID [0-9a-f-]*' "$work/last" | head -n 1 | sed 's/^Nextest run ID //')
fi
step "pending snapshots" check_pending_snapshots
# Known-baseline triage (SPEC 3.7.1 row 4, .config/known-failures.toml): sorts this run's failures
# into new / known / known-but-changed in a report section; it never turns a failure into a pass.
# The step itself fails on stale entries (expired, matching nothing, matching more than one test).
# Run alone (--steps without "nextest") it has no run id and fails rather than read an old report.
step "baseline triage" sh -c 'python3 scripts/triage.py --self-test && python3 scripts/triage.py "$1" --run-id "$2"' \
	sh "$gate_junit" "$nextest_run_id"
if should_run "baseline triage"; then
	grep -A 1000 '^## baseline triage' "$work/last" >"$work/triage" || :
fi
rm -f "$gate_junit"
step "doctests" python3 scripts/nextest_test_home.py --doc
if should_run "doctests"; then
	# read now: every later step overwrites $work/last
	doc_line=$(sum_results)
fi
# generated reference pages are current (SPEC 5.8.1 part four), made with this tree's own binary.
# Cargo reports where it put the binary (CARGO_BUILD_TARGET adds a triple directory), so a guess
# never picks up a stale `mare` elsewhere in a shared target directory; no binary fails the step.
# Under --steps, "generated docs current" needs "build mare" selected too (otherwise it fails).
step "build mare" sh -c 'cargo build -p mare-cli --bin mare --message-format=json >"$1"' - "$work/build.json"
if should_run "generated docs current"; then
	mare_bin=$(grep '"reason":"compiler-artifact"' "$work/build.json" 2>/dev/null | grep '"name":"mare"' |
		grep '"kind":\["bin"\]' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | sed 's/\\\\/\\/g' | tail -n 1)
	if [ -n "$mare_bin" ] && [ -x "$mare_bin" ]; then
		step "generated docs current" python3 scripts/gen_docs.py --mare "$mare_bin" --check
	else
		missing "generated docs current" "cargo reported no mare executable"
	fi
fi
step "cargo deny check" cargo deny check
case "$(uname -s)" in
	Linux*)
		step "coverage floors selftest" python3 scripts/check_coverage_floors.py --self-test
		step "coverage floors" python3 scripts/check_coverage_floors.py --run
		;;
	*)
		na "coverage floors selftest" "Linux only"
		na "coverage floors" "Linux only"
		;;
esac

resolve_sleep_base() {
	head_sha=$(git rev-parse --verify HEAD 2>/dev/null) || return 1
	for ref in main origin/main; do
		if git rev-parse --verify "$ref" >/dev/null 2>&1; then
			mb=$(git merge-base "$ref" HEAD 2>/dev/null || true)
			if [ -n "$mb" ] && [ "$mb" != "$head_sha" ]; then
				printf '%s\n' "$mb"
				return 0
			fi
		fi
	done
	if [ "$(git rev-parse --is-shallow-repository 2>/dev/null || true)" = "true" ]; then
		return 1
	fi
	if git cat-file -p HEAD 2>/dev/null | grep -q '^parent '; then
		return 1
	fi
	if ! git rev-parse --verify HEAD~1 >/dev/null 2>&1; then
		git hash-object -t tree /dev/null
		return 0
	fi
	return 1
}

step "new sleeps selftest" python3 scripts/check_new_sleeps.py --self-test
if should_run "new sleeps"; then
	if [ "$no_git" -eq 0 ] && [ -e .git ]; then
		case "$(uname -s)" in
			MINGW*|MSYS*|CYGWIN*|Windows_NT) na "new sleeps" "Unix git diff gate only" ;;
			*)
				if [ -n "$sleep_base_arg" ]; then
					step "new sleeps" python3 scripts/check_new_sleeps.py --base "$sleep_base_arg"
				elif sleep_base=$(resolve_sleep_base); then
					step "new sleeps" python3 scripts/check_new_sleeps.py --base "$sleep_base"
				else
					partial=1
					na "new sleeps" "unable to infer diff base on main; pass --sleep-base REV"
				fi
				;;
		esac
	elif [ "$allow_no_git" -eq 1 ]; then
		partial=1
		if [ "$no_git" -eq 1 ]; then
			na "new sleeps" "no-git mode (--allow-no-git)"
		else
			na "new sleeps" "no .git (--allow-no-git)"
		fi
	else
		echo "accept: new sleeps gate requires .git (pass --allow-no-git to mark PARTIAL)" >&2
		failed=1
		if [ "$no_git" -eq 1 ]; then
			printf '| %s | FAIL (no-git) | 0s |\n' "new sleeps" >>"$table"
		else
			printf '| %s | FAIL (no .git) | 0s |\n' "new sleeps" >>"$table"
		fi
	fi
fi
# Invoked through step below.
# shellcheck disable=SC2329
run_release_tests_compile() {
	cargo check --release --workspace --all-targets || return 1
	echo "Test modules excluded under not(debug_assertions) (compiled only in debug):"
	python3 scripts/check_seams.py --list-excluded-test-modules
}

# Invoked through step below.
# shellcheck disable=SC2329
run_release_seams_inert() {
	cargo build --release --locked -p mare-cli --bin mare || return 1
	python3 scripts/check_seams.py --verify-release "$target_dir/release/$mare_bin_name"
}

cleanup_faux_target() {
	[ -n "${faux_target:-}" ] || return 0
	if ! rm -rf "$faux_target"; then
		echo "accept: failed to remove faux target dir: $faux_target" >&2
		return 1
	fi
	rm -f "$work/faux_target"
	faux_target=""
	return 0
}

# Invoked through step below.
# shellcheck disable=SC2329
run_release_faux_absent() {
	python3 scripts/check_seams.py --verify-faux-absent "$target_dir/release/$mare_bin_name" || return 1
	# Register the deterministic path atomically before creating the directory so
	# cleanup_accept removes it even if SIGINT/SIGTERM lands right after mkdir.
	# Never register or delete a path that already existed before mkdir.
	faux_target="$target_dir/faux-target.${work##*/mare-accept.}"
	if [ -e "$faux_target" ] || [ -L "$faux_target" ]; then
		echo "accept: faux target path already exists: $faux_target" >&2
		faux_target=""
		return 1
	fi
	if ! { printf '%s\n' "$faux_target" >"$work/faux_target.tmp" && mv "$work/faux_target.tmp" "$work/faux_target"; }; then
		rm -f "$work/faux_target.tmp"
		faux_target=""
		return 1
	fi
	if ! mkdir "$faux_target"; then
		rm -f "$work/faux_target"
		faux_target=""
		return 1
	fi
	step_rc=0
	if ! CARGO_TARGET_DIR="$faux_target" cargo build --release --locked -p mare-cli --bin mare --features faux; then
		step_rc=1
	elif ! python3 scripts/check_seams.py --verify-faux-present "$faux_target/release/$mare_bin_name"; then
		step_rc=1
	elif python3 scripts/check_seams.py --verify-faux-absent "$faux_target/release/$mare_bin_name" >/dev/null 2>&1; then
		echo "accept: --verify-faux-absent unexpectedly passed on faux-enabled binary" >&2
		step_rc=1
	fi
	cleanup_faux_target || step_rc=1
	return "$step_rc"
}

# Invoked through step below.
# shellcheck disable=SC2329
run_debug_seams_active() {
	cargo build --locked -p mare-cli --bin mare || return 1
	python3 scripts/check_seams.py --verify-debug "$target_dir/debug/$mare_bin_name"
}

if [ "$accept_mode" = "release" ]; then
	step "release tests compile" run_release_tests_compile
	step "release seams inert" run_release_seams_inert
	step "release faux absent" run_release_faux_absent
	step "debug seams active" run_debug_seams_active
fi

step "temporary-file cleanup" check_tmp_leaks

case "$(uname -s)" in
	MINGW*|MSYS*|CYGWIN*|Windows_NT) na "python inventory" "linux/macos only" ;;
	*)
		step "python inventory selftest" python3 scripts/check_python.py --self-test
		step "python inventory" python3 scripts/check_python.py
		;;
esac

case "$spec_platform" in
	linux|macos)
		step "spec rules" sh -c 'python3 scripts/check_spec_rules.py --self-test && python3 scripts/check_spec_rules.py --table "'"$table"'" --platform "'"$spec_platform"'" --mode "'"$accept_mode"'"'
		;;
	*)
		na "spec rules" "linux/macos only"
		;;
esac

if [ -n "$steps_filter" ] && [ ! -s "$table" ]; then
	echo "accept: --steps matched no known steps: $steps_filter" >&2
	exit 2
fi

total=$(($(date +%s) - t_all))
if [ "$failed" -ne 0 ]; then
	verdict=FAIL
elif [ -n "$steps_filter" ] || [ "$partial" -ne 0 ]; then
	verdict=PARTIAL
else
	verdict=PASS
fi
{
	echo "<!-- accept-section-begin -->"
	echo "## $platform @ $host ($accept_mode): $verdict"
	echo
	echo "- git: \`$sha\`$dirty"
	echo "- started: $started, total ${total}s"
	[ -n "$tools_line" ] && echo "- tools: $tools_line"
	echo "- tests: ${nextest_line:-n/a}"
	echo "- sandbox: $sandbox_line"
	echo "- doctests: ${doc_line:-n/a}"
	echo
	echo "| step | result | duration |"
	echo "|---|---|---|"
	cat "$table"
	echo
	if [ -s "$work/triage" ]; then
		sed 's/^## /### /' "$work/triage"
		echo
	fi
	echo "<!-- accept-section-end -->"
} >"$work/section"

cat "$work/section" >>"$report"
echo
cat "$work/section"
echo "appended to $report"
if [ "$failed" -ne 0 ]; then
	exit "$failed"
fi
if [ "$accept_mode" = "release" ] && [ "$verdict" = "PARTIAL" ]; then
	echo "accept: release mode requires PASS (refusing PARTIAL verdict)" >&2
	exit 1
fi
exit 0
