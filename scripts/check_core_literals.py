#!/usr/bin/env python3
"""Ratchet built-in service name literals in core Rust sources."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import tempfile
import unittest
from collections import Counter
from pathlib import Path

from check_lua_public_api import _init_temp_git, ast_grep_matches, baseline_growth_errors, read_git_baseline_text, rust_lua_string

CONTRACTS = Path("crates/mare-plugin/preset/types/mare/services/contracts")
SOURCES = (Path("crates/mare-kernel/src"), Path("crates/mare-host/src"))
BASELINE = Path("scripts/baselines/core-service-literals.txt")
CFG_TEST = {
    "all": [{"kind": "attribute_item"}, {"regex": r"^#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]$"}],
    "stopBy": {"not": {"any": [{"kind": "attribute_item"}, {"kind": "line_comment"}, {"kind": "block_comment"}]}},
}


def scan(root: Path, files: list[Path], rule: dict, what: str) -> list[dict]:
    if not files:
        return []
    result = subprocess.run(
        ["ast-grep", "scan", "--inline-rules", json.dumps(rule), "--json=compact", *map(str, files)],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    return ast_grep_matches(result.returncode, result.stdout, result.stderr, what)


def service_names(root: Path) -> set[str]:
    paths = sorted(
        path.relative_to(root)
        for path in (root / CONTRACTS).glob("*.lua")
        if path.name not in {"schema.lua", "events.lua"}
    )
    if not paths or CONTRACTS / "names.lua" not in paths:
        raise ValueError(f"built-in service contracts missing in {CONTRACTS}")
    rule = {
        "id": "contract-names",
        "language": "Lua",
        "rule": {"all": [{"kind": "field"}, {"inside": {"kind": "table_constructor", "inside": {"kind": "expression_list", "inside": {"kind": "return_statement", "inside": {"kind": "chunk"}}}}}]},
    }
    names: set[str] = set()
    table_rule = {
        "id": "contract-tables",
        "language": "Lua",
        "rule": {"all": [{"kind": "table_constructor"}, {"inside": {"kind": "expression_list", "inside": {"kind": "return_statement", "inside": {"kind": "chunk"}}}}]},
    }
    seen_files = {match["file"] for match in scan(root, paths, table_rule, "service contract table scanner")}
    for match in scan(root, paths, rule, "service contract scanner"):
        key = re.match(r"\s*(?:\[\s*(['\"])([A-Za-z0-9_-]+)\1\s*\]|([A-Za-z_][A-Za-z0-9_]*))\s*=", match["text"])
        if key is None:
            raise ValueError(f"unsupported service contract key in {match['file']}: {match['text'][:80]}")
        names.add(key[2] or key[3])
    missing = {path.as_posix() for path in paths} - seen_files
    if missing:
        raise ValueError(f"no returned service contract table found in {', '.join(sorted(missing))}")
    return names


def excluded_external_modules(root: Path, files: list[Path]) -> set[Path]:
    rule = {"id": "test-modules", "language": "Rust", "rule": {"all": [{"kind": "mod_item"}, {"follows": CFG_TEST}]}}
    matches = scan(root, files, rule, "test module scanner")
    excluded: set[Path] = set()
    for match in matches:
        declaration = re.fullmatch(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", match["text"].strip())
        if not declaration:
            continue
        source = Path(match["file"])
        base = source.parent if source.name in {"lib.rs", "main.rs", "mod.rs"} else source.parent / source.stem
        modules = scan(root, [source], {"id": "modules", "language": "Rust", "rule": {"kind": "mod_item"}}, "module scanner")
        position = match["range"]["byteOffset"]["start"]
        ancestors = []
        for module in modules:
            span = module["range"]["byteOffset"]
            name = re.match(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{", module["text"])
            if name and span["start"] < position < span["end"]:
                ancestors.append((span["start"], name[1]))
        for _, name in sorted(ancestors):
            base /= name
        attrs = scan(
            root,
            [source],
            {"id": "attributes", "language": "Rust", "rule": {"any": [{"kind": "attribute_item"}, {"kind": "line_comment"}, {"kind": "block_comment"}]}},
            "module attribute scanner",
        )
        content = (root / source).read_bytes()
        cursor = position
        custom_path = None
        for attr in sorted(attrs, key=lambda item: item["range"]["byteOffset"]["start"], reverse=True):
            span = attr["range"]["byteOffset"]
            if span["end"] > cursor:
                continue
            if content[span["end"] : cursor].strip():
                break
            path_attr = re.fullmatch(r'#\s*\[\s*path\s*=\s*"([^"\\]+)"\s*\]', attr["text"])
            if path_attr:
                custom_path = path_attr[1]
            cursor = span["start"]
        if custom_path is not None:
            custom_base = base if ancestors else source.parent
            custom_file = (root / custom_base / custom_path).resolve()
            try:
                custom_file = custom_file.relative_to(root.resolve())
            except ValueError:
                continue  # outside the scanned source roots
            excluded.add(custom_file)
            module = custom_file.with_suffix("")
        else:
            module = base / declaration[1]
            excluded.add(module.with_suffix(".rs"))
        excluded.update(path for path in files if module in path.parents)
    return excluded


def collect_literals(root: Path) -> list[str]:
    names = service_names(root)
    files = sorted(
        path.relative_to(root)
        for directory in SOURCES
        for path in (root / directory).rglob("*.rs")
        if not path.name.endswith("_tests.rs") and path.name != "tests.rs" and "tests" not in path.relative_to(root / directory).parts
    )
    inner_cfg = {
        "id": "test-files",
        "language": "Rust",
        "rule": {"all": [{"kind": "inner_attribute_item"}, {"inside": {"kind": "source_file"}}, {"regex": r"^#!\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]$"}]},
    }
    excluded = excluded_external_modules(root, files)
    excluded.update(Path(match["file"]) for match in scan(root, files, inner_cfg, "test file scanner"))
    files = [path for path in files if path not in excluded]
    # The attribute belongs to the preceding sibling, not the module/function node.
    # Checking every ancestor also excludes nested items inside an inline test module.
    rule = {
        "id": "core-literal",
        "language": "Rust",
        "rule": {"all": [{"any": [{"kind": "string_literal"}, {"kind": "raw_string_literal"}]}, {"not": {"inside": {"follows": CFG_TEST, "stopBy": "end"}}}]},
    }
    found = []
    for match in scan(root, files, rule, "core literal scanner"):
        text = match["text"]
        if not (text.startswith('"') or re.match(r'^r#*"', text)):
            continue  # byte and C strings are not Rust str literals
        value, _ = rust_lua_string(text)
        if value in names:
            found.append(f"{Path(match['file']).as_posix()}:{value}")
    return sorted(found)


def parse_baseline(text: str, label: object) -> Counter[str]:
    lines = text.splitlines()
    if lines != sorted(lines) or any(not line or ":" not in line for line in lines):
        raise ValueError(f"{label} must contain sorted file:name entries")
    return Counter(lines)


def check_repo(root: Path, base: str | None = None) -> list[str]:
    actual = Counter(collect_literals(root))
    baseline = parse_baseline((root / BASELINE).read_text(encoding="utf-8"), BASELINE)
    errors = []
    if base is not None:
        base_counts = parse_baseline(read_git_baseline_text(root, BASELINE, base), f"{base}:{BASELINE.as_posix()}")
        errors.extend(baseline_growth_errors(baseline, base_counts, base, "core service literal"))
    for key in sorted(actual.keys() | baseline.keys()):
        if actual[key] > baseline[key]:
            errors.append(f"new core service literal {key}: found {actual[key]}, baseline {baseline[key]}")
        elif actual[key] < baseline[key]:
            errors.append(f"stale core service literal baseline {key}: found {actual[key]}, baseline {baseline[key]}")
    return errors


class CoreLiteralTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="mare-core-literals-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        contracts = self.root / "crates/mare-plugin/preset/types/mare/services/contracts"
        contracts.mkdir(parents=True)
        (contracts / "names.lua").write_text('return { ["agent"] = {}, ["query"] = {} }\n')
        (contracts / "theme.lua").write_text('return { ["theme"] = {} }\n')
        (contracts / "schema.lua").write_text('return { ["not_a_service"] = {} }\n')
        self.source = self.root / "crates/mare-kernel/src/probe.rs"
        self.source.parent.mkdir(parents=True)
        (self.root / "crates/mare-host/src").mkdir(parents=True)
        self.baseline = self.root / "scripts/baselines/core-service-literals.txt"
        self.baseline.parent.mkdir(parents=True)
        self.baseline.write_text("")

    def test_new_literal_fails(self) -> None:
        self.source.write_text('fn probe() { let _ = "agent"; }\n')
        errors = check_repo(self.root)
        self.assertTrue(any("probe.rs:agent" in error for error in errors), errors)

    def test_empty_contract_table_has_no_service_names(self) -> None:
        (self.root / CONTRACTS / "theme.lua").write_text("return {}\n")
        self.source.write_text('fn probe() { let _ = "theme"; }\n')
        try:
            errors = check_repo(self.root)
        except ValueError as error:
            self.fail(f"empty contract table rejected: {error}")
        self.assertEqual(errors, [])

    def test_events_only_contract_file_is_ignored(self) -> None:
        (self.root / CONTRACTS / "events.lua").write_text('return { ["tool"] = { owner = "tools", events = {} } }\n')
        self.source.write_text('fn probe() { let _ = "tool"; }\n')
        self.assertEqual(check_repo(self.root), [])

    def test_removed_literal_fails_with_stale_baseline(self) -> None:
        self.source.write_text('fn probe() {}\n')
        self.baseline.write_text('crates/mare-kernel/src/probe.rs:agent\n')
        errors = check_repo(self.root)
        self.assertTrue(any("stale" in error and "probe.rs:agent" in error for error in errors), errors)

    def test_repeat_literal_and_escaped_or_raw_literals_are_counted(self) -> None:
        self.source.write_text('fn probe() { let _ = "agent"; let _ = r#"agent"#; let _ = "\\x61gent"; }\n')
        self.baseline.write_text('crates/mare-kernel/src/probe.rs:agent\n')
        errors = check_repo(self.root)
        self.assertTrue(any("probe.rs:agent" in error for error in errors), errors)
        self.baseline.write_text('crates/mare-kernel/src/probe.rs:agent\n' * 3)
        self.assertEqual(check_repo(self.root), [])

    def test_test_modules_test_files_and_comments_are_ignored(self) -> None:
        self.source.write_text(
            '// "agent"\n'
            '/* "query" */\n'
            '#[cfg(test)]\n#[allow(dead_code)]\nmod checks { const S: &str = "agent"; mod nested { const Q: &str = "query"; } }\n'
            '#[cfg(test)]\nfn test_only() { let _ = "agent"; }\n'
            '#[cfg(test)]\nmod outside;\n'
            '#[cfg(test)]\n#[path = "custom.rs"]\nmod custom;\n'
            'fn probe() { let _ = "not_a_service"; }\n'
        )
        (self.source.parent / "other_tests.rs").write_text('const A: &str = "agent";\n')
        (self.source.parent / "probe").mkdir()
        (self.source.parent / "probe/outside.rs").write_text('const A: &str = "agent";\n')
        (self.source.parent / "custom.rs").write_text('const A: &str = "agent";\n')
        (self.source.parent / "test_only.rs").write_text('#![cfg(test)]\nconst A: &str = "agent";\n')
        self.assertEqual(check_repo(self.root), [])

    def test_checkout_with_tests_in_parent_path_is_scanned(self) -> None:
        root = self.root / "tests" / "checkout"
        contracts = root / CONTRACTS
        contracts.mkdir(parents=True)
        (contracts / "names.lua").write_text('return { ["agent"] = {} }\n')
        source = root / "crates/mare-kernel/src/probe.rs"
        source.parent.mkdir(parents=True)
        source.write_text('const S: &str = "agent";\n')
        (root / "crates/mare-host/src").mkdir(parents=True)
        baseline = root / BASELINE
        baseline.parent.mkdir(parents=True)
        baseline.write_text("")
        self.assertTrue(any("probe.rs:agent" in error for error in check_repo(root)))


    def test_base_monotonicity_rejects_growth_and_allows_shrink(self) -> None:
        self.source.write_text('fn probe() { let _ = "agent"; }\n')
        self.baseline.write_text('crates/mare-kernel/src/probe.rs:agent\n')
        _init_temp_git(self.root, "base")
        self.assertEqual(check_repo(self.root, base="HEAD"), [])
        self.source.write_text('fn probe() { let _ = "agent"; let _ = "agent"; }\n')
        self.baseline.write_text('crates/mare-kernel/src/probe.rs:agent\n' * 2)
        self.assertTrue(any("grew" in e and "probe.rs:agent" in e for e in check_repo(self.root, base="HEAD")))
        self.source.write_text('fn probe() {}\n')
        self.baseline.write_text("")
        self.assertEqual(check_repo(self.root, base="HEAD"), [])
        with self.assertRaises(ValueError):
            check_repo(self.root, base="nonexistent-ref")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--base", help="git ref whose baseline must not grow")
    args = parser.parse_args()
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CoreLiteralTests)
        return int(not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful())
    errors = check_repo(Path(__file__).resolve().parents[1], base=args.base)
    for error in errors:
        print(error)
    if not errors:
        print("core service literals: baseline matches")
    return int(bool(errors))


if __name__ == "__main__":
    raise SystemExit(main())
