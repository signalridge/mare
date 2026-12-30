#!/usr/bin/env python3
"""Run Python SDK unittest modules in parallel (stdlib only)."""

from __future__ import annotations

import argparse
import concurrent.futures
import os
import subprocess
import sys
import time
from pathlib import Path

TESTS_DIR = Path(__file__).resolve().parent
SRC_DIR = TESTS_DIR.parent / "src"


def _run_module(module: str, env: dict[str, str], extra_args: list[str]) -> tuple[str, int, float, str]:
    t0 = time.monotonic()
    proc = subprocess.run(
        [sys.executable, *extra_args, "-m", "unittest", module, "-v"],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed = time.monotonic() - t0
    output = (proc.stdout + proc.stderr).strip()
    return module, proc.returncode, elapsed, output


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--jobs",
        type=int,
        default=int(os.environ.get("MARE_SDK_TEST_JOBS", "4")),
        help="Maximum parallel test module subprocesses (default: 4)",
    )
    parser.add_argument(
        "--dev",
        action="store_true",
        help="Run each module with -X dev -W error",
    )
    args = parser.parse_args()

    modules = sorted(p.stem for p in TESTS_DIR.glob("test_*.py"))
    if not modules:
        print("no test modules found", file=sys.stderr)
        return 1

    env = dict(os.environ)
    existing_pp = env.get("PYTHONPATH", "")
    parts = [str(SRC_DIR), str(TESTS_DIR)]
    if existing_pp:
        parts.append(existing_pp)
    env["PYTHONPATH"] = os.pathsep.join(parts)

    extra_args = ["-X", "dev", "-W", "error"] if args.dev else []
    wall_start = time.monotonic()
    results: list[tuple[str, int, float, str]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futs = [pool.submit(_run_module, mod, env, extra_args) for mod in modules]
        for fut in concurrent.futures.as_completed(futs):
            results.append(fut.result())

    results.sort(key=lambda r: r[0])
    failed = 0
    for mod, rc, elapsed, output in results:
        status = "OK" if rc == 0 else f"FAIL(rc={rc})"
        print(f"{mod:32s} {elapsed:6.2f}s  {status}")
        if rc != 0:
            failed += 1
            print(output, file=sys.stderr)
        else:
            # Surface skipped lines clearly so missing optional extras are always visible.
            for line in output.splitlines():
                if "... skipped" in line or line.startswith("OK (skipped="):
                    print(f"  {line}")

    total_wall = time.monotonic() - wall_start
    print(f"Ran {len(results)} modules in {total_wall:.2f}s (wall, jobs={max(1, args.jobs)})")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
