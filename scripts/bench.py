#!/usr/bin/env python3
"""mare performance bench (SPEC §6.7 reference values). Run via `just bench` (release build).

Measures, in an isolated MARE_HOME with the scripted `faux` provider:
  1. startup → input (median of N): pty spawn until the input box is drawn
  2. idle RSS after 5s
  3. RSS after resuming a 100-turn session (rendered)
  4. per-frame render time p99 while streaming a long answer
  5. slow Lua callbacks (> 2ms) logged by the kernel
  6. slowest single plugin load (from --startuptime)
  7. idle CPU over 10s (timed redraws slow down when nothing happens, SPEC §6.7)

`--check` exits non-zero for incomplete or invalid measurements, not for exceeding references.
`--keep` retains the isolated synthetic workload and timing logs for profiling.
Modelled on jcode's scripts/bench_headless_memory.py.
"""

import json
import math
import os
import pty
import re
import select
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ARGS = [a for a in sys.argv[1:] if not a.startswith("--")]
CHECK = "--check" in sys.argv[1:]
KEEP = "--keep" in sys.argv[1:]
BIN = os.path.abspath(ARGS[0] if ARGS else "target/release/mare")
RUNS = int(os.environ.get("BENCH_RUNS", "10"))
BUDGET = {
    "startup_ms": 30,
    "idle_rss_mb": 50,
    "replay_rss_mb": 120,
    "frame_p99_ms": 16,
    "plugin_ms": 5,
    # not a §6.7 row: a guard against wakeup regressions (an idle TUI should barely run)
    "idle_cpu_ms": 100,
}


def spawn(args, env, cols=100, rows=30):
    pid, fd = pty.fork()
    if pid == 0:
        try:
            # An isolated home is not enough: inherited MARE_* overrides can select a real
            # provider, enable network update checks, or change the measured configuration.
            for key in list(os.environ):
                if key.startswith("MARE_") or key.endswith("_API_KEY"):
                    del os.environ[key]
            os.environ.update(env)
            os.environ["MARE_UPDATE_CHECK"] = "false"
            # Avoid credentials or user-level settings outside the isolated benchmark home.
            os.environ["HOME"] = env["MARE_HOME"]
            os.execv(BIN, [BIN, *args])
        finally:
            os._exit(127)  # never fall back into the parent's code
    import fcntl
    import struct
    import termios

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    return pid, fd


# CSI (colours, cursor moves), OSC (title, hyperlinks) and two-byte escapes: a marker the TUI
# draws may be interleaved with these, so markers are matched in the text without them
ANSI = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")


def screen_text(buf):
    return ANSI.sub(b"", buf)


def read_until(fd, needle, timeout, plain=False):
    """Read until `needle` shows up (in the escape-free text with `plain`)."""
    buf = b""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        r, _, _ = select.select([fd], [], [], 0.01)
        if r:
            try:
                d = os.read(fd, 65536)
            except OSError:
                break
            buf += d
            if b"\x1b[6n" in d:  # answer cursor position queries
                os.write(fd, b"\x1b[1;1R")
            if needle in (screen_text(buf) if plain else buf):
                return True, buf
    return False, buf


def drain(fd, secs):
    end = time.monotonic() + secs
    while time.monotonic() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                d = os.read(fd, 65536)
            except OSError:
                return
            if b"\x1b[6n" in d:
                os.write(fd, b"\x1b[1;1R")


def rss_mb(pid):
    out = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True
    ).stdout.strip()
    return int(out) / 1024 if out else float("nan")


def kill(pid, fd=None):
    # macOS: a killed process can't finish exiting while its pty holds unread output, so keep
    # draining the master until the child is reaped
    try:
        os.kill(pid, 9)
    except OSError:
        return
    end = time.monotonic() + 10
    while time.monotonic() < end:
        try:
            if os.waitpid(pid, os.WNOHANG)[0]:
                return
        except ChildProcessError:
            return
        if fd is not None:
            r, _, _ = select.select([fd], [], [], 0.02)
            if r:
                try:
                    os.read(fd, 65536)
                except OSError:
                    fd = None
        else:
            time.sleep(0.02)


