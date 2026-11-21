#!/usr/bin/env python3
"""M5 persistence static lint (SPEC §3.6.1, C3):
1. `rust-write-atomic-mode`: non-test Rust `write_atomic` / `write_atomic_checked` calls must pass an
   explicit `WriteMode::...` (no 2-arg calls, no `None`).
2. `lua-state-cache-no-mode`: built-in Lua statements combining `mare.paths.state` / `mare.paths.cache`
   with `mare.fs.write(...)` must pass `mode`.
3. `lua-session-version-literal`: built-in Lua session headers (`type = "session"`) must not hardcode
   a numeric `version = <digits>` literal (use `mare.store.format_version`).

Use `-- persist-ok: <reason>` (Lua) or `// persist-ok: <reason>` (Rust) to waive an intentional
exception with a justification. Legacy unmigrated sites belong in `KNOWN_GAPS`.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import sys
import tempfile
import unittest
from dataclasses import dataclass

from check_spec_rules import RUST_TOKENS_RE, mask_literals, strip_rust_comments

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Explicit migration ratchet (SPEC §3.6.1 / M5 C3): legacy writers using module-local helpers or
# pending migration. Entries must remain small and shrink to zero over follow-up tasks.
KNOWN_GAPS: list[tuple[str, str, str]] = []

RUST_ESCAPE_RE = re.compile(r"//\s*persist-ok:\s*\S")
LUA_ESCAPE_RE = re.compile(r"--\s*persist-ok:\s*\S")
CALL_START_RE = re.compile(r"\bwrite_atomic(?:_checked)?\s*\(")
LUA_WRITE_START_RE = re.compile(r"\bmare\.fs\.write\s*\(")
LUA_PATHS_RE = re.compile(r"\bmare\.paths\.(state|cache)\b")
LUA_MODE_RE = re.compile(r"\bmode\s*=")
LUA_SESSION_TYPE_RE = re.compile(r"""\btype\s*=\s*["']session["']""")
LUA_VERSION_NUM_RE = re.compile(r"\bversion\s*=\s*\d+\b")
LUA_TOKENS_RE = re.compile(r'''(?P<string>\[(?P<str_eq>=*)\[.*?\](?P=str_eq)\]|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|(?P<comment>--\[(?P<comment_eq>=*)\[.*?\](?P=comment_eq)\]|--[^\n]*)''', re.S)
CFG_TEST_MOD_RE = re.compile(r"#\s*\[\s*cfg\s*\(([^\]]*)\)\s*\]\s*(?:#\s*\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")


@dataclass
class Violation:
    path: str
    line: int
    rule: str
    detail: str


def is_rust_test_file(rel: str) -> bool:
    return (
        "/tests/" in rel
        or rel.startswith("tests/")
        or rel.endswith("/tests.rs")
        or rel.endswith("_tests.rs")
        or "_tests_" in rel
        or rel.endswith("_test.rs")
        or any(part.endswith("_tests") for part in pathlib.PurePosixPath(rel).parts[:-1])
    )


def strip_lua_comments(text: str) -> list[str]:
    return LUA_TOKENS_RE.sub(lambda m: re.sub(r"[^\n]", " ", m.group()) if m.group("comment") else m.group(), text).splitlines()


def balanced_call_span(lines: list[str], start_line_idx: int, open_paren_col: int) -> tuple[str, int]:
    """Return text from `(` through matching `)` and the 0-based inclusive end line index."""
    depth = 0
    chunks: list[str] = []
    for i in range(start_line_idx, len(lines)):
        segment = lines[i][open_paren_col:] if i == start_line_idx else lines[i]
        for ch in segment:
            chunks.append(ch)
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    return "".join(chunks), i
    return "".join(chunks), len(lines) - 1


def split_top_level_args(call_text: str) -> list[str]:
    """Split `(a, b, c)` at top-level commas."""
    inner = call_text.strip()
    if inner.startswith("(") and inner.endswith(")"):
        inner = inner[1:-1]
    args: list[str] = []
    cur: list[str] = []
    depth = 0
    for ch in inner:
        if ch in "([{":
            depth += 1
        elif ch in ")]}" and depth > 0:
            depth -= 1
        elif ch == "," and depth == 0:
            args.append("".join(cur).strip())
            cur = []
            continue
        cur.append(ch)
    tail = "".join(cur).strip()
    if tail:
        args.append(tail)
    return args


def requires_test(cfg: str) -> bool:
    cfg = cfg.strip()
    if cfg == "test":
        return True
    all_match = re.fullmatch(r"all\s*\((.*)\)", cfg, re.S)
    return bool(all_match and any(requires_test(arg) for arg in split_top_level_args(f"({all_match[1]})")))


def scan_rust_file(rel: str, raw_text: str) -> list[Violation]:
    if is_rust_test_file(rel):
        return []
    raw_lines = raw_text.splitlines()
    code_lines = strip_rust_comments(raw_text)
    syntax_lines = mask_literals("\n".join(code_lines), RUST_TOKENS_RE).splitlines()
    if re.match(r"\s*#!\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", "\n".join(syntax_lines)):
        return []
    violations: list[Violation] = []
    for idx, code_line in enumerate(syntax_lines):
        # Stop before inline `#[cfg(test)]` unit test modules at bottom of file.
        if re.match(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", code_line) and idx + 1 < len(code_lines):
            nxt = code_lines[idx + 1]
            if re.match(r"^\s*mod\s+\w+", nxt):
                break
        if re.search(r"\bfn\s+write_atomic(?:_checked)?\b", code_line):
            continue
        for m in CALL_START_RE.finditer(code_line):
            if RUST_ESCAPE_RE.search(raw_lines[idx]):
                continue
            call_text, end_idx = balanced_call_span(syntax_lines, idx, m.end() - 1)
            if any(RUST_ESCAPE_RE.search(raw_lines[k]) for k in range(idx, end_idx + 1)):
                continue
            args = split_top_level_args(call_text)
            is_checked = "write_atomic_checked" in m.group(0)
            if rel == "crates/mare-shared/src/paths.rs" and len(args) >= 3 and args[2] == "mode":
                continue
            mode_ok = False
            if is_checked and len(args) >= 4:
                mode_ok = "WriteMode::" in args[2]
            elif not is_checked and len(args) >= 3:
                mode_ok = "WriteMode::" in args[2]
            if not mode_ok:
                violations.append(
                    Violation(
                        path=rel,
                        line=idx + 1,
                        rule="rust-write-atomic-mode",
                        detail=f"missing explicit WriteMode in call: {call_text.splitlines()[0].strip()}",
                    )
                )
    return violations


def scan_lua_file(rel: str, raw_text: str) -> list[Violation]:
    raw_lines = raw_text.splitlines()
    code_lines = strip_lua_comments(raw_text)
    syntax_lines = mask_literals("\n".join(code_lines), LUA_TOKENS_RE).splitlines()
    violations: list[Violation] = []

    # Rule 2: mare.paths.(state|cache) combined with mare.fs.write(...) in one statement without `mode =`
    for idx, code_line in enumerate(syntax_lines):
        for m in LUA_WRITE_START_RE.finditer(code_line):
            call_text, end_idx = balanced_call_span(syntax_lines, idx, m.end() - 1)
            stmt_start = idx
            # Also include preceding expression context on the same statement line
            stmt_text = code_line[: m.start()] + call_text
            if LUA_PATHS_RE.search(stmt_text) and not LUA_MODE_RE.search(call_text):
                if any(LUA_ESCAPE_RE.search(raw_lines[k]) for k in range(stmt_start, end_idx + 1)):
                    continue
                violations.append(
                    Violation(
                        path=rel,
                        line=idx + 1,
                        rule="lua-state-cache-no-mode",
                        detail="mare.fs.write with mare.paths.state/cache path must specify `mode = ...`",
                    )
                )

    # Rule 3: session header literal with numeric `version = <digits>`
    for idx, code_line in enumerate(code_lines):
        if not LUA_SESSION_TYPE_RE.search(code_line):
            continue
        window = "\n".join(code_lines[max(0, idx - 2) : min(len(code_lines), idx + 5)])
        if LUA_VERSION_NUM_RE.search(window):
            raw_window = raw_lines[max(0, idx - 2) : min(len(raw_lines), idx + 5)]
            if any(LUA_ESCAPE_RE.search(r) for r in raw_window):
                continue
            violations.append(
                Violation(
                    path=rel,
                    line=idx + 1,
                    rule="lua-session-version-literal",
                    detail="session header uses numeric version literal instead of mare.store.format_version",
                )
            )

    return violations


def scan_tree(root: pathlib.Path, gaps: list[tuple[str, str, str]] | None = None) -> tuple[list[Violation], list[str]]:
    known = gaps if gaps is not None else KNOWN_GAPS
    found: list[Violation] = []

    crates_dir = root / "crates"
    if crates_dir.is_dir():
        texts = {p: p.read_text(encoding="utf-8", errors="replace") for p in sorted(crates_dir.rglob("*.rs"))}
        test_modules: set[pathlib.Path] = set()
        for p, text in texts.items():
            base = p.parent if p.name in ("lib.rs", "main.rs", "mod.rs") else p.with_suffix("")
            for m in CFG_TEST_MOD_RE.finditer(mask_literals("\n".join(strip_rust_comments(text)), RUST_TOKENS_RE)):
                if requires_test(m[1]):
                    test_modules.update((base / f"{m[2]}.rs", base / m[2] / "mod.rs"))
        for p, text in texts.items():
            if p in test_modules:
                continue
            rel = p.relative_to(root).as_posix()
            found.extend(scan_rust_file(rel, text))

    plugins_dir = root / "crates/mare-plugin/preset/plugins"
    if plugins_dir.is_dir():
        for p in sorted(plugins_dir.rglob("*.lua")):
            rel = p.relative_to(root).as_posix()
            found.extend(scan_lua_file(rel, p.read_text(encoding="utf-8", errors="replace")))

    unwaived: list[Violation] = []
    matched_gaps: set[tuple[str, str]] = set()
    gap_keys = {(p, r) for p, r, _ in known}
    for v in found:
        if (v.path, v.rule) in gap_keys:
            matched_gaps.add((v.path, v.rule))
        else:
            unwaived.append(v)

    stale = [f"stale KNOWN_GAPS entry: {p} ({r})" for p, r, _ in known if (p, r) not in matched_gaps]
    return unwaived, stale


def run_self_tests() -> int:
    class SelfTests(unittest.TestCase):
        def test_quoted_comment_markers_do_not_hide_or_corrupt_calls(self) -> None:
            rust = "crates/demo/src/lib.rs"
            for prefix in ['let url = "https://example.com";', 'let url = r#"https://example.com"#;', "let ch = '/';"]:
                self.assertEqual(len(scan_rust_file(rust, prefix + ' write_atomic(p, b"x", None);')), 1)
            self.assertEqual(scan_rust_file(rust, 'write_atomic(p, "https://example.com", WriteMode::Private);'), [])
            lua = "crates/mare-plugin/preset/plugins/demo.lua"
            for prefix in ['local flag = "--flag";', "local flag = '--flag';", 'local flag = [=[--flag]=];']:
                self.assertEqual(len(scan_lua_file(lua, prefix + ' mare.fs.write(mare.paths.state, "{}", {})')), 1)
            self.assertEqual(scan_lua_file(lua, 'mare.fs.write(mare.paths.state, "--flag", {mode = 384})'), [])

        def test_quoted_arguments_cannot_spoof_or_break_mode_checks(self) -> None:
            rust = "crates/demo/src/lib.rs"
            self.assertEqual(scan_rust_file(rust, 'write_atomic(p, "https://e.test/a,b", WriteMode::Private);'), [])
            self.assertEqual(len(scan_rust_file(rust, 'write_atomic(p, "https://e.test/,WriteMode::Private", None);')), 1)
            lua = "crates/mare-plugin/preset/plugins/demo.lua"
            self.assertEqual(len(scan_lua_file(lua, 'mare.fs.write(mare.paths.state, "-- mode = 384", {})')), 1)
            self.assertEqual(scan_rust_file(rust, '/* outer /* inner */ write_atomic(p, b"x", None); */'), [])

        def test_cfg_test_submodules_do_not_hide_production_modules(self) -> None:
            with tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                src = root / "crates/demo/src"
                src.mkdir(parents=True)
                (src / "lib.rs").write_text('#[cfg(test)] mod helper;\n#[cfg(all(unix, test))] mod platform;\n#[cfg(not(test))] mod production;\n#[cfg(any(unix, test))] mod mixed;\nconst EXAMPLE: &str = "#[cfg(test)] mod production;";\n', encoding="utf-8")
                for name in ("helper", "platform", "production", "mixed"):
                    (src / f"{name}.rs").write_text('write_atomic(p, b"x", None);\n', encoding="utf-8")
                violations, _ = scan_tree(root, [])
                self.assertEqual([v.path for v in violations], ["crates/demo/src/mixed.rs", "crates/demo/src/production.rs"])

        def test_rust_test_file_conventions(self) -> None:
            body = 'write_atomic(p, b"x", None);'
            for path in ("crates/demo/src/tests.rs", "crates/demo/src/parser_tests/helper.rs"):
                self.assertEqual(scan_rust_file(path, body), [])
            self.assertEqual(scan_rust_file("crates/demo/src/helper.rs", "#![cfg(test)]\n" + body), [])
            self.assertEqual(len(scan_rust_file("crates/demo/src/helper.rs", "mod test_only {\n#![cfg(test)]\n}\n" + body)), 1)

        def test_rule1_rust_write_atomic_mode(self) -> None:
            rel = "crates/demo/src/lib.rs"
            self.assert_lint(rel, 'write_atomic(p, b"x", None);', ["rust-write-atomic-mode"])
            self.assert_lint(rel, 'write_atomic(p, b"x", None); // persist-ok: intentional', [])
            self.assert_lint(rel, 'write_atomic(p, b"x", WriteMode::Private);', [])

        def test_rule2_lua_state_cache_no_mode(self) -> None:
            rel = "crates/mare-plugin/preset/plugins/demo.lua"
            self.assert_lint(rel, 'mare.fs.write(mare.paths.state .. "/x.json", "{}", { atomic = true })', ["lua-state-cache-no-mode"])
            self.assert_lint(rel, 'mare.fs.write(mare.paths.cache, "{}", {}) -- persist-ok: test waiver', [])
            self.assert_lint(rel, 'mare.fs.write(mare.paths.state, "{}", { atomic = true, mode = 384 })', [])

        def test_rule3_lua_session_version_literal(self) -> None:
            rel = "crates/mare-plugin/preset/plugins/sess.lua"
            self.assert_lint(rel, 'local hdr = { type = "session", version = 2, id = "1" }', ["lua-session-version-literal"])
            self.assert_lint(rel, 'local hdr = { type = "session", version = 2 } -- persist-ok: fixture test', [])
            self.assert_lint(rel, 'local hdr = { type = "session", version = mare.store.format_version }', [])

        def assert_lint(self, rel: str, text: str, expected: list[str]) -> None:
            with tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                path = root / rel
                path.parent.mkdir(parents=True)
                path.write_text(text + "\n", encoding="utf-8")
                self.assertEqual([v.rule for v in scan_tree(root, [])[0]], expected)

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SelfTests)
    res = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if res.wasSuccessful() else 1


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--self-test", action="store_true", help="run built-in positive/negative rule tests")
    args = ap.parse_args()
    if args.self_test:
        return run_self_tests()

    violations, stale = scan_tree(ROOT)
    for s in stale:
        print(f"ERROR: {s}", file=sys.stderr)
    for v in violations:
        print(f"ERROR: {v.path}:{v.line} [{v.rule}] {v.detail}", file=sys.stderr)
    if stale or violations:
        return 1
    print(f"persist lint OK (KNOWN_GAPS={len(KNOWN_GAPS)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
