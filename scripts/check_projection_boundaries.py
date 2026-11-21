#!/usr/bin/env python3
"""Keep wire projection at its registered transport and storage boundaries."""

from __future__ import annotations

import argparse
import tempfile
import unittest
from pathlib import Path

import check_core_literals
from check_core_literals import excluded_external_modules, scan
from check_seams import is_test_path

ROOT = Path(__file__).resolve().parent.parent
CFG_TEST = {
    "all": [{"kind": "attribute_item"}, {"regex": r"^#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\s*,.*\))\s*\)\s*\]$"}],
    "stopBy": {"not": {"any": [{"kind": "attribute_item"}, {"kind": "line_comment"}, {"kind": "block_comment"}]}},
}
# The shared external-module resolver reads this rule from its module.
check_core_literals.CFG_TEST = CFG_TEST
INNER_CFG = {"id": "test-files", "language": "Rust", "rule": {"all": [
    {"kind": "inner_attribute_item"}, {"inside": {"kind": "source_file"}},
    {"regex": r"^#!\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]$"},
]}}
ALLOWED = {
    "crates/mare-binding/src/peer_client/lua.rs",
    "crates/mare-binding/src/projection/json.rs", "crates/mare-binding/src/projection/lua_walk.rs",
    "crates/mare-binding/src/projection/mod.rs", "crates/mare-binding/src/session_query/reader.rs",
    "crates/mare-binding/src/session_query/search.rs", "crates/mare-binding/src/session_query/trace.rs",
    "crates/mare-binding/src/store/session.rs",
    "crates/mare-cli/src/acp/wire.rs",
    "crates/mare-cli/src/headless_output.rs",
    "crates/mare-cli/src/peer.rs", "crates/mare-cli/src/rpc/mod.rs",
    "crates/mare-kernel/src/dispatch/tap/log.rs",
    # These implement the common projector and RpcError's generic callback forwarding.
    "crates/mare-protocol/src/lib.rs", "crates/mare-shared/src/wire_projection.rs",
}
RULE = {
    "id": "projection-boundary",
    "language": "Rust",
    "rule": {"all": [
        {"kind": "call_expression"},
        {"has": {"field": "function", "regex": r"\bproject_(?:json(?:_checked)?|str|bytes)$"}},
        {"not": {"inside": {"follows": CFG_TEST, "stopBy": "end"}}},
    ]},
}


def violations(root: Path) -> list[str]:
    files = sorted(p.relative_to(root) for p in (root / "crates").rglob("*.rs")
                   if not is_test_path(p.relative_to(root).as_posix()))
    excluded = excluded_external_modules(root, files)
    excluded.update(Path(match["file"]) for match in scan(root, files, INNER_CFG, "test file scanner"))
    files = [p for p in files if p not in excluded and p.as_posix() not in ALLOWED]
    return sorted(
        f"{item['file']}:{item['range']['start']['line'] + 1}: projection outside an approved boundary"
        for item in scan(root, files, RULE, "projection boundary scanner")
    )


class ProjectionBoundaryTests(unittest.TestCase):
    def test_production_and_test_boundaries(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            bad = root / "crates/example/src/lib.rs"
            bad.parent.mkdir(parents=True)
            tests = (
                '#[cfg(test)]\nmod tests { fn sample(p: &P, v: &mut V) { p.project_str("x"); } }\n'
                '#[cfg(all(test, unix))]\nmod unix_tests { fn sample(p: &P) { p.project_bytes(b"x"); } }\n'
                '#[cfg(all(test, windows))]\nmod win_tests { fn sample(p: &P) { p.project_json("x"); } }\n'
                '#[cfg(all(test, unix))]\n#[path = "fixture.rs"]\nmod fixture;\n'
            )
            bad.write_text('fn emit(p: &P) { p.project_json("x"); p.project_bytes(b"x"); }\n' + tests)
            (bad.parent / "fixture.rs").write_text('fn sample(p: &P) { p.project_bytes(b"x"); }\n')
            (bad.parent / "test_only.rs").write_text('#![cfg(test)]\nfn sample(p: &P) { p.project_json("x"); }\n')
            for path in ("crates/mare-cli/src/rpc/mod.rs", "crates/mare-binding/src/projection/lua_walk.rs"):
                allowed = root / path
                allowed.parent.mkdir(parents=True)
                allowed.write_text('fn send(p: &P) { p.project_json("x"); p.project_bytes(b"x"); }\n')
            found = violations(root)
            self.assertEqual(len(found), 2, found)
            self.assertTrue(all("crates/example/src/lib.rs:1:" in item for item in found))
            bad.write_text(tests)
            self.assertEqual(violations(root), [])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        result = unittest.TextTestRunner(verbosity=2).run(
            unittest.defaultTestLoader.loadTestsFromTestCase(ProjectionBoundaryTests)
        )
        return int(not result.wasSuccessful())
    found = violations(ROOT)
    for item in found:
        print(item)
    print(f"projection boundaries: {len(found)} violation(s)")
    return int(bool(found))


if __name__ == "__main__":
    raise SystemExit(main())
