#!/usr/bin/env python3
"""Keep the inventory of binding files with ungated I/O from growing."""
from __future__ import annotations

import argparse
import re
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
    "open::that", "connect_async", "portable_pty", "WalkBuilder", "lookup_host",
)
IMPORT_IO_RE = re.compile(r"\buse\s+(?:std|tokio)::(?:(?:fs|process|net)\b|\{[^}]*\b(?:fs|process|net)\b)")
CFG_TEST_MOD_RE = re.compile(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]+\]\s*)*mod\s+(\w+)\s*;")
MARKER = "// exec-ctx: not a tool entry ("


def _is_test_file(rel: Path, src: str, test_mods: set[Path]) -> bool:
    return (
        rel in test_mods
        or rel.name == "tests.rs"
        or "_tests" in rel.stem
        or any(p == "tests" or p.endswith("_tests") for p in rel.parts[:-1])
        or "#![cfg(test)]" in src
    )


def scan(root: Path) -> set[str]:
    texts = {p: p.read_text(encoding="utf-8") for p in (root / SOURCE).rglob("*.rs")}
    test_mods = {(p.parent / f"{m.group(1)}.rs").relative_to(root) for p, t in texts.items() for m in CFG_TEST_MOD_RE.finditer(t)}
    paths = set()
    for path, src in texts.items():
        rel = path.relative_to(root)
        if not _is_test_file(rel, src, test_mods) and (any(t in src for t in IO_TOKENS) or IMPORT_IO_RE.search(src)) and "exec_ctx::" not in src and MARKER not in src:
            paths.add(rel.as_posix())
    return paths


def check(root: Path) -> list[str]:
    baseline = {l.strip() for l in (root / BASELINE).read_text(encoding="utf-8").splitlines() if l.strip() and not l.lstrip().startswith("#")}
    listed = scan(root)
    errors = [f"{p}: new file reaches fs/process/network without exec_ctx" for p in sorted(listed - baseline)]
    errors.extend(f"{p}: remove it from the baseline — the ratchet only shrinks" for p in sorted(baseline - listed))
    return errors


class RatchetTests(unittest.TestCase):
    def test_ratchet_and_exclusions(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            src = root / SOURCE
            (src / "tests").mkdir(parents=True)
            (root / BASELINE).parent.mkdir(parents=True)
            (root / BASELINE).write_text("crates/mare-binding/src/old.rs\n", encoding="utf-8")
            (src / "old.rs").write_text('fn old() { std::fs::read("x"); }\n', encoding="utf-8")
            (src / "mod.rs").write_text("#[cfg(test)]\nmod helper;\n", encoding="utf-8")
            for name in ("tests.rs", "thing_tests.rs", "http_serve_tests_body.rs", "tests/example.rs", "helper.rs"):
                (src / name).write_text("std::fs::read", encoding="utf-8")
            (src / "inner.rs").write_text("#![cfg(test)]\nstd::fs::read", encoding="utf-8")
            (src / "marked.rs").write_text(f"{MARKER} helper)\nstd::fs::read", encoding="utf-8")
            (src / "gated.rs").write_text("exec_ctx::check(); std::fs::read", encoding="utf-8")
            new = src / "new.rs"
            new.write_text("fn new() {}\n", encoding="utf-8")
            self.assertEqual(check(root), [])
            for snippet in (
                'fn f() { std::fs::read("x"); }\n',
                'use std::{fs, io};\nfn f() { let _ = fs::read("x"); }\n',
                'fn f() { let _ = open::that_detached("https://example.com"); }\n',
                'async fn f() { let _ = tokio_tungstenite::connect_async("ws://127.0.0.1").await; }\n',
            ):
                new.write_text(snippet, encoding="utf-8")
                self.assertIn("new file reaches", "\n".join(check(root)))
            new.write_text("fn new() {}\n", encoding="utf-8")
            (src / "old.rs").write_text("fn old() {}\n", encoding="utf-8")
            self.assertIn("ratchet only shrinks", "\n".join(check(root)))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    if parser.parse_args().self_test:
        return 0 if unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(RatchetTests)).wasSuccessful() else 1
    errors = check(ROOT)
    if errors:
        print("\n".join(errors))
        return 1
    print(f"exec_ctx ratchet: ok ({len(scan(ROOT))} baseline files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
