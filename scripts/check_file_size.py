#!/usr/bin/env python3
"""Warn on Rust (.rs) and Lua (.lua) file line counts against .config/file-size.toml."""

import argparse
import fnmatch
import pathlib
import sys
import tempfile
import tomllib
import unittest

DEFAULT_CONFIG = ".config/file-size.toml"
SCAN_ROOT = "crates"
GENERATED_MARKERS = (
    "@generated",
    "auto-generated",
    "automatically generated",
    "do not edit",
)


def is_excluded(path: pathlib.Path, rel_posix: str, exclude_globs: list[str]) -> bool:
    """Exclude test files, generated files, data-table files, and configured globs."""
    parts = rel_posix.split("/")
    name = parts[-1]

    # Test files
    if "tests" in parts or name in ("tests.rs", "tests.lua"):
        return True
    if name.endswith(("_tests.rs", "_test.rs", "_tests.lua", "_test.lua")):
        return True

    # Generated files (by path/name or header marker)
    if "generated" in parts or "target" in parts:
        return True
    if name.endswith((".generated.rs", ".generated.lua", "_generated.rs", "_generated.lua")):
        return True

    # Data-table files
    if "data" in parts or name.endswith(
        ("_table.rs", "_tables.rs", "_data.rs", "_table.lua", "_tables.lua", "_data.lua")
    ):
        return True

    if any(fnmatch.fnmatch(rel_posix, pat) for pat in exclude_globs):
        return True

    try:
        with path.open("r", encoding="utf-8", errors="replace") as fh:
            head = "".join(fh.readline() for _ in range(5)).lower()
        if any(marker in head for marker in GENERATED_MARKERS):
            return True
    except OSError:
        pass

    return False


def count_lines(path: pathlib.Path) -> int:
    with path.open("rb") as fh:
        return sum(1 for _ in fh)


def check_repo(root: pathlib.Path, config_rel: str = DEFAULT_CONFIG) -> list[str]:
    warnings: list[str] = []
    config_path = root / config_rel
    if not config_path.is_file():
        return [f"missing config file: {config_rel}"]

    with config_path.open("rb") as fh:
        cfg = tomllib.load(fh)

    limits = cfg.get("limits", {})
    rs_max = limits.get("rs_max", 1000)
    lua_max = limits.get("lua_max", 800)
    exclude_globs = [str(p) for p in limits.get("exclude", [])]

    registry: dict[str, dict] = {}
    for idx, entry in enumerate(cfg.get("file", [])):
        rel = entry.get("path", "")
        max_lines = entry.get("lines")
        reason = str(entry.get("reason", "")).strip()
        ledger = str(entry.get("ledger", "")).strip()
        if not rel or not isinstance(max_lines, int) or max_lines <= 0:
            warnings.append(f"file[{idx}]: invalid path or lines in {config_rel}")
            continue
        if not reason:
            warnings.append(f"file[{idx}] ({rel}): missing non-empty reason")
        if not ledger:
            warnings.append(f"file[{idx}] ({rel}): missing non-empty ledger")
        if rel in registry:
            warnings.append(f"duplicate registry entry for {rel}")
        registry[rel] = entry

    scan_dir = root / SCAN_ROOT
    if not scan_dir.is_dir():
        return [f"missing scan directory: {SCAN_ROOT}"]

    ext_limits = {".rs": rs_max, ".lua": lua_max}
    for path in sorted(scan_dir.rglob("*")):
        if not path.is_file():
            continue
        limit = ext_limits.get(path.suffix)
        if limit is None:
            continue
        rel = path.relative_to(root).as_posix()
        if is_excluded(path, rel, exclude_globs):
            continue
        lines = count_lines(path)
        entry = registry.get(rel)
        if lines > limit:
            if entry is None:
                warnings.append(
                    f"{rel}: {lines} lines exceeds {limit} (newly over limit; not registered in {config_rel})"
                )
            elif isinstance(entry.get("lines"), int):
                base_lines = entry["lines"]
                delta = lines - base_lines
                if delta > 0:
                    warnings.append(
                        f"{rel}: {lines} lines exceeds {limit} (registered baseline {base_lines}, +{delta} growth)"
                    )
                else:
                    warnings.append(
                        f"{rel}: {lines} lines exceeds {limit} (registered baseline {base_lines})"
                    )

    return warnings


