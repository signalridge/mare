#!/usr/bin/env python3
"""Keep the inventory of binding files with ungated I/O from growing."""

from __future__ import annotations

import argparse
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BASELINE = Path("scripts/exec_ctx_ratchet.txt")
SOURCE = Path("crates/mare-binding/src")
IO_TOKENS = (
    "std::fs::", "tokio::fs", "File::open", "File::create", "OpenOptions",
    "Command::new", "std::process::Command", "tokio::process", "TcpStream",
    "TcpListener", "UdpSocket", "UnixStream", "UnixListener", "reqwest::",
)
MARKER = "// exec-ctx: not a tool entry ("


def scan(root: Path) -> set[str]:
    paths = set()
    for path in (root / SOURCE).rglob("*.rs"):
        relative = path.relative_to(root)
        if path.name == "tests.rs" or path.name.endswith("_tests.rs") or "tests" in relative.parts:
            continue
        source = path.read_text(encoding="utf-8")
        if any(token in source for token in IO_TOKENS) and "exec_ctx::" not in source and MARKER not in source:
            paths.add(relative.as_posix())
    return paths


def check(root: Path) -> list[str]:
    baseline = {
        line.strip() for line in (root / BASELINE).read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    }
    listed = scan(root)
    errors = [
        f"{path}: new file reaches fs/process/network without exec_ctx: route it through exec_ctx or add the marker with a reason"
        for path in sorted(listed - baseline)
    ]
    errors.extend(
        f"{path}: remove it from the baseline — the ratchet only shrinks"
        for path in sorted(baseline - listed)
    )
    return errors


class RatchetTests(unittest.TestCase):
    def test_new_and_removed_io_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / SOURCE
            source.mkdir(parents=True)
            baseline = root / BASELINE
            baseline.parent.mkdir(parents=True)
            baseline.write_text("crates/mare-binding/src/old.rs\n", encoding="utf-8")
            old = source / "old.rs"
            old.write_text('fn old() { std::fs::read("x"); }\n', encoding="utf-8")
            new = source / "new.rs"
            new.write_text("fn new() {}\n", encoding="utf-8")
            self.assertEqual(check(root), [])
            new.write_text('fn new() { std::fs::read("x"); }\n', encoding="utf-8")
            self.assertIn("new file reaches", "\n".join(check(root)))
            new.write_text("fn new() {}\n", encoding="utf-8")
            old.write_text("fn old() {}\n", encoding="utf-8")
            self.assertIn("ratchet only shrinks", "\n".join(check(root)))

    def test_exclusions_and_marker(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / SOURCE
            (source / "tests").mkdir(parents=True)
            for name in ("tests.rs", "thing_tests.rs", "tests/example.rs"):
                (source / name).write_text("std::fs::read", encoding="utf-8")
            (source / "marked.rs").write_text(f"{MARKER} helper)\nstd::fs::read", encoding="utf-8")
            (source / "gated.rs").write_text("exec_ctx::check(); std::fs::read", encoding="utf-8")
            self.assertEqual(scan(root), set())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return 0 if unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(RatchetTests)).wasSuccessful() else 1
    errors = check(ROOT)
    if errors:
        for error in errors:
            print(error)
        return 1
    print(f"exec_ctx ratchet: ok ({len(scan(ROOT))} baseline files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
