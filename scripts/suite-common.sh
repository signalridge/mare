#!/usr/bin/env bash
# Shared helpers for external suite runners (cordis-suite.sh, plugins-suite.sh).

resolve_mare_bin() {
	local repo_root="$1"
	local arg="${2:-}"
	local mare_bin="${arg:-${MARE_BIN:-$repo_root/target/debug/mare}}"
	[[ -x "$mare_bin" ]] || {
		echo "mare binary not found: $mare_bin" >&2
		exit 2
	}
	case "$mare_bin" in
		/* | [A-Za-z]:/* | [A-Za-z]:\\*) ;;
		*) mare_bin="$(cd -- "$(dirname -- "$mare_bin")" && pwd)/$(basename -- "$mare_bin")" ;;
	esac
	printf '%s\n' "$mare_bin"
}

resolve_companion_repo() {
	local repo_root="$1"
	local env_name="$2"
	local src="$3"
	local repo_name="$4"
	if [[ -z "$src" ]]; then
		local candidate
		for candidate in "$repo_root/../$repo_name" "$(ghq root 2>/dev/null || echo /nonexistent)/github.com/signalridge/$repo_name"; do
			[[ -e "$candidate/.git" ]] && {
				src="$candidate"
				break
			}
		done
	fi
	[[ -n "$src" && -e "$src/.git" ]] || {
		echo "$repo_name repository not found; set $env_name" >&2
		exit 2
	}
	printf '%s\n' "$src"
}
