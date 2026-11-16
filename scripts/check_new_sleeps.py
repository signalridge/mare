#!/usr/bin/env python3
"""M11-R9 sleep gate: forbid unjustified new sleep() calls in test code.

Checks `git diff <merge-base>` (plus untracked test files) for newly added
`sleep(` (Rust) or `time.sleep(` (Python) lines in test files. Every new
sleep line must carry a `sleep-ok: <reason>` comment on the same line or the
immediately preceding line.
"""

from __future__ import annotations

import argparse
import fnmatch
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

RUST_TEST_GLOBS = (
    "crates/*/tests/*",
    "crates/*/tests/**/*",
    "*_tests.rs",
    "**/*_tests.rs",
    "tests.rs",
    "**/tests.rs",
    "**/src/**/tests/*",
    "**/src/**/tests/**/*",
)
PYTHON_TEST_GLOBS = (
    "crates/mare-cli/tests/*.py",
    "scripts/test_*.py",
)

RUST_SLEEP_RE = re.compile(r"\bsleep\(")
PYTHON_SLEEP_RE = re.compile(r"\btime\.sleep\(")
RUST_OK_RE = re.compile(r"//\s*sleep-ok:\s*\S+")
PYTHON_OK_RE = re.compile(r"#\s*sleep-ok:\s*\S+")
HUNK_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")
CFG_ATTR_START_RE = re.compile(r"#\s*\[\s*cfg\s*\(")


def is_test_file(rel_path: str) -> str | None:
    """Return 'rust' or 'python' if rel_path is a test file, else None."""
    norm = rel_path.replace("\\", "/")
    if norm.endswith(".rs"):
        for pat in RUST_TEST_GLOBS:
            if fnmatch.fnmatch(norm, pat):
                return "rust"
    elif norm.endswith(".py"):
        for pat in PYTHON_TEST_GLOBS:
            if fnmatch.fnmatch(norm, pat):
                return "python"
    return None


def is_rust_source_file(rel_path: str) -> bool:
    """Return True for Rust source files under src/ that may contain inline #[cfg(test)]."""
    norm = rel_path.replace("\\", "/")
    return norm.endswith(".rs") and "/src/" in f"/{norm}"


