#!/usr/bin/env bash
# Run mare-plugins' specs, API rules and strict LuaLS typecheck against this tree's mare binary
# and types directory. Needs a mare-plugins checkout ($MARE_PLUGINS_REPO, ../mare-plugins, or ghq),
# so it is not part of `just test`. Usage: scripts/plugins-suite.sh [mare binary]
set -euo pipefail
repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=suite-common.sh
source "$repo_root/scripts/suite-common.sh"

mare_bin="$(resolve_mare_bin "$repo_root" "${1:-}")"
src="$(resolve_companion_repo "$repo_root" MARE_PLUGINS_REPO "${MARE_PLUGINS_REPO:-}" mare-plugins)"
types="$repo_root/crates/mare-plugin/preset/types"

if [[ -n "${MARE_PLUGINS_REF:-}" ]]; then
	archive_ref="$MARE_PLUGINS_REF"
	display_ref="$MARE_PLUGINS_REF"
else
	tag="$(
		GIT_TERMINAL_PROMPT=0 git -C "$src" ls-remote --tags origin |
			python3 -c '
import functools, re, sys

SEMVER = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)

def parse(tag):
    m = SEMVER.match(tag.lstrip("v"))
    if not m:
        return None
    pre = m.group(4)
    if pre is not None:
        parts = pre.split(".")
        for p in parts:
            if p.isascii() and p.isdigit() and len(p) > 1 and p.startswith("0"):
                return None
    else:
        parts = None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)), parts, tag)

def cmp_pre(a, b):
    if a is None and b is None:
        return 0
    if a is None:
        return 1
    if b is None:
        return -1
    for x, y in zip(a, b):
        if x == y:
            continue
        xn, yn = x.isascii() and x.isdigit(), y.isascii() and y.isdigit()
        if xn and yn:
            return -1 if int(x) < int(y) else 1
        if xn != yn:
            return -1 if xn else 1
        return -1 if x < y else 1
    return (len(a) > len(b)) - (len(a) < len(b))

def cmp_ver(a, b):
    for i in range(3):
        if a[i] != b[i]:
            return -1 if a[i] < b[i] else 1
    c = cmp_pre(a[3], b[3])
    if c:
        return c
    return (a[4] > b[4]) - (a[4] < b[4])

tags = set()
for line in sys.stdin:
    parts = line.strip().split("\t", 1)
    if len(parts) == 2 and parts[1].startswith("refs/tags/"):
        tags.add(parts[1][len("refs/tags/"):].removesuffix("^{}"))
parsed = [v for v in (parse(t) for t in tags) if v is not None]
if not parsed:
    sys.exit(1)
parsed.sort(key=functools.cmp_to_key(cmp_ver))
print(parsed[-1][4])
'
	)" || {
		echo "could not resolve newest semver tag from origin in $src; set MARE_PLUGINS_REF to override" >&2
		exit 2
	}
	if ! git -C "$src" rev-parse --verify "refs/tags/${tag}^{commit}" >/dev/null 2>&1; then
		echo "mare-plugins tag $tag is not in $src; run: git -C $src fetch --tags" >&2
		exit 2
	fi
	archive_ref="refs/tags/$tag"
	display_ref="$tag"
fi

commit="$(git -C "$src" rev-parse --verify "${archive_ref}^{commit}")"
tmp_root="${MARE_TMPDIR:-${TMPDIR:-${TEMP:-${TMP:-/tmp}}}}"
tmp="$(mktemp -d "$tmp_root/mare-plugins-suite.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT INT TERM
# Use a detached shared clone rather than git archive so specs that need a git worktree pass
# without modifying $src (no worktree registration) or running hooks/prompts.
GIT_TERMINAL_PROMPT=0 git -c core.hooksPath=/dev/null clone --quiet --shared --no-checkout -- "$src" "$tmp/src"
GIT_TERMINAL_PROMPT=0 git -C "$tmp/src" -c core.hooksPath=/dev/null checkout --quiet --detach "$commit"
cd "$tmp/src"
echo "plugins-suite: mare-plugins ${display_ref} (${commit})"
TMPDIR="$tmp" MARE_BIN="$mare_bin" ./tests/run-specs.sh
python3 scripts/lua_api_rules.py --types-dir "$types"
python3 scripts/lua_typecheck.py --types-dir "$types" --require-types
