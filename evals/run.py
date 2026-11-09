#!/usr/bin/env python3
"""`just eval [group]` — complex real-model evals through Harbor (SPEC §8).

Groups:
  own     evals/tasks (codexradar qin-shi-huang and pompeii, tool-use cases 1–8); tools-6 runs
          `--parallel-tries` times to report how often the three reads share one message
  tbench  the Terminal-Bench 2.0 subset in evals/tbench.txt (full-access: the container is the
          sandbox)
  all     both (default)

Needs Docker and `harbor` (`uv tool install harbor`); OPENCODE_API_KEY must be in the environment
(`just eval` reads it from gopass). Not part of CI. Prints one row per trial: pass, wall time,
tokens, plus task details (Pompeii precision/recall/F1, the Qin SVG check, the tools-6 batch).
"""

import argparse
import datetime as dt
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EVALS = ROOT / "evals"
BIN_DIR = ROOT / "target" / "eval-bin"
JOBS = ROOT / "target" / "eval-jobs"
AGENT = "evals.agent.mare_agent:MareAgent"
PARALLEL_TASK = "tools-6-parallel-reads"


def sh(cmd, **kw):
    print("+", " ".join(cmd) if isinstance(cmd, list) else cmd, flush=True)
    return subprocess.run(cmd, check=True, **kw)


def build():
    """Static musl binaries for both architectures (Terminal-Bench images are amd64; our own
    tasks build natively). Docker volumes keep the build caches."""
    BIN_DIR.mkdir(parents=True, exist_ok=True)
    common = [
        "docker",
        "run",
        "--rm",
        "-v",
        f"{ROOT}:/src:ro",
        "-v",
        "mare-musl-target:/target",
        "-v",
        "mare-cargo-registry:/usr/local/cargo/registry",
        "-v",
        "mare-tools:/opt/tools",
        "-v",
        f"{BIN_DIR}:/out",
        "-e",
        "CARGO_TARGET_DIR=/target",
        "-w",
        "/src",
        "rust:latest",
        "bash",
        "-c",
    ]
    script = (
        "set -e; apt-get update -qq >/dev/null; apt-get install -y -qq musl-tools python3-pip >/dev/null 2>&1; "
        "pip install --break-system-packages -q ziglang >/dev/null 2>&1; export PATH=/opt/tools/bin:$PATH; "
        "command -v cargo-zigbuild >/dev/null || cargo install cargo-zigbuild --locked -q --root /opt/tools; "
        "rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl >/dev/null 2>&1; "
        "cargo build --release --locked -j 4 -p mare-cli --target aarch64-unknown-linux-musl; "
        "cargo zigbuild --release --locked -j 4 -p mare-cli --target x86_64-unknown-linux-musl; "
        "cp /target/aarch64-unknown-linux-musl/release/mare /out/mare-linux-arm64; "
        "cp /target/x86_64-unknown-linux-musl/release/mare /out/mare-linux-amd64"
    )
    sh(common + [script])


def sync_helpers():
    """Each task's verifier is self-contained: copy the shared helper into every tests/ dir."""
    src = EVALS / "lib" / "mare_log.py"
    for t in sorted((EVALS / "tasks").iterdir()):
        if (t / "task.toml").is_file():
            shutil.copyfile(src, t / "tests" / "mare_log.py")


def harbor(job, model, args, agent_kwargs=()):
    cmd = [
        "harbor",
        "run",
        "-a",
        AGENT,
        "-m",
        model,
        "-o",
        str(JOBS),
        "--job-name",
        job,
        *args,
    ]
    for kv in agent_kwargs:
        cmd += ["--ak", kv]
    env = dict(
        os.environ,
        PYTHONPATH=f"{ROOT}{os.pathsep}{os.environ.get('PYTHONPATH', '')}",
        MARE_EVAL_BIN_DIR=str(BIN_DIR),
    )
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, env=env)  # a failing trial is a result, not an error
    return JOBS / job


def seconds(a, b):
    try:
        return (
            dt.datetime.fromisoformat(b.replace("Z", "+00:00"))
            - dt.datetime.fromisoformat(a.replace("Z", "+00:00"))
        ).total_seconds()
    except Exception:
        return None


