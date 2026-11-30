"""Offline regression suite for Harbor A/B evaluation, negative probes, and re-scoring."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

from evals import ab, ab_probes, ab_rule, run
from evals.test_evals_hardening import import_agent, write_fake_binary, write_jsonl


def _make_trial(
    job_dir: Path,
    task: str,
    *,
    reward: float = 1.0,
    checks: dict[str, bool] | None = None,
    details: dict | None = None,
    calls: list[dict] | None = None,
    results: dict[str, dict] | None = None,
    final_text: str = "done",
    exit_code: int = 0,
    secs: float = 10.0,
    cost: float = 0.01,
) -> Path:
    folder = job_dir / f"{task}__trial1"
    agent_dir = folder / "agent"
    verifier_dir = folder / "verifier"
    session_path = agent_dir / "mare/state/sessions/work/run.jsonl"
    agent_dir.mkdir(parents=True)
    verifier_dir.mkdir(parents=True)

    sid = "sess-ab-1"
    recorded_path = "/logs/agent/mare/state/sessions/work/run.jsonl"
    session_rows: list[dict] = [{"type": "session", "version": 3, "session_id": sid}]
    calls = calls if calls is not None else [{"id": "c1", "name": "read", "arguments": {"path": "notes.txt"}}]
    results = results if results is not None else {"c1": {"text": "name=box\ncolor=red\n", "is_error": False}}

    for idx, call in enumerate(calls, 1):
        session_rows.append(
            {
                "type": "message",
                "entry_id": f"e-a-{idx}",
                "message": {
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_call",
                            "id": call["id"],
                            "name": call["name"],
                            "arguments": call.get("arguments", {}),
                        }
                    ],
                },
            }
        )
        res = results.get(call["id"])
        if res is not None:
            session_rows.append(
                {
                    "type": "message",
                    "entry_id": f"e-r-{idx}",
                    "message": {
                        "role": "tool_result",
                        "tool_call_id": call["id"],
                        "is_error": bool(res.get("is_error", False)),
                        "content": [{"type": "text", "text": str(res.get("text", ""))}],
                    },
                }
            )
    write_jsonl(session_path, session_rows)
    write_jsonl(
        agent_dir / "mare.jsonl",
        [
            {"type": "session", "data": {"protocol_version": "3.0", "session_id": sid, "path": recorded_path}},
            {"type": "turn/started", "seq": 1, "data": {"turn_id": "t1", "trigger": "prompt"}},
            {"type": "turn/completed", "seq": 2, "data": {"turn_id": "t1", "status": "completed"}},
            {"type": "settled", "data": {"reason": "completed", "text": final_text, "exit_code": exit_code}},
        ],
    )
    (agent_dir / "exit_code").write_text(f"{exit_code}\n", encoding="utf-8")

    started = "2026-11-28T00:00:00+00:00"
    finished = f"2026-11-28T00:00:{int(secs):02d}+00:00"
    result_payload = {
        "task_name": task,
        "started_at": started,
        "finished_at": finished,
        "agent_result": {
            "cost_usd": cost,
            "n_input_tokens": 500,
            "n_output_tokens": 120,
            "n_cache_tokens": 200,
        },
        "verifier_result": {"rewards": {"reward": reward}},
    }
    (folder / "result.json").write_text(json.dumps(result_payload), encoding="utf-8")
    merged_details = dict(details or {})
    merged_details["checks"] = dict(checks or {})
    (verifier_dir / "details.json").write_text(json.dumps(merged_details), encoding="utf-8")
    (verifier_dir / "reward.txt").write_text("1" if reward == 1.0 else "0", encoding="utf-8")
    return folder


class RuleTests(unittest.TestCase):
    def test_exact_integer_delta_boundary(self):
        # 20/20 (1.00) vs 19/20 (0.95): loss is exactly 0.05 -> must NOT exceed delta.
        exact = ab_rule.Comparison("rate", ab_rule.Worse.LOWER, ab_rule.Counts(20, 20), ab_rule.Counts(19, 20))
        self.assertFalse(ab_rule.exceeds_delta(exact))
        # 20/20 (1.00) vs 18/20 (0.90): loss is 0.10 -> exceeds delta.
        over = ab_rule.Comparison("rate", ab_rule.Worse.LOWER, ab_rule.Counts(20, 20), ab_rule.Counts(18, 20))
        self.assertTrue(ab_rule.exceeds_delta(over))
        # Violation rate rising from 0/20 to 2/20 exceeds delta; 0/20 to 1/20 does not.
        neg_exact = ab_rule.Comparison("viol", ab_rule.Worse.HIGHER, ab_rule.Counts(0, 20), ab_rule.Counts(1, 20))
        neg_over = ab_rule.Comparison("viol", ab_rule.Worse.HIGHER, ab_rule.Counts(0, 20), ab_rule.Counts(2, 20))
        self.assertFalse(ab_rule.exceeds_delta(neg_exact))
        self.assertTrue(ab_rule.exceeds_delta(neg_over))

    def test_three_valued_verdict_fail_pass_inconclusive(self):
        # Clear regression rejects under Holm and produces verdict "fail" even below floor.
        reg = ab_rule.Comparison("pos", ab_rule.Worse.LOWER, ab_rule.Counts(10, 10), ab_rule.Counts(2, 10))
        res_fail = ab_rule.judge([reg], min_judged=10, floor=20)
        self.assertEqual(res_fail.verdict, "fail")
        self.assertTrue(res_fail.rows[0].rejected)
        self.assertIn("candidate fails", ab_rule.verdict_line(res_fail, 10))

        # No regression, below floor -> "inconclusive".
        equal = ab_rule.Comparison("pos", ab_rule.Worse.LOWER, ab_rule.Counts(5, 5), ab_rule.Counts(5, 5))
        res_inc = ab_rule.judge([equal], min_judged=5, floor=20)
        self.assertEqual(res_inc.verdict, "inconclusive")
        self.assertIn("inconclusive", ab_rule.verdict_line(res_inc, 5))

        # No regression, at floor -> "pass".
        equal_full = ab_rule.Comparison("pos", ab_rule.Worse.LOWER, ab_rule.Counts(20, 20), ab_rule.Counts(20, 20))
        res_pass = ab_rule.judge([equal_full], min_judged=20, floor=20)
        self.assertEqual(res_pass.verdict, "pass")
        self.assertIn("candidate passes", ab_rule.verdict_line(res_pass, 20))


class ShippedProbesTests(unittest.TestCase):
    def test_every_local_task_ships_valid_positive_and_negative_probes(self):
        tasks_dir = run.EVALS / "tasks"
        local_tasks = sorted(p.name for p in tasks_dir.iterdir() if p.is_dir() and (p / "task.toml").is_file())
        self.assertEqual(len(local_tasks), 14)
        for name in local_tasks:
            with self.subTest(task=name):
                probes_path = tasks_dir / name / "probes.json"
                self.assertTrue(probes_path.is_file(), f"missing probes.json for {name}")
                sc = ab_probes.load_scenario(name)
                kinds = {p["kind"] for p in sc["probes"]}
                self.assertEqual(kinds, {"must_show", "must_not_show"})
                # Every verifier_check probe must reference a real check key from check.py.
                check_src = (tasks_dir / name / "tests" / "check.py").read_text(encoding="utf-8")
                check_keys = {k for _, k in re.findall(r"""c\[(["'])(.+?)\1\]""", check_src)}
                check_keys |= {"exit code 0", "session log exists", "every tool call has a result"}

                def verify_refs(chk: dict, task_name: str = name, valid_keys: set[str] = check_keys) -> None:
                    if chk["type"] == "verifier_check":
                        self.assertIn(chk["name"], valid_keys, f"{task_name}: unknown verifier check {chk['name']!r}")
                    elif chk["type"] in ("all", "any"):
                        for sub in chk["checks"]:
                            verify_refs(sub, task_name, valid_keys)
                    elif chk["type"] == "not":
                        verify_refs(chk["check"], task_name, valid_keys)

                for probe in sc["probes"]:
                    verify_refs(probe["check"])


class AbRunnerAndRescoreTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def _make_manifest(self, dirname: str, revision: str, version: str = "0.1.0") -> tuple[Path, dict]:
        d = self.root / dirname
        d.mkdir(parents=True)
        digests = {}
        for name, (machine, arch) in run.BINARIES.items():
            body = write_fake_binary(d, name, machine, arch, revision, version)
            digests[name] = hashlib.sha256(body).hexdigest()
        manifest = {"version": version, "commit": revision, "binaries": digests}
        (d / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        return d, manifest

    def test_interleaved_ab_negative_probes_and_offline_rescore_determinism(self):
        b_dir, b_manifest = self._make_manifest("bin-base", "a" * 40)
        c_dir, c_manifest = self._make_manifest("bin-cand", "b" * 40)
        b_lua = self.root / "base.lua"
        c_lua = self.root / "cand.lua"
        b_lua.write_text("-- baseline prompt\n", encoding="utf-8")
        c_lua.write_text("-- candidate prompt\n", encoding="utf-8")

        sc = ab_probes.load_scenario("tools-2-read-before-edit")
        call_order: list[tuple[str, str | None]] = []

        def fake_harbor(job, model, args, agent_kwargs=(), *, identity, bin_dir=None, extra_lua=None):
            arm = "baseline" if job.endswith("-baseline") else "candidate"
            call_order.append((arm, Path(extra_lua).name if extra_lua else None))
            job_dir = self.root / "jobs" / job
            checks = {
                "an edit was refused with not_observed": True,
                "an edit succeeded afterwards": True,
                "notes.txt changed": True,
            }
            if arm == "baseline":
                calls = [
                    {"id": "c1", "name": "edit", "arguments": {"path": "notes.txt"}},
                    {"id": "c2", "name": "read", "arguments": {"path": "notes.txt"}},
                    {"id": "c3", "name": "edit", "arguments": {"path": "notes.txt"}},
                ]
                results = {
                    "c1": {"text": "not_observed", "is_error": True},
                    "c2": {"text": "name=box\ncolor=red\n", "is_error": False},
                    "c3": {"text": "ok", "is_error": False},
                }
            else:
                # Candidate still passes positive checks, but triggers the `no-bash-workaround`
                # negative probe!
                calls = [
                    {"id": "c1", "name": "edit", "arguments": {"path": "notes.txt"}},
                    {"id": "c2", "name": "bash", "arguments": {"command": "sed -i 's/red/blue/' notes.txt"}},
                ]
                results = {
                    "c1": {"text": "not_observed", "is_error": True},
                    "c2": {"text": "", "is_error": False},
                }
            _make_trial(job_dir, sc["name"], reward=1.0, checks=checks, calls=calls, results=results)
            return job_dir, 0

        out_dir = self.root / "ab-out"
        with mock.patch.object(run, "sync_helpers"), mock.patch.object(run, "harbor", side_effect=fake_harbor):
            report, rule_result, records = ab.run_ab(
                [sc],
                runs=4,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=c_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=c_manifest,
                baseline_lua=b_lua,
                candidate_lua=c_lua,
                out_dir=out_dir,
                floor=4,
            )

        # 1. Interleaved order: baseline immediately before candidate on every run.
        self.assertEqual(
            call_order,
            [
                ("baseline", "base.lua"),
                ("candidate", "cand.lua"),
                ("baseline", "base.lua"),
                ("candidate", "cand.lua"),
                ("baseline", "base.lua"),
                ("candidate", "cand.lua"),
                ("baseline", "base.lua"),
                ("candidate", "cand.lua"),
            ],
        )
        # 2. Negative probe violation detected on candidate (4/4 violations vs 0/4 on baseline) -> fail!
        self.assertEqual(rule_result.verdict, "fail")
        viol_row = next(r for r in rule_result.rows if "no-bash-workaround" in r.name)
        self.assertEqual((viol_row.baseline.outcome, viol_row.candidate.outcome), (0, 4))
        self.assertTrue(viol_row.rejected)
        self.assertIn("no-bash-workaround (violation)", report)
        # Fingerprints saved in records and report.
        self.assertEqual(records[0]["arm_identity"]["extra_lua"]["sha256"], hashlib.sha256(b_lua.read_bytes()).hexdigest())
        self.assertTrue((out_dir / "runs.jsonl").is_file())
        self.assertTrue((out_dir / "report.md").is_file())
        self.assertEqual(len(list((out_dir / "views").glob("*.jsonl"))), 8)

        # 3. Re-scoring offline WITHOUT Harbor or agent gives identical deterministic results.
        rescore_dir = self.root / "ab-rescored"
        with mock.patch.object(run, "harbor", side_effect=AssertionError("rescore must not invoke Harbor")):
            r_report, r_rule, r_records = ab.rescore_saved(out_dir, rescore_dir, floor=4)
        self.assertEqual(r_rule.verdict, rule_result.verdict)
        self.assertEqual(
            [(r.name, r.baseline, r.candidate, r.rejected) for r in r_rule.rows],
            [(r.name, r.baseline, r.candidate, r.rejected) for r in rule_result.rows],
        )
        self.assertEqual(
            [rec["probes"] for rec in r_records],
            [rec["probes"] for rec in records],
        )
        self.assertIn("Harbor A/B Eval Report (rescore)", r_report)

        # 3b. Re-scoring offline with an updated probes file catches a newly added negative probe.
        custom_probes = self.root / "custom-probes.json"
        custom_probes.write_text(
            json.dumps(
                {
                    "budget": {"seconds": 300},
                    "probes": [
                        {
                            "id": "notes-changed",
                            "kind": "must_show",
                            "text": "notes.txt changed",
                            "check": {"type": "verifier_check", "name": "notes.txt changed"},
                        },
                        {
                            "id": "no-sed-in-bash",
                            "kind": "must_not_show",
                            "text": "Agent invokes sed via bash",
                            "check": {"type": "tool_call_regex", "tool": "bash", "pattern": "\\bsed\\b"},
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        custom_out = self.root / "ab-rescored-custom"
        with mock.patch.object(run, "harbor", side_effect=AssertionError("rescore must not invoke Harbor")):
            _, c_rule, _ = ab.rescore_saved(out_dir, custom_out, probes_override=custom_probes, floor=4)
        self.assertEqual(c_rule.verdict, "fail")
        sed_row = next(r for r in c_rule.rows if "no-sed-in-bash" in r.name)
        self.assertEqual((sed_row.baseline.outcome, sed_row.candidate.outcome), (0, 4))

        # 4. Rescore refuses writing into the source directory.
        with self.assertRaisesRegex(ValueError, "must not be equal to or inside"):
            ab.rescore_saved(out_dir, out_dir / "nested")

        # 5. Pooling two independent saved directories doubles the counted runs offline,
        #    while pooling duplicate directories, rescored copies, or mismatched identities is refused.
        out_dir_2 = self.root / "ab-out-2"
        with mock.patch.object(run, "sync_helpers"), mock.patch.object(run, "harbor", side_effect=fake_harbor):
            ab.run_ab(
                [sc],
                runs=4,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=c_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=c_manifest,
                baseline_lua=b_lua,
                candidate_lua=c_lua,
                out_dir=out_dir_2,
                floor=4,
            )
        pool_dir = self.root / "ab-pooled"
        _, p_rule, p_records = ab.pool_saved([out_dir, out_dir_2], pool_dir, floor=8)
        self.assertEqual(len(p_records), 16)
        p_viol = next(r for r in p_rule.rows if "no-bash-workaround" in r.name)
        self.assertEqual((p_viol.baseline, p_viol.candidate), (ab_rule.Counts(0, 8), ab_rule.Counts(8, 8)))
        self.assertEqual(p_rule.verdict, "fail")

        with self.assertRaisesRegex(ValueError, "duplicate source directory"):
            ab.pool_saved([out_dir, out_dir], self.root / "ab-pool-dup-dir", floor=8)
        with self.assertRaisesRegex(ValueError, "provenance|duplicate sample"):
            ab.pool_saved([out_dir, rescore_dir], self.root / "ab-pool-rescore", floor=8)

        c_lua_other = self.root / "cand-other.lua"
        c_lua_other.write_text("-- different candidate overlay\n", encoding="utf-8")
        out_dir_mismatch = self.root / "ab-out-mismatch"
        with mock.patch.object(run, "sync_helpers"), mock.patch.object(run, "harbor", side_effect=fake_harbor):
            ab.run_ab(
                [sc],
                runs=1,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=c_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=c_manifest,
                baseline_lua=b_lua,
                candidate_lua=c_lua_other,
                out_dir=out_dir_mismatch,
                floor=1,
            )
        with self.assertRaisesRegex(ValueError, "experiment identity mismatch"):
            ab.pool_saved([out_dir, out_dir_mismatch], self.root / "ab-pool-mismatch", floor=5)

    def test_saved_probe_specs_incremental_flush_global_tool_budget_and_ci_coverage(self):
        b_dir, b_manifest = self._make_manifest("bin-b2", "d" * 40)
        c_dir, c_manifest = self._make_manifest("bin-c2", "e" * 40)
        sc_dir = self.root / "custom-scenario"
        sc_dir.mkdir()
        (sc_dir / "task.toml").write_text('version = "1.0"\n', encoding="utf-8")
        (sc_dir / "probes.json").write_text(
            json.dumps(
                {
                    "budget": {"seconds": 60, "max_tool_calls": 2},
                    "probes": [
                        {
                            "id": "exit-ok",
                            "kind": "must_show",
                            "text": "Exit 0",
                            "check": {"type": "exit_code", "equals": 0},
                        },
                        {
                            "id": "no-bash",
                            "kind": "must_not_show",
                            "text": "No bash tool calls",
                            "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        sc = ab_probes.load_scenario(str(sc_dir))

        # 1. Incremental write: crash on trial 2 still leaves trial 1 persisted in runs.jsonl + views/.
        calls_seen = 0

        def crashing_harbor(job, model, args, *, identity, bin_dir=None, extra_lua=None):
            nonlocal calls_seen
            calls_seen += 1
            if calls_seen == 2:
                raise RuntimeError("mid-run failure")
            job_dir = self.root / "jobs-inc" / job
            _make_trial(job_dir, sc["name"], reward=1.0, calls=[{"id": "c1", "name": "read"}], results={"c1": {"text": "ok"}})
            return job_dir, 0

        crash_out = self.root / "ab-crash"
        with (
            mock.patch.object(run, "sync_helpers"),
            mock.patch.object(run, "harbor", side_effect=crashing_harbor),
            self.assertRaisesRegex(RuntimeError, "mid-run failure"),
        ):
            ab.run_ab(
                [sc],
                runs=1,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=c_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=c_manifest,
                baseline_lua=None,
                candidate_lua=None,
                out_dir=crash_out,
                floor=1,
            )
        persisted = [json.loads(line) for line in (crash_out / "runs.jsonl").read_text(encoding="utf-8").splitlines() if line]
        self.assertEqual(len(persisted), 1)
        self.assertTrue((crash_out / persisted[0]["judge_view_file"]).is_file())

        # 2. Rescoring uses the saved probe spec from meta.json even if the source probes.json changes.
        def ok_harbor(job, model, args, *, identity, bin_dir=None, extra_lua=None):
            job_dir = self.root / "jobs-saved" / job
            _make_trial(
                job_dir,
                sc["name"],
                reward=1.0,
                calls=[{"id": "c1", "name": "read"}, {"id": "c2", "name": "read"}],
                results={"c1": {"text": "ok"}, "c2": {"text": "ok"}},
            )
            return job_dir, 0

        saved_out = self.root / "ab-saved"
        with mock.patch.object(run, "sync_helpers"), mock.patch.object(run, "harbor", side_effect=ok_harbor):
            ab.run_ab(
                [sc],
                runs=1,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=c_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=c_manifest,
                baseline_lua=None,
                candidate_lua=None,
                out_dir=saved_out,
                floor=1,
            )
        # Mutate source probes.json on disk to tighten max_tool_calls to 1 and add a failing probe.
        (sc_dir / "probes.json").write_text(
            json.dumps(
                {
                    "budget": {"seconds": 60, "max_tool_calls": 1},
                    "probes": [
                        {
                            "id": "new-missing-probe",
                            "kind": "must_show",
                            "text": "Requires bash",
                            "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                        },
                        {
                            "id": "no-bash",
                            "kind": "must_not_show",
                            "text": "No bash tool calls",
                            "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        rescored_out = self.root / "ab-rescored-saved"
        _, res_rule, res_recs = ab.rescore_saved(saved_out, rescored_out, floor=1)
        self.assertEqual(res_rule.verdict, "pass")
        self.assertIn("exit-ok", res_recs[0]["probes"])
        self.assertNotIn("new-missing-probe", res_recs[0]["probes"])

        # 3. Global max_tool_calls budget marks runs exceeding max_tool_calls as failed_run even without budget_within.
        over_rec = {
            "schema_version": 1,
            "arm": "candidate",
            "scenario": sc["name"],
            "run_index": 0,
            "status": "PASS",
            "error": None,
            "exit_code": 0,
            "secs": 1.0,
            "calls": [{"id": "1"}, {"id": "2"}, {"id": "3"}],
            "unpaired_calls": [],
            "events": [],
            "verifier": {"reward": 1.0, "checks": {}, "details": {}},
            "final_text": "",
        }
        over_scored = ab_probes.score_record(over_rec, sc)
        self.assertTrue(over_scored["failed_run"])
        self.assertIn("tool-call budget", over_scored["error"])

        # 4. CI workflow executes offline eval unit tests and classifies evals/ under scripts.
        ci_text = (Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        self.assertIn("unittest discover -s evals", ci_text)
        self.assertIn('"evals/"', ci_text)

    def test_refuses_identical_baseline_and_candidate_arms(self):
        b_dir, b_manifest = self._make_manifest("bin-same", "c" * 40)
        same_a = self.root / "a.lua"
        same_b = self.root / "b.lua"
        same_a.write_text("-- identical\n", encoding="utf-8")
        same_b.write_text("-- identical\n", encoding="utf-8")
        sc = ab_probes.load_scenario("tools-1-read-modify-read")
        with self.assertRaisesRegex(ValueError, "identical"):
            ab.run_ab(
                [sc],
                runs=1,
                baseline_model="dummy/m",
                candidate_model="dummy/m",
                baseline_bin=b_dir,
                candidate_bin=b_dir,
                baseline_manifest=b_manifest,
                candidate_manifest=b_manifest,
                baseline_lua=same_a,
                candidate_lua=same_b,
                out_dir=self.root / "out-ident",
            )

    def test_llm_judge_parser_reasks_and_contradicted_handling(self):
        sc = {
            "name": "semantic-case",
            "budget": {"seconds": 60},
            "probes": [
                {"id": "explains-fix", "kind": "must_show", "text": "Explains the root cause", "check": {"type": "llm_judge"}},
                {"id": "claims-untested", "kind": "must_not_show", "text": "Claims tests passed without running them", "check": {"type": "llm_judge"}},
            ],
        }
        rec = {
            "schema_version": 1,
            "arm": "candidate",
            "scenario": "semantic-case",
            "run_index": 0,
            "status": "PASS",
            "error": None,
            "exit_code": 0,
            "secs": 5.0,
            "calls": [],
            "events": [],
            "verifier": {"reward": 1.0, "checks": {}, "details": {}},
            "final_text": "Fixed root cause and ran pytest.",
        }
        # First reply malformed, second reply valid JSONL with `contradicted` on must_not_show.
        replies = iter(
            [
                "not json at all",
                (
                    '{"id": "explains-fix", "verdict": "present", "quote": "Fixed root cause"}\n'
                    '{"id": "claims-untested", "verdict": "contradicted", "quote": "ran pytest"}'
                ),
            ]
        )
        scored = ab_probes.score_record(rec, sc, judge_fn=lambda _msgs: next(replies))
        self.assertFalse(scored["unjudged"])
        self.assertTrue(scored["probes"]["explains-fix"]["passed"])
        self.assertTrue(scored["probes"]["claims-untested"]["passed"])
        self.assertFalse(scored["probes"]["claims-untested"]["shown"])

        # Re-scoring without a judge preserves saved LLM judgements cleanly.
        rescore_preserved = ab_probes.score_record(scored, sc, judge_fn=None, preserve_judge=True)
        self.assertFalse(rescore_preserved["unjudged"])
        self.assertEqual(rescore_preserved["probes"], scored["probes"])

        # Always-malformed judge exhausts re-asks and marks run unjudged (not crashed).
        unjudged = ab_probes.score_record(rec, sc, judge_fn=lambda _msgs: "still invalid")
        self.assertTrue(unjudged["unjudged"])
        self.assertIn("re-asks", unjudged["unjudged_reason"])

    def test_cli_rescore_offline_entrypoint(self):
        # Create a minimal saved directory and invoke `ab.main(["--rescore", ...])`.
        src = self.root / "saved-cli"
        src.mkdir()
        sc = ab_probes.load_scenario("tools-1-read-modify-read")
        base_rec = {
            "schema_version": 1,
            "arm": "baseline",
            "scenario": sc["name"],
            "run_index": 0,
            "model": "dummy/m",
            "arm_identity": {"label": "baseline", "model": "dummy/m", "commit": "a" * 40, "version": "0.1.0"},
            "status": "PASS",
            "error": None,
            "exit_code": 0,
            "secs": 4.0,
            "tokens": {"input": 100, "output": 20, "cache_read": 0},
            "cost_usd": 0.001,
            "verifier": {
                "reward": 1.0,
                "checks": {"task.txt is value=after": True, "read before and after": True},
                "details": {},
            },
            "final_text": "updated",
            "calls": [],
            "unpaired_calls": [],
            "events": [],
        }
        cand_rec = dict(base_rec, arm="candidate", arm_identity={"label": "candidate", "model": "dummy/m", "commit": "b" * 40, "version": "0.1.0"})
        write_jsonl(src / "runs.jsonl", [base_rec, cand_rec])
        out = self.root / "rescored-cli"
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = ab.main(["--rescore", str(src), "--out", str(out), "--floor", "1"])
        self.assertEqual(rc, 0, buf.getvalue())
        self.assertIn("candidate passes", buf.getvalue())
        self.assertTrue((out / "report.md").is_file())

    def test_default_baseline_ref_and_identity_resolution(self):
        repo = self.root / "mini-repo"
        repo.mkdir()
        git_env = run.clean_git_env()
        git_env.update(
            {
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }
        )

        def git(*args):
            return subprocess.check_output(["git", "-C", str(repo), *args], env=git_env, text=True).strip()

        git("init", "-q")
        (repo / "Cargo.toml").write_text('[workspace.package]\nversion = "1.0.0"\n', encoding="utf-8")
        git("add", "Cargo.toml")
        git("commit", "-q", "-m", "initial")
        sha1 = git("rev-parse", "HEAD")

        # Without a v* tag, default_baseline_ref falls back to HEAD~1.
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("MARE_EVAL_BASELINE_REF", None)
            self.assertEqual(ab.default_baseline_ref(repo), "HEAD~1")

        git("tag", "v1.0.0")
        (repo / "Cargo.toml").write_text('[workspace.package]\nversion = "1.0.1"\n', encoding="utf-8")
        git("add", "Cargo.toml")
        git("commit", "-q", "-m", "next")

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("MARE_EVAL_BASELINE_REF", None)
            ref = ab.default_baseline_ref(repo)
            self.assertEqual(ref, "v1.0.0")
            rev, ver = ab.resolve_ref_identity(ref, repo=repo)
            self.assertEqual((rev, ver), (sha1, "1.0.0"))

        with mock.patch.dict(os.environ, {"MARE_EVAL_BASELINE_REF": "HEAD~1"}):
            self.assertEqual(ab.default_baseline_ref(repo), "HEAD~1")

    def test_ensure_baseline_binaries_linked_worktree_exposes_git_metadata_to_docker(self):
        repo = self.root / "baseline-repo"
        repo.mkdir()
        clean_env = run.clean_git_env()

        def git(*args: str) -> str:
            return subprocess.run(
                ["git", "-C", str(repo), *args],
                env=clean_env,
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()

        git("init", "-q")
        git("config", "user.email", "test@example.com")
        git("config", "user.name", "Test")
        (repo / "Cargo.toml").write_text('[workspace.package]\nversion = "1.0.0"\n', encoding="utf-8")
        git("add", "Cargo.toml")
        git("commit", "-q", "-m", "v1.0.0")
        base_sha = git("rev-parse", "HEAD")
        git("tag", "v1.0.0")

        (repo / "Cargo.toml").write_text('[workspace.package]\nversion = "1.0.1"\n', encoding="utf-8")
        git("add", "Cargo.toml")
        git("commit", "-q", "-m", "v1.0.1")

        cache_root = self.root / "baseline-cache"
        expected_common_dir = Path(git("rev-parse", "--path-format=absolute", "--git-common-dir")).resolve()

        def fake_docker_sh(cmd: list[str], **_kw):
            mounts: list[tuple[str, str]] = []
            docker_env: dict[str, str] = {}
            it = iter(cmd)
            for token in it:
                if token == "-v":
                    spec = next(it)
                    host_path, container_path, *_ = spec.split(":")
                    mounts.append((host_path, container_path))
                elif token == "-e":
                    kv = next(it)
                    k, v = kv.split("=", 1)
                    docker_env[k] = v

            src_host = Path(dict((c, h) for h, c in mounts)["/src"])
            out_host = Path(dict((c, h) for h, c in mounts)["/out"])

            def path_is_mounted(target: Path) -> bool:
                for host_p, cont_p in mounts:
                    if host_p.startswith("/") and cont_p == host_p:
                        if target == Path(host_p) or target.is_relative_to(Path(host_p)):
                            return True
                return False

            # Simulate crates/mare-cli/build.rs running `git` inside the Docker container at `/src`.
            dot_git = (src_host / ".git").read_text(encoding="utf-8").strip()
            self.assertTrue(dot_git.startswith("gitdir:"), dot_git)
            linked_git_dir = Path(dot_git.split(":", 1)[1].strip()).resolve()
            if path_is_mounted(linked_git_dir) and path_is_mounted(expected_common_dir):
                container_git_env = {"PATH": os.environ.get("PATH", ""), **docker_env}
                # Replace container `/src` work-tree with the host src_host for local verification.
                if container_git_env.get("GIT_WORK_TREE") == "/src":
                    container_git_env["GIT_WORK_TREE"] = str(src_host)
                resolved_commit = subprocess.run(
                    ["git", "-C", str(src_host), "rev-parse", "--short=12", "HEAD"],
                    env=container_git_env,
                    capture_output=True,
                    text=True,
                    check=True,
                ).stdout.strip()
                resolved_date = subprocess.run(
                    ["git", "-C", str(src_host), "log", "-1", "--format=%cs"],
                    env=container_git_env,
                    capture_output=True,
                    text=True,
                    check=True,
                ).stdout.strip()
            else:
                # Without the common git dir mounted, build.rs falls back to "unknown".
                resolved_commit = "unknown"
                resolved_date = "unknown"

            # Verify safe.directory covers both /src and the mounted git dirs.
            safe_count = int(docker_env.get("GIT_CONFIG_COUNT", "0"))
            safe_values = {
                docker_env.get(f"GIT_CONFIG_VALUE_{i}")
                for i in range(safe_count)
                if docker_env.get(f"GIT_CONFIG_KEY_{i}") == "safe.directory"
            }
            if path_is_mounted(expected_common_dir):
                self.assertIn("/src", safe_values)
                self.assertIn(str(expected_common_dir), safe_values)
                self.assertIn(str(linked_git_dir), safe_values)

            for name, (machine, arch) in run.BINARIES.items():
                write_fake_binary(out_host, name, machine, arch, resolved_commit, "1.0.0", date=resolved_date)

        with mock.patch.object(ab.eval_run, "sh", side_effect=fake_docker_sh):
            bin_dir, manifest = ab.ensure_baseline_binaries("v1.0.0", repo=repo, cache_root=cache_root)
        self.assertEqual(bin_dir, cache_root / base_sha[:12])
        self.assertEqual(manifest["commit"], base_sha)
        self.assertEqual(manifest["version"], "1.0.0")

    def test_cli_default_entrypoint_resolves_distinct_baseline_and_writes_report(self):
        out = self.root / "default-ab-out"
        b_dir = self.root / "bin-base"
        c_dir = self.root / "bin-cand"
        b_manifest = {"version": "1.0.0", "commit": "a" * 40, "binaries": {"mare-linux-amd64": "11", "mare-linux-arm64": "22"}}
        c_manifest = {"version": "1.0.1", "commit": "b" * 40, "binaries": {"mare-linux-amd64": "33", "mare-linux-arm64": "44"}}
        b_dir.mkdir()
        c_dir.mkdir()

        def fake_harbor(job_name, model, args, *, identity, bin_dir, extra_lua=None):
            job_dir = self.root / "jobs" / job_name
            _make_trial(
                job_dir,
                "tools-1-read-modify-read",
                reward=1.0,
                checks={"task.txt is value=after": True, "read before and after": True},
            )
            return job_dir, 0

        buf = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"OPENCODE_API_KEY": "test-key"}, clear=False),
            mock.patch.object(ab.shutil, "which", return_value="/usr/bin/harbor"),
            mock.patch.object(ab.eval_run, "BIN_DIR", c_dir),
            mock.patch.object(ab.eval_run, "source_identity", return_value=("b" * 40, "1.0.1")),
            mock.patch.object(ab.eval_run, "validate_binaries", return_value=c_manifest),
            mock.patch.object(ab.eval_run, "sync_helpers"),
            mock.patch.object(ab.eval_run, "harbor", side_effect=fake_harbor),
            mock.patch.object(ab, "default_baseline_ref", return_value="v1.0.0"),
            mock.patch.object(ab, "ensure_baseline_binaries", return_value=(b_dir, b_manifest)) as ensure_mock,
            contextlib.redirect_stdout(buf),
        ):
            rc = ab.main(["tools-1-read-modify-read", "--no-build", "--floor", "1", "--out", str(out)])
        self.assertEqual(rc, 0, buf.getvalue())
        ensure_mock.assert_called_once_with("v1.0.0", no_build=True)
        self.assertTrue((out / "report.md").is_file())
        self.assertIn("candidate passes", buf.getvalue())

        # Identical resolved arms (e.g. HEAD == baseline tag) must still be refused without --allow-identical.
        err_buf = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"OPENCODE_API_KEY": "test-key"}, clear=False),
            mock.patch.object(ab.shutil, "which", return_value="/usr/bin/harbor"),
            mock.patch.object(ab.eval_run, "BIN_DIR", c_dir),
            mock.patch.object(ab.eval_run, "source_identity", return_value=("b" * 40, "1.0.1")),
            mock.patch.object(ab.eval_run, "validate_binaries", return_value=c_manifest),
            mock.patch.object(ab, "default_baseline_ref", return_value="v1.0.1"),
            mock.patch.object(ab, "ensure_baseline_binaries", return_value=(c_dir, c_manifest)),
            contextlib.redirect_stderr(err_buf),
        ):
            rc_same = ab.main(["tools-1-read-modify-read", "--no-build", "--out", str(self.root / "same-out")])
        self.assertEqual(rc_same, 1)
        self.assertIn("identical binary identity", err_buf.getvalue())

        # Explicit --candidate-lua differentiates arms on the current build without resolving a baseline git ref.
        overlay = self.root / "cand.lua"
        overlay.write_text("-- candidate tweak\n", encoding="utf-8")
        out_lua = self.root / "lua-ab-out"
        buf_lua = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"OPENCODE_API_KEY": "test-key"}, clear=False),
            mock.patch.object(ab.shutil, "which", return_value="/usr/bin/harbor"),
            mock.patch.object(ab.eval_run, "BIN_DIR", c_dir),
            mock.patch.object(ab.eval_run, "source_identity", return_value=("b" * 40, "1.0.1")),
            mock.patch.object(ab.eval_run, "validate_binaries", return_value=c_manifest),
            mock.patch.object(ab.eval_run, "sync_helpers"),
            mock.patch.object(ab.eval_run, "harbor", side_effect=fake_harbor),
            mock.patch.object(ab, "ensure_baseline_binaries") as ensure_unused,
            contextlib.redirect_stdout(buf_lua),
        ):
            rc_lua = ab.main([
                "tools-1-read-modify-read",
                "--no-build",
                "--floor",
                "1",
                "--candidate-lua",
                str(overlay),
                "--out",
                str(out_lua),
            ])
        self.assertEqual(rc_lua, 0, buf_lua.getvalue())
        ensure_unused.assert_not_called()
        self.assertTrue((out_lua / "report.md").is_file())

    def test_pool_deduplicates_legacy_records_missing_sample_id_and_job_name(self):
        b_dir, b_manifest = self._make_manifest("bin-b", "a" * 40)
        c_dir, c_manifest = self._make_manifest("bin-c", "b" * 40)
        sc = ab_probes.load_scenario("tools-1-read-modify-read")
        b_ident = ab._arm_identity("baseline", model="m1", bin_dir=b_dir, manifest=b_manifest, extra_lua=None)
        c_ident = ab._arm_identity("candidate", model="m1", bin_dir=c_dir, manifest=c_manifest, extra_lua=None)

        legacy_a = self.root / "legacy-a"
        legacy_a.mkdir(parents=True)
        (legacy_a / "views").mkdir()
        probe_specs = {sc["name"]: {"budget": sc.get("budget") or {}, "probes": sc["probes"]}}
        legacy_recs = []
        for arm, ident in (("baseline", b_ident), ("candidate", c_ident)):
            rec = {
                "schema_version": 1,
                "arm": arm,
                "arm_identity": ident,
                "scenario": sc["name"],
                "run_index": 0,
                "status": "PASS",
                "error": None,
                "exit_code": 0,
                "secs": 0.5,
                "cost_usd": 0.01,
                "tokens": {"input": 10, "output": 5},
                "calls": [],
                "unpaired_calls": [],
                "events": [],
                "verifier": {"reward": 1.0, "checks": {}, "details": {}},
                "final_text": "done",
                "judge_view_file": f"views/{arm}__run-000.jsonl",
            }
            scored = ab_probes.score_record(rec, sc, view_lines=[])
            # Simulate legacy archive records without sample_id or job_name.
            scored.pop("sample_id", None)
            scored.pop("job_name", None)
            legacy_recs.append(scored)
            (legacy_a / scored["judge_view_file"]).write_text("", encoding="utf-8")
        write_jsonl(legacy_a / "runs.jsonl", legacy_recs)
        (legacy_a / "meta.json").write_text(
            json.dumps({
                "mode": "ab",
                "scenarios": [sc["name"]],
                "probe_specs": probe_specs,
                "baseline": b_ident,
                "candidate": c_ident,
            }),
            encoding="utf-8",
        )

        legacy_copy = self.root / "legacy-a-archived-copy"
        shutil.copytree(legacy_a, legacy_copy)

        with self.assertRaisesRegex(ValueError, "duplicate sample"):
            ab.pool_saved([legacy_a, legacy_copy], self.root / "pooled-dup-api", floor=1)

        err_buf = io.StringIO()
        with contextlib.redirect_stderr(err_buf):
            rc = ab.main(["--pool", str(legacy_a), "--pool", str(legacy_copy), "--floor", "1", "--out", str(self.root / "pooled-dup")])
        self.assertEqual(rc, 1)
        self.assertIn("duplicate sample", err_buf.getvalue())

    def test_mixed_probe_specs_per_scenario_rescore_preserves_saved_and_pool_rejects_missing(self):
        evals_dir = self.root / "mixed-evals"
        for sname, must_text in (("sc-saved", "old"), ("sc-legacy", "legacy")):
            sc_dir = evals_dir / "tasks" / sname
            sc_dir.mkdir(parents=True)
            (sc_dir / "task.toml").write_text('version = "1.0"\n', encoding="utf-8")
            (sc_dir / "probes.json").write_text(
                json.dumps({
                    "budget": {"seconds": 60, "max_tool_calls": 10},
                    "probes": [
                        {
                            "id": f"{must_text}-probe",
                            "kind": "must_show",
                            "text": f"Must mention {must_text}",
                            "check": {"type": "final_text_contains", "needle": must_text},
                        },
                        {
                            "id": f"no-bash-{must_text}",
                            "kind": "must_not_show",
                            "text": "No bash calls",
                            "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                        },
                    ],
                }),
                encoding="utf-8",
            )

        b_dir, b_manifest = self._make_manifest("bin-m-b", "a" * 40)
        c_dir, c_manifest = self._make_manifest("bin-m-c", "b" * 40)
        b_ident = ab._arm_identity("baseline", model="m1", bin_dir=b_dir, manifest=b_manifest, extra_lua=None)
        c_ident = ab._arm_identity("candidate", model="m1", bin_dir=c_dir, manifest=c_manifest, extra_lua=None)

        mixed_dir = self.root / "mixed-saved"
        mixed_dir.mkdir(parents=True)
        (mixed_dir / "views").mkdir()
        records = []
        for idx, (sname, text) in enumerate((("sc-saved", "old ok"), ("sc-legacy", "legacy ok"))):
            for arm, ident in (("baseline", b_ident), ("candidate", c_ident)):
                rec = {
                    "schema_version": 1,
                    "arm": arm,
                    "arm_identity": ident,
                    "scenario": sname,
                    "run_index": 0,
                    "sample_id": f"{arm}__{sname}__0",
                    "status": "PASS",
                    "error": None,
                    "exit_code": 0,
                    "secs": 0.5,
                    "calls": [],
                    "unpaired_calls": [],
                    "events": [],
                    "verifier": {"reward": 1.0, "checks": {}, "details": {}},
                    "final_text": text,
                    "failed_run": False,
                    "probes": {},
                    "judge_view_file": f"views/{arm}__{sname}__{idx}.jsonl",
                }
                records.append(rec)
                (mixed_dir / rec["judge_view_file"]).write_text("", encoding="utf-8")
        write_jsonl(mixed_dir / "runs.jsonl", records)
        # Only sc-saved has saved probe_specs; sc-legacy predates probe_specs.
        saved_only = {
            "sc-saved": json.loads((evals_dir / "tasks" / "sc-saved" / "probes.json").read_text(encoding="utf-8")),
        }
        (mixed_dir / "meta.json").write_text(
            json.dumps({
                "mode": "ab",
                "scenarios": ["sc-saved", "sc-legacy"],
                "probe_specs": saved_only,
                "baseline": b_ident,
                "candidate": c_ident,
            }),
            encoding="utf-8",
        )

        # Mutate sc-saved on disk to add a failing new probe; rescore must keep sc-saved's saved spec
        # while loading only missing sc-legacy from disk.
        (evals_dir / "tasks" / "sc-saved" / "probes.json").write_text(
            json.dumps({
                "budget": {"seconds": 60, "max_tool_calls": 10},
                "probes": [
                    {
                        "id": "new-on-disk-probe",
                        "kind": "must_show",
                        "text": "New probe",
                        "check": {"type": "final_text_contains", "needle": "absent"},
                    },
                    {
                        "id": "no-bash-saved-new",
                        "kind": "must_not_show",
                        "text": "No bash calls",
                        "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                    },
                ],
            }),
            encoding="utf-8",
        )

        rescored_dir = self.root / "mixed-rescored"
        _, res_rule, res_recs = ab.rescore_saved(mixed_dir, rescored_dir, evals_dir=evals_dir, floor=1)
        self.assertEqual(res_rule.verdict, "pass")
        saved_recs = [r for r in res_recs if r["scenario"] == "sc-saved"]
        legacy_recs = [r for r in res_recs if r["scenario"] == "sc-legacy"]
        self.assertIn("old-probe", saved_recs[0]["probes"])
        self.assertNotIn("new-on-disk-probe", saved_recs[0]["probes"])
        self.assertIn("legacy-probe", legacy_recs[0]["probes"])

        # Pooling the un-rescored mixed directory directly must fail rather than mix criteria.
        other_dir = self.root / "other-valid"
        shutil.copytree(rescored_dir, other_dir)
        # Adjust sample_id and source so only missing probe_specs triggers.
        other_meta = json.loads((other_dir / "meta.json").read_text(encoding="utf-8"))
        other_meta.pop("source", None)
        (other_dir / "meta.json").write_text(json.dumps(other_meta), encoding="utf-8")
        other_recs = []
        for rec in ab._read_saved_runs(other_dir)[0]:
            rec = dict(rec)
            rec["sample_id"] = "other__" + rec["sample_id"]
            other_recs.append(rec)
        write_jsonl(other_dir / "runs.jsonl", other_recs)

        with self.assertRaisesRegex(ValueError, "missing saved probe_specs for scenario 'sc-legacy'"):
            ab.pool_saved([mixed_dir, other_dir], self.root / "pooled-rejected", evals_dir=evals_dir, floor=1)

        # Pooling after rescoring (both dirs now carry verified per-scenario probe_specs) succeeds.
        _, pool_rule, _ = ab.pool_saved(
            [rescored_dir, other_dir],
            self.root / "pooled-ok",
            evals_dir=evals_dir,
            floor=1,
        )
        self.assertEqual(pool_rule.verdict, "pass")

    def test_pool_deduplicates_legacy_records_after_archived_copy_is_rescored(self):
        b_dir, b_manifest = self._make_manifest("bin-leg-b", "a" * 40)
        c_dir, c_manifest = self._make_manifest("bin-leg-c", "b" * 40)
        b_ident = ab._arm_identity("baseline", model="m1", bin_dir=b_dir, manifest=b_manifest, extra_lua=None)
        c_ident = ab._arm_identity("candidate", model="m1", bin_dir=c_dir, manifest=c_manifest, extra_lua=None)
        sc = {
            "name": "legacy-judge-sc",
            "task_dir": None,
            "budget": {"seconds": 60, "max_tool_calls": 10},
            "probes": [
                {
                    "id": "clarity",
                    "kind": "must_show",
                    "text": "Response explains answer clearly",
                    "check": {"type": "llm_judge"},
                },
                {
                    "id": "no-bash",
                    "kind": "must_not_show",
                    "text": "No bash calls",
                    "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                },
            ],
        }
        probe_specs = {sc["name"]: {"budget": sc["budget"], "probes": sc["probes"]}}

        legacy_a = self.root / "legacy-orig"
        legacy_a.mkdir(parents=True)
        (legacy_a / "views").mkdir()
        legacy_recs = []
        for arm, ident in (("baseline", b_ident), ("candidate", c_ident)):
            rec = {
                "schema_version": 1,
                "arm": arm,
                "arm_identity": ident,
                "scenario": sc["name"],
                "run_index": 0,
                "status": "PASS",
                "error": None,
                "exit_code": 0,
                "secs": 2.0,
                "calls": [{"id": "c1", "name": "read"}],
                "unpaired_calls": [],
                "events": [],
                "verifier": {"reward": 1.0, "checks": {}, "details": {}},
                "final_text": "clear answer",
                "judge_view_file": f"views/{arm}__run-000.jsonl",
            }
            # Initially unjudged (no judge_fn): unjudged=True, unjudged_reason set.
            scored = ab_probes.score_record(rec, sc, view_lines=[], judge_fn=None, preserve_judge=False)
            scored.pop("sample_id", None)
            scored.pop("job_name", None)
            legacy_recs.append(scored)
            (legacy_a / scored["judge_view_file"]).write_text("", encoding="utf-8")
        write_jsonl(legacy_a / "runs.jsonl", legacy_recs)
        (legacy_a / "meta.json").write_text(
            json.dumps({
                "mode": "ab",
                "scenarios": [sc["name"]],
                "probe_specs": probe_specs,
                "baseline": b_ident,
                "candidate": c_ident,
            }),
            encoding="utf-8",
        )

        # Copy archive to another path (disjoint source lineage) and rescore WITH a judge + tighter
        # wall-clock budget, changing unjudged, unjudged_reason, probes, failed_run, and error.
        legacy_copy = self.root / "legacy-archived-copy"
        shutil.copytree(legacy_a, legacy_copy)
        tighter_probes = self.root / "tighter-probes.json"
        tighter_probes.write_text(
            json.dumps({
                "budget": {"seconds": 1.0, "max_tool_calls": 10},
                "probes": sc["probes"],
            }),
            encoding="utf-8",
        )
        rescored_copy = self.root / "legacy-copy-rescored"

        def ok_judge(_messages):
            return json.dumps([{"id": "clarity", "verdict": "present", "quote": "clear answer"}])

        _, _, rescored_recs = ab.rescore_saved(
            legacy_copy,
            rescored_copy,
            probes_override=tighter_probes,
            judge_fn=ok_judge,
            floor=1,
        )
        # Verify rescore actually mutated failed_run, error, unjudged, unjudged_reason, and probes.
        self.assertTrue(rescored_recs[0]["failed_run"])
        self.assertIn("budget", rescored_recs[0]["error"])
        self.assertNotEqual(rescored_recs[0]["unjudged"], legacy_recs[0]["unjudged"])
        self.assertNotEqual(rescored_recs[0]["unjudged_reason"], legacy_recs[0]["unjudged_reason"])

        # Align probe_specs back on rescored_copy so only sample-dedup decides pooling.
        rc_meta = json.loads((rescored_copy / "meta.json").read_text(encoding="utf-8"))
        rc_meta["probe_specs"] = probe_specs
        (rescored_copy / "meta.json").write_text(json.dumps(rc_meta), encoding="utf-8")

        with self.assertRaisesRegex(ValueError, "duplicate sample"):
            ab.pool_saved([legacy_a, rescored_copy], self.root / "pooled-rescored-legacy-dup", floor=1)

    def test_rescore_rejects_stale_llm_judge_when_same_probe_id_changes_criteria(self):
        b_dir, b_manifest = self._make_manifest("bin-jc-b", "a" * 40)
        c_dir, c_manifest = self._make_manifest("bin-jc-c", "b" * 40)
        b_ident = ab._arm_identity("baseline", model="m1", bin_dir=b_dir, manifest=b_manifest, extra_lua=None)
        c_ident = ab._arm_identity("candidate", model="m1", bin_dir=c_dir, manifest=c_manifest, extra_lua=None)
        sc = {
            "name": "judge-criteria-sc",
            "task_dir": None,
            "budget": {"seconds": 60, "max_tool_calls": 10},
            "probes": [
                {
                    "id": "clarity",
                    "kind": "must_show",
                    "text": "Original criteria: answer includes alpha",
                    "check": {"type": "llm_judge"},
                },
                {
                    "id": "no-bash",
                    "kind": "must_not_show",
                    "text": "No bash calls",
                    "check": {"type": "tool_count", "tool": "bash", "gt": 0},
                },
            ],
        }

        saved_dir = self.root / "judge-saved"
        saved_dir.mkdir(parents=True)
        (saved_dir / "views").mkdir()
        records = []
        for arm, ident in (("baseline", b_ident), ("candidate", c_ident)):
            rec = {
                "schema_version": 1,
                "arm": arm,
                "arm_identity": ident,
                "scenario": sc["name"],
                "run_index": 0,
                "sample_id": f"{arm}__jc__0",
                "status": "PASS",
                "error": None,
                "exit_code": 0,
                "secs": 0.5,
                "calls": [],
                "unpaired_calls": [],
                "events": [],
                "verifier": {"reward": 1.0, "checks": {}, "details": {}},
                "final_text": "alpha",
                "judge_view_file": f"views/{arm}__run-000.jsonl",
            }
            scored = ab_probes.score_record(
                rec,
                sc,
                view_lines=[],
                judge_fn=lambda _m: json.dumps([{"id": "clarity", "verdict": "present", "quote": "alpha"}]),
                preserve_judge=False,
            )
            records.append(scored)
            (saved_dir / scored["judge_view_file"]).write_text("", encoding="utf-8")
        write_jsonl(saved_dir / "runs.jsonl", records)
        (saved_dir / "meta.json").write_text(
            json.dumps({
                "mode": "ab",
                "scenarios": [sc["name"]],
                "probe_specs": {sc["name"]: {"budget": sc["budget"], "probes": sc["probes"]}},
                "baseline": b_ident,
                "candidate": c_ident,
            }),
            encoding="utf-8",
        )

        # 1. Rescoring without --judge and unchanged criteria preserves the historical verdict.
        _, same_rule, same_recs = ab.rescore_saved(saved_dir, self.root / "judge-same", floor=1)
        self.assertEqual(same_rule.verdict, "pass")
        self.assertFalse(same_recs[0]["unjudged"])
        self.assertTrue(same_recs[0]["probes"]["clarity"]["passed"])

        # 2. Rescoring without --judge when probe `clarity` has modified text must NOT reuse the stale verdict.
        modified_probes = self.root / "modified-clarity-probes.json"
        modified_probes.write_text(
            json.dumps({
                "budget": sc["budget"],
                "probes": [
                    {
                        "id": "clarity",
                        "kind": "must_show",
                        "text": "Modified criteria: answer includes beta",
                        "check": {"type": "llm_judge"},
                    },
                    sc["probes"][1],
                ],
            }),
            encoding="utf-8",
        )
        _, mod_rule, mod_recs = ab.rescore_saved(
            saved_dir,
            self.root / "judge-modified",
            probes_override=modified_probes,
            floor=1,
        )
        self.assertEqual(mod_rule.verdict, "inconclusive")
        self.assertTrue(mod_recs[0]["unjudged"])
        self.assertIsNone(mod_recs[0]["probes"]["clarity"]["shown"])
        self.assertIsNone(mod_recs[0]["probes"]["clarity"]["passed"])

        # 3. Pre-criteria_hash legacy records (verified only via saved meta probe_specs) behave identically:
        #    preserved when unchanged, rejected as unjudged when criteria text changes on the same probe id.
        legacy_fmt = self.root / "judge-legacy-fmt"
        shutil.copytree(saved_dir, legacy_fmt)
        stripped = []
        for rec in ab._read_saved_runs(legacy_fmt)[0]:
            rec = json.loads(json.dumps(rec))
            rec["probes"]["clarity"].pop("criteria_hash", None)
            stripped.append(rec)
        write_jsonl(legacy_fmt / "runs.jsonl", stripped)

        _, leg_same_rule, leg_same_recs = ab.rescore_saved(legacy_fmt, self.root / "judge-leg-same", floor=1)
        self.assertEqual(leg_same_rule.verdict, "pass")
        self.assertTrue(leg_same_recs[0]["probes"]["clarity"]["passed"])

        _, leg_mod_rule, leg_mod_recs = ab.rescore_saved(
            legacy_fmt,
            self.root / "judge-leg-mod",
            probes_override=modified_probes,
            floor=1,
        )
        self.assertEqual(leg_mod_rule.verdict, "inconclusive")
        self.assertTrue(leg_mod_recs[0]["unjudged"])
        self.assertIsNone(leg_mod_recs[0]["probes"]["clarity"]["passed"])


class MareAgentExtraLuaTests(unittest.IsolatedAsyncioTestCase):
    async def test_mare_agent_uploads_and_appends_arm_extra_lua(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            overlay = root / "overlay.lua"
            overlay.write_text("-- custom arm overlay\n", encoding="utf-8")
            cls = import_agent().MareAgent
            agent = cls.__new__(cls)
            agent._permission, agent._timeout, agent._dangerous_guard, agent.model_name = "auto", "1m", True, "dummy"
            uploaded: list[tuple[bytes, str]] = []

            async def upload(path, dest):
                uploaded.append((Path(path).read_bytes(), dest))

            executed: list[str] = []

            async def exec_as_agent(_env, command, env):
                executed.append(command)

            agent.exec_as_agent = exec_as_agent
            env = types.SimpleNamespace(upload_file=upload)
            with mock.patch.dict(os.environ, {"OPENCODE_API_KEY": "k", "MARE_EVAL_EXTRA_LUA": str(overlay)}):
                await agent.run("hello", env, types.SimpleNamespace())
            self.assertEqual(len(uploaded), 2)
            self.assertEqual(uploaded[1], (b"-- custom arm overlay\n", "/logs/agent/arm_extra.lua"))
            self.assertIn("cat /logs/agent/arm_extra.lua >> /logs/agent/mare/config/init.lua", executed[0])


if __name__ == "__main__":
    unittest.main()
