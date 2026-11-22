#!/usr/bin/env python3
"""Check registered test seams in product code and verify release binaries."""

import argparse
import base64
import http.server
import json
import os
import pathlib
import queue
import re
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest

DEFAULT_CONFIG = ".config/seams.toml"
SCAN_ROOT = "crates"
MARE_TEST_RE = re.compile(r"\bMARE_TEST_[A-Z0-9_]+\b")


def is_test_path(rel_posix: str) -> bool:
    parts = rel_posix.split("/")
    if any(p == "tests" or p.endswith("_tests") for p in parts[:-1]):
        return True
    name = parts[-1]
    return name == "tests.rs" or name.endswith("_tests.rs")


def strip_cfg_test_blocks(lines: list[str]) -> list[tuple[int, str]]:
    """Return (1-based line_no, line) excluding #[cfg(test)] / #[cfg(all(test, ...))] items."""
    out: list[tuple[int, str]] = []
    skip_attr = False
    brace_depth = 0
    in_test_block = False

    for idx, line in enumerate(lines, start=1):
        stripped = line.strip()
        if not in_test_block:
            if re.match(r"^#\[cfg\((test|all\([^)]*\btest\b[^)]*\))\)\]", stripped):
                skip_attr = True
                continue
            if skip_attr:
                if stripped.startswith("#[") or stripped == "":
                    continue
                if "{" in line:
                    brace_depth = line.count("{") - line.count("}")
                    in_test_block = brace_depth > 0
                    skip_attr = False
                    continue
                if stripped.endswith(";"):
                    skip_attr = False
                    continue
                # Multi-line signature before '{'
                continue
            out.append((idx, line))
        else:
            brace_depth += line.count("{") - line.count("}")
            if brace_depth <= 0:
                in_test_block = False
                brace_depth = 0
    return out


def strip_line_comment(line: str) -> str:
    """Strip trailing // comments outside string literals (best-effort)."""
    in_str = False
    escape = False
    for i, ch in enumerate(line):
        if escape:
            escape = False
            continue
        if ch == "\\" and in_str:
            escape = True
            continue
        if ch == '"':
            in_str = not in_str
            continue
        if not in_str and ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            return line[:i]
    return line


def _split_top_level_args(s: str) -> list[str]:
    args: list[str] = []
    depth = 0
    in_str = False
    escape = False
    start = 0
    for i, ch in enumerate(s):
        if escape:
            escape = False
            continue
        if ch == "\\" and in_str:
            escape = True
            continue
        if ch == '"':
            in_str = not in_str
            continue
        if in_str:
            continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "," and depth == 0:
            part = s[start:i].strip()
            if part:
                args.append(part)
            start = i + 1
    tail = s[start:].strip()
    if tail:
        args.append(tail)
    return args


def eval_cfg(
    expr: str,
    *,
    debug_assertions: bool,
    feature_faux: bool | None = None,
    cfg_test: bool | None = False,
) -> bool | None:
    """Evaluate a Rust cfg(...) predicate under given flags. Returns None if unknown."""
    s = expr.strip()
    if not s:
        return None
    if s == "debug_assertions":
        return debug_assertions
    if s == "test":
        return cfg_test
    if re.fullmatch(r'feature\s*=\s*"faux"', s):
        return feature_faux
    for op in ("not", "all", "any"):
        prefix = f"{op}("
        if s.startswith(prefix) and s.endswith(")"):
            # Verify outer parens match each other
            depth = 0
            in_str = False
            escape = False
            matched_end = -1
            for i, ch in enumerate(s):
                if escape:
                    escape = False
                    continue
                if ch == "\\" and in_str:
                    escape = True
                    continue
                if ch == '"':
                    in_str = not in_str
                    continue
                if in_str:
                    continue
                if ch == "(":
                    depth += 1
                elif ch == ")":
                    depth -= 1
                    if depth == 0:
                        matched_end = i
                        break
            if matched_end == len(s) - 1:
                inner = s[len(prefix) : -1]
                args = _split_top_level_args(inner)
                if op == "not":
                    if len(args) != 1:
                        return None
                    v = eval_cfg(
                        args[0],
                        debug_assertions=debug_assertions,
                        feature_faux=feature_faux,
                        cfg_test=cfg_test,
                    )
                    return None if v is None else (not v)
                vals = [
                    eval_cfg(
                        a,
                        debug_assertions=debug_assertions,
                        feature_faux=feature_faux,
                        cfg_test=cfg_test,
                    )
                    for a in args
                ]
                if op == "all":
                    if any(v is False for v in vals):
                        return False
                    if all(v is True for v in vals):
                        return True
                    return None
                if op == "any":
                    if any(v is True for v in vals):
                        return True
                    if all(v is False for v in vals):
                        return False
                    return None
    return None


def _cfg_excludes_release(pred: str, test_feature: str | None = None) -> bool:
    if test_feature:
        pred = re.sub(r'feature\s*=\s*"' + re.escape(test_feature) + r'"', 'test', pred)
    return eval_cfg(pred, debug_assertions=False, cfg_test=False) is False


def _cfg_excludes_non_faux_release(pred: str) -> bool:
    return eval_cfg(pred, debug_assertions=False, feature_faux=False, cfg_test=False) is False


