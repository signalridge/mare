"""Same-machine comparison of the performance probes against a reference build
(`bench.py BIN --compare REF_BIN`).

The two binaries alternate on one machine. A pair is a hit only when the candidate is slower by
both the absolute and the relative margin, and a metric is suspect at three hits of four, so one
stall does not count. Exit status: 0 no slowdown, 1 possible slowdown, 2 incomplete candidate."""

import math
import shutil
import statistics
import subprocess
import tempfile

from scripts import bench

ORDERS = (("ref", "cand"), ("cand", "ref"), ("cand", "ref"), ("ref", "cand"))
RUNS = 5
# probe: {field: (extra, ratio)}. Every field is positive by construction, as `compare` requires;
# many_empty therefore uses the 50-plugin startup time, not the marginal difference.
METRICS = {
    "startup": {"input_median_ms": (15, 1.25)},
    "many_empty": {"n50_median_ms": (20, 1.25)},
    "idle": {"rss_mb": (10, 1.2)},
    "replay": {"peak_vmhwm_mb": (15, 1.2)},
    "frames": {"p99_ms": (4, 1.5)},
    "headless": {"first_text_ms": (50, 1.3)},
    "reload": {"median_ms": (50, 1.5)},
}


def compare(pairs, limit):
    """Judge `(reference, candidate)` pairs against `limit = (extra, ratio)`."""
    if len(pairs) != len(ORDERS):
        raise ValueError(f"incomplete comparison: expected {len(ORDERS)} pairs, got {len(pairs)}")
    if not all(math.isfinite(value) and value > 0 for pair in pairs for value in pair):
        raise ValueError("both sides need a positive, finite value")
    extra, ratio = limit
    deltas = [cand - ref for ref, cand in pairs]
    ratios = [cand / ref for ref, cand in pairs]
    hits = sum(d >= extra and r >= ratio for d, r in zip(deltas, ratios))
    return {
        "reference": statistics.median(ref for ref, _ in pairs),
        "candidate": statistics.median(cand for _, cand in pairs),
        "delta": statistics.median(deltas),
        "ratio": statistics.median(ratios),
        "hits": hits,
        "suspect": hits >= 3,
    }


def sample(binary, probe):
    bench.BIN = binary
    home, cwd = bench.make_home(), tempfile.mkdtemp(prefix="mare-bench-cwd-", dir=bench.temp_root())
    try:
        return bench.run_probe(probe, home, cwd)
    finally:
        shutil.rmtree(home, ignore_errors=True)
        shutil.rmtree(cwd, ignore_errors=True)


def measure(probe, bins):
    """Four alternating pairs: ({field: result}, None), or (None, why the reference failed).
    A candidate failure raises."""
    samples, reference_error = {"ref": [], "cand": []}, None
    for order in ORDERS:
        for side in order:
            if side == "cand":
                samples[side].append(sample(bins[side], probe))
            elif reference_error is None:
                try:
                    samples[side].append(sample(bins[side], probe))
                except bench.PROBE_ERRORS as exc:
                    reference_error = str(exc)
    if reference_error is not None:
        return None, reference_error
    return {
        field: compare([(r[field], c[field]) for r, c in zip(samples["ref"], samples["cand"])], limit)
        for field, limit in METRICS[probe].items()
    }, None


def version(binary):
    try:
        return subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30).stdout.partition("\n")[0]
    except (OSError, subprocess.SubprocessError) as exc:
        return f"unknown ({exc})"


def run(ref_bin, cand_bin, only=()):
    try:
        bench.isolate_network()
    except (OSError, AttributeError) as exc:
        raise SystemExit(f"cannot isolate benchmark network: {exc}")
    bench.RUNS = RUNS
    bins = {"ref": ref_bin, "cand": cand_bin}
    print(f"reference: {version(ref_bin)}\ncandidate: {version(cand_bin)}")
    print(f"{'metric':<28}{'reference':>11}{'candidate':>11}{'delta':>10}{'ratio':>7}{'hits':>6}")
    slower, incomplete = [], False
    for probe in METRICS:
        if only and probe not in only:
            continue
        try:
            results, reference_error = measure(probe, bins)
            # One retry: only a complete second round can clear a suspect metric.
            if results and any(row["suspect"] for row in results.values()):
                retry, _ = measure(probe, bins)
                if retry:
                    results = {field: retry[field] if row["suspect"] else row for field, row in results.items()}
        except bench.PROBE_ERRORS as exc:
            print(f"incomplete: {probe}: {exc}", flush=True)
            incomplete = True
            continue
        if results is None:
            print(f"incomparable: {probe}: the reference failed: {reference_error}", flush=True)
            continue
        for field, row in results.items():
            name = f"{probe}.{field}"
            print(
                f"{name:<28}{row['reference']:>11.1f}{row['candidate']:>11.1f}{row['delta']:>+10.1f}"
                f"{row['ratio']:>7.2f}{row['hits']:>4}/{len(ORDERS)}{'  SLOWER' if row['suspect'] else ''}",
                flush=True,
            )
            if row["suspect"]:
                slower.append(name)
    if slower:
        print(f"possible slowdown in {', '.join(slower)}; re-run on an idle machine")
    return 2 if incomplete else 1 if slower else 0
