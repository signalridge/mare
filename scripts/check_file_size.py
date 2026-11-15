#!/usr/bin/env python3
"""Check Rust (.rs) and Lua (.lua) file line counts against .config/file-size.toml."""

import argparse
import pathlib
import sys
import tempfile
import tomllib
import unittest

DEFAULT_CONFIG = ".config/file-size.toml"
SCAN_ROOT = "crates"


def count_lines(path: pathlib.Path) -> int:
    with path.open("rb") as fh:
        return sum(1 for _ in fh)


def check_repo(root: pathlib.Path, config_rel: str = DEFAULT_CONFIG) -> list[str]:
    errors: list[str] = []
    config_path = root / config_rel
    if not config_path.is_file():
        return [f"missing config file: {config_rel}"]

    with config_path.open("rb") as fh:
        cfg = tomllib.load(fh)

    limits = cfg.get("limits", {})
    rs_max = limits.get("rs_max", 1000)
    lua_max = limits.get("lua_max", 800)

    registry: dict[str, dict] = {}
    for idx, entry in enumerate(cfg.get("file", [])):
        rel = entry.get("path", "")
        max_lines = entry.get("lines")
        reason = str(entry.get("reason", "")).strip()
        ledger = str(entry.get("ledger", "")).strip()
        if not rel or not isinstance(max_lines, int) or max_lines <= 0:
            errors.append(f"file[{idx}]: invalid path or lines in {config_rel}")
            continue
        if not reason:
            errors.append(f"file[{idx}] ({rel}): missing non-empty reason")
        if not ledger:
            errors.append(f"file[{idx}] ({rel}): missing non-empty ledger")
        if rel in registry:
            errors.append(f"duplicate registry entry for {rel}")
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
        lines = count_lines(path)
        entry = registry.get(rel)
        if lines > limit:
            if entry is None:
                errors.append(
                    f"{rel}: {lines} lines exceeds {limit} and is not registered in {config_rel}"
                )
            elif isinstance(entry.get("lines"), int) and lines > entry["lines"]:
                errors.append(
                    f"{rel}: {lines} lines exceeds registered max {entry['lines']} in {config_rel}"
                )

    return errors


class FileSizeSelfTests(unittest.TestCase):
    def _make_repo(self, tmp: str, toml_text: str, files: dict[str, int]) -> pathlib.Path:
        root = pathlib.Path(tmp)
        (root / ".config").mkdir(parents=True, exist_ok=True)
        (root / ".config" / "file-size.toml").write_text(toml_text, encoding="utf-8")
        for rel, nlines in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("line\n" * nlines, encoding="utf-8")
        return root

    def test_unregistered_rs_over_limit_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {"crates/a/src/big.rs": 1001},
            )
            errs = check_repo(root)
            self.assertTrue(any("not registered" in e for e in errs), errs)

    def test_unregistered_lua_over_limit_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {"crates/a/preset/big.lua": 801},
            )
            errs = check_repo(root)
            self.assertTrue(any("not registered" in e for e in errs), errs)

    def test_registered_exceeding_registered_max_fails(self):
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
            errs = check_repo(root)
            self.assertTrue(any("exceeds registered max 1200" in e for e in errs), errs)

    def test_missing_reason_or_ledger_fails(self):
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
            errs = check_repo(root)
            self.assertTrue(any("missing non-empty reason" in e for e in errs), errs)
            self.assertTrue(any("missing non-empty ledger" in e for e in errs), errs)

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
            errs = check_repo(root)
            self.assertEqual(errs, [])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--config", default=DEFAULT_CONFIG, help="Config path relative to root")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(FileSizeSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = pathlib.Path(args.root).resolve()
    errors = check_repo(root, args.config)
    if errors:
        for err in errors:
            print(f"file-size check failed: {err}", file=sys.stderr)
        return 1
    print("file-size check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
