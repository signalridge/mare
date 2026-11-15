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


def _is_comment_only(line: str, lang: str) -> bool:
    stripped = line.lstrip()
    if lang == "rust":
        return stripped.startswith("//")
    return stripped.startswith("#")


def _has_sleep(line: str, lang: str) -> bool:
    if _is_comment_only(line, lang):
        return False
    pattern = RUST_SLEEP_RE if lang == "rust" else PYTHON_SLEEP_RE
    return bool(pattern.search(line))


def _has_sleep_ok(line: str, lang: str) -> bool:
    pattern = RUST_OK_RE if lang == "rust" else PYTHON_OK_RE
    return bool(pattern.search(line))


def check_diff_text(diff_text: str) -> list[str]:
    """Return a list of violation strings from unified diff output."""
    violations: list[str] = []
    current_file: str | None = None
    lang: str | None = None
    new_line_no = 0
    prev_line: str = ""

    for raw in diff_text.splitlines():
        if raw.startswith("+++ "):
            path = raw[4:]
            if path.startswith("b/"):
                path = path[2:]
            if path == "/dev/null":
                current_file = None
                lang = None
            else:
                current_file = path
                lang = is_test_file(path)
            prev_line = ""
            continue
        if raw.startswith("--- ") or raw.startswith("diff --git "):
            continue
        if current_file is None or lang is None:
            continue

        hunk = HUNK_RE.match(raw)
        if hunk:
            new_line_no = int(hunk.group(1))
            prev_line = ""
            continue

        if raw.startswith("-"):
            continue
        if raw.startswith("+"):
            content = raw[1:]
            if _has_sleep(content, lang):
                if not (_has_sleep_ok(content, lang) or _has_sleep_ok(prev_line, lang)):
                    violations.append(
                        f"{current_file}:{new_line_no}: new sleep without `sleep-ok: <reason>`: {content.strip()}"
                    )
            prev_line = content
            new_line_no += 1
        elif raw.startswith(" "):
            prev_line = raw[1:]
            new_line_no += 1
        elif raw == r"\ No newline at end of file":
            continue

    return violations


def check_untracked_file(path: Path, rel_path: str) -> list[str]:
    """Check an untracked test file for unjustified sleep calls."""
    lang = is_test_file(rel_path)
    if lang is None or not path.is_file():
        return []
    violations: list[str] = []
    prev_line = ""
    for lineno, content in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
        if _has_sleep(content, lang):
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
    head_sha = head.stdout.strip() if head.returncode == 0 else ""
    for candidate in ("main", "origin/main"):
        if _git(repo, "rev-parse", "--verify", candidate).returncode == 0:
            mb = _git(repo, "merge-base", candidate, "HEAD")
            if mb.returncode == 0 and mb.stdout.strip():
                mb_sha = mb.stdout.strip()
                if mb_sha != head_sha:
                    return mb_sha
                break
    parent = _git(repo, "rev-parse", "--verify", "HEAD~1")
    if parent.returncode == 0 and parent.stdout.strip():
        return parent.stdout.strip()
    empty_tree = _git(repo, "hash-object", "-t", "tree", "/dev/null")
    if empty_tree.returncode == 0 and empty_tree.stdout.strip():
        return empty_tree.stdout.strip()
    if head_sha:
        return head_sha
    raise RuntimeError("unable to resolve git base commit")


def check_repo(repo: Path, explicit_base: str | None = None) -> tuple[bool, list[str]]:
    """Return (checked, violations). checked is False when .git is absent."""
    if not (repo / ".git").exists():
        return False, []
    base = resolve_base(repo, explicit_base)
    diff = _git(repo, "diff", "--no-ext-diff", "--unified=3", base)
    if diff.returncode != 0:
        raise RuntimeError(f"git diff failed: {diff.stderr.strip()}")
    violations = check_diff_text(diff.stdout)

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

            # Fast-forward to main (HEAD == main, clean working tree): must still catch it.
            subprocess.run(["git", "-C", str(repo), "checkout", "main"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "merge", "--ff-only", "feat"], check=True, stdout=subprocess.PIPE)
            for explicit in (None, "HEAD~1"):
                checked, violations = check_repo(repo, explicit_base=explicit)
                self.assertTrue(checked)
                self.assertEqual(len(violations), 1, (explicit, violations))
                self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])

            # Non-fast-forward merge commit on main: must still catch it.
            subprocess.run(["git", "-C", str(repo), "reset", "--hard", "HEAD~1"], check=True, stdout=subprocess.PIPE)
            subprocess.run(["git", "-C", str(repo), "merge", "--no-ff", "feat", "-m", "merge feat"], check=True, stdout=subprocess.PIPE)
            for explicit in (None, "HEAD~1"):
                checked, violations = check_repo(repo, explicit_base=explicit)
                self.assertTrue(checked)
                self.assertEqual(len(violations), 1, (explicit, violations))
                self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", violations[0])


def main() -> int:
    parser = argparse.ArgumentParser(description="Forbid unjustified new sleep() calls in test code.")
    parser.add_argument("--base", help="Base git ref/commit (defaults to merge-base with main)")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SleepGateTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    checked, violations = check_repo(ROOT, args.base)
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
