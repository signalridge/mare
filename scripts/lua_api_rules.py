"""Boundary import, public-event, and preset private-API audit rules for Lua plugins."""

from __future__ import annotations

import re
import subprocess
from collections import Counter
from pathlib import Path

from lua_api_runner import ROOT, ast_grep_matches


CTX_RECEIVER = re.compile(r"(?:ctx|caller|scope|owner|sub|self\.ctx|D\.ctx)")


BOUNDARY_IDENTS = (
    "require",
    "rawget",
    "rawset",
    "load",
    "loadstring",
    "_G",
    "_ENV",
    "package",
)


def _unwrap_parens(expr: str) -> str:
    expr = expr.strip()
    while expr.startswith("(") and expr.endswith(")"):
        depth = 0
        wrapped = True
        for index, ch in enumerate(expr):
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0 and index < len(expr) - 1:
                    wrapped = False
                    break
        if not wrapped or depth != 0:
            break
        expr = expr[1:-1].strip()
    return expr


def module_violations(workspace: Path, owner: str) -> list[dict]:
    """Check imports and dynamic/raw loader bypasses with ast-grep's Lua parser."""
    public = {
        match[1]
        for path in (workspace / "types").rglob("*.lua")
        for match in re.finditer(r"(?m)^---@meta\s+([\w.-]+)", path.read_text())
        if match[1] != "_"
    }
    sources = [str(path.relative_to(workspace)) for path in workspace.glob("*.lua")]
    sources += [
        str(path.relative_to(workspace)) for path in (workspace / "lua").rglob("*.lua")
    ]
    if not sources:
        return []

    def parsed(pattern: str, selector: str | None = None) -> list[dict]:
        command = [
            "ast-grep",
            "run",
            "--lang",
            "lua",
            "--pattern",
            pattern,
            "--json=compact",
        ]
        if selector:
            command += ["--selector", selector]
        result = subprocess.run(
            [*command, *sources],
            cwd=workspace,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "Lua import parser")

    def scanned(rules_yaml: str) -> list[dict]:
        result = subprocess.run(
            ["ast-grep", "scan", "--inline-rules", rules_yaml, "--json=compact", *sources],
            cwd=workspace,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "Lua AST scanner")

    blocks_by_file: dict[str, list[tuple[int, int]]] = {}
    for match in scanned("id: block\nlanguage: lua\nrule:\n  kind: block"):
        offset = match["range"]["byteOffset"]
        blocks_by_file.setdefault(match["file"], []).append(
            (offset["start"], offset["end"])
        )

    local_load_scopes: dict[str, list[tuple[int, int]]] = {}
    for pattern in (
        "local function load($$$ARGS) $$$BODY end",
        "local load = function($$$ARGS) $$$BODY end",
    ):
        for match in parsed(pattern):
            rel = match["file"]
            offset = match["range"]["byteOffset"]
            decl_start, decl_end = offset["start"], offset["end"]
            enclosing = [
                (b_start, b_end)
                for b_start, b_end in blocks_by_file.get(rel, ())
                if b_start <= decl_start and decl_end <= b_end
            ]
            if enclosing:
                _, scope_end = min(enclosing, key=lambda span: span[1] - span[0])
            else:
                scope_end = (workspace / rel).stat().st_size
            local_load_scopes.setdefault(rel, []).append((decl_start, scope_end))

    calls = parsed("require $ARG")
    direct = {(match["file"], match["range"]["byteOffset"]["start"]) for match in calls}
    errors: list[dict] = []
    reported_positions: set[tuple[str, int, int]] = set()

    def add_error(rel: str, start: dict, message: str) -> None:
        pos = (rel, start["line"] + 1, start["column"] + 1)
        if pos in reported_positions:
            return
        reported_positions.add(pos)
        errors.append(
            {
                "file": Path(rel),
                "line": pos[1],
                "column": pos[2],
                "message": message,
            }
        )

    for match in parsed("$TABLE[$KEY]", "bracket_index_expression"):
        table = _unwrap_parens(match["metaVariables"]["single"].get("TABLE", {}).get("text", ""))
        if table in {"_ENV", "_G"}:
            add_error(
                match["file"],
                match["range"]["start"],
                "dynamic global/loader access via _G/_ENV is forbidden",
            )
        elif table == "package":
            add_error(
                match["file"],
                match["range"]["start"],
                "dynamic loader access via package is forbidden",
            )

    # Plugin Lua never reads the root context (dsh's rule, docs/defensive-patterns/general.md):
    # a plugin that needs to see every scope registers with `{ global = true }`. Only ctx-like
    # receivers are checked; kernel Lua (crates/mare-kernel/lua) is outside this audit.
    for pattern, selector in [("$TABLE.root", "dot_index_expression"), ("$TABLE[$KEY]", "bracket_index_expression")]:
        for match in parsed(pattern, selector):
            variables = match["metaVariables"]["single"]
            table = _unwrap_parens(variables.get("TABLE", {}).get("text", ""))
            if selector == "bracket_index_expression" and variables.get("KEY", {}).get("text") not in {'"root"', "'root'"}:
                continue
            if CTX_RECEIVER.fullmatch(table):
                add_error(
                    match["file"],
                    match["range"]["start"],
                    "plugin code must not read the root context (ctx.root); observe every scope with { global = true }",
                )

    for name in BOUNDARY_IDENTS:
        fields: set[tuple[str, int]] = set()
        for pattern, selector, at_end in [
            (f"$TABLE.{name}", "dot_index_expression", True),
            (f"$TABLE:{name}()", "method_index_expression", True),
            (f"{{{name} = $VALUE}}", "field", False),
        ]:
            for match in parsed(pattern, selector):
                table = match["metaVariables"]["single"].get("TABLE", {}).get("text", "")
                if _unwrap_parens(table) in {"_ENV", "_G", "package"}:
                    continue
                offset = match["range"]["byteOffset"]
                fields.add(
                    (
                        match["file"],
                        offset["end"] - len(name) if at_end else offset["start"],
                    )
                )
        for match in parsed(name, "identifier"):
            rel = match["file"]
            byte_start = match["range"]["byteOffset"]["start"]
            if (rel, byte_start) in fields:
                continue
            if name == "require":
                if (rel, byte_start) in direct:
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "require must be a direct checked call; storing/passing the loader cannot be resolved",
                )
            elif name in {"rawget", "rawset"}:
                add_error(
                    rel,
                    match["range"]["start"],
                    "rawget/rawset bypasses public API type and metatable checks",
                )
            elif name in {"load", "loadstring"}:
                if name == "load" and (
                    owner == "lua-console"
                    or any(
                        s <= byte_start <= e for s, e in local_load_scopes.get(rel, ())
                    )
                ):
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic code loading via load/loadstring is forbidden",
                )
            elif name in {"_G", "_ENV"}:
                if owner == "lua-console" and name == "_ENV":
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic global/loader access via _G/_ENV is forbidden",
                )
            elif name == "package":
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic loader access via package is forbidden",
                )

    for match in calls:
        argument = _unwrap_parens(match["metaVariables"]["single"]["ARG"]["text"])
        literal = re.fullmatch(r"(['\"])([\w.-]+)\1", argument)
        long_literal = re.fullmatch(r"\[(=*)\[([\w.-]+)\]\1\]", argument)
        module = literal[2] if literal else long_literal[2] if long_literal else None
        owned = module is not None and (
            module == owner or module.startswith(owner + ".")
        )
        exists = False
        if owned:
            path = workspace / "lua" / module.replace(".", "/")
            exists = path.with_suffix(".lua").is_file() or (path / "init.lua").is_file()
        if module in public or (owned and exists):
            continue
        add_error(
            match["file"],
            match["range"]["start"],
            f"undeclared import {module!r}" if module else "unresolved dynamic import",
        )
    return errors


