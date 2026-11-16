#!/usr/bin/env python3
"""Python inventory ratchet check (M11-LANG L0). Stdlib-only."""

from __future__ import annotations

import fnmatch
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import tomllib

VALID_CATEGORIES = {"example", "check", "manual", "eval", "migrating"}
FORBIDDEN_PTY_TOKENS = ("open" + "pty", "pty." + "fork")
MARE_INVOKE_RE = re.compile(r"""(?:^|[\s"'\[])mare(?:\s+|["'])""")
SKIP_DIRS = {".git", "target", "target-wt", "__pycache__", ".venv", "node_modules"}


def list_python_files(root: pathlib.Path) -> tuple[list[str], set[str] | None]:
    """Return (all_non_ignored_py_files, tracked_files_or_none)."""
    if (root / ".git").exists():
        res = subprocess.run(
            ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "*.py"],
            cwd=root,
            capture_output=True,
            check=True,
        )
        files = sorted(p for p in res.stdout.decode("utf-8").split("\0") if p)
        tracked_res = subprocess.run(
            ["git", "ls-files", "-z", "*.py"],
            cwd=root,
            capture_output=True,
            check=True,
        )
        tracked = {p for p in tracked_res.stdout.decode("utf-8").split("\0") if p}
        return files, tracked

    files: list[str] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
        for name in filenames:
            if name.endswith(".py"):
                rel = pathlib.Path(dirpath, name).relative_to(root).as_posix()
                files.append(rel)
    return sorted(files), None


def is_glob(pattern: str) -> bool:
    return any(ch in pattern for ch in "*?[")


def match_pattern(path: str, pattern: str) -> bool:
    """Match a POSIX relative path against a manifest glob pattern."""
    if "**" in pattern:
        # Handle `prefix/**/suffix` where `**` matches zero or more path segments.
        regex = re.escape(pattern)
        regex = regex.replace(r"/\*\*/", r"/(?:.*/)?")
        regex = regex.replace(r"\*\*/", r"(?:.*/)?")
        regex = regex.replace(r"/\*\*", r"(?:/.*)?")
        regex = regex.replace(r"\*", r"[^/]*")
        return re.fullmatch(regex, path) is not None
    # Single-star fnmatch per segment: `*` must not cross `/`.
    parts_p = path.split("/")
    parts_pat = pattern.split("/")
    if len(parts_p) != len(parts_pat):
        return False
    return all(fnmatch.fnmatchcase(p, pat) for p, pat in zip(parts_p, parts_pat))


def count_lines(path: pathlib.Path) -> int:
    return len(path.read_bytes().splitlines())


def check_repo(root: pathlib.Path) -> list[str]:
    errors: list[str] = []
    manifest_path = root / ".config" / "python-files.toml"
    if not manifest_path.is_file():
        return [f"missing manifest: {manifest_path}"]

    data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    entries = data.get("file", [])
    if not isinstance(entries, list):
        return ["manifest: [[file]] must be an array of tables"]

    py_files, tracked = list_python_files(root)
    py_file_set = set(py_files)

    if tracked is not None:
        for t in sorted(tracked):
            if match_pattern(t, "evals/tasks/*/tests/mare_log.py"):
                errors.append(f"tracked mare_log.py copy must be deleted: {t}")

    matched_files: dict[str, list[dict]] = {f: [] for f in py_files}

    for idx, entry in enumerate(entries):
        pattern = entry.get("path")
        category = entry.get("category")
        max_lines = entry.get("max_lines")
        if not isinstance(pattern, str) or not pattern:
            errors.append(f"entry #{idx}: missing 'path'")
            continue
        if category not in VALID_CATEGORIES:
            errors.append(f"entry {pattern}: invalid category {category!r}")
            continue
        if not isinstance(max_lines, int) or max_lines < 0:
            errors.append(f"entry {pattern}: invalid max_lines {max_lines!r}")
            continue
        if category == "migrating":
            mig_id = entry.get("id")
            if not isinstance(mig_id, str) or not mig_id.strip():
                errors.append(f"entry {pattern}: migrating entry must carry non-empty 'id'")

        if is_glob(pattern):
            members = entry.get("files")
            if (
                not isinstance(members, list)
                or not members
                or not all(isinstance(m, str) and m for m in members)
            ):
                errors.append(f"entry {pattern}: glob pattern must list expected 'files'")
                continue
            for m in members:
                if not match_pattern(m, pattern):
                    errors.append(f"entry {pattern}: listed file {m} does not match pattern")
                elif m not in py_file_set:
                    errors.append(f"registered file missing: {m} (under {pattern})")
            member_set = set(members)
            hits = [f for f in py_files if match_pattern(f, pattern) and f in member_set]
        else:
            hits = [f for f in py_files if match_pattern(f, pattern)]
            if not hits:
                errors.append(f"registered path does not match any file: {pattern}")
                continue

        for f in hits:
            matched_files[f].append(entry)
            lines = count_lines(root / f)
            if lines > max_lines:
                errors.append(f"{f}: {lines} lines exceeds max_lines {max_lines}")

    for f, f_entries in matched_files.items():
        if not f_entries:
            errors.append(f"unregistered python file: {f}")
            continue
        if len(f_entries) > 1:
            pats = [e["path"] for e in f_entries]
            errors.append(f"{f}: matched multiple manifest entries: {pats}")
            continue

        category = f_entries[0]["category"]
        if match_pattern(f, "crates/**/tests/*.py") or match_pattern(f, "crates/**/tests/**/*.py"):
            if category != "migrating":
                errors.append(
                    f"{f}: files under crates/**/tests/ must have category 'migrating', got {category!r}"
                )

        text = (root / f).read_text(encoding="utf-8", errors="replace")
        if category not in ("manual", "migrating"):
            for tok in FORBIDDEN_PTY_TOKENS:
                if tok in text:
                    errors.append(f"{f} ({category}): forbidden PTY primitive {tok!r}")

        if match_pattern(f, "evals/**/tests/check.py"):
            for lineno, line in enumerate(text.splitlines(), 1):
                if MARE_INVOKE_RE.search(line):
                    errors.append(
                        f"{f}:{lineno}: eval verifier must not invoke mare ({line.strip()})"
                    )

    return errors