def _strip_rust_comments_and_strings(text: str) -> str:
    """Replace Rust comments and string/char literals with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    block_comment_depth = 0

    while i < n:
        ch = text[i]
        if block_comment_depth > 0:
            if ch == "/" and i + 1 < n and text[i + 1] == "*":
                block_comment_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and i + 1 < n and text[i + 1] == "/":
                block_comment_depth -= 1
                out.append("  ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            block_comment_depth = 1
            out.append("  ")
            i += 2
            continue

        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_match = None
        if ch in ("r", "b", "c") and i + 1 < n:
            m = re.match(r'(?:[bc]?r)(#*)(")', text[i:])
            if m:
                raw_match = m
        if raw_match:
            hashes = raw_match.group(1)
            prefix_len = raw_match.end()
            out.append(" " * prefix_len)
            i += prefix_len
            closing = '"' + hashes
            while i < n:
                if text.startswith(closing, i):
                    out.append(" " * len(closing))
                    i += len(closing)
                    break
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            continue

        # Normal strings: "..." or b"..." or c"..."
        if ch == '"' or (ch in ("b", "c") and i + 1 < n and text[i + 1] == '"'):
            if ch != '"':
                out.append("  ")
                i += 2
            else:
                out.append(" ")
                i += 1
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    out.append("\n" if text[i + 1] == "\n" else "  ")
                    if text[i + 1] == "\n":
                        out[-1] = " \n"
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue

        # Char literals: 'a', '\n', '\x7f', '\u{1234}' (do not match lifetimes like 'a)
        if ch == "'" or (ch == "b" and i + 1 < n and text[i + 1] == "'"):
            m = re.match(r"b?'(?:[^'\\\n]|\\(?:[^'\n]{1,12}))'", text[i:])
            if m:
                out.append(" " * len(m.group(0)))
                i += len(m.group(0))
                continue

        out.append(ch)
        i += 1

    return "".join(out)


def _strip_python_comments_and_strings(text: str) -> str:
    """Replace Python comments and string literals with spaces, preserving f-string expressions and newlines."""
    out: list[str] = []
    n = len(text)
    prefix_re = re.compile(r"[rRbBfFuU]{1,2}(?=['\"])")

    def _scan_format_spec(i: int) -> int:
        while i < n:
            ch = text[i]
            if ch == "{":
                if i + 1 < n and text[i + 1] == "{":
                    out.append("  ")
                    i += 2
                else:
                    out.append(" ")
                    i = _scan_segment(i + 1, stop_on_rbrace=True)
            elif ch == "}":
                out.append(" ")
                return i + 1
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
        return i

    def _scan_segment(i: int, *, stop_on_rbrace: bool) -> int:
        expr_depth = 0
        while i < n:
            ch = text[i]
            if ch == "#":
                while i < n and text[i] != "\n":
                    out.append(" ")
                    i += 1
                continue

            if stop_on_rbrace:
                if ch in ("(", "[", "{"):
                    expr_depth += 1
                    out.append(ch)
                    i += 1
                    continue
                if ch in (")", "]"):
                    expr_depth = max(0, expr_depth - 1)
                    out.append(ch)
                    i += 1
                    continue
                if ch == "}":
                    if expr_depth == 0:
                        out.append(" ")
                        return i + 1
                    expr_depth -= 1
                    out.append(ch)
                    i += 1
                    continue
                if ch == ":" and expr_depth == 0:
                    if i + 1 < n and text[i + 1] == "=":
                        out.append(":=")
                        i += 2
                        continue
                    out.append(" ")
                    return _scan_format_spec(i + 1)

            prefix_len = 0
            is_fstring = False
            if ch in "rRbBfFuU":
                m = prefix_re.match(text, i)
                if m:
                    prefix_str = m.group(0)
                    prefix_len = len(prefix_str)
                    is_fstring = "f" in prefix_str.lower()
                    ch = text[i + prefix_len]

            if ch in ("'", '"') and (prefix_len > 0 or text[i] == ch):
                out.append(" " * prefix_len)
                i += prefix_len
                quote = ch * 3 if text.startswith(ch * 3, i) else ch
                out.append(" " * len(quote))
                i += len(quote)
                while i < n:
                    if text[i] == "\\" and i + 1 < n:
                        out.append(" \n" if text[i + 1] == "\n" else "  ")
                        i += 2
                    elif text.startswith(quote, i):
                        out.append(" " * len(quote))
                        i += len(quote)
                        break
                    elif is_fstring and text[i] == "{":
                        if i + 1 < n and text[i + 1] == "{":
                            out.append("  ")
                            i += 2
                        else:
                            out.append(" ")
                            i = _scan_segment(i + 1, stop_on_rbrace=True)
                    elif is_fstring and text[i] == "}":
                        if i + 1 < n and text[i + 1] == "}":
                            out.append("  ")
                            i += 2
                        else:
                            out.append(" ")
                            i += 1
                    elif text[i] == "\n":
                        out.append("\n")
                        i += 1
                        if len(quote) == 1:
                            break
                    else:
                        out.append(" ")
                        i += 1
                continue

            out.append(text[i])
            i += 1

        return i

    _scan_segment(0, stop_on_rbrace=False)
    return "".join(out)


def _strip_comments_and_strings(text: str, lang: str) -> str:
    if lang == "rust":
        return _strip_rust_comments_and_strings(text)
    return _strip_python_comments_and_strings(text)


def _eval_cfg_expr(expr: str, test_val: str) -> str:
    """Evaluate a Rust cfg(...) predicate in 3-valued logic ('True', 'False', 'Unknown')."""
    tokens = re.findall(r'[(),=]|"[^"]*"|[A-Za-z_][A-Za-z0-9_]*', expr)
    idx = 0

    def _combine_all(vals: list[str]) -> str:
        if "False" in vals:
            return "False"
        if all(v == "True" for v in vals):
            return "True"
        return "Unknown"

    def _combine_any(vals: list[str]) -> str:
        if "True" in vals:
            return "True"
        if all(v == "False" for v in vals):
            return "False"
        return "Unknown"

    def _parse_pred() -> str:
        nonlocal idx
        if idx >= len(tokens):
            return "Unknown"
        tok = tokens[idx]
        if tok in (")", ","):
            return "Unknown"
        idx += 1
        if idx < len(tokens) and tokens[idx] == "(":
            idx += 1
            args: list[str] = []
            while idx < len(tokens) and tokens[idx] != ")":
                if tokens[idx] == ",":
                    idx += 1
                    continue
                args.append(_parse_pred())
            if idx < len(tokens) and tokens[idx] == ")":
                idx += 1
            if tok == "not":
                inner = args[0] if args else "Unknown"
                if inner == "True":
                    return "False"
                if inner == "False":
                    return "True"
                return "Unknown"
            if tok == "all":
                return _combine_all(args)
            if tok == "any":
                return _combine_any(args)
            return "Unknown"
        if idx < len(tokens) and tokens[idx] == "=":
            idx += 1
            if idx < len(tokens) and tokens[idx] not in (")", ","):
                idx += 1
            return "Unknown"
        if tok == "test":
            return test_val
        return "Unknown"

    return _parse_pred()


def _is_test_cfg_expr(expr: str) -> bool:
    """Return True if a cfg(...) expression is only active when `test` is set."""
    val_with_test = _eval_cfg_expr(expr, "True")
    val_without_test = _eval_cfg_expr(expr, "False")
    return val_with_test != "False" and val_without_test == "False"


def _match_cfg_attr(text: str, pos: int) -> tuple[int, bool] | None:
    """If `#[cfg(...)]` starts at `pos`, return `(end_pos, is_test_cfg)`, else None."""
    m = CFG_ATTR_START_RE.match(text, pos)
    if not m:
        return None
    i = m.end()
    n = len(text)
    depth = 1
    while i < n and depth > 0:
        if text[i] == "(":
            depth += 1
        elif text[i] == ")":
            depth -= 1
        i += 1
    if depth != 0:
        return None
    expr = text[m.end() : i - 1]
    while i < n and text[i] in " \t\r\n":
        i += 1
    if i >= n or text[i] != "]":
        return None
    return i + 1, _is_test_cfg_expr(expr)


def cfg_test_line_numbers(text: str) -> set[int]:
    """Return 1-based line numbers inside any test-gated #[cfg(...)] item in Rust source."""
    cleaned = _strip_rust_comments_and_strings(text)
    cfg_lines: set[int] = set()
    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    cfg_depths: list[int] = []
    pending_start: int | None = None
    lineno = 1
    pos = 0
    n = len(cleaned)

    while pos < n:
        ch = cleaned[pos]
        if ch == "\n":
            if pending_start is not None or cfg_depths:
                cfg_lines.add(lineno)
            lineno += 1
            if cfg_depths:
                cfg_lines.add(lineno)
            pos += 1
            continue

        if pending_start is None and ch == "#":
            matched = _match_cfg_attr(cleaned, pos)
            if matched is not None:
                end_pos, is_test = matched
                if is_test:
                    pending_start = lineno
                    cfg_lines.add(lineno)
                for c in cleaned[pos:end_pos]:
                    if c == "\n":
                        lineno += 1
                        if is_test:
                            cfg_lines.add(lineno)
                pos = end_pos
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
            if pending_start is not None:
                for ln in range(pending_start, lineno + 1):
                    cfg_lines.add(ln)
                cfg_depths.append(brace_depth)
                pending_start = None
            brace_depth += 1
        elif ch == "}":
            brace_depth = max(0, brace_depth - 1)
            if cfg_depths and brace_depth == cfg_depths[-1]:
                cfg_depths.pop()
        elif ch == ";" and pending_start is not None and paren_depth == 0 and bracket_depth == 0:
            for ln in range(pending_start, lineno + 1):
                cfg_lines.add(ln)
            pending_start = None
        pos += 1

    if pending_start is not None or cfg_depths:
        cfg_lines.add(lineno)

    return cfg_lines


