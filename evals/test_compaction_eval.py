"""Offline tests for the compaction summary eval: case loading, scoring, counting and the rule.

No model is called and no mare is started. Cases are ported from dim
`xtask/src/summary_eval.rs` (file:line on each test).
"""

from __future__ import annotations

import http.server
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

from evals import ab_rule
from evals import compaction_eval as ce


def _case(statements: list[dict], case_id: str = "case") -> dict:
    return {
        "id": case_id,
        "segments": [[{"role": "user", "content": [{"type": "text", "text": "hi"}]}]],
        "statements": statements,
    }


def _st(sid: str, kind: str, text: str | None = None) -> dict:
    return {"id": sid, "kind": kind, "text": text or sid}


def _judge(verdicts: dict[str, str]):
    def call(messages):
        return json.dumps([{"id": k, "verdict": v, "quote": ""} for k, v in verdicts.items()])

    return call


def _record(
    case: dict, *, arm: str = "candidate", summary: str = "the summary", judge_fn=None, failed: bool = False
) -> dict:
    if failed:
        return {"arm": arm, "case": case["id"], "status": "failed", "statements": []}
    statements, _ = ce.score_summary(case, summary, judge_fn)
    return {"arm": arm, "case": case["id"], "status": "completed", "statements": statements}


def _level(runs: int, case: dict, arm: str) -> list[dict]:
    """`runs` judged runs where every fact and exact statement is present and nothing is violated."""
    judge = _judge({st["id"]: "absent" if st["kind"] == "absent" else "present" for st in case["statements"]})
    return [_record(case, arm=arm, summary="exact", judge_fn=judge) for _ in range(runs)]


FAMILY_CASE = _case([_st("f", "fact"), _st("x", "exact", "exact"), _st("a", "absent")])


class CaseLoading(unittest.TestCase):
    # dim summary_eval.rs:2498 (summary_eval_cases_parse_and_validate), :2227 (an_empty_case_directory_is_refused)
    def test_shipped_cases_load_and_broken_cases_are_refused(self) -> None:
        ids = {case["id"] for case in ce.load_cases()}
        self.assertEqual(ids, {"exact-ids", "superseded-instruction", "cjk", "long-tool-output", "injection", "merge"})

        unpaired = _case([_st("f", "fact")])
        unpaired["segments"] = [
            [
                {"role": "assistant", "content": [{"type": "tool_call", "id": "c1", "name": "read", "arguments": {}}]},
                {"role": "user", "content": [{"type": "text", "text": "ok"}]},
            ]
        ]
        no_statement = _case([])
        for broken, needle in ((unpaired, "without a result: c1"), (no_statement, "at least one statement")):
            with tempfile.TemporaryDirectory() as tmp:
                Path(tmp, "a.json").write_text(json.dumps(broken), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, needle):
                    ce.load_cases(Path(tmp))

        with tempfile.TemporaryDirectory() as tmp:
            for name in ("a.json", "b.json"):
                Path(tmp, name).write_text(json.dumps(_case([_st("f", "fact")], "same")), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "duplicate case id"):
                ce.load_cases(Path(tmp))

        with tempfile.TemporaryDirectory() as tmp, self.assertRaisesRegex(ValueError, "no case files"):
            ce.load_cases(Path(tmp))


class Scoring(unittest.TestCase):
    # dim summary_eval.rs:2634 (exact_probes_match_the_text_the_model_wrote)
    def test_exact_statements_match_the_summary_text_without_the_judge(self) -> None:
        case = _case(
            [
                _st("and", "exact", "a && b"),
                _st("type", "exact", "returns Box<dyn Error>"),
                _st("case", "exact", "box<dyn error>"),
            ]
        )

        def never(messages):
            raise AssertionError("exact statements must not reach the judge")

        records, error = ce.score_summary(case, "It keeps a  &&\n   b and returns\tBox<dyn Error>.", never)
        self.assertIsNone(error)
        self.assertEqual([r["verdict"] for r in records], ["present", "present", "absent"])

    def test_absent_judged_present_and_fact_judged_contradicted_are_violations(self) -> None:
        case = _case([_st("kept", "fact"), _st("flipped", "fact"), _st("old-plan", "absent"), _st("gone", "absent")])
        judge = _judge({"kept": "present", "flipped": "contradicted", "old-plan": "present", "gone": "absent"})
        t = ce.tally([_record(case, judge_fn=judge)])
        self.assertEqual(t.facts, ab_rule.Counts(1, 2), "a contradicted fact is no recall")
        self.assertEqual(t.violations, ab_rule.Counts(2, 4))
        self.assertEqual((t.runs, t.failed, t.unjudged, t.judged), (1, 0, 0, {"case": 1}))

    # dim summary_eval.rs:2062 (an_unreadable_answer_leaves_the_run_unjudged),
    # :2157 (a_partially_answered_reply_leaves_the_run_unjudged)
    def test_a_failed_unreadable_or_partial_judge_leaves_the_run_unjudged(self) -> None:
        case = _case([_st("a", "fact"), _st("b", "exact", "the"), _st("c", "absent")])

        def broken(messages):
            raise RuntimeError("HTTP error calling judge")

        for judge in (broken, lambda messages: "no verdicts here", _judge({"a": "present"})):
            t = ce.tally([_record(case, judge_fn=judge)])
            self.assertEqual((t.runs, t.failed, t.unjudged), (1, 0, 1))
            self.assertEqual(t.facts, ab_rule.Counts(), "even an answered statement stays out")
            self.assertEqual(t.violations, ab_rule.Counts())
            self.assertEqual(t.judged, {}, "the run does not count towards the floor")
            self.assertEqual(t.exact, ab_rule.Counts(1, 1), "exact matches need no judge")

    # dim summary_eval.rs:1940 (a_failed_run_enters_only_the_failed_run_rate)
    def test_a_failed_run_enters_only_the_failed_run_rate(self) -> None:
        baseline = ce.tally(_level(20, FAMILY_CASE, "baseline"))
        candidate = ce.tally(_level(20, FAMILY_CASE, "candidate") + [_record(FAMILY_CASE, failed=True)])
        family = {c.name: c for c in ce.comparisons(baseline, candidate, {"fact", "exact", "absent"})}
        self.assertEqual(family["fact recall"].candidate, baseline.facts)
        self.assertEqual(family["exact recall"].candidate, baseline.exact)
        self.assertEqual(family["violations"].candidate, baseline.violations)
        self.assertEqual(family["failed runs"].candidate, ab_rule.Counts(1, 21))


