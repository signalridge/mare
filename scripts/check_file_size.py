#!/usr/bin/env python3
"""Shrink-only file-size ratchet for the CONTRIBUTING.md "One file, one job" rule.

A Rust file over 1000 lines or a Lua file over 800 lines (whole file, `wc -l`) must be
listed in scripts/file_size_baseline.json, and a listed file may not grow past its
recorded size. An entry for a file that is gone or back under the limit is stale and
must be removed. The baseline itself may not raise or add entries relative to the
baseline at the merge-base with origin/main, so a branch cannot approve its own debt
(the same anchoring as dim xtask/check/src/boundaries.rs:287 verify_ratchet_against_base).

  check_file_size.py             check (just lint, accept.sh, CI lint jobs)
  check_file_size.py --update    rewrite the baseline to current sizes; only lowers and removes
  check_file_size.py --self-test
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path, PurePosixPath
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
BASELINE = "scripts/file_size_baseline.json"
LIMITS = {".rs": 1000, ".lua": 800}
SCOPED_LIMITS = {"sdk/": {".ts": 1000, ".py": 1000}}
EXCLUDED_NAMES = (
    "*_test.rs",
    "*_tests.rs",
    "tests.rs",
    "*_spec.lua",
    "*.gen.lua",
    "*.gen.ts",
    "_protocol_gen.py",
)
EXCLUDED_DIRS = ("node_modules", "dist", "dist-test", "__pycache__")
# preset/types are LuaLS declarations; cordis mirrors upstream cordis-lua file by file.
EXCLUDED_PREFIXES = (
    "crates/mare-plugin/preset/types/",
    "crates/mare-kernel/lua/cordis/",
)
RULE = 'CONTRIBUTING.md "One file, one job"'


class GitError(Exception):
    pass


def git(root: Path, *args: str) -> str:
    out = subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=False
    )
    if out.returncode != 0:
        raise GitError(out.stderr.strip() or f"git {args[0]} failed")
    return out.stdout


def excluded(path: str) -> bool:
    p = PurePosixPath(path)
    if any(
        d == "tests" or d.endswith("_tests") or d in EXCLUDED_DIRS
        for d in p.parts[:-1]
    ):
        return True
    return any(p.match(n) for n in EXCLUDED_NAMES) or path.startswith(EXCLUDED_PREFIXES)


def limit_for(
    path: str,
    limits: dict[str, int],
    scoped_limits: dict[str, dict[str, int]] = SCOPED_LIMITS,
) -> int | None:
    suffix = PurePosixPath(path).suffix
    if suffix in limits:
        return limits[suffix]
    for prefix, prefix_limits in scoped_limits.items():
        if path.startswith(prefix) and suffix in prefix_limits:
            return prefix_limits[suffix]
    return None


def walk(root: Path) -> list[str]:
    """Files under root, minus dot directories and cargo target directories."""
    paths = []
    for top, dirs, files in os.walk(root):
        dirs[:] = [
            d
            for d in dirs
            if not d.startswith((".", "target")) and d not in EXCLUDED_DIRS
        ]
        rel = Path(top).relative_to(root)
        paths += [(rel / f).as_posix() for f in files]
    return paths


def line_counts(
    root: Path,
    limits: dict[str, int],
    scoped_limits: dict[str, dict[str, int]] = SCOPED_LIMITS,
) -> dict[str, int]:
    """Lines (newline bytes, as `wc -l`) of every checked file, untracked ones included."""
    all_exts = sorted(
        set(limits) | {ext for table in scoped_limits.values() for ext in table}
    )
    globs = [f"*{ext}" for ext in all_exts]
    try:
        listed = git(
            root,
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            *globs,
        ).split("\0")
    except (GitError, OSError):
        listed = walk(root)  # a tree shipped without .git (remote acceptance)
    counts = {}
    for path in sorted(set(filter(None, listed))):
        file = root / path
        if (
            limit_for(path, limits, scoped_limits) is not None
            and not excluded(path)
            and file.is_file()
        ):
            counts[path] = file.read_bytes().count(b"\n")
    return counts


def in_work_tree(root: Path) -> bool:
    try:
        return git(root, "rev-parse", "--is-inside-work-tree").strip() == "true"
    except (GitError, OSError):
        return False


def base_baseline(root: Path) -> dict[str, int] | None:
    """The baseline at the merge-base with origin/main (or main); None when there is none to compare."""
    try:
        refs = git(
            root,
            "for-each-ref",
            "--format=%(refname)",
            "refs/remotes/origin/main",
            "refs/heads/main",
        ).split()
        if not refs:
            raise GitError("no origin/main or main")
        ref = (
            "refs/remotes/origin/main"
            if "refs/remotes/origin/main" in refs
            else refs[0]
        )
        base = git(root, "merge-base", "HEAD", ref).strip()
    except (GitError, OSError) as err:
        # In CI a shallow checkout would silently disable the self-approval check;
        # a tree without .git (remote acceptance) has no base to compare anywhere.
        if os.environ.get("GITHUB_ACTIONS") == "true" and in_work_tree(root):
            raise SystemExit(
                f"file size: cannot resolve the merge-base with origin/main in CI ({err});"
                " the checkout needs fetch-depth: 0"
            )
        print(f"file size: skipping base comparison ({err})", file=sys.stderr)
        return None
    if not git(root, "ls-tree", "--name-only", base, "--", BASELINE).strip():
        return None  # bootstrap: the base has no baseline yet
    text = git(root, "show", f"{base}:{BASELINE}")
    try:
        return json.loads(text)
    except json.JSONDecodeError as err:
        raise SystemExit(f"{BASELINE} at merge-base {base[:12]}: {err}")


def over_limit(
    counts: dict[str, int],
    limits: dict[str, int],
    scoped_limits: dict[str, dict[str, int]] = SCOPED_LIMITS,
) -> dict[str, int]:
    return {
        p: n
        for p, n in counts.items()
        if (limit := limit_for(p, limits, scoped_limits)) is not None and n > limit
    }


def check(
    counts: dict[str, int],
    baseline: dict[str, int],
    base: dict[str, int] | None,
    limits: dict[str, int],
    scoped_limits: dict[str, dict[str, int]] = SCOPED_LIMITS,
) -> list[str]:
    errors = []
    over = over_limit(counts, limits, scoped_limits)
    for path, lines in over.items():
        if path not in baseline:
            limit = limit_for(path, limits, scoped_limits)
            errors.append(
                f"{path}: {lines} lines > {limit} limit and not in {BASELINE} (split it — {RULE})"
            )
        elif lines > baseline[path]:
            errors.append(
                f"{path}: {lines} lines > baseline {baseline[path]} (shrink-only; split it — {RULE})"
            )
    for path in sorted(baseline):
        if path not in counts:
            errors.append(
                f"{BASELINE}: stale entry {path} (file no longer exists); remove it"
            )
        elif path not in over:
            limit = limit_for(path, limits, scoped_limits)
            errors.append(
                f"{BASELINE}: stale entry {path} (now {counts[path]} lines <= {limit}); remove it"
            )
    errors += against_base(baseline, base)
    return errors


def against_base(candidate: dict[str, int], base: dict[str, int] | None) -> list[str]:
    if base is None:
        return []
    errors = []
    for path, cap in sorted(candidate.items()):
        if path not in base:
            errors.append(
                f"{BASELINE}: cannot add {path} (not in origin/main baseline)"
            )
        elif cap > base[path]:
            errors.append(
                f"{BASELINE}: {path} raised from {base[path]} to {cap} vs origin/main baseline (only shrink)"
            )
    return errors


def write_baseline(root: Path, entries: dict[str, int]) -> None:
    target = root / BASELINE
    # a plain open() keeps the umask mode; mkstemp's 0600 would hide the file from other uids
    tmp = target.with_name(f".{target.name}.tmp")
    with open(tmp, "w", encoding="utf-8", newline="\n") as f:
        f.write(json.dumps(entries, indent=2, sort_keys=True) + "\n")
    os.replace(tmp, target)


def run(
    root: Path,
    limits: dict[str, int] = LIMITS,
    update: bool = False,
    scoped_limits: dict[str, dict[str, int]] = SCOPED_LIMITS,
) -> tuple[int, list[str]]:
    counts = line_counts(root, limits, scoped_limits)
    base = base_baseline(root)
    if update:
        entries = over_limit(counts, limits, scoped_limits)
        if errors := against_base(entries, base):
            return 1, [*errors, f"{BASELINE}: not written"]
        write_baseline(root, entries)
        return 0, [f"file size: wrote {len(entries)} entries to {BASELINE}"]
    path = root / BASELINE
    baseline = json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}
    if errors := check(counts, baseline, base, limits, scoped_limits):
        return 1, errors
    return 0, [f"file size: ok ({len(counts)} files, {len(baseline)} baselined)"]


class FileSizeRatchetTests(unittest.TestCase):
    """Limits are 3 lines here; the cases follow dim boundaries.rs:546-725
    accepted_boundaries_reject_self_approval_and_allow_debt_removal: bootstrap,
    raise rejected, dropping surviving debt rejected, paying debt off passes."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "gitconfig").write_text("", encoding="utf-8")
        # A hook or `rebase -x` exports GIT_DIR and friends; they must not reach the real repo.
        # GITHUB_ACTIONS switches the missing-base skip to a failure; each test sets it itself.
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("GIT_") and k != "GITHUB_ACTIONS"
        }
        env |= {
            "GIT_CONFIG_GLOBAL": str(self.root / "gitconfig"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CEILING_DIRECTORIES": str(self.root),
        }
        patcher = mock.patch.dict(os.environ, env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.repo = self.root / "repo"
        (self.repo / "scripts").mkdir(parents=True)
        git(self.repo, "init", "-q", "-b", "main")
        (self.repo / ".gitignore").write_text("ignored/\n", encoding="utf-8")
        self.write("big.rs", 5)
        self.write("small.lua", 2)
        self.commit("no baseline yet")

    def write(self, path: str, lines: int) -> None:
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(b"x\n" * lines)

    def save(self, entries: dict[str, int]) -> None:
        (self.repo / BASELINE).write_text(json.dumps(entries) + "\n", encoding="utf-8")

    def commit(self, message: str) -> None:
        git(self.repo, "add", "-A")
        git(
            self.repo,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "--allow-empty",
            "-m",
            message,
        )

    def run_check(self, update: bool = False) -> tuple[int, str]:
        code, lines = run(
            self.repo,
            {".rs": 3, ".lua": 3},
            update,
            scoped_limits={"sdk/": {".ts": 3, ".py": 3}},
        )
        return code, "\n".join(lines)

    def assert_passes(self, update: bool = False) -> None:
        code, out = self.run_check(update)
        self.assertEqual(code, 0, out)

    def assert_fails(self, expected: str, update: bool = False) -> None:
        code, out = self.run_check(update)
        self.assertEqual(code, 1, out)
        self.assertIn(expected, out)

    def bootstrap(self) -> None:
        self.assert_fails("big.rs: 5 lines > 3 limit and not in")
        self.assert_passes(update=True)  # no baseline at the base: --update may add
        self.assertEqual(
            json.loads((self.repo / BASELINE).read_text(encoding="utf-8")),
            {"big.rs": 5},
        )
        self.assert_passes()
        self.commit("bootstrap")
        git(self.repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        git(self.repo, "checkout", "-q", "-b", "candidate")

    def test_growth_and_new_oversized_files_fail(self) -> None:
        self.bootstrap()
        self.write("big.rs", 6)
        self.assert_fails("big.rs: 6 lines > baseline 5")
        self.write("big.rs", 5)
        self.write("new/fresh.lua", 4)  # untracked, never `git add`ed
        self.assert_fails("new/fresh.lua: 4 lines > 3 limit and not in")
        self.write("small.lua", 4)
        self.assert_fails("small.lua: 4 lines > 3 limit")
        self.write("small.lua", 2)
        (self.repo / "new/fresh.lua").unlink()
        for path in (
            "tests/a.rs",
            "crate/fs_tests/b.rs",
            "c_spec.lua",
            "crates/mare-kernel/lua/cordis/d.lua",
            "ignored/e.rs",
        ):
            self.write(path, 9)
        self.assert_passes()

    def test_stale_entries_fail(self) -> None:
        self.bootstrap()
        self.write("big.rs", 3)
        self.assert_fails("stale entry big.rs (now 3 lines <= 3)")
        (self.repo / "big.rs").unlink()
        self.assert_fails("stale entry big.rs (file no longer exists)")
        self.save({})
        self.assert_passes()

    def test_baseline_cannot_raise_or_add_against_base(self) -> None:
        self.bootstrap()
        self.write("big.rs", 6)
        self.save({"big.rs": 6})
        # committed on the branch: the comparison is anchored to the merge-base, not HEAD
        self.commit("raise the cap on the branch itself")
        self.assert_fails("big.rs raised from 5 to 6 vs origin/main baseline")
        self.write("big.rs", 5)
        self.write("small.lua", 4)
        self.save({"big.rs": 5, "small.lua": 4})
        self.assert_fails("cannot add small.lua")
        self.write("small.lua", 2)
        # a rename substitutes a new entry for the accepted one
        (self.repo / "big.rs").rename(self.repo / "big_mod.rs")
        self.save({"big_mod.rs": 5})
        self.assert_fails("cannot add big_mod.rs")
        # dropping the entry of a file that is still over the limit
        self.save({})
        self.assert_fails("big_mod.rs: 5 lines > 3 limit and not in")
        (self.repo / "big_mod.rs").rename(self.repo / "big.rs")
        self.write("big.rs", 4)
        self.save({"big.rs": 4})
        # paying debt down lowers the entry
        self.assert_passes()

    def test_tree_without_git_is_still_checked(self) -> None:
        self.bootstrap()
        # an archive shipped for remote acceptance has no .git and builds into target/
        (self.repo / ".git").rename(self.root / "moved-git")
        self.write("target/debug/build/out.rs", 9)
        self.assert_passes()
        self.write("big.rs", 6)
        self.assert_fails("big.rs: 6 lines > baseline 5")

    def test_missing_base_fails_in_ci_but_skips_locally(self) -> None:
        self.bootstrap()
        # a shallow CI checkout of a PR merge ref: neither origin/main nor main exists
        git(self.repo, "update-ref", "-d", "refs/remotes/origin/main")
        git(self.repo, "branch", "-m", "main", "other")
        self.write("big.rs", 6)
        self.save({"big.rs": 6})
        self.assert_passes()  # locally the self-approval check is skipped
        with mock.patch.dict(os.environ, {"GITHUB_ACTIONS": "true"}):
            with self.assertRaises(SystemExit) as raised:
                self.run_check()
        self.assertIn("fetch-depth", str(raised.exception))

    def test_tree_without_git_skips_base_in_ci(self) -> None:
        self.bootstrap()
        (self.repo / ".git").rename(self.root / "moved-git")
        with mock.patch.dict(os.environ, {"GITHUB_ACTIONS": "true"}):
            self.assert_passes()
            self.write("big.rs", 6)
            self.assert_fails("big.rs: 6 lines > baseline 5")

    def test_update_only_lowers_and_removes(self) -> None:
        self.bootstrap()
        before = (self.repo / BASELINE).read_bytes()
        self.write("big.rs", 6)
        self.assert_fails("big.rs raised from 5 to 6", update=True)
        self.write("big.rs", 5)
        self.write("small.lua", 4)
        self.assert_fails("cannot add small.lua", update=True)
        self.assertEqual((self.repo / BASELINE).read_bytes(), before)
        self.write("small.lua", 2)
        self.write("big.rs", 4)
        umask = os.umask(0o022)
        self.addCleanup(os.umask, umask)
        self.assert_passes(update=True)
        # other uids (a container, a shared acceptance checkout) must still read it
        self.assertEqual((self.repo / BASELINE).stat().st_mode & 0o777, 0o644)
        self.assertEqual(
            json.loads((self.repo / BASELINE).read_text(encoding="utf-8")),
            {"big.rs": 4},
        )
        self.write("big.rs", 1)
        self.assert_passes(update=True)
        self.assertEqual(
            json.loads((self.repo / BASELINE).read_text(encoding="utf-8")), {}
        )
        self.assert_passes()

    def test_sdk_scoped_limits_exclude_generated_and_non_sdk(self) -> None:
        self.bootstrap()
        for path in (
            "docs-site/large.ts",
            "scripts/large.py",
            "sdk/typescript/src/protocol.gen.ts",
            "sdk/python/src/mare_sdk/_protocol_gen.py",
            "sdk/typescript/node_modules/pkg/index.ts",
            "sdk/typescript/dist/index.ts",
        ):
            self.write(path, 9)
        self.assert_passes()
        self.write("sdk/typescript/src/client.ts", 4)
        self.assert_fails("sdk/typescript/src/client.ts: 4 lines > 3 limit")
        (self.repo / "sdk/typescript/src/client.ts").unlink()
        self.write("sdk/python/src/mare_sdk/client.py", 4)
        self.assert_fails("sdk/python/src/mare_sdk/client.py: 4 lines > 3 limit")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--update",
        action="store_true",
        help="rewrite the baseline; only lowers and removes entries",
    )
    mode.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(FileSizeRatchetTests)
        return (
            0 if unittest.TextTestRunner(verbosity=1).run(suite).wasSuccessful() else 1
        )
    code, lines = run(ROOT, update=args.update)
    for line in lines:
        print(line, file=sys.stderr if code else sys.stdout)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
