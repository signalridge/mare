#!/usr/bin/env python3
"""Check registered test seams in product code and verify release binaries."""

import argparse
import base64
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest

DEFAULT_CONFIG = ".config/seams.toml"
SCAN_ROOT = "crates"
MARE_TEST_RE = re.compile(r"\bMARE_TEST_[A-Z0-9_]+\b")


def is_test_path(rel_posix: str) -> bool:
    parts = rel_posix.split("/")
    if "tests" in parts:
        return True
    name = parts[-1]
    return name == "tests.rs" or name.endswith("_tests.rs")


def strip_cfg_test_blocks(lines: list[str]) -> list[tuple[int, str]]:
    """Return (1-based line_no, line) excluding #[cfg(test)] / #[cfg(all(test, ...))] items."""
    out: list[tuple[int, str]] = []
    skip_attr = False
    brace_depth = 0
    in_test_block = False

    for idx, line in enumerate(lines, start=1):
        stripped = line.strip()
        if not in_test_block:
            if re.match(r"^#\[cfg\((test|all\([^)]*\btest\b[^)]*\))\)\]", stripped):
                skip_attr = True
                continue
            if skip_attr:
                if stripped.startswith("#[") or stripped == "":
                    continue
                if "{" in line:
                    brace_depth = line.count("{") - line.count("}")
                    in_test_block = brace_depth > 0
                    skip_attr = False
                    continue
                if stripped.endswith(";"):
                    skip_attr = False
                    continue
                # Multi-line signature before '{'
                continue
            out.append((idx, line))
        else:
            brace_depth += line.count("{") - line.count("}")
            if brace_depth <= 0:
                in_test_block = False
                brace_depth = 0
    return out


def strip_line_comment(line: str) -> str:
    """Strip trailing // comments outside string literals (best-effort)."""
    in_str = False
    escape = False
    for i, ch in enumerate(line):
        if escape:
            escape = False
            continue
        if ch == "\\" and in_str:
            escape = True
            continue
        if ch == '"':
            in_str = not in_str
            continue
        if not in_str and ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            return line[:i]
    return line


def has_debug_assertions_guard(lines: list[str], match_line_1based: int) -> bool:
    """Check if the match line is guarded by cfg!(debug_assertions) or #[cfg(debug_assertions)]."""
    idx = match_line_1based - 1
    line = lines[idx]
    if "cfg!(debug_assertions)" in line:
        return True
    # Look back up to 8 lines for #[cfg(debug_assertions)] or #[cfg(any(debug_assertions, ...))]
    start = max(0, idx - 8)
    for back in range(idx, start - 1, -1):
        s = lines[back].strip()
        if re.search(r"#\[cfg\([^]]*\bdebug_assertions\b[^]]*\)\]", s):
            return True
    return False