def _has_sleep(line: str, lang: str, *, stripped: bool = False) -> bool:
    target = line if stripped else _strip_comments_and_strings(line, lang)
    pattern = RUST_SLEEP_RE if lang == "rust" else PYTHON_SLEEP_RE
    return bool(pattern.search(target))


def _has_sleep_ok(line: str, lang: str) -> bool:
    pattern = RUST_OK_RE if lang == "rust" else PYTHON_OK_RE
    return bool(pattern.search(line))


def check_diff_text(diff_text: str, repo: Path | None = None) -> list[str]:
    """Return a list of violation strings from unified diff output."""
    violations: list[str] = []
    current_file: str | None = None
    lang: str | None = None
    inline_cfg_test = False
    cfg_lines: set[int] | None = None
    stripped_lines: list[str] | None = None
    hunk_cfg_pending = False
    hunk_cfg_depths: list[int] = []
    hunk_brace_depth = 0
    hunk_paren_depth = 0
    hunk_bracket_depth = 0
    new_line_no = 0
    prev_line: str = ""

    def _advance_hunk_cfg(line_text: str) -> bool:
        nonlocal hunk_cfg_pending, hunk_brace_depth, hunk_paren_depth, hunk_bracket_depth
        in_cfg = bool(hunk_cfg_depths)
        pos = 0
        while pos < len(line_text):
            if not hunk_cfg_pending and line_text[pos] == "#":
                matched = _match_cfg_attr(line_text, pos)
                if matched is not None:
                    end_pos, is_test = matched
                    if is_test:
                        hunk_cfg_pending = True
                        in_cfg = True
                    pos = end_pos
                    continue
            ch = line_text[pos]
            if ch == "(":
                hunk_paren_depth += 1
            elif ch == ")":
                hunk_paren_depth = max(0, hunk_paren_depth - 1)
            elif ch == "[":
                hunk_bracket_depth += 1
            elif ch == "]":
                hunk_bracket_depth = max(0, hunk_bracket_depth - 1)
            elif ch == "{":
                if hunk_cfg_pending:
                    hunk_cfg_depths.append(hunk_brace_depth)
                    hunk_cfg_pending = False
                    in_cfg = True
                hunk_brace_depth += 1
            elif ch == "}":
                hunk_brace_depth = max(0, hunk_brace_depth - 1)
                if hunk_cfg_depths and hunk_brace_depth == hunk_cfg_depths[-1]:
                    hunk_cfg_depths.pop()
            elif ch == ";" and hunk_cfg_pending and hunk_paren_depth == 0 and hunk_bracket_depth == 0:
                hunk_cfg_pending = False
                in_cfg = True
            pos += 1
        return in_cfg or hunk_cfg_pending or bool(hunk_cfg_depths)

    for raw in diff_text.splitlines():
        if raw.startswith("+++ "):
            path = raw[4:]
            if path.startswith("b/"):
                path = path[2:]
            if path == "/dev/null":
                current_file = None
                lang = None
                inline_cfg_test = False
                cfg_lines = None
                stripped_lines = None
            else:
                current_file = path
                lang = is_test_file(path)
                inline_cfg_test = False
                cfg_lines = None
                stripped_lines = None
                if lang is None and is_rust_source_file(path):
                    lang = "rust"
                    inline_cfg_test = True
                if lang is not None and repo is not None and (repo / path).is_file():
                    full_text = (repo / path).read_text(encoding="utf-8", errors="replace")
                    stripped_lines = _strip_comments_and_strings(full_text, lang).splitlines()
                    if inline_cfg_test:
                        cfg_lines = cfg_test_line_numbers(full_text)
            prev_line = ""
            hunk_cfg_pending = False
            hunk_cfg_depths = []
            hunk_brace_depth = 0
            hunk_paren_depth = 0
            hunk_bracket_depth = 0
            continue
        if raw.startswith("--- ") or raw.startswith("diff --git "):
            continue
        if current_file is None or lang is None:
            continue

        hunk = HUNK_RE.match(raw)
        if hunk:
            new_line_no = int(hunk.group(1))
            prev_line = ""
            hunk_cfg_pending = False
            hunk_cfg_depths = []
            hunk_brace_depth = 0
            hunk_paren_depth = 0
            hunk_bracket_depth = 0
            continue

        if raw.startswith("-"):
            continue
        if raw.startswith("+"):
            content = raw[1:]
            if stripped_lines is not None and 1 <= new_line_no <= len(stripped_lines):
                stripped_content = stripped_lines[new_line_no - 1]
            else:
                stripped_content = _strip_comments_and_strings(content, lang)
            in_scope = True
            if inline_cfg_test:
                if cfg_lines is not None:
                    in_scope = new_line_no in cfg_lines
                else:
                    in_scope = _advance_hunk_cfg(stripped_content)
            if in_scope and _has_sleep(stripped_content, lang, stripped=True):
                if not (_has_sleep_ok(content, lang) or _has_sleep_ok(prev_line, lang)):
                    violations.append(
                        f"{current_file}:{new_line_no}: new sleep without `sleep-ok: <reason>`: {content.strip()}"
                    )
            prev_line = content
            new_line_no += 1
        elif raw.startswith(" "):
            content = raw[1:]
            if inline_cfg_test and cfg_lines is None:
                if stripped_lines is not None and 1 <= new_line_no <= len(stripped_lines):
                    stripped_content = stripped_lines[new_line_no - 1]
                else:
                    stripped_content = _strip_comments_and_strings(content, lang)
                _advance_hunk_cfg(stripped_content)
            prev_line = content
            new_line_no += 1
        elif raw == r"\ No newline at end of file":
            continue

    return violations