def trials(job_dir):
    rows = []
    for t in sorted(
        p for p in job_dir.iterdir() if p.is_dir() and (p / "result.json").is_file()
    ):
        r = json.loads((t / "result.json").read_text())
        reward = ((r.get("verifier_result") or {}).get("rewards") or {}).get("reward")
        agent = r.get("agent_result") or {}
        details = {}
        dpath = t / "verifier" / "details.json"
        if dpath.is_file():
            try:
                details = json.loads(dpath.read_text())
            except ValueError:
                pass
        exit_code = (
            (t / "agent" / "exit_code").read_text().strip()
            if (t / "agent" / "exit_code").is_file()
            else "-"
        )
        rows.append(
            {
                "task": r.get("task_name") or t.name.split("__")[0],
                "pass": reward == 1.0,
                "reward": reward,
                "secs": seconds(r.get("started_at", ""), r.get("finished_at", "")),
                "tok_in": agent.get("n_input_tokens"),
                "tok_out": agent.get("n_output_tokens"),
                "cost": agent.get("cost_usd"),
                "exit": exit_code,
                "error": ((r.get("exception_info") or {}).get("exception_type")),
                "details": {k: v for k, v in details.items() if k != "checks"},
                "failed": [
                    k for k, v in (details.get("checks") or {}).items() if not v
                ],
            }
        )
    return rows


def table(rows):
    print()
    print(
        f"{'task':34} {'result':6} {'time':>7} {'tok in':>8} {'tok out':>8} {'cost $':>8} {'exit':>4}  notes"
    )
    for r in rows:
        notes = []
        d = r["details"]
        for k in ("precision", "recall", "f1", "svg root", "max reads in one message"):
            if k in d:
                notes.append(f"{k}={d[k]}")
        if r["failed"]:
            notes.append("failed: " + "; ".join(r["failed"]))
        if r["error"]:
            notes.append(f"error: {r['error']}")
        secs = f"{r['secs']:.0f}s" if r["secs"] is not None else "-"
        res = "PASS" if r["pass"] else ("FAIL" if r["reward"] is not None else "ERROR")
        cost = f"{r['cost']:.4f}" if r.get("cost") is not None else "-"
        print(
            f"{r['task']:34} {res:6} {secs:>7} {r['tok_in'] or '-'!s:>8} {r['tok_out'] or '-'!s:>8} {cost:>8} {r['exit']:>4}  {', '.join(notes)}"
        )
    passed = sum(r["pass"] for r in rows)
    total = sum(r.get("cost") or 0.0 for r in rows)
    print(f"\n{passed}/{len(rows)} passed · usage.cost total ${total:.4f}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("group", nargs="?", default="all", choices=["own", "tbench", "all"])
    ap.add_argument(
        "--model",
        default=os.environ.get("MARE_LIVE_MODEL", "opencode-go/glm-5.3-flash"),
    )
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--concurrency", "-n", default="3")
    # the model is billed (opencode Go glm-5.3-flash): one try by default, raise it on purpose
    ap.add_argument("--parallel-tries", type=int, default=1)
    a = ap.parse_args()
    if not os.environ.get("OPENCODE_API_KEY"):
        sys.exit("OPENCODE_API_KEY is not set (`just eval` reads it from gopass)")
    if not shutil.which("harbor"):
        sys.exit("harbor not found: uv tool install harbor")
    if not a.no_build:
        build()
    sync_helpers()
    stamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    rows = []
    if a.group in ("own", "all"):
        job = harbor(
            f"own-{stamp}",
            a.model,
            ["-p", str(EVALS / "tasks"), "-n", a.concurrency, "-x", PARALLEL_TASK],
        )
        rows += trials(job)
        job = harbor(
            f"parallel-{stamp}",
            a.model,
            [
                "-p",
                str(EVALS / "tasks" / PARALLEL_TASK),
                "-k",
                str(a.parallel_tries),
                "-n",
                a.concurrency,
            ],
        )
        prow = trials(job)
        rows += prow
        par = sum(1 for r in prow if r["details"].get("parallel"))
        print(
            f"\ntools-6: the three reads were issued in one assistant message in {par}/{len(prow)} runs"
        )
    if a.group in ("tbench", "all"):
        names = [
            l.strip()
            for l in (EVALS / "tbench.txt").read_text().splitlines()
            if l.strip() and not l.startswith("#")
        ]
        args = ["-d", "terminal-bench@2.0", "-n", a.concurrency]
        for n in names:
            args += ["-i", n]
        job = harbor(
            f"tbench-{stamp}", a.model, args, ["permission=full-access", "dangerous_guard=off", "mare_timeout=13m"]
        )
        rows += trials(job)
    table(rows)


if __name__ == "__main__":
    main()
