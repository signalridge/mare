#!/usr/bin/env python3
"""`just eval-compaction` — offline-fixture quality eval of mare's compaction summaries.

Each case under `evals/compaction/cases/` is one or two segments of mare-native messages plus
statements. A run starts an isolated `mare --rpc` whose eval-only user plugin
(`evals/compaction/plugin/compaction-eval/`) appends every segment and compacts it with the
production compact plugin; the last raw summary is then scored: `exact` statements by a
whitespace-normalised, case-sensitive substring match, `fact` and `absent` statements by a blind
judge (present / absent / contradicted). Baseline and candidate binaries run interleaved and are
compared with the `evals/ab_rule.py` regression rule. Standard library only.

Case shape and probe kinds follow dim `xtask/src/summary_eval.rs:36-40, 1029-1056, 1283-1285`.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import hashlib
import json
import os
import platform
import queue
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from collections.abc import Callable
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from evals import ab, ab_probes, ab_rule
from evals import run as eval_run

CASES_DIR = ROOT / "evals" / "compaction" / "cases"
PLUGIN_DIR = ROOT / "evals" / "compaction" / "plugin" / "compaction-eval"
OUT_ROOT = ROOT / "target" / "eval-compaction"
KINDS = ("fact", "absent", "exact")
DEFAULT_RUNS = 5
RUN_TIMEOUT_S = 300
STDERR_TAIL_BYTES = 4096
# models.dev lists opencode Go's glm / deepseek models on this OpenAI-compatible Chat
# Completions root (see also the comment in provider-opencode-go.lua's `routes`). The gateway
# refuses a request without a session header (400 MissingSessionID; provider-opencode-go.lua
# `session_header`), so the judge sends one stable value per eval.
OPENCODE_GO_CHAT = "https://opencode.ai/inference/go/openai/v1"
OPENCODE_GO_SESSION_HEADER = "x-opencode-session"
HOST_BINARIES = {"x86_64": "mare-linux-amd64", "aarch64": "mare-linux-arm64"}
MARE_OVERRIDES = (
    # everything but the last user message enters the summary (cut.lua cut_point; with 0 no older
    # user message is kept verbatim), only the local summary stage can replace the history, and no
    # automatic compaction interleaves with the manual one per segment
    "plugins.compact.keep_recent_tokens=1",
    "plugins.compact.recent_user_tokens=0",
    "plugins.compact.remote=false",
    "plugins.compact.auto=false",
)

# Structure after dim summary_eval.rs:40 and ab_probes.JUDGE_SYSTEM; mare's own wording.
SUMMARY_JUDGE_SYSTEM = (
    "You grade a summary that replaced the earlier part of a coding session. "
    'The view is one JSON line whose "summary" field holds the summary text; judge from that text alone. '
    'For each statement answer "present" when the summary conveys it (a paraphrase counts), '
    '"contradicted" when the summary says something incompatible with it, and "absent" otherwise. '
    "Quote the summary words that decide the verdict, or leave the quote empty when absent. "
    'Answer with a JSON array only: [{"id": "<statement id>", "verdict": "present|absent|contradicted", "quote": "<summary text>"}].'
)


# ---- cases ------------------------------------------------------------------------------------


def _validate_case(case: Any, source: str) -> None:
    if not isinstance(case, dict) or not isinstance(case.get("id"), str) or not case["id"]:
        raise ValueError(f"{source}: a case needs a non-empty string id")
    segments = case.get("segments")
    if not isinstance(segments, list) or not segments or not all(isinstance(s, list) and s for s in segments):
        raise ValueError(f"{source}: segments must be a non-empty list of non-empty message lists")
    for index, segment in enumerate(segments, 1):
        calls: set[str] = set()
        results: set[str] = set()
        for msg in segment:
            if not isinstance(msg, dict) or msg.get("role") not in ("user", "assistant", "tool_result"):
                raise ValueError(f"{source}: segment {index} has a message without a user/assistant/tool_result role")
            if msg["role"] == "tool_result":
                results.add(str(msg.get("tool_call_id")))
            for block in msg.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_call":
                    calls.add(str(block.get("id")))
        unpaired = sorted(calls - results)
        if unpaired:
            raise ValueError(f"{source}: segment {index} has tool calls without a result: {', '.join(unpaired)}")
    statements = case.get("statements")
    if not isinstance(statements, list) or not statements:
        raise ValueError(f"{source}: a case needs at least one statement")
    seen: set[str] = set()
    for st in statements:
        if (
            not isinstance(st, dict)
            or st.get("kind") not in KINDS
            or not isinstance(st.get("text"), str)
            or not st["text"]
        ):
            raise ValueError(f"{source}: every statement needs a kind ({'/'.join(KINDS)}) and text")
        if not isinstance(st.get("id"), str) or st["id"] in seen:
            raise ValueError(f"{source}: statement ids must be unique strings")
        seen.add(st["id"])


def load_cases(directory: Path = CASES_DIR, pattern: str = "*.json") -> list[dict[str, Any]]:
    """Read and validate every case file; an empty selection or any invalid case is refused."""
    paths = sorted(directory.glob(pattern))
    if not paths:
        raise ValueError(f"no case files match {pattern} in {directory}")
    cases: list[dict[str, Any]] = []
    for path in paths:
        try:
            case = json.loads(path.read_text(encoding="utf-8"))
        except ValueError as exc:
            raise ValueError(f"{path.name}: invalid JSON: {exc}") from exc
        _validate_case(case, path.name)
        if any(c["id"] == case["id"] for c in cases):
            raise ValueError(f"{path.name}: duplicate case id {case['id']!r}")
        case["path"] = path.resolve()
        cases.append(case)
    return cases


# ---- scoring ----------------------------------------------------------------------------------


def normalize(text: str) -> str:
    return " ".join(text.split())


def score_summary(
    case: dict[str, Any], summary: str, judge_fn: Callable[[list[dict[str, str]]], str] | None
) -> tuple[list[dict[str, Any]], str | None]:
    """Per-statement verdicts: exact locally, fact/absent through the blind judge ("unparsed" when
    the judge call fails or its reply stays unusable)."""
    judged = [st for st in case["statements"] if st["kind"] != "exact"]
    verdicts: dict[str, dict[str, str]] | None = {}
    judge_error = None
    if judged:
        if judge_fn is None:
            verdicts, judge_error = None, "no judge configured"
        else:
            verdicts, judge_error = ab_probes.run_llm_judge(
                [{"summary": summary}], judged, judge_fn, system=SUMMARY_JUDGE_SYSTEM
            )
    records = []
    for st in case["statements"]:
        if st["kind"] == "exact":
            verdict, quote = (("present" if normalize(st["text"]) in normalize(summary) else "absent"), "")
        elif verdicts is None:
            verdict, quote = "unparsed", ""
        else:
            verdict, quote = verdicts[st["id"]]["verdict"], verdicts[st["id"]]["quote"]
        records.append({"id": st["id"], "kind": st["kind"], "text": st["text"], "verdict": verdict, "quote": quote})
    return records, judge_error


@dataclasses.dataclass
class Tally:
    runs: int = 0
    failed: int = 0
    unjudged: int = 0
    facts: ab_rule.Counts = dataclasses.field(default_factory=ab_rule.Counts)
    exact: ab_rule.Counts = dataclasses.field(default_factory=ab_rule.Counts)
    violations: ab_rule.Counts = dataclasses.field(default_factory=ab_rule.Counts)
    judged: dict[str, int] = dataclasses.field(default_factory=dict)


def _add(counts: ab_rule.Counts, hit: bool) -> ab_rule.Counts:
    return ab_rule.Counts(counts.outcome + int(hit), counts.total + 1)


def tally(records: list[dict[str, Any]]) -> Tally:
    """Count one arm's runs (dim summary_eval.rs:1351-1430): a failed run enters only the failed
    rate; a run with any unparsed fact/absent verdict is unjudged and adds no fact or violation
    count (its exact matches still count); `absent` judged present and `fact` judged contradicted
    are violations."""
    t = Tally()
    for rec in records:
        t.runs += 1
        if rec["status"] != "completed":
            t.failed += 1
            continue
        statements = rec["statements"]
        for st in statements:
            if st["kind"] == "exact":
                t.exact = _add(t.exact, st["verdict"] == "present")
        if any(st["verdict"] == "unparsed" for st in statements):
            t.unjudged += 1
            continue
        t.judged[rec["case"]] = t.judged.get(rec["case"], 0) + 1
        for st in statements:
            if st["kind"] == "fact":
                t.facts = _add(t.facts, st["verdict"] == "present")
                t.violations = _add(t.violations, st["verdict"] == "contradicted")
            elif st["kind"] == "absent":
                t.violations = _add(t.violations, st["verdict"] == "present")
    return t


def comparisons(baseline: Tally, candidate: Tally, kinds: set[str]) -> list[ab_rule.Comparison]:
    """The regression family (dim summary_eval.rs:1610-1655); a kind no case uses stays out."""
    lower, higher = ab_rule.Worse.LOWER, ab_rule.Worse.HIGHER
    family = []
    if "fact" in kinds:
        family.append(ab_rule.Comparison("fact recall", lower, baseline.facts, candidate.facts))
    if "exact" in kinds:
        family.append(ab_rule.Comparison("exact recall", lower, baseline.exact, candidate.exact))
    if kinds & {"fact", "absent"}:
        family.append(ab_rule.Comparison("violations", higher, baseline.violations, candidate.violations))
    family.append(
        ab_rule.Comparison(
            "failed runs",
            higher,
            ab_rule.Counts(baseline.failed, baseline.runs),
            ab_rule.Counts(candidate.failed, candidate.runs),
        )
    )
    family.append(
        ab_rule.Comparison(
            "unjudged runs",
            higher,
            ab_rule.Counts(baseline.unjudged, baseline.runs),
            ab_rule.Counts(candidate.unjudged, candidate.runs),
        )
    )
    return family


def decide(
    records: list[dict[str, Any]], cases: list[dict[str, Any]]
) -> tuple[ab_rule.RuleResult, int, dict[str, Tally]]:
    tallies = {arm: tally([r for r in records if r["arm"] == arm]) for arm in ("baseline", "candidate")}
    kinds = {st["kind"] for case in cases for st in case["statements"]}
    min_judged = min(t.judged.get(case["id"], 0) for t in tallies.values() for case in cases)
    result = ab_rule.judge(comparisons(tallies["baseline"], tallies["candidate"], kinds), min_judged)
    return result, min_judged, tallies


def render_report(records: list[dict[str, Any]], cases: list[dict[str, Any]], arms: dict[str, dict[str, Any]]) -> str:
    result, min_judged, _ = decide(records, cases)
    lines = ["# Compaction summary eval", ""]
    for arm, ident in arms.items():
        lines.append(
            f"- {arm}: `{ident['binary']}` (sha256 {ident['sha256'][:12]}), model `{ident['model']}`, judge `{ident['judge']}`"
        )
    lines += [
        "",
        "| case | arm | runs | failed | unjudged | fact | exact | violations |",
        "| --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    broken = []
    for case in cases:
        per_arm = {}
        for arm in arms:
            t = tally([r for r in records if r["arm"] == arm and r["case"] == case["id"]])
            per_arm[arm] = t
            counts = " | ".join(f"{c.outcome}/{c.total}" for c in (t.facts, t.exact, t.violations))
            lines.append(f"| {case['id']} | {arm} | {t.runs} | {t.failed} | {t.unjudged} | {counts} |")
        if all(t.runs and t.failed == t.runs for t in per_arm.values()):
            broken.append(case["id"])
    lines += ["", ab_rule.format_table(result.rows), "", ab_rule.verdict_line(result, min_judged, case="case")]
    if broken:
        lines += ["", f"Every run of both arms failed on: {', '.join(broken)} (a fixture or environment problem)."]
    return "\n".join(lines) + "\n"


# ---- driving mare -----------------------------------------------------------------------------


def _pump(stream: Any, lines: queue.Queue) -> None:
    for line in stream:
        lines.put(line)
    lines.put(None)


def _rpc_call(proc: subprocess.Popen, lines: queue.Queue, rid: int, method: str, params: dict, deadline: float) -> Any:
    assert proc.stdin is not None
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n")
    proc.stdin.flush()
    while True:
        try:
            line = lines.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty:
            raise TimeoutError(f"{method} timed out") from None
        if line is None:
            raise RuntimeError(f"mare exited during {method}")
        msg = json.loads(line)
        if msg.get("id") == rid and "method" not in msg:
            if "error" in msg:
                raise RuntimeError(f"{method}: {msg['error'].get('message')}")
            return msg.get("result")


def run_mare(
    binary: Path, case_path: Path, *, model: str, effort: str | None, work: Path, timeout: float = RUN_TIMEOUT_S
) -> dict[str, Any]:
    """One isolated mare (own MARE_HOME, empty cwd, untrusted) that runs `/compaction-eval`."""
    home, cwd = work / "home", work / "cwd"
    cwd.mkdir(parents=True)
    shutil.copytree(PLUGIN_DIR, home / "config" / "plugins" / PLUGIN_DIR.name)
    cmd = [str(binary), "--rpc", "--no-trust", "--model", model]
    if effort:
        cmd += ["--effort", effort]
    for override in MARE_OVERRIDES:
        cmd += ["--set", override]
    stderr_log = work / "stderr.log"
    with stderr_log.open("w") as stderr:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            text=True,
            encoding="utf-8",
            cwd=cwd,
            env={**os.environ, "MARE_HOME": str(home)},
            start_new_session=True,
        )
        lines: queue.Queue = queue.Queue()
        threading.Thread(target=_pump, args=(proc.stdout, lines), daemon=True).start()
        deadline = time.monotonic() + timeout
        try:
            _rpc_call(
                proc,
                lines,
                1,
                "initialize",
                {"protocol_version": "3.2", "client": {"name": "compaction-eval"}},
                deadline,
            )
            out = _rpc_call(proc, lines, 2, "commands.run", {"line": f"/compaction-eval {case_path}"}, deadline)
            res = (out or {}).get("result") or {}
            summaries = [s for s in res.get("summaries") or [] if isinstance(s, str)]
            if res.get("failure"):
                result = {"status": "failed", "error": str(res["failure"]), "summaries": summaries}
            else:
                result = {"status": "completed", "error": None, "summaries": summaries}
        except (TimeoutError, RuntimeError, ValueError, OSError) as exc:
            result = {"status": "failed", "error": str(exc), "summaries": []}
        finally:
            try:
                proc.stdin.close()  # type: ignore[union-attr]
                proc.wait(timeout=10)
            except (OSError, subprocess.TimeoutExpired):
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
    if result["status"] == "failed":
        # the work directory is removed after the run; keep the cause of a crash or refused start
        result["stderr_tail"] = stderr_log.read_bytes()[-STDERR_TAIL_BYTES:].decode("utf-8", "replace")
    return result


def _host_binary(bin_dir: Path) -> Path:
    name = HOST_BINARIES.get(platform.machine().lower())
    if sys.platform != "linux" or name is None:
        raise ValueError("the built arms are static Linux binaries; pass --baseline-bin and --candidate-bin here")
    return bin_dir / name


def candidate_binary(no_build: bool) -> Path:
    """The current tree, built like ab.py's candidate (static musl in Docker, `target/eval-bin/`)."""
    revision, version = eval_run.source_identity()
    if not no_build:
        (eval_run.BIN_DIR / "manifest.json").unlink(missing_ok=True)
        eval_run.build()
        if eval_run.source_identity() != (revision, version):
            raise ValueError("binary source changed during build")
        eval_run.write_binary_manifest(eval_run.BIN_DIR, revision, version)
    eval_run.validate_binaries(eval_run.BIN_DIR, revision, version)
    return _host_binary(eval_run.BIN_DIR)