def _scan_rust_scopes_to_target(
    text: str,
    target_line: int,
    target_col: int | None = None,
) -> tuple[list[list[str]], list[str], list[str]]:
    """Scan Rust source up to (target_line, target_col) tracking enclosing #[cfg] and cfg!().

    Returns (scope_stack_cfgs, pending_attrs_cfgs, stmt_cfg_bangs).
    """
    n = len(text)
    i = 0
    line = 1
    col = 0
    scope_stack: list[list[str]] = [[]]
    pending_attrs: list[str] = []
    header_cfgs: list[str] = []
    stmt_cfgs: list[str] = []
    paren_depth = 0
    bracket_depth = 0

    def at_target() -> bool:
        if line > target_line:
            return True
        return line == target_line and target_col is not None and col >= target_col

    def advance(count: int = 1) -> None:
        nonlocal i, line, col
        for _ in range(count):
            if i >= n:
                return
            if text[i] == "\n":
                line += 1
                col = 0
            else:
                col += 1
            i += 1

    def read_balanced(open_ch: str, close_ch: str) -> str:
        """Assuming text[i] == open_ch, read until matching close_ch and return inner text."""
        assert text[i] == open_ch
        advance()
        start_buf: list[str] = []
        depth = 1
        in_str = False
        escape = False
        while i < n and depth > 0:
            ch = text[i]
            if escape:
                start_buf.append(ch)
                escape = False
                advance()
                continue
            if ch == "\\" and in_str:
                start_buf.append(ch)
                escape = True
                advance()
                continue
            if ch == '"':
                in_str = not in_str
                start_buf.append(ch)
                advance()
                continue
            if not in_str:
                if ch == open_ch:
                    depth += 1
                elif ch == close_ch:
                    depth -= 1
                    if depth == 0:
                        advance()
                        break
            start_buf.append(ch)
            advance()
        return "".join(start_buf)

    while i < n and not at_target():
        ch = text[i]

        # Line comment
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                advance()
            continue

        # Block comment (nested)
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            advance(2)
            depth = 1
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    advance(2)
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    advance(2)
                else:
                    advance()
            continue

        # Raw string literal r#"..."# / br#"..."# / cr#"..."#
        raw_m = re.match(r'(?:b|c)?r(#*)"', text[i:])
        if raw_m and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            hashes = raw_m.group(1)
            advance(len(raw_m.group(0)))
            closing = '"' + hashes
            while i < n:
                if text[i : i + len(closing)] == closing:
                    advance(len(closing))
                    break
                advance()
            continue

        # Normal string literal "..."
        if ch == '"':
            if at_target():
                break
            advance()
            escape = False
            while i < n:
                c = text[i]
                advance()
                if escape:
                    escape = False
                elif c == "\\":
                    escape = True
                elif c == '"':
                    break
            continue

        # Char literal '...' (avoid lifetimes like 'a)
        if ch == "'" and i + 1 < n and (text[i + 1] == "\\" or (i + 2 < n and text[i + 2] == "'")):
            advance()
            if i < n and text[i] == "\\":
                advance()
            if i < n:
                advance()
            if i < n and text[i] == "'":
                advance()
            continue

        # Attribute #[...] or #![...]
        if ch == "#" and i + 1 < n and (text[i + 1] == "[" or (text[i + 1] == "!" and i + 2 < n and text[i + 2] == "[")):
            is_inner = text[i + 1] == "!"
            advance(2 if is_inner else 1)
            attr_body = read_balanced("[", "]").strip()
            if attr_body.startswith("cfg(") and attr_body.endswith(")"):
                pred = attr_body[4:-1].strip()
                if is_inner:
                    scope_stack[-1].append(pred)
                else:
                    pending_attrs.append(pred)
            continue

        # cfg!(...) macro
        if text[i : i + 5] == "cfg!(" and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            prev_tail = text[:i].rstrip()
            preceded_by_op = prev_tail.endswith(("!", "==", "!=", "^"))
            advance(4)  # stop at '('
            pred = read_balanced("(", ")").strip()
            j = i
            while j < n and (text[j].isspace() or text[j] == ")"):
                j += 1
            followed_by_cmp = text[j : j + 2] in ("==", "!=") or (j < n and text[j] == "^")
            if not preceded_by_op and not followed_by_cmp:
                stmt_cfgs.append(pred)
                header_cfgs.append(pred)
            continue

        if ch == "|" and i + 1 < n and text[i + 1] == "|":
            stmt_cfgs.clear()
            header_cfgs.clear()
            advance(2)
            continue

        if ch == "(":
            paren_depth += 1
        elif ch == ")":
            paren_depth = max(0, paren_depth - 1)
        elif ch == "[":
            bracket_depth += 1
        elif ch == "]":
            bracket_depth = max(0, bracket_depth - 1)
        elif ch == "{":
            scope_stack.append(pending_attrs + header_cfgs)
            pending_attrs = []
            header_cfgs = []
            stmt_cfgs = []
        elif ch == "}":
            if len(scope_stack) > 1:
                scope_stack.pop()
            pending_attrs = []
            header_cfgs = []
            stmt_cfgs = []
        elif ch == ";" and paren_depth == 0 and bracket_depth == 0:
            pending_attrs = []
            header_cfgs = []
            stmt_cfgs = []

        advance()

    return scope_stack, pending_attrs, stmt_cfgs


def has_debug_assertions_guard(
    lines: list[str],
    match_line_1based: int,
    match_col_0based: int | None = None,
    test_feature: str | None = None,
) -> bool:
    """Check if the match site is genuinely gated on debug_assertions (and not not(debug_assertions))."""
    text = "\n".join(lines[:match_line_1based])
    scope_stack, pending_attrs, stmt_cfgs = _scan_rust_scopes_to_target(
        text, match_line_1based, match_col_0based
    )
    for frame in scope_stack:
        if any(_cfg_excludes_release(p, test_feature) for p in frame):
            return True
    if any(_cfg_excludes_release(p, test_feature) for p in pending_attrs):
        return True
    return any(_cfg_excludes_release(p, test_feature) for p in stmt_cfgs)


def _test_feature_is_dev_only(root: pathlib.Path, rel: str, feature: str) -> bool:
    """Reject test features reachable through normal, build, or forwarded features."""
    parts = pathlib.PurePosixPath(rel).parts
    if len(parts) < 3 or parts[0] != "crates":
        return False
    owner = root / parts[0] / parts[1] / "Cargo.toml"
    manifests = [root / "Cargo.toml", *(root / "crates").glob("*/Cargo.toml")]
    if not owner.is_file():
        return False
    for manifest in manifests:
        if not manifest.is_file():
            continue
        with manifest.open("rb") as fh:
            data = tomllib.load(fh)
        features = data.get("features", {})
        if manifest == owner and features.get(feature) != []:
            return False
        for values in features.values():
            if any(value == feature or value.endswith(f"/{feature}") for value in values):
                return False
        scopes = [data, data.get("workspace", {}), *data.get("target", {}).values()]
        for scope in scopes:
            for section in ("dependencies", "build-dependencies"):
                for dep in scope.get(section, {}).values():
                    if isinstance(dep, dict) and feature in dep.get("features", []):
                        return False
    return True