def check_untracked_file(path: Path, rel_path: str) -> list[str]:
    """Check an untracked test file (or inline test-gated #[cfg(...)] in src/**/*.rs) for unjustified sleep calls."""
    if not path.is_file():
        return []
    lang = is_test_file(rel_path)
    raw_text = path.read_text(encoding="utf-8", errors="replace")
    cfg_lines: set[int] | None = None
    if lang is None:
        if not is_rust_source_file(rel_path):
            return []
        lang = "rust"
        cfg_lines = cfg_test_line_numbers(raw_text)
        if not cfg_lines:
            return []
    stripped_lines = _strip_comments_and_strings(raw_text, lang).splitlines()
    raw_lines = raw_text.splitlines()
    violations: list[str] = []
    prev_line = ""
    for lineno, content in enumerate(raw_lines, 1):
        stripped_content = stripped_lines[lineno - 1] if lineno <= len(stripped_lines) else ""
        if (cfg_lines is None or lineno in cfg_lines) and _has_sleep(stripped_content, lang, stripped=True):
            if not (_has_sleep_ok(content, lang) or _has_sleep_ok(prev_line, lang)):
                violations.append(
                    f"{rel_path}:{lineno}: new sleep without `sleep-ok: <reason>`: {content.strip()}"
                )
        prev_line = content
    return violations


def _git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )


def resolve_base(repo: Path, explicit_base: str | None) -> str:
    if explicit_base:
        res = _git(repo, "rev-parse", "--verify", explicit_base)
        if res.returncode != 0:
            raise RuntimeError(f"invalid --base {explicit_base!r}: {res.stderr.strip()}")
        return res.stdout.strip()
    head = _git(repo, "rev-parse", "--verify", "HEAD")
    if head.returncode != 0 or not head.stdout.strip():
        raise RuntimeError("unable to resolve HEAD")
    head_sha = head.stdout.strip()
    for candidate in ("main", "origin/main"):
        if _git(repo, "rev-parse", "--verify", candidate).returncode == 0:
            mb = _git(repo, "merge-base", candidate, "HEAD")
            if mb.returncode == 0 and mb.stdout.strip():
                mb_sha = mb.stdout.strip()
                if mb_sha != head_sha:
                    return mb_sha
    # Only when HEAD is a true root commit (not a shallow clone and no parent)
    # is empty-tree a complete baseline.
    is_shallow = _git(repo, "rev-parse", "--is-shallow-repository")
    if is_shallow.returncode == 0 and is_shallow.stdout.strip() == "true":
        raise RuntimeError(
            "unable to infer diff base in shallow clone (main/origin/main are at HEAD or absent); "
            "pass --base <ref> or fetch full history"
        )
    commit_obj = _git(repo, "cat-file", "-p", "HEAD")
    has_parent_header = commit_obj.returncode == 0 and any(
        line.startswith("parent ") for line in commit_obj.stdout.splitlines()
    )
    parent = _git(repo, "rev-parse", "--verify", "HEAD~1")
    if parent.returncode != 0 and not has_parent_header:
        empty_tree = _git(repo, "hash-object", "-t", "tree", "/dev/null")
        if empty_tree.returncode == 0 and empty_tree.stdout.strip():
            return empty_tree.stdout.strip()
    raise RuntimeError(
        "unable to infer diff base (main/origin/main are at HEAD or absent); "
        "pass --base <ref>"
    )


def check_repo(repo: Path, explicit_base: str | None = None) -> tuple[bool, list[str]]:
    """Return (checked, violations). checked is False when .git is absent."""
    if not (repo / ".git").exists():
        return False, []
    base = resolve_base(repo, explicit_base)
    diff = _git(repo, "diff", "--no-ext-diff", "--unified=3", base)
    if diff.returncode != 0:
        raise RuntimeError(f"git diff failed: {diff.stderr.strip()}")
    violations = check_diff_text(diff.stdout, repo=repo)

    untracked = _git(repo, "ls-files", "--others", "--exclude-standard")
    if untracked.returncode == 0:
        for rel in untracked.stdout.splitlines():
            rel = rel.strip()
            if rel:
                violations.extend(check_untracked_file(repo / rel, rel))
    return True, violations


