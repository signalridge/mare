#!/usr/bin/env bash
# Vendor cordis-lua into crates/mare-kernel/lua/cordis/ (batch-10 CK-0 T4).
#
#   scripts/vendor-cordis.sh <ref>     copy lua/cordis/ of cordis-lua at <ref>, its LICENSE and
#                                      NOTICE, and record <ref> and its commit in VENDOR
#   scripts/vendor-cordis.sh --check   verify the copy against the recorded ref and commit
#
# <ref> is a tag (v0.2.0), branch or commit of the cordis-lua repository at $CORDIS_LUA_REPO
# (default: ../cordis-lua next to this repository, else the ghq location). The copy is
# byte-for-byte; lua/cordis/host/ (the reference scheduler for cordis-lua's own tests) is not
# vendored: inside mare the host is mare's own.
#
# --check needs that repository, so it is a separate provenance step (`just vendor-check`), not
# part of the default tests: the vendored files are in this repository and run without it.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
lua_dir="$repo_root/crates/mare-kernel/lua"
dest="$lua_dir/cordis"
vendor_file="$lua_dir/cordis/VENDOR"

src="${CORDIS_LUA_REPO:-}"
if [[ -z "$src" ]]; then
	for candidate in "$repo_root/../cordis-lua" "$(ghq root 2>/dev/null || echo /nonexistent)/github.com/signalridge/cordis-lua"; do
		if [[ -d "$candidate/.git" ]]; then
			src="$candidate"
			break
		fi
	done
fi
[[ -n "$src" && -d "$src/.git" ]] || {
	echo "cordis-lua repository not found; set CORDIS_LUA_REPO" >&2
	exit 2
}

# <commit> <outdir>: what the vendored directory must contain for <commit>
export_commit() {
	local commit="$1" out="$2"
	mkdir -p "$out"
	git -C "$src" archive "$commit" lua/cordis LICENSE NOTICE | tar -x -C "$out"
	rm -rf "$out/lua/cordis/host"
	mv "$out/LICENSE" "$out/lua/cordis/LICENSE"
	mv "$out/NOTICE" "$out/lua/cordis/NOTICE"
}

vendor_text() { # <ref> <commit>
	printf 'repo https://github.com/signalridge/cordis-lua\nref %s\ncommit %s\n' "$1" "$2"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

if [[ "${1:-}" == "--check" ]]; then
	[[ -f "$vendor_file" ]] || {
		echo "missing $vendor_file" >&2
		exit 1
	}
	ref="$(sed -n 's/^ref //p' "$vendor_file")"
	commit="$(sed -n 's/^commit //p' "$vendor_file")"
	[[ -n "$ref" && -n "$commit" ]] || {
		echo "$vendor_file lacks ref or commit" >&2
		exit 1
	}
	# the recorded ref must still name the recorded commit (a moved tag or an edited ref fails)
	resolved="$(git -C "$src" rev-parse --verify --quiet "$ref^{commit}" || true)"
	if [[ "$resolved" != "$commit" ]]; then
		echo "VENDOR ref $ref resolves to ${resolved:-nothing}, not the recorded commit $commit" >&2
		exit 1
	fi
	export_commit "$commit" "$tmp"
	vendor_text "$ref" "$commit" >"$tmp/lua/cordis/VENDOR"
	if diff -r "$tmp/lua/cordis" "$dest" >/dev/null; then
		echo "crates/mare-kernel/lua/cordis matches cordis-lua $ref ($commit)"
	else
		echo "crates/mare-kernel/lua/cordis differs from cordis-lua $ref ($commit):" >&2
		diff -r "$tmp/lua/cordis" "$dest" >&2 || true
		exit 1
	fi
	exit 0
fi

ref="${1:?usage: vendor-cordis.sh <ref> | --check}"
commit="$(git -C "$src" rev-parse --verify "$ref^{commit}")"
export_commit "$commit" "$tmp"
vendor_text "$ref" "$commit" >"$tmp/lua/cordis/VENDOR"
rm -rf "$dest"
mkdir -p "$lua_dir"
cp -R "$tmp/lua/cordis" "$dest"
echo "vendored cordis-lua $ref ($commit) into crates/mare-kernel/lua/cordis"