PROTOCOL_EVENT_REGISTRY = ROOT / "crates/mare-protocol/src/event_registry.rs"


# a bare cordis dispatch (a call through `ctx.bus` is the entry, §14.12 ①)
BARE_DISPATCH_MODES = {"emit", "emit_checked", "serial", "parallel", "bail", "waterfall", "waterfall_checked"}


def public_events() -> set[str]:
    """The public event list (mare-protocol protocol_events!): the one source of publicity."""
    text = PROTOCOL_EVENT_REGISTRY.read_text()
    start = text.find("protocol_events! {")
    if start == -1:
        raise ValueError(f"cannot find protocol_events! in {PROTOCOL_EVENT_REGISTRY}")
    return set(re.findall(r'^\s*"([^"]+)"\s*=>\s*[A-Za-z0-9_]+\(', text[start:], re.M))


def string_literal(text: str) -> str | None:
    """The value of a Lua short or long string literal, else None (an expression)."""
    if len(text) >= 2 and text[0] == text[-1] and text[0] in "'\"":
        return text[1:-1]
    long = re.fullmatch(r"\[(=*)\[(.*)\]\1\]", text, re.DOTALL)
    return long[2] if long else None


def public_event_violations(
    files: list[Path], public: set[str], root: Path = ROOT
) -> list[str]:
    """ck2-interface §14.12 ①: a plugin emits a public mare event through `ctx.bus` (the Rust entry:
    taps, blocked turns, the record), never with a bare cordis dispatch.
    Method calls are read with ast-grep (comments, quote styles and line breaks are the parser's)."""
    if not files:
        return []
    errors: list[tuple[tuple[str, int, int], str]] = []
    seen: set[tuple[str, int, int]] = set()
    for pattern in ("$R:$M($E, $$$A)", "$R:$M($E)"):
        result = subprocess.run(
            [
                "ast-grep",
                "run",
                "--lang",
                "lua",
                "--pattern",
                pattern,
                "--json=compact",
                *map(str, files),
            ],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        for match in ast_grep_matches(
            result.returncode, result.stdout, result.stderr, "public-event scanner"
        ):
            single = match["metaVariables"]["single"]
            receiver, mode = single["R"]["text"], single["M"]["text"]
            event = string_literal(single["E"]["text"])
            start = match["range"]["start"]
            key = (match["file"], start["line"], start["column"])
            if key in seen or mode not in BARE_DISPATCH_MODES or event is None:
                continue
            seen.add(key)
            is_bus = receiver.split(".")[-1] == "bus" or re.search(
                r''':get\s*\(\s*(["'])bus\1\s*\)\s*$''', receiver
            )
            if not is_bus and event in public:
                path = Path(match["file"])
                path = path if path.is_absolute() else root / path
                position = (str(path.relative_to(root)), start["line"], start["column"])
                errors.append(
                    (
                        position,
                        (
                            f"{position[0]}:{start['line'] + 1}:{start['column'] + 1}: public-event: "
                            f"`{event}` is a public event: emit it through ctx.bus:{mode}, "
                            f"not a bare cordis dispatch (it would miss the taps)"
                        ),
                    )
                )
    return [message for _, message in sorted(errors)]


def preset_private_api_counts(root: Path) -> Counter[str]:
    files = sorted(
        path.relative_to(root)
        for directory in ("crates/mare-plugin/preset", "crates/mare-config/preset")
        for path in (root / directory).glob("*.lua")
    )
    if not files:
        return Counter()
    counts: Counter[str] = Counter()
    for pattern, selector in (
        ("$TABLE.$FIELD", "dot_index_expression"),
        ("$TABLE:$FIELD()", "method_index_expression"),
        ("$TABLE[$KEY]", "bracket_index_expression"),
        ("rawget($TABLE, $KEY)", None),
        ("rawset($TABLE, $KEY, $VALUE)", None),
    ):
        command = ["ast-grep", "run", "--lang", "lua", "--pattern", pattern, "--json=compact"]
        if selector:
            command += ["--selector", selector]
        result = subprocess.run(
            [*command, *map(str, files)],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        matches = ast_grep_matches(result.returncode, result.stdout, result.stderr, "preset private API scanner")
        for match in matches:
            variables = match["metaVariables"]["single"]
            table = _unwrap_parens(variables.get("TABLE", {}).get("text", ""))
            if table not in {"ui", "mare"}:
                continue
            if "KEY" in variables:
                key = preset_lua_string(variables["KEY"]["text"])
            else:
                key = variables.get("FIELD", {}).get("text", "")
            if key and key.startswith("_"):
                counts[f"{Path(match['file']).as_posix()}:{table}.{key}"] += 1
    return counts


def preset_lua_string(text: str) -> str | None:
    value = string_literal(text)
    if value is None or text.startswith("["):
        return value

    def unescape(match: re.Match[str]) -> str:
        escape = match[1]
        if escape.isdecimal():
            return chr(int(escape))
        if escape.startswith("x"):
            return chr(int(escape[1:], 16))
        if escape.startswith("u{"):
            return chr(int(escape[2:-1], 16))
        if escape.startswith("z"):
            return ""
        return {"a": "\a", "b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t", "v": "\v"}.get(escape, escape)

    return re.sub(r"\\(\d{1,3}|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|z\s*|\r?\n|.)", unescape, value)


def read_git_baseline_text(root: Path, rel_path: Path, base_ref: str) -> str:
    """Resolve `base_ref` in `root` and return `rel_path`'s content at that commit."""
    rev = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--verify", f"{base_ref}^{{commit}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if rev.returncode != 0 or not rev.stdout.strip():
        detail = rev.stderr.strip() or "not a valid commit"
        raise ValueError(f"invalid --base git ref {base_ref!r}: {detail}")
    base_sha = rev.stdout.strip()
    posix_rel = rel_path.as_posix()
    show = subprocess.run(
        ["git", "-C", str(root), "show", f"{base_sha}:{posix_rel}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if show.returncode != 0:
        detail = show.stderr.strip() or f"missing `{posix_rel}`"
        raise ValueError(f"cannot read {posix_rel} at --base {base_ref} ({base_sha[:8]}): {detail}")
    return show.stdout


def baseline_growth_errors(
    current: dict[str, int] | Counter[str],
    base: dict[str, int] | Counter[str],
    base_ref: str,
    label: str,
) -> list[str]:
    """Fail when total baseline entries or any individual entry grew relative to `base_ref`."""
    errors: list[str] = []
    cur_total = sum(current.values())
    base_total = sum(base.values())
    if cur_total > base_total:
        errors.append(
            f"{label} baseline grew vs --base {base_ref}: total {cur_total} > base {base_total}"
        )
    for key in sorted(current.keys()):
        cur_n = current[key]
        base_n = base.get(key, 0)
        if cur_n > base_n:
            errors.append(
                f"{label} baseline entry grew vs --base {base_ref} for {key}: current {cur_n}, base {base_n}"
            )
    return errors


def parse_preset_private_api_baseline(text: str, label: object) -> dict[str, int]:
    lines = text.splitlines()
    if lines != sorted(lines):
        raise ValueError(f"{label} must contain sorted file:name:count entries")
    baseline: dict[str, int] = {}
    for line in lines:
        key, sep, count = line.rpartition(":")
        if not sep or ":" not in key or not count.isdecimal() or int(count) < 1 or key in baseline:
            raise ValueError(f"invalid preset private API baseline entry in {label}: {line!r}")
        baseline[key] = int(count)
    return baseline


def _split_origin(rel_path: str, symbol: str, base: dict[str, int]) -> str | None:
    """Return `<stem>.lua:<symbol>` when `rel_path` is a `<stem>_<part>.lua` split of a base file."""
    if any(k.startswith(f"{rel_path}:") for k in base) or not rel_path.endswith(".lua"):
        return None
    directory, _, name = rel_path.rpartition("/")
    stem = name[:-4]
    idx = stem.find("_")
    best: str | None = None
    while idx != -1:
        parent = f"{directory}/{stem[:idx]}.lua" if directory else f"{stem[:idx]}.lua"
        candidate = f"{parent}:{symbol}"
        if candidate in base:
            best = candidate
        idx = stem.find("_", idx + 1)
    return best


def preset_private_api_growth_errors(
    current: dict[str, int],
    base: dict[str, int],
    base_ref: str,
) -> list[str]:
    """Fail when baseline entries grow vs `base_ref`, allowing zero-growth `<stem>_*.lua` splits."""
    errors: list[str] = []
    cur_total, base_total = sum(current.values()), sum(base.values())
    if cur_total > base_total:
        errors.append(
            f"preset private API baseline grew vs --base {base_ref}: total {cur_total} > base {base_total}"
        )
    split_origins: dict[str, str] = {}
    family_totals: Counter[str] = Counter(current)
    for key, cur_n in current.items():
        if cur_n <= base.get(key, 0):
            continue
        rel_path, _, symbol = key.partition(":")
        origin = _split_origin(rel_path, symbol, base)
        if origin is not None:
            split_origins[key] = origin
            family_totals[origin] += cur_n
    for key in sorted(current.keys()):
        cur_n, base_n = current[key], base.get(key, 0)
        if cur_n <= base_n:
            continue
        origin = split_origins.get(key)
        if origin is not None and current.get(origin, 0) <= base[origin] and family_totals[origin] <= base[origin]:
            continue
        errors.append(
            f"preset private API baseline entry grew vs --base {base_ref} for {key}: current {cur_n}, base {base_n}"
        )
    return errors


def preset_private_api_violations(root: Path, base: str | None = None) -> list[str]:
    actual = preset_private_api_counts(root)
    rel = Path("scripts/baselines/preset-private-api.txt")
    path = root / rel
    baseline = parse_preset_private_api_baseline(path.read_text(encoding="utf-8"), path)
    errors = []
    if base is not None:
        base_text = read_git_baseline_text(root, rel, base)
        base_counts = parse_preset_private_api_baseline(base_text, f"{base}:{rel.as_posix()}")
        errors.extend(preset_private_api_growth_errors(baseline, base_counts, base))
    for key in sorted(actual.keys() | baseline.keys()):
        expected = baseline.get(key, 0)
        if actual[key] > expected:
            errors.append(f"new preset private API {key}: found {actual[key]}, baseline {expected}")
        elif actual[key] < expected:
            errors.append(f"stale preset private API baseline {key}: found {actual[key]}, baseline {expected}")
    return errors
