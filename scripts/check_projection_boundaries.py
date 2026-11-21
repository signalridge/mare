#!/usr/bin/env python3
"""Keep wire projection at its registered transport and storage boundaries."""

from __future__ import annotations

import argparse
import tempfile
import unittest
from pathlib import Path

from check_core_literals import CFG_TEST, excluded_external_modules, scan
from check_seams import is_test_path

ROOT = Path(__file__).resolve().parent.parent
ALLOWED = {
    "crates/mare-binding/src/peer_client/lua.rs",
    "crates/mare-binding/src/projection/json.rs",
    "crates/mare-binding/src/projection/mod.rs",
    "crates/mare-binding/src/session_query/reader.rs",
    "crates/mare-binding/src/session_query/search.rs",
    "crates/mare-binding/src/session_query/trace.rs",
    "crates/mare-binding/src/store/session.rs",
    "crates/mare-cli/src/acp/wire.rs",
    "crates/mare-cli/src/headless_output.rs",
    "crates/mare-cli/src/peer.rs",
    "crates/mare-cli/src/rpc/mod.rs",
    "crates/mare-kernel/src/dispatch/tap/log.rs",
    # These implement the common projector and RpcError's generic callback forwarding.
    "crates/mare-protocol/src/lib.rs",
    "crates/mare-shared/src/wire_projection.rs",
}
RULE = {
    "id": "projection-boundary",
    "language": "Rust",
    "rule": {
        "all": [
            {"kind": "call_expression"},
            {
                "has": {
                    "field": "function",
                    "regex": r"\bproject_(?:json(?:_checked)?|str)$",
                }
            },
            {"not": {"inside": {"follows": CFG_TEST, "stopBy": "end"}}},
        ]
    },
}


def violations(root: Path) -> list[str]:
    files = sorted(
        p.relative_to(root)
        for p in (root / "crates").rglob("*.rs")
        if not is_test_path(p.relative_to(root).as_posix())
    )
    excluded = excluded_external_modules(root, files)
    files = [p for p in files if p not in excluded and p.as_posix() not in ALLOWED]
    return sorted(
        f"{item['file']}:{item['range']['start']['line'] + 1}: projection outside an approved boundary"
        for item in scan(root, files, RULE, "projection boundary scanner")
    )


class ProjectionBoundaryTests(unittest.TestCase):
    def test_rejects_production_calls_but_not_tests_or_approved_boundaries(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            bad = root / "crates/example/src/lib.rs"
            bad.parent.mkdir(parents=True)
            bad.write_text(
                "fn emit(p: &P, v: &mut V) { p.project_json(v); }\n"
                '#[cfg(test)]\nmod tests { fn sample(p: &P, v: &mut V) { p.project_str("x"); } }\n'
            )
            allowed = root / "crates/mare-cli/src/rpc/mod.rs"
            allowed.parent.mkdir(parents=True)
            allowed.write_text("fn send(p: &P, v: &mut V) { p.project_json(v); }\n")
            found = violations(root)
            self.assertEqual(len(found), 1, found)
            self.assertIn("crates/example/src/lib.rs:1:", found[0])
            bad.write_text(
                '#[cfg(test)]\nmod tests { fn sample(p: &P) { p.project_str("x"); } }\n'
            )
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