class FileSizeSelfTests(unittest.TestCase):
    def _make_repo(self, tmp: str, toml_text: str, files: dict[str, str | int]) -> pathlib.Path:
        root = pathlib.Path(tmp)
        (root / ".config").mkdir(parents=True, exist_ok=True)
        (root / ".config" / "file-size.toml").write_text(toml_text, encoding="utf-8")
        for rel, content in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, int):
                p.write_text("line\n" * content, encoding="utf-8")
            else:
                p.write_text(content, encoding="utf-8")
        return root

    def test_unregistered_rs_over_limit_warns_and_exits_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {"crates/a/src/big.rs": 1001},
            )
            warns = check_repo(root)
            self.assertTrue(any("newly over limit" in w for w in warns), warns)
            self.assertEqual(main(["--root", str(root)]), 0)

    def test_unregistered_lua_over_limit_warns_and_exits_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {"crates/a/preset/big.lua": 801},
            )
            warns = check_repo(root)
            self.assertTrue(any("newly over limit" in w for w in warns), warns)
            self.assertEqual(main(["--root", str(root)]), 0)

    def test_registered_exceeding_registered_max_warns_and_exits_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                (
                    "[limits]\nrs_max = 1000\nlua_max = 800\n\n"
                    '[[file]]\npath = "crates/a/src/big.rs"\nlines = 1200\n'
                    'reason = "pending split"\nledger = "D1"\n'
                ),
                {"crates/a/src/big.rs": 1201},
            )
            warns = check_repo(root)
            self.assertTrue(any("registered baseline 1200, +1 growth" in w for w in warns), warns)
            self.assertEqual(main(["--root", str(root)]), 0)

    def test_registered_at_baseline_still_reports_over_limit_and_exits_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                (
                    "[limits]\nrs_max = 1000\nlua_max = 800\n\n"
                    '[[file]]\npath = "crates/a/src/big.rs"\nlines = 1200\n'
                    'reason = "pending split"\nledger = "D1"\n'
                ),
                {"crates/a/src/big.rs": 1200},
            )
            warns = check_repo(root)
            self.assertTrue(any("1200 lines exceeds 1000 (registered baseline 1200)" in w for w in warns), warns)
            self.assertEqual(main(["--root", str(root)]), 0)

    def test_missing_reason_or_ledger_warns(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                (
                    "[limits]\nrs_max = 1000\nlua_max = 800\n\n"
                    '[[file]]\npath = "crates/a/src/big.rs"\nlines = 1200\n'
                    'reason = ""\nledger = ""\n'
                ),
                {"crates/a/src/big.rs": 1100},
            )
            warns = check_repo(root)
            self.assertTrue(any("missing non-empty reason" in w for w in warns), warns)
            self.assertTrue(any("missing non-empty ledger" in w for w in warns), warns)
            self.assertTrue(any("registered baseline 1200" in w for w in warns), warns)

    def test_registered_within_limit_and_shrunk_file_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                (
                    "[limits]\nrs_max = 1000\nlua_max = 800\n\n"
                    '[[file]]\npath = "crates/a/src/big.rs"\nlines = 1200\n'
                    'reason = "pending split"\nledger = "D1"\n'
                ),
                {"crates/a/src/big.rs": 500, "crates/a/src/ok.rs": 1000},
            )
            warns = check_repo(root)
            self.assertEqual(warns, [])

    def test_excludes_test_generated_and_data_table_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                '[limits]\nrs_max = 1000\nlua_max = 800\nexclude = ["crates/a/src/custom_blob.rs"]\n',
                {
                    "crates/a/tests/suite.rs": 1500,
                    "crates/a/src/http_serve_tests.rs": 2705,
                    "crates/a/src/tests.rs": 1200,
                    "crates/a/src/gen_header.rs": "// @generated\n" + "line\n" * 1200,
                    "crates/a/src/schema.generated.rs": 1200,
                    "crates/a/src/opcodes_tables.rs": 1500,
                    "crates/a/src/data/unicode.rs": 1500,
                    "crates/a/src/custom_blob.rs": 1500,
                },
            )
            warns = check_repo(root)
            self.assertEqual(warns, [])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--config", default=DEFAULT_CONFIG, help="Config path relative to root")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(FileSizeSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = pathlib.Path(args.root).resolve()
    warnings = check_repo(root, args.config)
    if warnings:
        for warn in warnings:
            print(f"file-size warning: {warn}", file=sys.stderr)
        print(f"file-size check completed with {len(warnings)} warning(s) (warn-only)")
        return 0
    print("file-size check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
