#!/usr/bin/env python3
"""Warn on Rust (.rs) and Lua (.lua) file line counts against .config/file-size.toml."""

import argparse
import fnmatch
import pathlib
import re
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


_CFG_TEST_RE = re.compile(r"^#\[cfg\((test|all\([^)]*\btest\b[^)]*\))\)\]")
_LEADING_ATTR_RE = re.compile(r"^#\[[^\]]*\]\s*")


def _scan_braces(line: str) -> tuple[int, bool]:
    """Count net '{' - '}' and whether '{' appears outside comments, strings, and char literals."""
    delta = 0
    saw_open = False
    in_str = False
    escape = False
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if escape:
            escape = False
            i += 1
            continue
        if in_str:
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_str = False
            i += 1
            continue
        if ch == "/" and i + 1 < n and line[i + 1] == "/":
            break
        if ch == '"':
            in_str = True
        elif ch == "'":
            if i + 2 < n and line[i + 1] not in ("\\", "'") and line[i + 2] == "'":
                i += 3
                continue
            if i + 2 < n and line[i + 1] == "\\":
                j = i + 3
                limit = min(n, i + 14)
                while j < limit and line[j] not in ("'", '"', ";") and not line[j].isspace():
                    j += 1
                if j < limit and line[j] == "'":
                    i = j + 1
                    continue
        elif ch == "{":
            delta += 1
            saw_open = True
        elif ch == "}":
            delta -= 1
        i += 1
    return delta, saw_open


def _brace_delta(line: str) -> int:
    """Count net '{' - '}' outside // line comments, string literals, and char literals."""
    return _scan_braces(line)[0]


def count_lines(path: pathlib.Path) -> int:
    """Count lines in a file, excluding inline #[cfg(test)] blocks in Rust files."""
    with path.open("r", encoding="utf-8", errors="replace") as fh:
        lines = fh.readlines()
    if path.suffix != ".rs":
        return len(lines)

    count = 0
    skip_attr = False
    brace_depth = 0
    in_test_block = False
    for line in lines:
        stripped = line.strip()
        if not in_test_block:
            if not skip_attr:
                match = _CFG_TEST_RE.match(stripped)
                if not match:
                    count += 1
                    continue
                skip_attr = True
                text = stripped[match.end() :].strip()
                if not text:
                    continue
            else:
                text = stripped

            while True:
                attr_match = _LEADING_ATTR_RE.match(text)
                if not attr_match:
                    break
                text = text[attr_match.end() :]
            if not text:
                continue

            delta, saw_open = _scan_braces(text)
            if saw_open and delta > 0:
                brace_depth = delta
                in_test_block = True
                skip_attr = False
            elif saw_open or text.endswith(";"):
                skip_attr = False
        else:
            brace_depth += _brace_delta(line)
            if brace_depth <= 0:
                in_test_block = False
                brace_depth = 0
    return count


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


    def test_excludes_inline_cfg_test_modules_from_rs_count(self):
        with tempfile.TemporaryDirectory() as tmp:
            prod = "fn prod() {}\n" * 200
            inline_tests = (
                "#[cfg(test)]\n"
                "#[path = \"ext_tests.rs\"]\n"
                "mod ext_tests;\n\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                + ("    #[test] fn t() { let _ = \"{\"; }\n" * 600)
                + "}\n\n"
                "#[cfg(all(test, unix))]\n"
                "mod unix_tests {\n"
                + ("    #[test] fn u() {}\n" * 300)
                + "}\n"
            )
            over_prod = (
                "fn prod() {}\n" * 1001
                + "#[cfg(test)]\nmod tests {\n"
                + ("    #[test] fn t() {}\n" * 200)
                + "}\n"
            )
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {
                    "crates/a/src/with_inline_tests.rs": prod + inline_tests,
                    "crates/a/src/over_prod.rs": over_prod,
                },
            )
            warns = check_repo(root)
            self.assertFalse(
                any("with_inline_tests.rs" in w for w in warns),
                f"inline #[cfg(test)] should not count toward product lines: {warns}",
            )
            self.assertTrue(
                any("over_prod.rs: 1001 lines exceeds 1000" in w for w in warns),
                f"expected 1001 product lines (excluding 200+ inline test lines): {warns}",
            )

    def test_single_line_cfg_test_and_char_braces_count_prod_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                "[limits]\nrs_max = 1000\nlua_max = 800\n",
                {
                    "crates/a/src/single_line.rs": (
                        "#[cfg(test)] mod tests { #[test] fn t() {} }\n"
                        "fn prod() {}\n"
                    ),
                    "crates/a/src/single_line_header.rs": (
                        "#[cfg(test)] mod tests {\n"
                        "    #[test] fn t() { let _ = '{'; let _ = '\\u{7b}'; }\n"
                        "}\n"
                        "fn prod() {}\n"
                    ),
                    "crates/a/src/char_brace.rs": (
                        "#[cfg(test)]\n"
                        "mod tests {\n"
                        "    #[test] fn t() { let _ = '{'; }\n"
                        "}\n"
                        "fn prod() {}\n"
                    ),
                },
            )
            self.assertEqual(count_lines(root / "crates/a/src/single_line.rs"), 1)
            self.assertEqual(count_lines(root / "crates/a/src/single_line_header.rs"), 1)
            self.assertEqual(count_lines(root / "crates/a/src/char_brace.rs"), 1)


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