def check_inventory(root: pathlib.Path, config_rel: str = DEFAULT_CONFIG) -> list[str]:
    errors: list[str] = []
    config_path = root / config_rel
    if not config_path.is_file():
        return [f"missing config file: {config_rel}"]

    with config_path.open("rb") as fh:
        cfg = tomllib.load(fh)

    registered_env: dict[str, dict] = {}
    registered_symbols: list[dict] = []
    for entry in cfg.get("seam", []):
        env_var = entry.get("env_var", "")
        if env_var:
            registered_env[env_var] = entry
        elif entry.get("file") and entry.get("symbol"):
            registered_symbols.append(entry)
        else:
            errors.append(f"invalid seam entry without env_var or file+symbol in {config_rel}")

    scan_dir = root / SCAN_ROOT
    if not scan_dir.is_dir():
        return [f"missing scan directory: {SCAN_ROOT}"]

    seen_registered: set[str] = set()
    for path in sorted(scan_dir.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if is_test_path(rel):
            continue
        raw_lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        non_test_lines = strip_cfg_test_blocks(raw_lines)
        for line_no, line in non_test_lines:
            code_part = strip_line_comment(line)
            for m in MARE_TEST_RE.finditer(code_part):
                name = m.group(0)
                if name not in registered_env:
                    errors.append(
                        f"{rel}:{line_no}: unregistered {name} in non-test source"
                    )
                    continue
                entry = registered_env[name]
                if entry.get("file") != rel:
                    errors.append(
                        f"{rel}:{line_no}: {name} found in {rel}, expected {entry.get('file')}"
                    )
                    continue
                is_env_read = "env::var" in code_part or "var_os(" in code_part or "var(" in code_part
                if is_env_read:
                    if not has_debug_assertions_guard(raw_lines, line_no, m.start()):
                        errors.append(
                            f"{rel}:{line_no}: {name} is not guarded by debug_assertions"
                        )
                    seen_registered.add(name)

    for name, entry in registered_env.items():
        if name not in seen_registered:
            errors.append(
                f"registered seam {name} ({entry.get('file')}) not found in non-test source"
            )

    for entry in registered_symbols:
        rel = entry["file"]
        sym = entry["symbol"]
        test_feature = entry.get("test_feature")
        if test_feature and not _test_feature_is_dev_only(root, rel, test_feature):
            errors.append(f"{rel}: test feature {test_feature} is not restricted to dev-dependencies")
            test_feature = None
        sym_path = root / rel
        if not sym_path.is_file():
            errors.append(f"registered seam {rel}::{sym}: missing file {rel}")
            continue
        raw_lines = sym_path.read_text(encoding="utf-8", errors="replace").splitlines()
        non_test_lines = strip_cfg_test_blocks(raw_lines)
        sym_re = re.compile(rf"\b(?:mod|fn|const|static|struct|enum|type)\s+{re.escape(sym)}\b")
        found_sym = False
        for line_no, line in non_test_lines:
            code_part = strip_line_comment(line)
            m = sym_re.search(code_part)
            if not m:
                continue
            found_sym = True
            if not has_debug_assertions_guard(raw_lines, line_no, m.start(), test_feature):
                errors.append(
                    f"{rel}:{line_no}: registered seam {sym} is not guarded by debug_assertions"
                )
        if not found_sym:
            errors.append(
                f"registered seam {sym} ({rel}) not found in non-test source"
            )

    faux = cfg.get("faux")
    if faux:
        faux_path = root / faux["file"]
        if not faux_path.is_file():
            errors.append(f"missing faux loader file: {faux['file']}")
        else:
            faux_lines = faux_path.read_text(encoding="utf-8", errors="replace").splitlines()
            faux_sym = faux.get("symbol", "FAUX")
            sym_re = re.compile(rf"\b(?:const|static|fn)\s+{re.escape(faux_sym)}\b")
            non_test_faux = strip_cfg_test_blocks(faux_lines)
            faux_text = "\n".join(faux_lines)
            found_non_empty = False
            for line_no, line in non_test_faux:
                code_part = strip_line_comment(line)
                m = sym_re.search(code_part)
                if not m:
                    continue
                # Skip empty fallback definitions like `const FAUX: ... = &[];`
                if re.search(r"=\s*&\s*\[\s*\]\s*;", code_part):
                    continue
                found_non_empty = True
                scope_stack, pending_attrs, _ = _scan_rust_scopes_to_target(
                    faux_text, line_no, m.start()
                )
                all_cfgs = [p for frame in scope_stack for p in frame] + pending_attrs
                if not any(_cfg_excludes_non_faux_release(p) for p in all_cfgs):
                    errors.append(
                        f"{faux['file']}:{line_no}: provider-faux ({faux_sym}) must be gated by debug_assertions or feature = \"faux\""
                    )
            if not found_non_empty:
                errors.append(
                    f"{faux['file']}: provider-faux symbol {faux_sym} not found in non-test source"
                )

    return errors


def list_excluded_test_modules(root: pathlib.Path) -> list[str]:
    """List test modules/files under crates/*/tests/** gated by #[cfg(debug_assertions)]."""
    hits: list[str] = []
    for path in sorted((root / SCAN_ROOT).glob("*/tests/**/*.rs")):
        rel = path.relative_to(root).as_posix()
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        for idx, line in enumerate(lines, start=1):
            m = re.search(r"#\[cfg\(([^]]+)\)\]", line)
            if m and _cfg_excludes_release(m.group(1)):
                next_line = lines[idx].strip() if idx < len(lines) else ""
                hits.append(f"{rel}:{idx}: {next_line}")
    return hits


def rpc_exchange(
    binary: pathlib.Path,
    requests: list[dict],
    env: dict[str, str],
    cwd: pathlib.Path,
    extra_args: list[str] | None = None,
    *,
    no_session: bool = True,
    start_new_session: bool = False,
) -> list[dict]:
    args = [str(binary), "--rpc", "--yolo"]
    if no_session:
        args.append("--no-session")
    if extra_args:
        args.extend(extra_args)
    proc = subprocess.Popen(
        args,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        cwd=str(cwd),
        start_new_session=start_new_session,
    )
    responses: list[dict] = []
    q: queue.Queue[str | None] = queue.Queue()

    def _reader() -> None:
        assert proc.stdout is not None
        try:
            for line in proc.stdout:
                q.put(line)
        finally:
            q.put(None)

    reader = threading.Thread(target=_reader, daemon=True)
    reader.start()
    try:
        assert proc.stdin is not None
        for req in requests:
            req_id = req.get("id")
            proc.stdin.write(json.dumps(req) + "\n")
            proc.stdin.flush()
            if req_id is None:
                continue
            while True:
                try:
                    line = q.get(timeout=5.0)
                except queue.Empty:
                    break
                if line is None:
                    break
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    obj = json.loads(stripped)
                except json.JSONDecodeError:
                    continue
                if "id" in obj:
                    responses.append(obj)
                    if obj.get("id") == req_id:
                        break
        proc.stdin.close()
        proc.stdin = None
        _, err = proc.communicate(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        _, err = proc.communicate()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        reader.join(timeout=1)
    if not responses and proc.returncode != 0:
        raise RuntimeError(
            f"rpc failed (rc={proc.returncode}): {err.strip()}"
        )
    return responses


def rpc_initialize() -> dict:
    return {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocol_version": "3.0"}}


def _probe_pipe_first_name(
    binary: pathlib.Path,
    mare_home: pathlib.Path,
    ws: pathlib.Path,
    base_env: dict[str, str],
    *,
    expect_active: bool,
) -> None:
    forced_name = r"\\.\pipe\mare-0123456789abcdef0123456789abcdef"
    pipe_env = dict(base_env, MARE_TEST_PIPE_FIRST_NAME=forced_name)
    proc = subprocess.Popen(
        [str(binary), "--rpc", "--peer", "--yolo", "--no-session"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=pipe_env,
        cwd=str(ws),
    )
    try:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(rpc_initialize()) + "\n")
        proc.stdin.flush()
        sock_path = mare_home / "state" / "peers" / f"{proc.pid}.sock"
        import time

        deadline = time.monotonic() + 15.0
        pipe_name = ""
        while time.monotonic() < deadline:
            if sock_path.is_file():
                pipe_name = sock_path.read_text(encoding="utf-8").strip()
                if pipe_name:
                    break
            if proc.poll() is not None:
                break
            time.sleep(0.05)
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {}}) + "\n")
        proc.stdin.close()
        proc.stdin = None
        out, err = proc.communicate(timeout=15)
        if proc.returncode != 0:
            raise RuntimeError(
                f"MARE_TEST_PIPE_FIRST_NAME probe failed (rc={proc.returncode}): {out}{err}"
            )
        if not pipe_name:
            raise RuntimeError(
                f"MARE_TEST_PIPE_FIRST_NAME probe did not write peer socket file while running: {sock_path}"
            )
        if not pipe_name.startswith(r"\\.\pipe\mare-"):
            raise RuntimeError(
                f"MARE_TEST_PIPE_FIRST_NAME probe got unexpected endpoint: {pipe_name!r}"
            )
        if expect_active:
            if pipe_name != forced_name:
                raise RuntimeError(
                    f"MARE_TEST_PIPE_FIRST_NAME was not active in debug: got {pipe_name!r}, expected {forced_name!r}"
                )
        else:
            if pipe_name == forced_name:
                raise RuntimeError(
                    f"MARE_TEST_PIPE_FIRST_NAME was not inert in release: got forced name {pipe_name!r}"
                )
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


