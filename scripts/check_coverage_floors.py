#!/usr/bin/env python3
"""Check per-file line coverage against .config/coverage-floors.toml.

SPEC §3.7.1 #14 (inspired by dsh `test:coverage` per-file thresholds):
- Every Rust source file under `crates/*/src/**/*.rs` and every built-in preset
  Lua file under `crates/mare-plugin/preset/` has a line-coverage floor in
  `.config/coverage-floors.toml`.
- Any file below its floor fails.
- New files not yet listed in `.config/coverage-floors.toml` must meet the
  median of existing floors.
- Floors are ratchet-only (may only increase, never decrease).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FLOORS_PATH = REPO_ROOT / ".config" / "coverage-floors.toml"

LUAC_LINE_RE = re.compile(r"^\s*\d+\s+\[(\d+)\]\s+")


def is_rust_test_file(rel_posix: str) -> bool:
    name = rel_posix.rsplit("/", 1)[-1]
    return name == "tests.rs" or name.endswith("_tests.rs") or "/tests/" in rel_posix


def discover_rust_sources(repo_root: Path) -> list[str]:
    files: list[str] = []
    crates_dir = repo_root / "crates"
    if not crates_dir.is_dir():
        return files
    for crate_dir in sorted(crates_dir.iterdir()):
        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue
        for path in sorted(src_dir.rglob("*.rs")):
            rel = path.relative_to(repo_root).as_posix()
            if not is_rust_test_file(rel):
                files.append(rel)
    return files


def discover_lua_sources(repo_root: Path) -> list[str]:
    preset_dir = repo_root / "crates" / "mare-plugin" / "preset"
    if not preset_dir.is_dir():
        return []
    files: list[str] = []
    for path in sorted(preset_dir.glob("*.lua")):
        files.append(path.relative_to(repo_root).as_posix())
    plugins_dir = preset_dir / "plugins"
    if plugins_dir.is_dir():
        for path in sorted(plugins_dir.rglob("*.lua")):
            files.append(path.relative_to(repo_root).as_posix())
    return files


def discover_all_sources(repo_root: Path) -> list[str]:
    return sorted(set(discover_rust_sources(repo_root) + discover_lua_sources(repo_root)))


def parse_llvm_cov_json(json_path: Path, repo_root: Path) -> dict[str, float]:
    raw = json.loads(json_path.read_text(encoding="utf-8"))
    root_resolved = repo_root.resolve()
    result: dict[str, float] = {}
    for entry in raw.get("data", []):
        for file_entry in entry.get("files", []):
            filename = file_entry.get("filename", "")
            if not filename:
                continue
            p = Path(filename)
            try:
                rel = p.resolve().relative_to(root_resolved).as_posix()
            except ValueError:
                # Fallback for non-existent paths in unit tests or different mount prefixes
                norm = filename.replace("\\", "/")
                marker = "/crates/"
                idx = norm.find(marker)
                if idx == -1:
                    continue
                rel = norm[idx + 1 :]
            if not (rel.startswith("crates/") and "/src/" in rel and rel.endswith(".rs")):
                continue
            lines = file_entry.get("summary", {}).get("lines", {})
            count = int(lines.get("count", 0))
            covered = int(lines.get("covered", 0))
            pct = 100.0 if count == 0 else (100.0 * covered / count)
            result[rel] = pct
    return result


def lua_executable_lines(path: Path, luac_bin: str | None = None) -> set[int]:
    luac = luac_bin if luac_bin is not None else shutil.which("luac")
    if luac:
        proc = subprocess.run(
            [luac, "-l", "-p", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            lines: set[int] = set()
            for row in proc.stdout.splitlines():
                m = LUAC_LINE_RE.match(row)
                if m:
                    ln = int(m.group(1))
                    if ln > 0:
                        lines.add(ln)
            return lines
    # Fallback when luac is unavailable: non-empty, non-comment lines.
    lines = set()
    in_block = False
    for idx, raw_line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = raw_line.strip()
        if in_block:
            if "]]" in stripped:
                in_block = False
            continue
        if stripped.startswith("--[["):
            if "]]" not in stripped[4:]:
                in_block = True
            continue
        if not stripped or stripped.startswith("--"):
            continue
        lines.add(idx)
    return lines


def parse_lua_cov_dir(lua_cov_dir: Path, repo_root: Path, lua_files: list[str]) -> dict[str, float]:
    covered_by_file: dict[str, set[int]] = {}
    if lua_cov_dir.is_dir():
        for cov_file in sorted(lua_cov_dir.glob("*.luacov")):
            for line in cov_file.read_text(encoding="utf-8").splitlines():
                if not line.strip():
                    continue
                parts = line.split("\t", 1)
                if len(parts) != 2:
                    continue
                rel_path, nums_str = parts
                target = covered_by_file.setdefault(rel_path, set())
                for item in nums_str.split(","):
                    item = item.strip()
                    if item.isdigit():
                        target.add(int(item))

    luac_bin = shutil.which("luac")
    result: dict[str, float] = {}
    for rel in lua_files:
        abs_path = repo_root / rel
        exec_lines = lua_executable_lines(abs_path, luac_bin=luac_bin)
        if not exec_lines:
            result[rel] = 100.0
            continue
        cov_lines = covered_by_file.get(rel, set()) & exec_lines
        result[rel] = 100.0 * len(cov_lines) / len(exec_lines)
    return result


def load_floors(floors_path: Path) -> dict[str, float]:
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    raw_files = data.get("files", {})
    return {str(k): float(v) for k, v in raw_files.items()}


def compute_median_floor(floors: dict[str, float]) -> float:
    if not floors:
        return 0.0
    return float(statistics.median(floors.values()))


def check_ratchet(
    current_floors: dict[str, float],
    prev_floors: dict[str, float],
    existing_sources: set[str] | None = None,
) -> list[str]:
    errors: list[str] = []
    for path, prev_val in sorted(prev_floors.items()):
        if existing_sources is not None and path not in existing_sources:
            continue
        if path not in current_floors:
            errors.append(f"ratchet: {path} removed from floors while still present in repo (was {prev_val:.2f}%)")
        elif current_floors[path] + 1e-9 < prev_val:
            errors.append(f"ratchet: {path} floor decreased from {prev_val:.2f}% to {current_floors[path]:.2f}%")
    baseline_median = compute_median_floor(prev_floors)
    for path, curr_val in sorted(current_floors.items()):
        if path in prev_floors:
            continue
        if existing_sources is not None and path not in existing_sources:
            continue
        if curr_val + 1e-9 < baseline_median:
            errors.append(
                f"ratchet: new file {path} floor {curr_val:.2f}% is below baseline median {baseline_median:.2f}%"
            )
    return errors


def check_coverage(
    measured: dict[str, float],
    floors: dict[str, float],
    all_sources: list[str],
    prev_floors: dict[str, float] | None = None,
) -> tuple[list[str], float]:
    median_floor = compute_median_floor(prev_floors if prev_floors is not None else floors)
    failures: list[str] = []
    for path in all_sources:
        actual = measured.get(path, 0.0)
        is_new_against_baseline = prev_floors is not None and path not in prev_floors
        if is_new_against_baseline:
            registered = floors.get(path)
            if registered is not None and registered + 1e-9 >= median_floor:
                required = registered
                kind = "floor"
            else:
                required = median_floor
                kind = "new-file median"
        elif path in floors:
            required = floors[path]
            kind = "floor"
        else:
            required = median_floor
            kind = "new-file median"
        if actual + 1e-6 < required:
            failures.append(f"{path}: {actual:.2f}% < {required:.2f}% ({kind})")
    return failures, median_floor


def write_floors_toml(floors_path: Path, floors: dict[str, float]) -> None:
    lines = [
        "# Per-file line coverage floors (percentage, 0.0..=100.0).",
        "# Ratchet only: floors may only increase, never decrease.",
        "# New files not listed here default to the current median floor.",
        "",
        "[meta]",
        "version = 1",
        "",
        "[files]",
    ]
    for path in sorted(floors):
        val = math.floor(floors[path] * 100.0) / 100.0
        lines.append(f'"{path}" = {val:.2f}')
    lines.append("")
    floors_path.parent.mkdir(parents=True, exist_ok=True)
    floors_path.write_text("\n".join(lines), encoding="utf-8")


def run_live_measurement(repo_root: Path) -> tuple[dict[str, float], list[str]]:
    cargo_bin = os.environ.get("MARE_CARGO", "cargo")
    all_sources = discover_all_sources(repo_root)
    lua_sources = discover_lua_sources(repo_root)
    with tempfile.TemporaryDirectory(prefix="mare-cov-") as tmp:
        tmp_path = Path(tmp)
        lua_cov_dir = tmp_path / "luacov"
        lua_cov_dir.mkdir()
        cov_json = tmp_path / "llvm-cov.json"
        env = dict(os.environ)
        env["MARE_LUA_COV_DIR"] = str(lua_cov_dir)
        cmd = [
            cargo_bin,
            "llvm-cov",
            "nextest",
            "--workspace",
            "--no-fail-fast",
            "--json",
            "--summary-only",
            "--output-path",
            str(cov_json),
        ]
        proc = subprocess.run(cmd, cwd=repo_root, env=env, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"cargo llvm-cov failed with exit code {proc.returncode}")
        measured = parse_llvm_cov_json(cov_json, repo_root)
        measured.update(parse_lua_cov_dir(lua_cov_dir, repo_root, lua_sources))
        return measured, all_sources


def git_show_floors(repo_root: Path, git_ref: str, rel_path: str) -> dict[str, float] | None:
    proc = subprocess.run(
        ["git", "show", f"{git_ref}:{rel_path}"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    data = tomllib.loads(proc.stdout)
    return {str(k): float(v) for k, v in data.get("files", {}).items()}


class CoverageFloorsSelfTests(unittest.TestCase):
    def test_baseline_passes(self) -> None:
        floors = {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 80.0}
        measured = {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 92.5}
        failures, median = check_coverage(measured, floors, sorted(floors))
        self.assertEqual(failures, [])
        self.assertAlmostEqual(median, 65.0)

    def test_below_floor_fails(self) -> None:
        floors = {"crates/a/src/lib.rs": 70.0, "crates/b/src/lib.rs": 80.0}
        measured = {"crates/a/src/lib.rs": 69.5, "crates/b/src/lib.rs": 85.0}
        failures, _ = check_coverage(measured, floors, sorted(floors))
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/a/src/lib.rs: 69.50% < 70.00% (floor)", failures[0])

    def test_new_file_below_median_fails_and_above_passes(self) -> None:
        floors = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
        }
        all_sources = sorted(list(floors) + ["crates/d/src/new.rs"])
        # Median is 60.0; 55.0 must fail.
        measured_fail = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
            "crates/d/src/new.rs": 55.0,
        }
        failures, median = check_coverage(measured_fail, floors, all_sources)
        self.assertAlmostEqual(median, 60.0)
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/d/src/new.rs: 55.00% < 60.00% (new-file median)", failures[0])

        # 60.0 meets median and must pass.
        measured_pass = dict(measured_fail, **{"crates/d/src/new.rs": 60.0})
        failures_ok, _ = check_coverage(measured_pass, floors, all_sources)
        self.assertEqual(failures_ok, [])

    def test_ratchet_rejects_lowered_floor(self) -> None:
        prev = {"crates/a/src/lib.rs": 75.0, "crates/b/src/lib.rs": 50.0}
        curr_bad = {"crates/a/src/lib.rs": 74.0, "crates/b/src/lib.rs": 55.0}
        errors = check_ratchet(curr_bad, prev, existing_sources=set(prev))
        self.assertEqual(len(errors), 1)
        self.assertIn("decreased from 75.00% to 74.00%", errors[0])

        curr_ok = {"crates/a/src/lib.rs": 75.0, "crates/b/src/lib.rs": 55.0}
        self.assertEqual(check_ratchet(curr_ok, prev, existing_sources=set(prev)), [])

    def test_new_file_registered_below_median_rejected(self) -> None:
        prev = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
        }
        all_sources = sorted(list(prev) + ["crates/d/src/new.rs"])

        # Registering 0% or any value below baseline median (60.0%) must be rejected by ratchet.
        for low_floor in (0.0, 55.0):
            curr_bad = dict(prev, **{"crates/d/src/new.rs": low_floor})
            errors = check_ratchet(curr_bad, prev, existing_sources=set(all_sources))
            self.assertEqual(len(errors), 1)
            self.assertIn("crates/d/src/new.rs", errors[0])
            self.assertIn("below baseline median 60.00%", errors[0])

        # Effective floor in check_coverage must also remain at least baseline median (60.0%).
        curr_zero = dict(prev, **{"crates/d/src/new.rs": 0.0})
        measured_low = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
            "crates/d/src/new.rs": 10.0,
        }
        failures, median = check_coverage(measured_low, curr_zero, all_sources, prev_floors=prev)
        self.assertAlmostEqual(median, 60.0)
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/d/src/new.rs: 10.00% < 60.00% (new-file median)", failures[0])

        # Registering >= baseline median and meeting it passes.
        curr_ok = dict(prev, **{"crates/d/src/new.rs": 65.0})
        measured_ok = dict(measured_low, **{"crates/d/src/new.rs": 65.0})
        self.assertEqual(check_ratchet(curr_ok, prev, existing_sources=set(all_sources)), [])
        failures_ok, _ = check_coverage(measured_ok, curr_ok, all_sources, prev_floors=prev)
        self.assertEqual(failures_ok, [])

    def test_parse_llvm_cov_json_and_luacov(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lua_file = root / "crates" / "mare-plugin" / "preset" / "demo.lua"
            lua_file.parent.mkdir(parents=True)
            lua_file.write_text("local x = 1\nlocal y = 2\nreturn x + y\n", encoding="utf-8")

            cov_dir = root / "luacov"
            cov_dir.mkdir()
            (cov_dir / "1-0.luacov").write_text(
                "crates/mare-plugin/preset/demo.lua\t1,2\n", encoding="utf-8"
            )
            lua_cov = parse_lua_cov_dir(cov_dir, root, ["crates/mare-plugin/preset/demo.lua"])
            self.assertAlmostEqual(lua_cov["crates/mare-plugin/preset/demo.lua"], 200.0 / 3.0, places=2)

            rs_file = root / "crates" / "mare-config" / "src" / "lib.rs"
            rs_file.parent.mkdir(parents=True)
            rs_file.write_text("pub fn f() {}\n", encoding="utf-8")
            cov_json = root / "cov.json"
            cov_json.write_text(
                json.dumps(
                    {
                        "data": [
                            {
                                "files": [
                                    {
                                        "filename": str(rs_file),
                                        "summary": {"lines": {"count": 10, "covered": 8, "percent": 80.0}},
                                    }
                                ]
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            rs_cov = parse_llvm_cov_json(cov_json, root)
            self.assertAlmostEqual(rs_cov["crates/mare-config/src/lib.rs"], 80.0)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run unit self-tests")
    parser.add_argument("--floors", type=Path, default=DEFAULT_FLOORS_PATH)
    parser.add_argument("--prev-floors", type=Path, default=None)
    parser.add_argument("--git-ratchet-ref", default="main", help="Git ref for ratchet check")
    parser.add_argument("--coverage-json", type=Path, default=None)
    parser.add_argument("--lua-cov-dir", type=Path, default=None)
    parser.add_argument("--run", action="store_true", help="Run cargo llvm-cov + Lua coverage")
    parser.add_argument("--write-floors", action="store_true", help="Write/ratchet floors TOML")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CoverageFloorsSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if args.run:
        measured, all_sources = run_live_measurement(REPO_ROOT)
    elif args.coverage_json is not None:
        all_sources = discover_all_sources(REPO_ROOT)
        measured = parse_llvm_cov_json(args.coverage_json, REPO_ROOT)
        if args.lua_cov_dir is not None:
            measured.update(parse_lua_cov_dir(args.lua_cov_dir, REPO_ROOT, discover_lua_sources(REPO_ROOT)))
    else:
        parser.error("specify --self-test, --run, or --coverage-json")

    if args.write_floors:
        existing = load_floors(args.floors) if args.floors.exists() else {}
        merged: dict[str, float] = {}
        for path in all_sources:
            pct = math.floor(measured.get(path, 0.0) * 100.0) / 100.0
            merged[path] = max(pct, existing.get(path, 0.0))
        write_floors_toml(args.floors, merged)
        print(f"wrote {len(merged)} file floors to {args.floors}")
        return 0

    if not args.floors.exists():
        print(f"coverage floors file missing: {args.floors}", file=sys.stderr)
        return 1

    floors = load_floors(args.floors)
    prev_floors: dict[str, float] | None = None
    ratchet_errors: list[str] = []
    if args.prev_floors is not None:
        prev_floors = load_floors(args.prev_floors)
        ratchet_errors = check_ratchet(floors, prev_floors, set(all_sources))
    elif args.git_ratchet_ref:
        rel_floors = args.floors.resolve().relative_to(REPO_ROOT.resolve()).as_posix()
        prev_floors = git_show_floors(REPO_ROOT, args.git_ratchet_ref, rel_floors)
        if prev_floors is not None:
            ratchet_errors = check_ratchet(floors, prev_floors, set(all_sources))

    failures, median_floor = check_coverage(measured, floors, all_sources, prev_floors=prev_floors)
    all_errors = ratchet_errors + failures
    if all_errors:
        print(f"coverage floors FAILED ({len(all_errors)} violations, median={median_floor:.2f}%):", file=sys.stderr)
        for err in all_errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"coverage floors OK: {len(all_sources)} files checked (median floor {median_floor:.2f}%)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