class SleepGateTests(unittest.TestCase):
    def test_diff_classification_and_allowlist(self) -> None:
        diff = """\
diff --git a/crates/mare-cli/tests/suite/foo.rs b/crates/mare-cli/tests/suite/foo.rs
--- a/crates/mare-cli/tests/suite/foo.rs
+++ b/crates/mare-cli/tests/suite/foo.rs
@@ -10,2 +10,12 @@ fn t() {
+    std::thread::sleep(Duration::from_millis(10));
+    // sleep-ok: polling interval
+    std::thread::sleep(Duration::from_millis(20));
+    tokio::time::sleep(Duration::from_millis(30)).await; // sleep-ok: intentional delay
+    // sleep-ok:
+    std::thread::sleep(Duration::from_millis(40));
+    // do not call sleep() here
diff --git a/crates/mare-cli/src/main.rs b/crates/mare-cli/src/main.rs
--- a/crates/mare-cli/src/main.rs
+++ b/crates/mare-cli/src/main.rs
@@ -1,0 +1,1 @@
+    std::thread::sleep(Duration::from_millis(5));
diff --git a/crates/mare-cli/tests/bar.py b/crates/mare-cli/tests/bar.py
--- a/crates/mare-cli/tests/bar.py
+++ b/crates/mare-cli/tests/bar.py
@@ -1,0 +1,4 @@
+time.sleep(0.1)
+# sleep-ok: wait for child
+time.sleep(0.05)
+# time.sleep(1) in comment
"""
        violations = check_diff_text(diff)
        self.assertEqual(len(violations), 3, violations)
        self.assertIn("crates/mare-cli/tests/suite/foo.rs:10:", violations[0])
        self.assertIn("crates/mare-cli/tests/suite/foo.rs:15:", violations[1])
        self.assertIn("crates/mare-cli/tests/bar.py:1:", violations[2])

    def test_git_repo_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self.assertEqual(check_repo(repo), (False, []))

            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)

            test_file = repo / "crates/mare-cli/tests/suite/sample.rs"
            test_file.parent.mkdir(parents=True)
            test_file.write_text("fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            subprocess.run(["git", "-C", str(repo), "checkout", "-b", "feat"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            test_file.write_text("fn ok() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n", encoding="utf-8")
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)

            # Adding an untracked test file with bare sleep is also caught.
            untracked = repo / "crates/mare-cli/src/foo_tests.rs"
            untracked.parent.mkdir(parents=True, exist_ok=True)
            untracked.write_text("fn bad() { tokio::time::sleep(d); }\n", encoding="utf-8")
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 2, violations)

            # Justify both.
            test_file.write_text(
                "fn ok() {\n    // sleep-ok: timer behavior under test\n    std::thread::sleep(Duration::from_millis(5));\n}\n",
                encoding="utf-8",
            )
            untracked.write_text("fn good() { tokio::time::sleep(d); // sleep-ok: timeout under test\n}\n", encoding="utf-8")
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(violations, [])

    def test_committed_sleep_caught_on_branch_and_after_merge_to_main(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)

            test_file = repo / "crates/mare-cli/tests/suite/sample.rs"
            test_file.parent.mkdir(parents=True)
            test_file.write_text("fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            # Commit a bare sleep on a feature branch.
            subprocess.run(["git", "-C", str(repo), "checkout", "-b", "feat"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            test_file.write_text("fn ok() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "add bare sleep"], check=True, stdout=subprocess.PIPE)

            for explicit in (None, "HEAD~1"):
                checked, violations = check_repo(repo, explicit_base=explicit)
                self.assertTrue(checked)
                self.assertEqual(len(violations), 1, (explicit, violations))
                self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

            # Fast-forward to main (HEAD == main, no origin/main, clean tree):
            # without explicit base, cannot infer baseline; with explicit base, catches it.
            subprocess.run(["git", "-C", str(repo), "checkout", "main"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "merge", "--ff-only", "feat"], check=True, stdout=subprocess.PIPE)
            with self.assertRaises(RuntimeError):
                check_repo(repo, explicit_base=None)
            checked, violations = check_repo(repo, explicit_base="HEAD~1")
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

            # Non-fast-forward merge commit on main: same behavior.
            subprocess.run(["git", "-C", str(repo), "reset", "--hard", "HEAD~1"], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "merge", "--no-ff", "feat", "-m", "merge feat"], check=True, stdout=subprocess.PIPE)
            with self.assertRaises(RuntimeError):
                check_repo(repo, explicit_base=None)
            checked, violations = check_repo(repo, explicit_base="HEAD~1")
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

    def test_inline_cfg_test_in_src_rs(self) -> None:
        diff = """\
diff --git a/crates/mare-cli/src/lib.rs b/crates/mare-cli/src/lib.rs
--- a/crates/mare-cli/src/lib.rs
+++ b/crates/mare-cli/src/lib.rs
@@ -1,2 +1,12 @@
+pub fn prod() {
+    std::thread::sleep(Duration::from_millis(5));
+}
+#[cfg(test)]
+mod tests {
+    #[test]
+    fn bad_test() {
+        std::thread::sleep(Duration::from_millis(5));
+    }
+}
"""
        violations = check_diff_text(diff)
        self.assertEqual(len(violations), 1, violations)
        self.assertIn("crates/mare-cli/src/lib.rs:8:", violations[0])

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)

            src = repo / "crates/mare-cli/src/lib.rs"
            src.parent.mkdir(parents=True)
            src.write_text(
                "pub fn prod() {}\n\n#[cfg(test)]\nmod tests {\n    fn a() {}\n    fn b() {}\n    fn c() {}\n    fn d() {}\n    fn e() {}\n}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            # Edit far below #[cfg(test)] so #[cfg(test)] is outside the 3-line diff hunk.
            src.write_text(
                "pub fn prod() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n\n#[cfg(test)]\nmod tests {\n    fn a() {}\n    fn b() {}\n    fn c() {}\n    fn d() {}\n    fn e() {\n        tokio::time::sleep(d);\n    }\n}\n",
                encoding="utf-8",
            )
            # Also add an untracked src/**/*.rs with inline #[cfg(test)].
            untracked = repo / "crates/mare-cli/src/extra.rs"
            untracked.write_text(
                "pub fn ok_prod() { std::thread::sleep(d); }\n#[cfg(test)]\nmod t {\n    fn bad() { std::thread::sleep(d); }\n}\n",
                encoding="utf-8",
            )
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 2, violations)
            self.assertTrue(any("crates/mare-cli/src/lib.rs:12:" in v for v in violations), violations)
            self.assertTrue(any("crates/mare-cli/src/extra.rs:4:" in v for v in violations), violations)

    def test_multi_commit_ff_merge_falls_through_main_to_origin_main(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)

            sample = repo / "crates/mare-cli/tests/suite/sample.rs"
            other = repo / "crates/mare-cli/tests/suite/other.rs"
            sample.parent.mkdir(parents=True)
            sample.write_text("fn ok() {}\n", encoding="utf-8")
            other.write_text("fn other() {}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)
            base_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", base_sha], check=True)

            subprocess.run(["git", "-C", str(repo), "checkout", "-b", "feat"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            sample.write_text("fn ok() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "c1: add sleep"], check=True, stdout=subprocess.PIPE)

            other.write_text("fn other() { let _ = 1; }\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "c2: clean"], check=True, stdout=subprocess.PIPE)

            subprocess.run(["git", "-C", str(repo), "checkout", "main"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "merge", "--ff-only", "feat"], check=True, stdout=subprocess.PIPE)

            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

            # When both main and origin/main are fast-forwarded to HEAD,
            # default base resolution must refuse to silently fall back to HEAD~1.
            head_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", head_sha], check=True)
            with self.assertRaises(RuntimeError):
                check_repo(repo)
            checked, violations = check_repo(repo, explicit_base=base_sha)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

    def test_composite_cfg_test_attributes(self) -> None:
        diff = """\
diff --git a/crates/mare-cli/src/lib.rs b/crates/mare-cli/src/lib.rs
--- a/crates/mare-cli/src/lib.rs
+++ b/crates/mare-cli/src/lib.rs
@@ -1,0 +1,20 @@
+#[cfg(not(test))]
+pub fn prod_only() {
+    std::thread::sleep(Duration::from_millis(5));
+}
+#[cfg(any(test, unix))]
+pub fn prod_unix() {
+    std::thread::sleep(Duration::from_millis(5));
+}
+#[cfg(all(test, unix))]
+mod unix_tests {
+    #[test]
+    fn bad_unix_test() {
+        std::thread::sleep(Duration::from_millis(5));
+    }
+}
+#[cfg(all(test, unix))]
+fn helper_with_array() -> [u8; 1] {
+    std::thread::sleep(Duration::from_millis(5));
+    [0]
+}
"""
        violations = check_diff_text(diff)
        self.assertEqual(len(violations), 2, violations)
        self.assertIn("crates/mare-cli/src/lib.rs:13:", violations[0])
        self.assertIn("crates/mare-cli/src/lib.rs:18:", violations[1])

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)

            src = repo / "crates/mare-cli/src/lib.rs"
            src.parent.mkdir(parents=True)
            src.write_text(
                "#[cfg(all(test, unix))]\nmod unix_tests {\n    fn a() {}\n    fn b() {}\n    fn c() {}\n    fn d() {}\n    fn e() {}\n}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            src.write_text(
                "#[cfg(any(test, unix))]\npub fn prod_unix() {\n    std::thread::sleep(d);\n}\n"
                "#[cfg(all(test, unix))]\nfn helper() -> [u8; 1] {\n    std::thread::sleep(d);\n    [0]\n}\n"
                "#[cfg(all(test, unix))]\nmod unix_tests {\n    fn a() {}\n    fn b() {}\n    fn c() {}\n    fn d() {}\n    fn e() {\n        tokio::time::sleep(d);\n    }\n}\n",
                encoding="utf-8",
            )
            untracked = repo / "crates/mare-cli/src/extra.rs"
            untracked.write_text(
                "#[cfg(not(test))]\nfn prod() { std::thread::sleep(d); }\n"
                "#[cfg(any(test, unix))]\nfn prod_unix() { std::thread::sleep(d); }\n"
                "#[cfg(all(test, unix))]\nfn helper() -> [u8; 1] { std::thread::sleep(d); [0] }\n"
                "#[cfg(all(test, unix))]\nmod t {\n    fn bad() { std::thread::sleep(d); }\n}\n",
                encoding="utf-8",
            )
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 4, violations)
            self.assertTrue(any("crates/mare-cli/src/lib.rs:7:" in v for v in violations), violations)
            self.assertTrue(any("crates/mare-cli/src/lib.rs:17:" in v for v in violations), violations)
            self.assertTrue(any("crates/mare-cli/src/extra.rs:6:" in v for v in violations), violations)
            self.assertTrue(any("crates/mare-cli/src/extra.rs:9:" in v for v in violations), violations)

    def test_ignores_sleep_in_strings_and_comments(self) -> None:
        diff = """\
diff --git a/crates/mare-cli/tests/suite/foo.rs b/crates/mare-cli/tests/suite/foo.rs
--- a/crates/mare-cli/tests/suite/foo.rs
+++ b/crates/mare-cli/tests/suite/foo.rs
@@ -1,0 +1,12 @@
+fn t() {
+    let label = "sleep(1)";
+    let raw = r#"tokio::time::sleep(d)"#;
+    /* std::thread::sleep(d); */
+    let x = 1; // sleep(1)
+    // sleep-ok: intentional delay
+    std::thread::sleep(Duration::from_millis(5));
+    std::thread::sleep(Duration::from_millis(10)); // sleep-ok: inline reason
+    let y = 2;
+    std::thread::sleep(Duration::from_millis(20));
+}
diff --git a/crates/mare-cli/tests/bar.py b/crates/mare-cli/tests/bar.py
--- a/crates/mare-cli/tests/bar.py
+++ b/crates/mare-cli/tests/bar.py
@@ -1,0 +1,5 @@
+label = "time.sleep(1)"
+msg = 'time.sleep(0.1)'
+x = 1  # time.sleep(1)
+time.sleep(0.2)
"""
        violations = check_diff_text(diff)
        self.assertEqual(len(violations), 2, violations)
        self.assertIn("crates/mare-cli/tests/suite/foo.rs:10:", violations[0])
        self.assertIn("crates/mare-cli/tests/bar.py:4:", violations[1])

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
            base_file = repo / "crates/mare-cli/tests/suite/base.rs"
            base_file.parent.mkdir(parents=True)
            base_file.write_text("fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            untracked = repo / "crates/mare-cli/tests/suite/new_test.rs"
            untracked.write_text(
                'fn t() {\n    let s = "sleep(1)";\n    /* sleep(2); */\n    std::thread::sleep(d);\n}\n',
                encoding="utf-8",
            )
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/new_test.rs:4:", violations[0])

    def test_shallow_clone_does_not_fall_back_to_empty_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            origin = tmp_path / "origin"
            subprocess.run(["git", "init", "-b", "main", str(origin)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(origin), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(origin), "config", "user.name", "Test"], check=True)

            hist = origin / "crates/mare-cli/tests/suite/historical.rs"
            hist.parent.mkdir(parents=True)
            hist.write_text("fn old() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-m", "historical sleep"], check=True, stdout=subprocess.PIPE)

            # A true root commit (non-shallow) still uses empty-tree as baseline.
            checked, violations = check_repo(origin, explicit_base=None)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("crates/mare-cli/tests/suite/historical.rs:2:", violations[0])

            clean = origin / "crates/mare-cli/tests/suite/clean.rs"
            clean.write_text("fn clean() {}\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-m", "clean second commit"], check=True, stdout=subprocess.PIPE)

            shallow = tmp_path / "shallow"
            subprocess.run(
                ["git", "clone", "--depth", "1", f"file://{origin}", str(shallow)],
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            # Shallow clone has no HEAD~1, but it is NOT a root commit; it must refuse
            # to fall back to empty-tree and scan historical sleeps.
            with self.assertRaises(RuntimeError):
                check_repo(shallow, explicit_base=None)

    def test_python_fstring_sleep_detection_and_literal_exclusions(self) -> None:
        diff = """\
diff --git a/crates/mare-cli/tests/bar.py b/crates/mare-cli/tests/bar.py
--- a/crates/mare-cli/tests/bar.py
+++ b/crates/mare-cli/tests/bar.py
@@ -1,0 +1,8 @@
+literal = f"time.sleep(1)"
+escaped = f"{{time.sleep(1)}}"
+inner_str = f"{label('time.sleep(1)')}"
+fmt = f"{x:>10}"
+message = f"delay: {time.sleep(1)}"
+nested = f"{f'{time.sleep(2)}'}"
+escaped_and_expr = f"{{{time.sleep(3)}}}"
+rf_str = rf"time.sleep(1)\\n{time.sleep(4)}"
"""
        violations = check_diff_text(diff)
        self.assertEqual(len(violations), 4, violations)
        self.assertIn("crates/mare-cli/tests/bar.py:5:", violations[0])
        self.assertIn("crates/mare-cli/tests/bar.py:6:", violations[1])
        self.assertIn("crates/mare-cli/tests/bar.py:7:", violations[2])
        self.assertIn("crates/mare-cli/tests/bar.py:8:", violations[3])

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
            base_file = repo / "crates/mare-cli/tests/base_test.py"
            base_file.parent.mkdir(parents=True)
            base_file.write_text("x = 1\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-m", "base"], check=True, stdout=subprocess.PIPE)

            untracked = repo / "scripts/test_fstring_sleep.py"
            untracked.parent.mkdir(parents=True, exist_ok=True)
            untracked.write_text(
                'literal = f"time.sleep(1)"\n'
                'escaped = f"{{time.sleep(1)}}"\n'
                'inner_str = f"{label(\'time.sleep(1)\')}"\n'
                'message = f"delay: {time.sleep(1)}"\n',
                encoding="utf-8",
            )
            checked, violations = check_repo(repo)
            self.assertTrue(checked)
            self.assertEqual(len(violations), 1, violations)
            self.assertIn("scripts/test_fstring_sleep.py:4:", violations[0])


def main() -> int:
    parser = argparse.ArgumentParser(description="Forbid unjustified new sleep() calls in test code.")
    parser.add_argument("--base", help="Base git ref/commit (defaults to merge-base with main)")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SleepGateTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    try:
        checked, violations = check_repo(ROOT, args.base)
    except RuntimeError as err:
        print(f"new sleeps: {err}", file=sys.stderr)
        return 2
    if not checked:
        print("new sleeps: n/a (no .git)")
        return 0
    if violations:
        for v in violations:
            print(v, file=sys.stderr)
        print(
            f"new sleeps: {len(violations)} unjustified sleep(s) in test diff; "
            "wait on an event/condition or add `// sleep-ok: <reason>` (`# sleep-ok: <reason>` in Python)",
            file=sys.stderr,
        )
        return 1
    print("new sleeps: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