def make_home():
    home = tempfile.mkdtemp(prefix="mare-bench-")
    os.makedirs(f"{home}/config", exist_ok=True)
    with open(f"{home}/config/init.lua", "w") as f:
        f.write('mare.setup { model = "faux/echo", update_check = false }\n')
        f.write('mare.plugin("llm", { models_dev = false })\n')
        f.write('mare.plugin("provider-openai-compat", { endpoints = { ollama = { list_models = false } } })\n')
    return home


INPUT_BOX = "╰".encode()  # bottom-left corner of the input box (wording-independent)

# `--startuptime` rows, exactly as mare_shared::profile::render writes them
# ("{clock:8.3} {self:7.3}  {label}"); a plugin load is labelled "plugin <name> (<origin>)"
# by the kernel (Kernel::apply)
STARTUP_ROW = re.compile(r"^\s*(\d+\.\d{3})\s+(\d+\.\d{3})  (.*)$")
PLUGIN_LABEL = re.compile(r"^plugin (\S+) \((builtin|package|user|project)\)$")
# the kernel's watchdog line (mare-kernel: "slow callback: [plugin] event ran N.Nms (budget 2ms)")
SLOW_CALLBACK = re.compile(r"slow callback: \[[^\]]+\] \S+ ran \d+\.\dms \(budget 2ms\)")


def plugin_loads(path):
    """Per-plugin load times (ms) from a --startuptime file; raises when the format is not
    recognised, so a changed format never reads as "every plugin took 0 ms"."""
    lines = open(path).read().splitlines()
    if not lines or lines[0].split() != ["clock", "self", "step"]:
        raise RuntimeError(f"{path}: not a --startuptime file (header {lines[:1]!r})")
    loads = {}
    for line in lines[1:]:
        row = STARTUP_ROW.match(line)
        if not row:
            raise RuntimeError(f"{path}: unrecognised --startuptime row {line!r}")
        label = PLUGIN_LABEL.match(row.group(3))
        if label:
            loads[label.group(1)] = float(row.group(2))
    if not loads:
        raise RuntimeError(f"{path}: no `plugin <name> (<origin>)` rows")
    return loads


def bench_startup(home):
    times, plugin_max = [], 0.0
    for i in range(RUNS):
        st = f"{home}/startuptime-{i}.txt"
        t0 = time.monotonic()
        pid, fd = spawn(
            ["--startuptime", st], {"MARE_HOME": home, "TERM": "xterm-256color"}
        )
        ok, _ = read_until(fd, INPUT_BOX, 10)
        dt = (time.monotonic() - t0) * 1000
        drain(fd, 0.15)
        kill(pid, fd)
        if ok:
            times.append(dt)
        if ok:
            if not os.path.exists(st):
                raise RuntimeError(f"--startuptime wrote no file ({st})")
            plugin_max = max(plugin_max, *plugin_loads(st).values())
    return statistics.median(times) if times else float("nan"), plugin_max, len(times)


def cpu_ms(pid):
    """User + system CPU time of a process, in ms (ps TIME: [[dd-]hh:]mm:ss[.ss])."""
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    if not out:
        return float("nan")
    days, _, rest = out.rpartition("-")
    parts = [float(p) for p in rest.split(":")]
    secs = 0.0
    for p in parts:
        secs = secs * 60 + p
    return (secs + (int(days) * 86400 if days else 0)) * 1000


def bench_idle_cpu(home):
    pid, fd = spawn([], {"MARE_HOME": home})
    ready, _ = read_until(fd, INPUT_BOX, 10)
    if not ready:
        kill(pid, fd)
        raise RuntimeError("idle CPU benchmark did not reach the input frame")
    drain(fd, 2)
    before = cpu_ms(pid)
    drain(fd, 10)
    used = cpu_ms(pid) - before
    kill(pid, fd)
    return used