def run_self_test() -> None:
    def setup_tree(tmp: pathlib.Path, manifest: str, files: dict[str, str]) -> pathlib.Path:
        (tmp / ".config").mkdir(parents=True, exist_ok=True)
        (tmp / ".config" / "python-files.toml").write_text(manifest, encoding="utf-8")
        for rel, body in files.items():
            p = tmp / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(body, encoding="utf-8")
        return tmp

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "scripts/ok.py"\ncategory = "check"\nmax_lines = 5\n',
            {"scripts/ok.py": "print(1)\n"},
        )
        assert check_repo(root) == [], f"expected pass, got {check_repo(root)}"

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "scripts/ok.py"\ncategory = "check"\nmax_lines = 5\n',
            {"scripts/ok.py": "print(1)\n", "scripts/extra.py": "x = 1\n"},
        )
        errs = check_repo(root)
        assert any("unregistered python file: scripts/extra.py" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "scripts/ok.py"\ncategory = "check"\nmax_lines = 1\n',
            {"scripts/ok.py": "a = 1\nb = 2\n"},
        )
        errs = check_repo(root)
        assert any("exceeds max_lines 1" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "scripts/missing.py"\ncategory = "check"\nmax_lines = 5\n',
            {},
        )
        errs = check_repo(root)
        assert any("does not match any file" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "evals/tasks/*/tests/check.py"\ncategory = "eval"\nmax_lines = 5\n'
            'files = ["evals/tasks/t1/tests/check.py", "evals/tasks/t2/tests/check.py"]\n',
            {"evals/tasks/t1/tests/check.py": "x = 1\n"},
        )
        errs = check_repo(root)
        assert any("evals/tasks/t2/tests/check.py" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "evals/tasks/*/tests/check.py"\ncategory = "eval"\nmax_lines = 5\n',
            {"evals/tasks/t1/tests/check.py": "x = 1\n"},
        )
        errs = check_repo(root)
        assert any("must list expected 'files'" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "evals/tasks/*/tests/check.py"\ncategory = "eval"\nmax_lines = 5\n'
            'files = ["evals/tasks/t1/tests/check.py"]\n',
            {"evals/tasks/t1/tests/check.py": "x = 1\n", "evals/tasks/t2/tests/check.py": "x = 1\n"},
        )
        errs = check_repo(root)
        assert any("unregistered python file: evals/tasks/t2/tests/check.py" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "evals/tasks/*/tests/check.py"\ncategory = "eval"\nmax_lines = 5\n'
            'files = ["evals/tasks/t1/tests/check.py", "evals/tasks/t2/tests/check.py"]\n',
            {"evals/tasks/t1/tests/check.py": "x = 1\n", "evals/tasks/t2/tests/check.py": "x = 1\n"},
        )
        assert check_repo(root) == [], check_repo(root)

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "crates/mare-cli/tests/foo.py"\ncategory = "check"\nmax_lines = 5\n',
            {"crates/mare-cli/tests/foo.py": "x = 1\n"},
        )
        errs = check_repo(root)
        assert any("must have category 'migrating'" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "scripts/bad_pty.py"\ncategory = "check"\nmax_lines = 5\n',
            {"scripts/bad_pty.py": f"os.{'open' + 'pty'}()\n"},
        )
        errs = check_repo(root)
        assert any("forbidden PTY primitive" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as d:
        root = setup_tree(
            pathlib.Path(d),
            '[[file]]\npath = "evals/tasks/t1/tests/check.py"\ncategory = "eval"\nmax_lines = 5\n',
            {"evals/tasks/t1/tests/check.py": 'subprocess.run(["mare", "--help"])\n'},
        )
        errs = check_repo(root)
        assert any("must not invoke mare" in e for e in errs), errs

    print("check_python.py: self-test passed")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        run_self_test()
        return 0

    root = pathlib.Path(__file__).resolve().parent.parent
    errors = check_repo(root)
    if errors:
        for e in errors:
            print(f"ERROR: {e}", file=sys.stderr)
        return 1
    print("check_python.py: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