def check_inventory(root: pathlib.Path, config_rel: str = DEFAULT_CONFIG) -> list[str]:
    errors: list[str] = []
    config_path = root / config_rel
    if not config_path.is_file():
        return [f"missing config file: {config_rel}"]

    with config_path.open("rb") as fh:
        cfg = tomllib.load(fh)

    registered_env: dict[str, dict] = {}
    for entry in cfg.get("seam", []):
        env_var = entry.get("env_var", "")
        if not env_var:
            errors.append(f"invalid seam entry without env_var in {config_rel}")
            continue
        registered_env[env_var] = entry

    scan_dir = root / SCAN_ROOT
    if not scan_dir.is_dir():
        return [f"missing scan directory: {SCAN_ROOT}"]

    seen_registered: set[str] = set()
    for path in sorted(scan_dir.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if is_test_path(rel):
            continue
        raw_lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        non_test_lines = strip_cfg_test_blocks(raw_lines)
        for line_no, line in non_test_lines:
            code_part = strip_line_comment(line)
            for m in MARE_TEST_RE.finditer(code_part):
                name = m.group(0)
                if name not in registered_env:
                    errors.append(
                        f"{rel}:{line_no}: unregistered {name} in non-test source"
                    )
                    continue
                entry = registered_env[name]
                if entry.get("file") != rel:
                    errors.append(
                        f"{rel}:{line_no}: {name} found in {rel}, expected {entry.get('file')}"
                    )
                    continue
                is_env_read = "env::var" in code_part or "var_os(" in code_part or "var(" in code_part
                if is_env_read:
                    if not has_debug_assertions_guard(raw_lines, line_no):
                        errors.append(
                            f"{rel}:{line_no}: {name} is not guarded by debug_assertions"
                        )
                    seen_registered.add(name)

    for name, entry in registered_env.items():
        if name not in seen_registered:
            errors.append(
                f"registered seam {name} ({entry.get('file')}) not found in non-test source"
            )

    faux = cfg.get("faux")
    if faux:
        faux_path = root / faux["file"]
        if not faux_path.is_file():
            errors.append(f"missing faux loader file: {faux['file']}")
        else:
            faux_text = faux_path.read_text(encoding="utf-8", errors="replace")
            has_feature_gate = (
                'feature = "faux"' in faux_text and "debug_assertions" in faux_text
            )
            if not has_feature_gate:
                errors.append(
                    f"{faux['file']}: provider-faux must be gated by debug_assertions or feature = \"faux\""
                )

    return errors


def list_excluded_test_modules(root: pathlib.Path) -> list[str]:
    """List test modules/files under crates/*/tests/** gated by #[cfg(debug_assertions)]."""
    hits: list[str] = []
    for path in sorted((root / SCAN_ROOT).glob("*/tests/**/*.rs")):
        rel = path.relative_to(root).as_posix()
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        for idx, line in enumerate(lines, start=1):
            if re.search(r"#\[cfg\([^]]*\bdebug_assertions\b[^]]*\)\]", line):
                next_line = lines[idx].strip() if idx < len(lines) else ""
                hits.append(f"{rel}:{idx}: {next_line}")
    return hits


def rpc_exchange(
    binary: pathlib.Path,
    requests: list[dict],
    env: dict[str, str],
    cwd: pathlib.Path,
    extra_args: list[str] | None = None,
) -> list[dict]:
    args = [str(binary), "--rpc", "--no-session", "--yolo"]
    if extra_args:
        args.extend(extra_args)
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    proc = subprocess.run(
        args,
        input=payload,
        text=True,
        capture_output=True,
        env=env,
        cwd=str(cwd),
        timeout=30,
        check=False,
    )
    responses: list[dict] = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if "id" in obj:
            responses.append(obj)
    if not responses and proc.returncode != 0:
        raise RuntimeError(
            f"rpc failed (rc={proc.returncode}): {proc.stderr.strip()}"
        )
    return responses


def verify_release_seams_inert(binary: pathlib.Path) -> None:
    """Counter-examples proving registered seams are inert in a release binary."""
    if not binary.is_file():
        raise RuntimeError(f"release binary not found: {binary}")

    with tempfile.TemporaryDirectory(prefix="mare-seam-verify-") as tmp:
        root = pathlib.Path(tmp)
        mare_home = root / "mare_home"
        ws = root / "ws"
        mare_home.mkdir()
        ws.mkdir()

        base_env = dict(os.environ)
        base_env["MARE_HOME"] = str(mare_home)

        # 1. MARE_TEST_FS_FAULT=write-then-eio:fault.txt must be ignored in release.
        fs_env = dict(base_env, MARE_TEST_FS_FAULT="write-then-eio:fault.txt")
        content = b"hello-release-seam"
        resps = rpc_exchange(
            binary,
            [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "fs.write",
                    "params": {
                        "path": "fault.txt",
                        "dataBase64": base64.b64encode(content).decode("ascii"),
                        "atomic": False,
                    },
                },
                {"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}},
            ],
            env=fs_env,
            cwd=ws,
        )
        write_resp = next((r for r in resps if r.get("id") == 2), None)
        if not write_resp or "error" in write_resp:
            raise RuntimeError(f"MARE_TEST_FS_FAULT was not inert: {write_resp}")
        written = (ws / "fault.txt").read_bytes()
        if written != content:
            raise RuntimeError(
                f"MARE_TEST_FS_FAULT corrupted write in release: got {written!r}"
            )

        # 2. MARE_TEST_UNSTABLE_READ=2026-01-01T00-00-00_busy.jsonl must be ignored in release.
        busy_name = "2026-01-01T00-00-00_busy.jsonl"
        busy_path = ws / busy_name
        header = {
            "type": "session",
            "version": 1,
            "id": "2026-01-01T00-00-00_busy",
            "timestamp": "2026-01-01T00:00:00Z",
            "cwd": str(ws),
        }
        busy_path.write_text(json.dumps(header) + "\n", encoding="utf-8")
        unstable_env = dict(base_env, MARE_TEST_UNSTABLE_READ=busy_name)
        resps = rpc_exchange(
            binary,
            [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session.resume",
                    "params": {"session": str(busy_path)},
                },
                {"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}},
            ],
            env=unstable_env,
            cwd=ws,
        )
        resume_resp = next((r for r in resps if r.get("id") == 2), None)
        if resume_resp and "error" in resume_resp:
            msg = str(resume_resp["error"])
            if "changed" in msg or "unstable" in msg.lower():
                raise RuntimeError(
                    f"MARE_TEST_UNSTABLE_READ was not inert: {resume_resp}"
                )

        # 3. MARE_TEST_CLIPBOARD=osc52: verify a Lua plugin calling mare.clipboard.copy
        # does NOT report "skipped (MARE_TEST_CLIPBOARD)" in release.
        plugin_dir = mare_home / "config" / "plugins" / "seam_probe"
        plugin_dir.mkdir(parents=True)
        (plugin_dir / "init.lua").write_text(
            'local r = mare.clipboard.copy("probe")\n'
            'if r and r.error and string.find(r.error, "MARE_TEST_CLIPBOARD", 1, true) then\n'
            '  error("seam active: " .. r.error)\n'
            "end\n",
            encoding="utf-8",
        )
        clip_env = dict(base_env, MARE_TEST_CLIPBOARD="osc52")
        proc = subprocess.run(
            [str(binary), "-p", "--model", "openai/gpt-4o", "--no-session", "hi"],
            input="",
            text=True,
            capture_output=True,
            env=clip_env,
            cwd=str(ws),
            timeout=30,
            check=False,
        )
        combined = proc.stdout + proc.stderr
        if "MARE_TEST_CLIPBOARD" in combined:
            raise RuntimeError(f"MARE_TEST_CLIPBOARD was not inert: {combined}")


def verify_faux_absent(binary: pathlib.Path) -> None:
    if not binary.is_file():
        raise RuntimeError(f"release binary not found: {binary}")
    with tempfile.TemporaryDirectory(prefix="mare-faux-absent-") as tmp:
        env = dict(os.environ, MARE_HOME=tmp)
        proc = subprocess.run(
            [str(binary), "-p", "--model", "faux/echo", "--no-session", "hi"],
            input="",
            text=True,
            capture_output=True,
            env=env,
            cwd=tmp,
            timeout=30,
            check=False,
        )
        if proc.returncode == 0:
            raise RuntimeError(
                "release binary unexpectedly succeeded with model faux/echo"
            )


def verify_faux_present(binary: pathlib.Path) -> None:
    if not binary.is_file():
        raise RuntimeError(f"faux release binary not found: {binary}")
    with tempfile.TemporaryDirectory(prefix="mare-faux-present-") as tmp:
        env = dict(os.environ, MARE_HOME=tmp)
        proc = subprocess.run(
            [str(binary), "-p", "--model", "faux/echo", "--no-session", "hi"],
            input="",
            text=True,
            capture_output=True,
            env=env,
            cwd=tmp,
            timeout=30,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"faux release binary failed with faux/echo (rc={proc.returncode}): "
                f"{proc.stdout}{proc.stderr}"
            )


class SeamSelfTests(unittest.TestCase):
    def _make_repo(self, tmp: str, files: dict[str, str]) -> pathlib.Path:
        root = pathlib.Path(tmp)
        (root / ".config").mkdir(parents=True, exist_ok=True)
        (root / ".config" / "seams.toml").write_text(
            '[[seam]]\nenv_var = "MARE_TEST_OK"\n'
            'file = "crates/a/src/ok.rs"\nsymbol = "f"\ncondition = "#[cfg(debug_assertions)]"\n\n'
            '[faux]\nfile = "crates/p/src/loader.rs"\nsymbol = "FAUX"\n'
            'condition = "debug_assertions or feature = \\"faux\\""\n',
            encoding="utf-8",
        )
        for rel, content in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(content, encoding="utf-8")
        return root

    def test_valid_inventory_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/a/src/ok_tests.rs": 'const X: &str = "MARE_TEST_TESTONLY";\n',
                    "crates/a/src/in_mod.rs": (
                        "#[cfg(test)]\nmod tests {\n"
                        '    const Y: &str = "MARE_TEST_UNITONLY";\n}\n'
                    ),
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            self.assertEqual(check_inventory(root), [])

    def test_unregistered_seam_in_non_test_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/a/src/bad.rs": 'fn g() { let _ = std::env::var("MARE_TEST_ROGUE"); }\n',
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("unregistered MARE_TEST_ROGUE" in e for e in errs), errs)

    def test_unguarded_registered_seam_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": 'fn f() {\n    let _ = std::env::var("MARE_TEST_OK");\n}\n',
                    "crates/p/src/loader.rs": (
                        '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
                        "const FAUX: usize = 1;\n"
                    ),
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("not guarded by debug_assertions" in e for e in errs), errs)

    def test_unguarded_faux_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(
                tmp,
                {
                    "crates/a/src/ok.rs": (
                        "fn f() {\n    #[cfg(debug_assertions)]\n"
                        '    let _ = std::env::var("MARE_TEST_OK");\n}\n'
                    ),
                    "crates/p/src/loader.rs": "const FAUX: usize = 1;\n",
                },
            )
            errs = check_inventory(root)
            self.assertTrue(any("provider-faux must be gated" in e for e in errs), errs)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--config", default=DEFAULT_CONFIG, help="Seams config path")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    parser.add_argument(
        "--list-excluded-test-modules",
        action="store_true",
        help="List test modules excluded when not(debug_assertions)",
    )
    parser.add_argument("--verify-release", type=pathlib.Path, help="Verify seams inert on release binary")
    parser.add_argument("--verify-faux-absent", type=pathlib.Path, help="Verify faux/echo absent on release binary")
    parser.add_argument("--verify-faux-present", type=pathlib.Path, help="Verify faux/echo works on faux binary")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SeamSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = pathlib.Path(args.root).resolve()

    if args.list_excluded_test_modules:
        for item in list_excluded_test_modules(root):
            print(item)
        return 0

    if args.verify_release or args.verify_faux_absent or args.verify_faux_present:
        try:
            if args.verify_release:
                verify_release_seams_inert(args.verify_release.resolve())
                print(f"release seams inert verified: {args.verify_release}")
            if args.verify_faux_absent:
                verify_faux_absent(args.verify_faux_absent.resolve())
                print(f"release faux absent verified: {args.verify_faux_absent}")
            if args.verify_faux_present:
                verify_faux_present(args.verify_faux_present.resolve())
                print(f"release faux present verified: {args.verify_faux_present}")
        except RuntimeError as exc:
            print(f"release verification failed: {exc}", file=sys.stderr)
            return 1
        return 0

    errors = check_inventory(root, args.config)
    if errors:
        for err in errors:
            print(f"seam inventory failed: {err}", file=sys.stderr)
        return 1
    print("seam inventory passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