def bench_idle(home):
    pid, fd = spawn([], {"MARE_HOME": home})
    ready, _ = read_until(fd, INPUT_BOX, 10)
    if not ready:
        kill(pid, fd)
        raise RuntimeError("idle memory benchmark did not reach the input frame")
    drain(fd, 5)
    r = rss_mb(pid)
    kill(pid, fd)
    return r


def write_long_session(home, cwd, turns=100):
    slug = (
        "--"
        + "".join(c if c.isalnum() or c in "._" else "-" for c in cwd.lstrip("/"))
        + "--"
    )
    d = f"{home}/state/sessions/{slug}"
    os.makedirs(d, exist_ok=True)
    path = f"{d}/2026-01-01T00-00-00_bench.jsonl"
    with open(path, "w") as f:
        f.write(
            json.dumps({"type": "session", "version": 2, "id": "bench", "cwd": cwd})
            + "\n"
        )
        parent = None
        for i in range(turns):
            u = {
                "type": "message",
                "id": f"u{i}",
                "parent": parent,
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": f"question {i}: explain step {i}"}
                    ],
                },
            }
            body = (
                f"## Step {i}\n\nHere is **some** explanation with `inline code` and a list:\n\n- one\n- two\n\n"
                '```rust\nfn main() {\n    println!("hello");\n}\n```\n'
            )
            a = {
                "type": "message",
                "id": f"a{i}",
                "parent": f"u{i}",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": body}],
                    "usage": {"input": 1000 + i, "output": 200},
                },
            }
            f.write(json.dumps(u) + "\n" + json.dumps(a) + "\n")
            parent = f"a{i}"
    return path


def bench_replay(home):
    cwd = tempfile.mkdtemp(prefix="mare-bench-cwd-")
    write_long_session(home, os.path.realpath(cwd))
    old = os.getcwd()
    os.chdir(cwd)
    t0 = time.monotonic()
    pid, fd = spawn(["-c"], {"MARE_HOME": home})
    os.chdir(old)
    ready, _ = read_until(fd, INPUT_BOX, 20)
    if not ready:
        kill(pid, fd)
        shutil.rmtree(cwd, ignore_errors=True)
        raise RuntimeError("session replay benchmark did not reach the input frame")
    # time to the first usable frame (input box), before the history finishes rendering
    resume_ms = (time.monotonic() - t0) * 1000
    drain(fd, 3)
    r = rss_mb(pid)
    kill(pid, fd)
    shutil.rmtree(cwd, ignore_errors=True)
    return r, resume_ms


def bench_frames(home):
    start_marker = "MARE_BENCH_STREAM_STARTED"
    marker = "MARE_BENCH_STREAM_FINISHED"
    text = start_marker + "\n\n" + "\n\n".join(
        f"### Section {i}\n\nSome streaming text with **bold**, `code`, and a table:\n\n| a | b |\n|---|---|\n| {i} | {i * 2} |\n\n"
        "```python\nfor x in range(10):\n    print(x)\n```"
        for i in range(120)
    ) + "\n\n" + marker
    script = f"{home}/stream.json"
    json.dump([{"text": text, "delay_ms": 3}], open(script, "w"))
    log = f"{home}/frames.log"
    pid, fd = spawn(
        [],
        {
            "MARE_HOME": home,
            "MARE_FAUX_SCRIPT": script,
            "MARE_FRAME_LOG": log,
            "MARE_LOG": "debug",
        },
    )
    ready, _ = read_until(fd, INPUT_BOX, 10)
    if not ready:
        kill(pid, fd)
        raise RuntimeError("stream benchmark did not reach the input frame")
    os.write(fd, b"go\r")
    started, _ = read_until(fd, start_marker.encode(), 10, plain=True)
    if not started:
        kill(pid, fd)
        raise RuntimeError("stream benchmark did not start producing output")
    # The log includes startup and prompt processing. Record its length once output is visible;
    # do not truncate it because the app keeps the file descriptor and offset open.
    initial_frames = len(open(log).read().split())
    completed, _ = read_until(fd, marker.encode(), 30, plain=True)
    drain(fd, 0.25)
    kill(pid, fd)
    vals = sorted(int(x) / 1000 for x in open(log).read().split()[initial_frames:] if x.strip())
    if not completed:
        raise RuntimeError(f"stream benchmark never showed the end marker {marker}")
    if not vals:
        return float("nan"), 0, 0, completed
    p99 = vals[min(len(vals) - 1, int(len(vals) * 0.99))]
    slow = 0
    logf = f"{home}/state/log/mare.log"
    if os.path.exists(logf):
        slow = sum(1 for line in open(logf, errors="ignore") if SLOW_CALLBACK.search(line))
    return p99, slow, len(vals), completed