def _run_seams_probe(binary: pathlib.Path, *, expect_active: bool) -> None:
    if not binary.is_file():
        raise RuntimeError(f"binary not found: {binary}")
    mode_label = "debug" if expect_active else "release"

    with tempfile.TemporaryDirectory(prefix=f"mare-seam-{mode_label}-") as tmp:
        root = pathlib.Path(tmp)
        mare_home = root / "mare_home"
        ws = root / "ws"
        mare_home.mkdir()
        ws.mkdir()

        base_env = dict(os.environ)
        base_env["MARE_HOME"] = str(mare_home)

        # 1. MARE_TEST_FS_FAULT=write-then-eio:fault.txt
        fs_env = dict(base_env, MARE_TEST_FS_FAULT="write-then-eio:fault.txt")
        content = b"hello-release-seam"
        resps = rpc_exchange(
            binary,
            [
                rpc_initialize(),
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "fs.write",
                    "params": {
                        "path": "fault.txt",
                        "data_base64": base64.b64encode(content).decode("ascii"),
                        "atomic": False,
                    },
                },
                {"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}},
            ],
            env=fs_env,
            cwd=ws,
        )
        write_resp = next((r for r in resps if r.get("id") == 2), None)
        if not write_resp:
            raise RuntimeError(f"MARE_TEST_FS_FAULT ({mode_label}): missing fs.write reply")
        written = (ws / "fault.txt").read_bytes() if (ws / "fault.txt").is_file() else b""
        if expect_active:
            err_msg = str(write_resp.get("error", ""))
            if "error" not in write_resp or "MARE_TEST_FS_FAULT" not in err_msg:
                raise RuntimeError(
                    f"MARE_TEST_FS_FAULT was not active in debug: {write_resp}"
                )
            if written != content[: len(content) // 2]:
                raise RuntimeError(
                    f"MARE_TEST_FS_FAULT debug partial write mismatch: got {written!r}"
                )
        else:
            if "error" in write_resp or "result" not in write_resp:
                raise RuntimeError(f"MARE_TEST_FS_FAULT was not inert: {write_resp}")
            if written != content:
                raise RuntimeError(
                    f"MARE_TEST_FS_FAULT corrupted write in release: got {written!r}"
                )

        # 2. MARE_TEST_UNSTABLE_READ=2026-01-01T00-00-00_busy.jsonl
        busy_name = "2026-01-01T00-00-00_busy.jsonl"
        busy_path = ws / busy_name
        header = {
            "type": "session",
            "version": 2,
            "id": "2026-01-01T00-00-00_busy",
            "cwd": str(ws),
            "created": 1,
        }
        busy_path.write_text(json.dumps(header) + "\n", encoding="utf-8")
        unstable_env = dict(base_env, MARE_TEST_UNSTABLE_READ=busy_name)
        resps = rpc_exchange(
            binary,
            [
                rpc_initialize(),
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session.load",
                    "params": {"path": str(busy_path)},
                },
                {"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}},
            ],
            env=unstable_env,
            cwd=ws,
            no_session=False,
        )
        resume_resp = next((r for r in resps if r.get("id") == 2), None)
        if not resume_resp:
            raise RuntimeError(f"MARE_TEST_UNSTABLE_READ ({mode_label}): missing session.load reply")
        if expect_active:
            err_msg = str(resume_resp.get("error", ""))
            if "error" not in resume_resp or "changed" not in err_msg.lower() and "changing" not in err_msg.lower():
                raise RuntimeError(
                    f"MARE_TEST_UNSTABLE_READ was not active in debug: {resume_resp}"
                )
        else:
            if "error" in resume_resp or "result" not in resume_resp:
                raise RuntimeError(
                    f"MARE_TEST_UNSTABLE_READ did not succeed cleanly in release: {resume_resp}"
                )

        # 3. MARE_TEST_CLIPBOARD=osc52: run via config/init.lua session/start hook
        # (not plugin top-level, which is forbidden by the plugin loader) and verify
        # the probe actually executed and wrote MARE_PROBE_OUT.
        config_dir = mare_home / "config"
        config_dir.mkdir(parents=True, exist_ok=True)
        probe_out = root / "clipboard_probe.txt"
        (config_dir / "init.lua").write_text(
            'mare.on("session/started", function()\n'
            '  local r = mare.clipboard.copy("probe")\n'
            '  local line = string.format("ok=%s;method=%s;error=%s\\n",\n'
            '    tostring(r.ok), tostring(r.method or ""), tostring(r.error or ""))\n'
            '  local f = assert(io.open(os.getenv("MARE_PROBE_OUT"), "w"))\n'
            "  f:write(line)\n"
            "  f:close()\n"
            "end)\n",
            encoding="utf-8",
        )
        clip_env = dict(base_env, MARE_TEST_CLIPBOARD="osc52", MARE_PROBE_OUT=str(probe_out))
        for var in ("DISPLAY", "WAYLAND_DISPLAY", "SSH_TTY", "SSH_CONNECTION", "TMUX", "WSL_DISTRO_NAME"):
            clip_env[var] = ""
        resps = rpc_exchange(
            binary,
            [
                rpc_initialize(),
                {"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {}},
            ],
            env=clip_env,
            cwd=ws,
            no_session=False,
            start_new_session=(os.name != "nt"),
        )
        init_resp = next((r for r in resps if r.get("id") == 1), None)
        if not init_resp or "error" in init_resp:
            raise RuntimeError(f"MARE_TEST_CLIPBOARD ({mode_label}) rpc init failed: {init_resp}")
        if not probe_out.is_file():
            raise RuntimeError(
                f"MARE_TEST_CLIPBOARD ({mode_label}) probe did not execute (missing {probe_out})"
            )
        probe_text = probe_out.read_text(encoding="utf-8")
        if expect_active:
            if "native clipboard:" in probe_text:
                raise RuntimeError(
                    f"MARE_TEST_CLIPBOARD was not active in debug (native ran): {probe_text!r}"
                )
            if "ok=true;method=osc52" not in probe_text and "OSC 52 clipboard copy failed over SSH:" not in probe_text:
                raise RuntimeError(
                    f"MARE_TEST_CLIPBOARD debug probe unexpected result: {probe_text!r}"
                )
        else:
            if "MARE_TEST_CLIPBOARD" in probe_text:
                raise RuntimeError(
                    f"MARE_TEST_CLIPBOARD was not inert in release: {probe_text!r}"
                )
            if "ok=true;method=native" not in probe_text and "native clipboard:" not in probe_text:
                raise RuntimeError(
                    f"MARE_TEST_CLIPBOARD release probe did not reach native clipboard path: {probe_text!r}"
                )

        # 4. MARE_TEST_OFFLINE and MARE_TEST_ALLOW_LIVE via local mock HTTP proxy
        _probe_offline_seams(
            binary,
            mare_home,
            ws,
            root,
            base_env,
            expect_active=expect_active,
            mode_label=mode_label,
        )

        # 5. MARE_TEST_PIPE_FIRST_NAME (Windows named pipe endpoint)
        if sys.platform == "win32":
            _probe_pipe_first_name(
                binary, mare_home, ws, base_env, expect_active=expect_active
            )


class _MockProxyHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.server.hits += 1  # type: ignore[attr-defined]
        body = b"from-mock-proxy"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        pass


def _probe_offline_seams(
    binary: pathlib.Path,
    mare_home: pathlib.Path,
    ws: pathlib.Path,
    root: pathlib.Path,
    base_env: dict[str, str],
    *,
    expect_active: bool,
    mode_label: str,
) -> None:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockProxyHandler)
    server.hits = 0  # type: ignore[attr-defined]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        proxy_url = f"http://127.0.0.1:{server.server_port}"
        config_dir = mare_home / "config"
        config_dir.mkdir(parents=True, exist_ok=True)
        (config_dir / "init.lua").write_text(
            'mare.on("session/started", function()\n'
            "  local ok, res = pcall(function()\n"
            '    return mare.http.request({ url = "http://example.com/", timeout_ms = 5000 })\n'
            "  end)\n"
            "  local line\n"
            "  if ok then\n"
            '    line = "ok=true;body=" .. tostring(res:text()) .. "\\n"\n'
            "  else\n"
            '    line = "ok=false;error=" .. tostring(res) .. "\\n"\n'
            "  end\n"
            '  local f = assert(io.open(os.getenv("MARE_PROBE_OUT"), "w"))\n'
            "  f:write(line)\n"
            "  f:close()\n"
            "end)\n",
            encoding="utf-8",
        )
        proxy_base = dict(base_env)
        for var in (
            "NO_PROXY",
            "no_proxy",
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "MARE_TEST_OFFLINE",
            "MARE_TEST_ALLOW_LIVE",
        ):
            proxy_base.pop(var, None)
        proxy_base["HTTP_PROXY"] = proxy_url
        proxy_base["http_proxy"] = proxy_url

        def _run_case(
            label: str, extra_env: dict[str, str], probe_name: str
        ) -> tuple[str, int]:
            server.hits = 0  # type: ignore[attr-defined]
            probe_out = root / probe_name
            env = dict(proxy_base, MARE_PROBE_OUT=str(probe_out), **extra_env)
            resps = rpc_exchange(
                binary,
                [
                    rpc_initialize(),
                    {"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {}},
                ],
                env=env,
                cwd=ws,
                no_session=False,
            )
            init_resp = next((r for r in resps if r.get("id") == 1), None)
            if not init_resp or "error" in init_resp:
                raise RuntimeError(
                    f"{label} ({mode_label}) rpc init failed: {init_resp}"
                )
            if not probe_out.is_file():
                raise RuntimeError(
                    f"{label} ({mode_label}) probe did not execute (missing {probe_out})"
                )
            return probe_out.read_text(encoding="utf-8"), int(server.hits)  # type: ignore[attr-defined]

        text_off, hits_off = _run_case(
            "MARE_TEST_OFFLINE",
            {"MARE_TEST_OFFLINE": "1"},
            "http_offline_probe.txt",
        )
        if expect_active:
            if "ok=false;" not in text_off or "offline test guard" not in text_off:
                raise RuntimeError(
                    f"MARE_TEST_OFFLINE was not active in debug: {text_off!r}"
                )
            if hits_off != 0:
                raise RuntimeError(
                    f"MARE_TEST_OFFLINE debug probe contacted mock proxy ({hits_off} hits): {text_off!r}"
                )
        else:
            if (
                "offline test guard" in text_off
                or "ok=true;body=from-mock-proxy" not in text_off
            ):
                raise RuntimeError(
                    f"MARE_TEST_OFFLINE was not inert in release: {text_off!r}"
                )
            if hits_off < 1:
                raise RuntimeError(
                    f"MARE_TEST_OFFLINE release probe did not reach mock proxy ({hits_off} hits): {text_off!r}"
                )

        text_live, hits_live = _run_case(
            "MARE_TEST_ALLOW_LIVE",
            {"MARE_TEST_OFFLINE": "1", "MARE_TEST_ALLOW_LIVE": "1"},
            "http_live_probe.txt",
        )
        if expect_active:
            if "ok=true;body=from-mock-proxy" not in text_live or hits_live < 1:
                raise RuntimeError(
                    f"MARE_TEST_ALLOW_LIVE did not override MARE_TEST_OFFLINE in debug (hits={hits_live}): {text_live!r}"
                )
        else:
            if "ok=true;body=from-mock-proxy" not in text_live or hits_live < 1:
                raise RuntimeError(
                    f"MARE_TEST_ALLOW_LIVE changed request behavior in release (hits={hits_live}): {text_live!r}"
                )
    finally:
        server.shutdown()
        server.server_close()


def verify_release_seams_inert(binary: pathlib.Path) -> None:
    """Counter-examples proving registered seams are inert in a release binary."""
    _run_seams_probe(binary, expect_active=False)


def verify_debug_seams_active(binary: pathlib.Path) -> None:
    """Positive examples proving registered seams are active in a debug binary."""
    _run_seams_probe(binary, expect_active=True)


FAUX_ARTIFACT_MARKERS = (
    b"MARE_FAUX_SCRIPT",
    b"Faux Echo",
    b"provider-faux: script table configuration is not supported",
)


def verify_faux_absent(binary: pathlib.Path) -> None:
    if not binary.is_file():
        raise RuntimeError(f"release binary not found: {binary}")
    raw = binary.read_bytes()
    found_markers = [m.decode("ascii") for m in FAUX_ARTIFACT_MARKERS if m in raw]
    if found_markers:
        raise RuntimeError(f"release binary unexpectedly contains packaged faux artifact markers: {found_markers}")
    with tempfile.TemporaryDirectory(prefix="mare-faux-absent-") as tmp:
        env = dict(os.environ, MARE_HOME=tmp)
        resps = rpc_exchange(
            binary,
            [
                rpc_initialize(),
                {"jsonrpc": "2.0", "id": 2, "method": "llm.list_models", "params": {}},
                {"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}},
            ],
            env=env,
            cwd=pathlib.Path(tmp),
        )
        models_resp = next((r for r in resps if r.get("id") == 2), None)
        if not models_resp or "error" in models_resp or "result" not in models_resp:
            raise RuntimeError(f"llm.list_models failed on release binary: {models_resp}")
        models = models_resp["result"].get("data")
        if not isinstance(models, list) or not models:
            raise RuntimeError(f"llm.list_models returned empty/invalid models: {models_resp}")
        faux_models = [
            m for m in models
            if m.get("provider") == "faux" or str(m.get("ref", "")).startswith("faux/")
        ]
        if faux_models:
            raise RuntimeError(
                f"release binary unexpectedly registered faux models: {faux_models}"
            )


def verify_faux_present(binary: pathlib.Path) -> None:
    if not binary.is_file():
        raise RuntimeError(f"faux release binary not found: {binary}")
    with tempfile.TemporaryDirectory(prefix="mare-faux-present-") as tmp:
        env = dict(os.environ, MARE_HOME=tmp)
        proc = subprocess.run(
            [str(binary), "-p", "--model", "faux/echo", "--no-session", "hi"],
            input="",
            text=True,
            capture_output=True,
            env=env,
            cwd=tmp,
            timeout=30,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"faux release binary failed with faux/echo (rc={proc.returncode}): "
                f"{proc.stdout}{proc.stderr}"
            )
        if "echo: hi" not in proc.stdout:
            raise RuntimeError(
                f"faux release binary did not produce expected echo output: {proc.stdout!r}"
            )


class SeamSelfTests(unittest.TestCase):
    def _make_repo(self, tmp: str, files: dict[str, str]) -> pathlib.Path:
        root = pathlib.Path(tmp)
        (root / ".config").mkdir(parents=True, exist_ok=True)
        (root / ".config" / "seams.toml").write_text(
            '[[seam]]\nenv_var = "MARE_TEST_OK"\n'
            'file = "crates/a/src/ok.rs"\nsymbol = "f"\ncondition = "#[cfg(debug_assertions)]"\n\n'
            '[faux]\nfile = "crates/p/src/loader.rs"\nsymbol = "FAUX"\n'
            'condition = "debug_assertions or feature = \\"faux\\""\n',
            encoding="utf-8",
        )
        for rel, content in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(content, encoding="utf-8")
        return root

    def test_valid_inventory_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/a/src/ok_tests.rs": 'const X: &str = "MARE_TEST_TESTONLY";\n',
                    "crates/a/src/in_mod.rs": (
                        "#[cfg(test)]\nmod tests {\n"
                        '    const Y: &str = "MARE_TEST_UNITONLY";\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            self.assertEqual(check_inventory(root), [])

    def test_unregistered_seam_in_non_test_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/a/src/bad.rs": 'fn g() { let _ = std::env::var("MARE_TEST_ROGUE"); }\n',
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("unregistered MARE_TEST_ROGUE" in e for e in errs), errs)

    def test_unguarded_registered_seam_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": 'fn f() {\n    let _ = std::env::var("MARE_TEST_OK");\n}\n',
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("not guarded by debug_assertions" in e for e in errs), errs)

    def test_unguarded_faux_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": "const FAUX: usize = 1;\n",
                },
            )
            errs = check_inventory(root)
            self.assertTrue(
                any("provider-faux" in e and "must be gated" in e for e in errs), errs
            )

    def test_negated_cfg_not_debug_assertions_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "#[cfg(not(debug_assertions))]\n"
                        'fn f() {\n    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("not guarded by debug_assertions" in e for e in errs), errs)

    def test_any_cfg_with_debug_assertions_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(any(debug_assertions, unix))]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("not guarded by debug_assertions" in e for e in errs), errs)

    def test_adjacent_unrelated_fn_and_stmt_cfg_fail(self):
        for body in (
            ("#[cfg(debug_assertions)]\nfn helper() {}\n\n"
             'fn f() {\n    let _ = std::env::var("MARE_TEST_OK");\n}\n'),
            ("fn f() {\n    #[cfg(debug_assertions)]\n    let _x = 1;\n"
             '    let _ = std::env::var("MARE_TEST_OK");\n}\n'),
            'fn f() {\n    let _ = cfg!(debug_assertions);\n    let _ = std::env::var("MARE_TEST_OK");\n}\n',
            'fn f() {\n    let _ = !cfg!(debug_assertions) && std::env::var("MARE_TEST_OK").is_ok();\n}\n',
            'fn f() {\n    if cfg!(debug_assertions) == false {\n        let _ = std::env::var("MARE_TEST_OK");\n    }\n}\n',
            'fn f() {\n    if cfg!(debug_assertions) != true {\n        let _ = std::env::var("MARE_TEST_OK");\n    }\n}\n',
            'fn f() {\n    if false == cfg!(debug_assertions) {\n        let _ = std::env::var("MARE_TEST_OK");\n    }\n}\n',
            'fn f() {\n    if (cfg!(debug_assertions)) == false {\n        let _ = std::env::var("MARE_TEST_OK");\n    }\n}\n',
        ):
            with self.subTest(body=body), tempfile.TemporaryDirectory() as tmp:
                root = self._make_repo(
                    tmp,
                    {
                        "crates/a/src/ok.rs": body,
                        "crates/p/src/loader.rs": (
                            '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                            "const FAUX: usize = 1;\n"
                        ),
                    },
                )
                errs = check_inventory(root)
                self.assertTrue(any("not guarded by debug_assertions" in e for e in errs), errs)

    def test_faux_inverted_or_comment_only_fails(self):
        for loader in (
            '// debug_assertions feature = "faux"\nconst FAUX: usize = 1;\n',
            '#[cfg(not(feature = "faux"))]\nconst FAUX: usize = 1;\n',
            '#[cfg(not(debug_assertions))]\nconst FAUX: usize = 1;\n',
        ):
            with self.subTest(loader=loader), tempfile.TemporaryDirectory() as tmp:
                root = self._make_repo(
                    tmp,
                    {
                        "crates/a/src/ok.rs": (
                            "fn f() {\n    #[cfg(debug_assertions)]\n"
                            '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                        ),
                        "crates/p/src/loader.rs": loader,
                    },
                )
                errs = check_inventory(root)
                self.assertTrue(any("provider-faux" in e for e in errs), errs)

    def test_symbol_seam_test_support_must_remain_dev_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                    "crates/a/src/lock.rs": (
                        '#[cfg(any(debug_assertions, test, feature = "test-support"))]\n'
                        "pub mod testing {}\n"
                    ),
                    "crates/a/Cargo.toml": '[package]\nname = "a"\n[features]\ntest-support = []\n',
                    "crates/b/Cargo.toml": (
                        '[package]\nname = "b"\n[dev-dependencies]\na = { path = "../a", features = ["test-support"] }\n'
                    ),
                },
            )
            cfg_path = root / ".config" / "seams.toml"
            cfg_path.write_text(
                cfg_path.read_text(encoding="utf-8")
                + '\n[[seam]]\nfile = "crates/a/src/lock.rs"\nsymbol = "testing"\n'
                'test_feature = "test-support"\n',
                encoding="utf-8",
            )
            self.assertEqual(check_inventory(root), [])
            (root / "crates" / "b" / "Cargo.toml").write_text(
                '[package]\nname = "b"\n[dependencies]\na = { path = "../a", features = ["test-support"] }\n',
                encoding="utf-8",
            )
            self.assertTrue(check_inventory(root), "production dependencies must not enable test support")
            (root / "crates" / "b" / "Cargo.toml").write_text(
                '[package]\nname = "b"\n[features]\nexpose = ["a/test-support"]\n', encoding="utf-8"
            )
            self.assertTrue(check_inventory(root), "production features must not forward test support")
            owner = root / "crates" / "a" / "Cargo.toml"
            consumer = root / "crates" / "b" / "Cargo.toml"
            workspace = root / "Cargo.toml"
            valid_owner = '[package]\nname = "a"\n[features]\ntest-support = []\n'
            valid_consumer = '[package]\nname = "b"\n[dev-dependencies]\na = { path = "../a", features = ["test-support"] }\n'
            cases = [
                ("workspace dependency", workspace, '[workspace.dependencies]\na = { path = "crates/a", features = ["test-support"] }\n'),
                ("build dependency", consumer, '[package]\nname = "b"\n[build-dependencies]\na = { path = "../a", features = ["test-support"] }\n'),
                ("target dependency", consumer, '[package]\nname = "b"\n[target.\'cfg(windows)\'.dependencies]\na = { path = "../a", features = ["test-support"] }\n'),
                ("default feature", owner, valid_owner + 'default = ["test-support"]\n'),
                ("forwarded default feature", consumer, '[package]\nname = "b"\n[features]\ndefault = ["a?/test-support"]\n'),
            ]
            for label, manifest, content in cases:
                with self.subTest(activation=label):
                    owner.write_text(valid_owner, encoding="utf-8")
                    consumer.write_text(valid_consumer, encoding="utf-8")
                    workspace.write_text("", encoding="utf-8")
                    manifest.write_text(content, encoding="utf-8")
                    errors = check_inventory(root)
                    self.assertTrue(any("test feature test-support is not restricted" in error for error in errors), errors)

    def test_symbol_seam_cfg_any_debug_assertions_test(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                    "crates/a/src/lock.rs": (
                        "#[cfg(any(debug_assertions, test))]\n"
                        "pub mod testing {}\n"
                    ),
                },
            )
            cfg_path = root / ".config" / "seams.toml"
            cfg_path.write_text(
                cfg_path.read_text(encoding="utf-8")
                + '\n[[seam]]\nfile = "crates/a/src/lock.rs"\nsymbol = "testing"\n'
                'condition = "#[cfg(any(debug_assertions, test))]"\n',
                encoding="utf-8",
            )
            self.assertEqual(check_inventory(root), [])

            (root / "crates" / "a" / "src" / "lock.rs").write_text(
                "pub mod testing {}\n",
                encoding="utf-8",
            )
            errs = check_inventory(root)
            self.assertTrue(any("testing is not guarded by debug_assertions" in e for e in errs), errs)

    def _write_mock_bin(self, path: pathlib.Path, script_body: str) -> pathlib.Path:
        path.write_text(f"#!{sys.executable}\n{script_body}", encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_verify_release_rejects_empty_passes(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        common_imports = "import base64, json, os, pathlib, sys\n"
        # 1. Missing session.load reply
        with tempfile.TemporaryDirectory() as tmp:
            mock = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-mock",
                common_imports
                + """
if "--rpc" in sys.argv:
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        if m == "initialize":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "fs.write":
            p = pathlib.Path(req["params"]["path"])
            p.write_bytes(base64.b64decode(req["params"]["data_base64"]))
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "session.load":
            pass  # drop reply!
        elif m == "shutdown":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
""",
            )
            with self.assertRaisesRegex(RuntimeError, "missing session.load reply"):
                verify_release_seams_inert(mock)

        # 2. Unrelated error on session.load
        with tempfile.TemporaryDirectory() as tmp:
            mock = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-mock",
                common_imports
                + """
if "--rpc" in sys.argv:
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        if m == "initialize":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "fs.write":
            p = pathlib.Path(req["params"]["path"])
            p.write_bytes(base64.b64decode(req["params"]["data_base64"]))
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "session.load":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {"message": "bad params"}}), flush=True)
        elif m == "shutdown":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
""",
            )
            with self.assertRaisesRegex(RuntimeError, "did not succeed cleanly"):
                verify_release_seams_inert(mock)

        # 3. Missing clipboard probe execution (MARE_PROBE_OUT not written)
        with tempfile.TemporaryDirectory() as tmp:
            mock = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-mock",
                common_imports
                + """
if "--rpc" in sys.argv:
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        if m == "fs.write":
            p = pathlib.Path(req["params"]["path"])
            p.write_bytes(base64.b64decode(req["params"]["data_base64"]))
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
""",
            )
            with self.assertRaisesRegex(RuntimeError, "probe did not execute"):
                verify_release_seams_inert(mock)

    def test_verify_faux_probes_reject_unrelated_exit_and_empty_echo(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        with tempfile.TemporaryDirectory() as tmp:
            bad_absent = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-bad-absent",
                'import json, sys\n'
                'for line in sys.stdin:\n'
                '    req = json.loads(line)\n'
                '    assert req.get("method") != "initialize" or req.get("params") == {"protocol_version": "3.0"}, req\n'
                '    if req.get("method") == "llm.list_models":\n'
                '        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"data": [{"provider": "faux", "ref": "faux/echo"}]}}), flush=True)\n'
                '    else:\n'
                '        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)\n',
            )
            with self.assertRaisesRegex(RuntimeError, "unexpectedly registered faux models"):
                verify_faux_absent(bad_absent)

            bad_present = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-bad-present",
                "import sys; sys.exit(0)\n",
            )
            with self.assertRaisesRegex(RuntimeError, "expected echo output"):
                verify_faux_present(bad_present)

    def test_verify_faux_absent_rejects_packaged_but_unregistered_faux(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        with tempfile.TemporaryDirectory() as tmp:
            # Simulates faux bytecode packaged in the binary even when llm.list_models hides it.
            packaged_hidden = self._write_mock_bin(
                pathlib.Path(tmp) / "mare-packaged-hidden",
                'import json, sys\n'
                '# Embedded faux artifact marker: MARE_FAUX_SCRIPT / Faux Echo\n'
                'for line in sys.stdin:\n'
                '    req = json.loads(line)\n'
                '    if req.get("method") == "llm.list_models":\n'
                '        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"data": [{"provider": "openai", "ref": "openai/gpt-6.1-terra"}]}}), flush=True)\n'
                '    else:\n'
                '        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)\n',
            )
            with self.assertRaisesRegex(RuntimeError, "faux"):
                verify_faux_absent(packaged_hidden)

    def test_verify_release_and_debug_positive_and_windows_pipe_mock(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        mock_body = """
import base64, json, os, pathlib, sys, urllib.parse, urllib.request
mode = os.environ["MOCK_MODE"]
if "--peer" in sys.argv:
    peers = pathlib.Path(os.environ["MARE_HOME"]) / "state" / "peers"
    peers.mkdir(parents=True, exist_ok=True)
    sock = peers / f"{os.getpid()}.sock"
    forced = os.environ.get("MARE_TEST_PIPE_FIRST_NAME", "")
    chosen = forced if (mode == "debug" and forced) else r"\\\\.\\pipe\\mare-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    sock.write_text(chosen, encoding="utf-8")
    for line in sys.stdin:
        req = json.loads(line)
        assert req.get("method") != "initialize" or req.get("params") == {"protocol_version": "3.0"}, req
        if req.get("method") == "shutdown":
            sock.unlink(missing_ok=True)
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
    sys.exit(0)

if "--rpc" in sys.argv:
    if "--no-session" not in sys.argv and os.environ.get("MARE_PROBE_OUT"):
        if os.environ.get("HTTP_PROXY"):
            offline = os.environ.get("MARE_TEST_OFFLINE") == "1"
            allow_live = os.environ.get("MARE_TEST_ALLOW_LIVE") == "1"
            if mode == "debug" and offline and not allow_live:
                msg = "ok=false;error=offline test guard: example.com is not a loopback address\\n"
            else:
                proxy = urllib.parse.urlparse(os.environ["HTTP_PROXY"])
                opener = urllib.request.build_opener(
                    urllib.request.ProxyHandler({"http": f"http://{proxy.hostname}:{proxy.port}"})
                )
                with opener.open("http://example.com/", timeout=5) as resp:
                    body = resp.read().decode("utf-8")
                msg = f"ok=true;body={body}\\n"
        elif mode == "debug" and os.environ.get("MARE_TEST_CLIPBOARD") == "osc52":
            msg = "ok=false;method=;error=OSC 52 clipboard copy failed over SSH: no terminal\\n"
        else:
            msg = "ok=false;method=;error=native clipboard: unavailable; OSC 52 fallback: no terminal\\n"
        pathlib.Path(os.environ["MARE_PROBE_OUT"]).write_text(msg, encoding="utf-8")
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        assert m != "initialize" or req.get("params") == {"protocol_version": "3.0"}, req
        assert m != "session.load" or set(req.get("params", {})) == {"path"}, req
        if m == "fs.write":
            raw = base64.b64decode(req["params"]["data_base64"])
            p = pathlib.Path(req["params"]["path"])
            if mode == "debug" and os.environ.get("MARE_TEST_FS_FAULT") == f"write-then-eio:{p.name}":
                p.write_bytes(raw[: len(raw) // 2])
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {"message": "injected I/O error (MARE_TEST_FS_FAULT)"}}), flush=True)
            else:
                p.write_bytes(raw)
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "session.load":
            sess = pathlib.Path(req["params"]["path"]).name
            if mode == "debug" and os.environ.get("MARE_TEST_UNSTABLE_READ") == sess:
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {"message": "session file keeps changing while it is opened"}}), flush=True)
            else:
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"id": "busy"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
"""
        with tempfile.TemporaryDirectory() as tmp:
            mock = self._write_mock_bin(pathlib.Path(tmp) / "mare-mock", mock_body)
            orig_mode = os.environ.get("MOCK_MODE")
            orig_plat = sys.platform
            try:
                sys.platform = "win32"
                os.environ["MOCK_MODE"] = "release"
                verify_release_seams_inert(mock)
                with self.assertRaises(RuntimeError):
                    verify_debug_seams_active(mock)

                os.environ["MOCK_MODE"] = "debug"
                verify_debug_seams_active(mock)
                with self.assertRaises(RuntimeError):
                    verify_release_seams_inert(mock)
            finally:
                sys.platform = orig_plat
                if orig_mode is None:
                    os.environ.pop("MOCK_MODE", None)
                else:
                    os.environ["MOCK_MODE"] = orig_mode

    def test_verify_release_rejects_active_offline_guard_and_debug_requires_allow_live(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        mock_body = """
import base64, json, os, pathlib, sys, urllib.parse, urllib.request
mode = os.environ["MOCK_MODE"]
if "--rpc" in sys.argv:
    if "--no-session" not in sys.argv and os.environ.get("MARE_PROBE_OUT"):
        if os.environ.get("HTTP_PROXY"):
            offline = os.environ.get("MARE_TEST_OFFLINE") == "1"
            allow_live = os.environ.get("MARE_TEST_ALLOW_LIVE") == "1"
            if mode == "release_unguarded":
                blocked = offline and not allow_live
            elif mode == "debug_no_offline":
                blocked = False
            elif mode == "debug_no_allow_live":
                blocked = offline
            else:
                blocked = False
            if blocked:
                msg = "ok=false;error=offline test guard: example.com is not a loopback address\\n"
            else:
                proxy = urllib.parse.urlparse(os.environ["HTTP_PROXY"])
                opener = urllib.request.build_opener(
                    urllib.request.ProxyHandler({"http": f"http://{proxy.hostname}:{proxy.port}"})
                )
                with opener.open("http://example.com/", timeout=5) as resp:
                    body = resp.read().decode("utf-8")
                msg = f"ok=true;body={body}\\n"
            pathlib.Path(os.environ["MARE_PROBE_OUT"]).write_text(msg, encoding="utf-8")
        else:
            if mode.startswith("debug") and os.environ.get("MARE_TEST_CLIPBOARD") == "osc52":
                msg = "ok=false;method=;error=OSC 52 clipboard copy failed over SSH: no terminal\\n"
            else:
                msg = "ok=false;method=;error=native clipboard: unavailable; OSC 52 fallback: no terminal\\n"
            pathlib.Path(os.environ["MARE_PROBE_OUT"]).write_text(msg, encoding="utf-8")
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        if m == "fs.write":
            raw = base64.b64decode(req["params"]["data_base64"])
            p = pathlib.Path(req["params"]["path"])
            if mode.startswith("debug") and os.environ.get("MARE_TEST_FS_FAULT") == f"write-then-eio:{p.name}":
                p.write_bytes(raw[: len(raw) // 2])
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {"message": "injected I/O error (MARE_TEST_FS_FAULT)"}}), flush=True)
            else:
                p.write_bytes(raw)
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
        elif m == "session.load":
            sess = pathlib.Path(req["params"]["path"]).name
            if mode.startswith("debug") and os.environ.get("MARE_TEST_UNSTABLE_READ") == sess:
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {"message": "session file keeps changing while it is opened"}}), flush=True)
            else:
                print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"id": "busy"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
"""
        with tempfile.TemporaryDirectory() as tmp:
            mock = self._write_mock_bin(pathlib.Path(tmp) / "mare-mock", mock_body)
            orig_mode = os.environ.get("MOCK_MODE")
            try:
                os.environ["MOCK_MODE"] = "release_unguarded"
                with self.assertRaisesRegex(RuntimeError, "MARE_TEST_OFFLINE"):
                    verify_release_seams_inert(mock)

                os.environ["MOCK_MODE"] = "debug_no_offline"
                with self.assertRaisesRegex(RuntimeError, "MARE_TEST_OFFLINE"):
                    verify_debug_seams_active(mock)

                os.environ["MOCK_MODE"] = "debug_no_allow_live"
                with self.assertRaisesRegex(RuntimeError, "MARE_TEST_ALLOW_LIVE"):
                    verify_debug_seams_active(mock)
            finally:
                if orig_mode is None:
                    os.environ.pop("MOCK_MODE", None)
                else:
                    os.environ["MOCK_MODE"] = orig_mode

    def test_rpc_exchange_and_probe_pipe_first_name_close_stdin_before_communicate(self):
        if os.name == "nt":
            self.skipTest("executable python shebang mock is POSIX-only")
        stub_body = (
            "import json, os, pathlib, sys\n"
            'if "--peer" in sys.argv:\n'
            '    peers = pathlib.Path(os.environ["MARE_HOME"]) / "state" / "peers"\n'
            "    peers.mkdir(parents=True, exist_ok=True)\n"
            '    sock = peers / f"{os.getpid()}.sock"\n'
            '    sock.write_text(os.environ["MARE_TEST_PIPE_FIRST_NAME"], encoding="utf-8")\n'
            "for line in sys.stdin:\n"
            "    req = json.loads(line)\n"
            '    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"ok": True}}), flush=True)\n'
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            stub = self._write_mock_bin(tmp_path / "rpc-stub", stub_body)
            mare_home = tmp_path / "mare-home"
            mare_home.mkdir()
            env = dict(os.environ, MARE_HOME=str(mare_home))
            resps = rpc_exchange(
                stub,
                [rpc_initialize()],
                env=env,
                cwd=tmp_path,
            )
            self.assertEqual(len(resps), 1)
            self.assertEqual(resps[0]["id"], 1)
            _probe_pipe_first_name(stub, mare_home, tmp_path, env, expect_active=True)

    def test_repo_real_seams_inventory_passes(self):
        repo_root = pathlib.Path(__file__).resolve().parent.parent
        if not (repo_root / DEFAULT_CONFIG).is_file():
            self.skipTest("repo .config/seams.toml not present")
        self.assertEqual(check_inventory(repo_root), [])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--config", default=DEFAULT_CONFIG, help="Seams config path")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    parser.add_argument(
        "--list-excluded-test-modules",
        action="store_true",
        help="List test modules excluded when not(debug_assertions)",
    )
    parser.add_argument("--verify-release", type=pathlib.Path, help="Verify seams inert on release binary")
    parser.add_argument("--verify-debug", type=pathlib.Path, help="Verify seams active on debug binary")
    parser.add_argument("--verify-faux-absent", type=pathlib.Path, help="Verify faux/echo absent on release binary")
    parser.add_argument("--verify-faux-present", type=pathlib.Path, help="Verify faux/echo works on faux binary")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SeamSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = pathlib.Path(args.root).resolve()

    if args.list_excluded_test_modules:
        for item in list_excluded_test_modules(root):
            print(item)
        return 0

    if args.verify_release or args.verify_debug or args.verify_faux_absent or args.verify_faux_present:
        try:
            if args.verify_release:
                verify_release_seams_inert(args.verify_release.resolve())
                print(f"release seams inert verified: {args.verify_release}")
            if args.verify_debug:
                verify_debug_seams_active(args.verify_debug.resolve())
                print(f"debug seams active verified: {args.verify_debug}")
            if args.verify_faux_absent:
                verify_faux_absent(args.verify_faux_absent.resolve())
                print(f"release faux absent verified: {args.verify_faux_absent}")
            if args.verify_faux_present:
                verify_faux_present(args.verify_faux_present.resolve())
                print(f"release faux present verified: {args.verify_faux_present}")
        except RuntimeError as exc:
            print(f"release verification failed: {exc}", file=sys.stderr)
            return 1
        return 0

    errors = check_inventory(root, args.config)
    if errors:
        for err in errors:
            print(f"seam inventory failed: {err}", file=sys.stderr)
        return 1
    print("seam inventory passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