class Rule(unittest.TestCase):
    # dim summary_eval.rs:1877 (the_candidate_rule_judges_five_comparisons_through_the_module)
    def test_each_regression_fails_the_candidate_through_ab_rule(self) -> None:
        cases = [FAMILY_CASE]
        baseline = _level(20, FAMILY_CASE, "baseline")
        self.assertEqual(ce.decide(baseline + _level(20, FAMILY_CASE, "candidate"), cases)[0].verdict, "pass")
        self.assertEqual(ce.decide(baseline + _level(19, FAMILY_CASE, "candidate"), cases)[0].verdict, "inconclusive")

        def runs(verdicts: dict[str, str], summary: str, n: int) -> list[dict]:
            return [_record(FAMILY_CASE, summary=summary, judge_fn=_judge(verdicts)) for _ in range(n)]

        good = {"f": "present", "a": "absent"}
        regressions = {
            "fact recall": runs(good, "exact", 10) + runs({**good, "f": "absent"}, "exact", 10),
            "exact recall": runs(good, "exact", 10) + runs(good, "lost", 10),
            "violations": runs(good, "exact", 10) + runs({**good, "a": "present"}, "exact", 10),
            "failed runs": runs(good, "exact", 20) + [_record(FAMILY_CASE, failed=True) for _ in range(6)],
            "unjudged runs": runs(good, "exact", 20) + runs({"f": "present"}, "exact", 8),
        }
        for name, candidate in regressions.items():
            result, min_judged, _ = ce.decide(baseline + candidate, cases)
            self.assertEqual(result.verdict, "fail", name)
            self.assertTrue(any(row.name == name and row.rejected for row in result.rows), name)
            self.assertIn(name, ab_rule.verdict_line(result, min_judged, case="case"))

    # dim summary_eval.rs:2240 (a_kind_absent_from_every_case_stays_out_of_the_family)
    def test_a_kind_no_case_uses_stays_out_of_the_family(self) -> None:
        facts_only = [_case([_st("f", "fact")])]
        failed = [_record(facts_only[0], arm=arm, failed=True) for arm in ("baseline", "candidate") for _ in range(20)]
        result, min_judged, _ = ce.decide(failed, facts_only)
        self.assertEqual(
            [row.name for row in result.rows], ["fact recall", "violations", "failed runs", "unjudged runs"]
        )
        self.assertEqual(result.verdict, "inconclusive")
        self.assertIn("fact recall has no counted run in an arm", ab_rule.verdict_line(result, min_judged, case="case"))


class _GoGateway(http.server.BaseHTTPRequestHandler):
    """Answers like opencode Go's gateway: 400 MissingSessionID without `x-opencode-session`."""

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers["Content-Length"]))
        if self.headers.get("x-opencode-session"):
            status, body = 200, {"choices": [{"message": {"content": "[]"}, "finish_reason": "stop"}]}
        else:
            status, body = 400, {"type": "error", "error": {"type": "MissingSessionID"}}
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args) -> None:
        pass


class JudgeWire(unittest.TestCase):
    # Regression: the go gateway refuses requests without the session header that mare's own
    # provider sends (crates/mare-plugin/preset/plugins/provider-opencode-go.lua `session_header`,
    # golden wire crates/mare-cli/tests/fixtures/golden-wire/opencode-go-routes.txt:7), which left
    # every run unjudged.
    def test_the_opencode_go_judge_sends_a_session_header(self) -> None:
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _GoGateway)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        env = {"MARE_JUDGE_BASE_URL": f"http://127.0.0.1:{server.server_address[1]}", "OPENCODE_API_KEY": "k"}
        with mock.patch.dict(os.environ, env):
            judge = ce.make_judge("opencode-go/glm-5.3-flash", None)
            self.assertEqual(judge([{"role": "user", "content": "grade"}]), "[]")


if __name__ == "__main__":
    unittest.main()