def main():
    if not os.path.exists(BIN):
        sys.exit(f"build first: {BIN} not found (cargo build --release)")
    home = make_home()
    # run from an empty directory outside $HOME: project trust walks up from the cwd, and a
    # trust-gated file above the repo (e.g. ~/.agents/skills) would open the trust prompt
    work = tempfile.mkdtemp(prefix="mare-bench-work-")
    original_cwd = os.getcwd()
    os.chdir(work)
    try:
        startup, plugin_max, startup_samples = bench_startup(home)
        idle = bench_idle(home)
        replay, resume_ms = bench_replay(home)
        p99, slow, frame_count, stream_completed = bench_frames(home)
        idle_cpu = bench_idle_cpu(home)
    finally:
        os.chdir(original_cwd)
        if KEEP:
            print(f"benchmark artifacts: {home}", flush=True)
        else:
            shutil.rmtree(home, ignore_errors=True)
        shutil.rmtree(work, ignore_errors=True)
    rows = [
        (
            "startup → input (median of %d/%d)" % (startup_samples, RUNS),
            f"{startup:.1f} ms",
            f"≤ {BUDGET['startup_ms']} ms",
            startup <= BUDGET["startup_ms"],
        ),
        (
            "idle RSS (5s)",
            f"{idle:.1f} MB",
            f"≤ {BUDGET['idle_rss_mb']} MB",
            idle <= BUDGET["idle_rss_mb"],
        ),
        (
            "RSS after resuming 100 turns",
            f"{replay:.1f} MB (input box after {resume_ms:.0f} ms)",
            f"≤ {BUDGET['replay_rss_mb']} MB",
            replay <= BUDGET["replay_rss_mb"],
        ),
        (
            f"frame time p99 (streaming, {frame_count} samples)",
            f"{p99:.2f} ms",
            f"≤ {BUDGET['frame_p99_ms']} ms; ≥ 100 samples; completed",
            stream_completed and frame_count >= 100 and p99 <= BUDGET["frame_p99_ms"],
        ),
        ("slow Lua callbacks (> 2ms)", f"{slow}", "logged", True),
        (
            "idle CPU (10s, after 2s)",
            f"{idle_cpu:.0f} ms",
            f"≤ {BUDGET['idle_cpu_ms']} ms",
            idle_cpu <= BUDGET["idle_cpu_ms"],
        ),
        (
            "slowest plugin load",
            f"{plugin_max:.2f} ms",
            f"≤ {BUDGET['plugin_ms']} ms",
            plugin_max <= BUDGET["plugin_ms"],
        ),
    ]
    w = max(len(r[0]) for r in rows)
    for name, val, budget, ok in rows:
        print(f"{'within' if ok else 'review'} {name:<{w}}  {val:<28} reference: {budget}")
    print("Performance values are references, not pass/fail requirements.")
    complete = (
        RUNS > 0
        and startup_samples == RUNS
        and all(math.isfinite(x) for x in (startup, idle, replay, resume_ms, p99, idle_cpu, plugin_max))
        and plugin_max > 0
        and stream_completed
        and frame_count >= 100
    )
    if CHECK and not complete:
        sys.exit("benchmark incomplete: missing or invalid measurements")


if __name__ == "__main__":
    main()