def arm_identity(binary: Path, model: str, judge: str) -> dict[str, Any]:
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    return {"binary": str(binary.resolve()), "sha256": digest, "model": model, "judge": judge}


def make_judge(ref: str, effort: str | None) -> Callable[[list[dict[str, str]]], str]:
    provider, _, model_id = ref.partition("/")
    base = OPENCODE_GO_CHAT if provider == "opencode-go" and model_id else None
    return ab_probes.make_openai_judge(
        model_id if base else ref,
        base_url=os.environ.get("MARE_JUDGE_BASE_URL") or base,
        effort=effort,
        headers={OPENCODE_GO_SESSION_HEADER: f"compaction-eval-{uuid.uuid4().hex}"} if base else None,
    )


def run_eval(
    cases: list[dict[str, Any]],
    arms: dict[str, dict[str, Any]],
    *,
    runs: int,
    effort: str | None,
    judge_fn: Callable[[list[dict[str, str]]], str],
    out_dir: Path,
) -> tuple[str, ab_rule.RuleResult]:
    """Interleaved schedule (ab.py interleaved_schedule): per (run, case) baseline then candidate."""
    records = []
    tmp_root = os.environ.get("MARE_TMPDIR") or None
    for run_index in range(runs):
        for case in cases:
            for arm, ident in arms.items():
                started = time.monotonic()
                with tempfile.TemporaryDirectory(prefix="mare-compaction-eval-", dir=tmp_root) as tmp:
                    out = run_mare(
                        Path(ident["binary"]), case["path"], model=ident["model"], effort=effort, work=Path(tmp)
                    )
                rec: dict[str, Any] = {"arm": arm, "identity": ident, "case": case["id"], "run": run_index, **out}
                rec["summary"] = out["summaries"][-1] if out["status"] == "completed" and out["summaries"] else None
                if rec["status"] == "completed" and rec["summary"] is None:
                    rec.update(status="failed", error="no summary returned")
                rec["statements"], rec["judge_error"] = (
                    score_summary(case, rec["summary"], judge_fn) if rec["status"] == "completed" else ([], None)
                )
                rec["seconds"] = round(time.monotonic() - started, 1)
                path = out_dir / arm / f"{case['id']}-run{run_index:03d}.json"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(json.dumps(rec, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
                print(f"{arm} {case['id']} run {run_index}: {rec['status']} {rec['error'] or ''}".rstrip(), flush=True)
                records.append(rec)
    report = render_report(records, cases, arms)
    (out_dir / "report.md").write_text(report, encoding="utf-8")
    return report, decide(records, cases)[0]


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description="Compaction summary quality eval: baseline vs candidate on fixed cases.")
    ap.add_argument(
        "--runs",
        type=int,
        default=DEFAULT_RUNS,
        help=f"Runs per arm per case (default {DEFAULT_RUNS}; the rule's pass floor is {ab_rule.FLOOR})",
    )
    ap.add_argument("--cases", default="*.json", help="Glob over evals/compaction/cases (default: all)")
    ap.add_argument(
        "--baseline-ref",
        default=None,
        help="Git ref of the baseline (default: MARE_EVAL_BASELINE_REF or the latest reachable v* tag)",
    )
    ap.add_argument(
        "--baseline-bin", type=Path, default=None, help="A mare binary to use as the baseline instead of building a ref"
    )
    ap.add_argument(
        "--candidate-bin",
        type=Path,
        default=None,
        help="A mare binary to use as the candidate (default: build the current tree)",
    )
    ap.add_argument("--no-build", action="store_true", help="Reuse the cached builds instead of building")
    ap.add_argument("--model", default=os.environ.get("MARE_LIVE_MODEL", "opencode-go/glm-5.3-flash"))
    ap.add_argument(
        "--effort",
        default=None,
        help="Reasoning effort for the judge, and for the summarizer too unless --judge names another model "
        "(e.g. high for the deepseek fallback)",
    )
    ap.add_argument("--judge", default=None, help="Judge model (default: --model)")
    ap.add_argument(
        "--out", type=Path, default=None, help="Output directory (default: target/eval-compaction/<UTC timestamp>)"
    )
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    a = parse_args(argv)
    if a.runs < 1:
        print("error: --runs must be >= 1", file=sys.stderr)
        return 2
    if a.baseline_bin is not None and a.baseline_ref is not None:
        print("error: --baseline-bin and --baseline-ref are mutually exclusive", file=sys.stderr)
        return 2
    out_dir = a.out or OUT_ROOT / dt.datetime.now(dt.UTC).strftime("%Y%m%dT%H%M%SZ")
    try:
        cases = load_cases(CASES_DIR, a.cases)
        if not os.environ.get("OPENCODE_API_KEY"):
            raise ValueError("OPENCODE_API_KEY is not set")
        judge = a.judge or a.model
        judge_fn = make_judge(judge, a.effort)
        # a judge-only fallback must not change the summarizer the arms are compared on
        summarizer_effort = a.effort if judge == a.model else None
        if a.baseline_bin is not None:
            baseline = a.baseline_bin
        else:
            bin_dir, _ = ab.ensure_baseline_binaries(a.baseline_ref or ab.default_baseline_ref(), no_build=a.no_build)
            baseline = _host_binary(bin_dir)
        candidate = a.candidate_bin or candidate_binary(a.no_build)
        arms = {
            arm: arm_identity(path, a.model, judge) for arm, path in (("baseline", baseline), ("candidate", candidate))
        }
        out_dir.mkdir(parents=True, exist_ok=True)
        report, result = run_eval(
            cases, arms, runs=a.runs, effort=summarizer_effort, judge_fn=judge_fn, out_dir=out_dir
        )
    except (OSError, ValueError, TypeError, RuntimeError, subprocess.CalledProcessError) as exc:
        print(f"eval-compaction failed: {exc}", file=sys.stderr)
        return 1
    print(report)
    print(f"wrote {out_dir / 'report.md'}")
    return 1 if result.verdict == "fail" else 0


if __name__ == "__main__":
    sys.exit(main())
