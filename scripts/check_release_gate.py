#!/usr/bin/env python3
"""Verify that ci.yml ran and succeeded for all required jobs on the release commit."""

import argparse
import json
import pathlib
import subprocess
import sys
import unittest

REQUIRED_JOBS = (
    "fmt · clippy · test (macos-latest)",
    "fmt · clippy · test (ubuntu-latest)",
    "fmt · clippy · test (windows-latest)",
    "cargo-deny",
    "stylua · public-api-lint",
    "accept (macos-latest)",
    "accept (ubuntu-latest)",
    "accept (windows-latest)",
)


def evaluate_jobs(jobs: list[dict]) -> list[str]:
    by_name = {job.get("name"): job for job in jobs if job.get("name")}
    errors: list[str] = []
    for name in REQUIRED_JOBS:
        job = by_name.get(name)
        if job is None:
            errors.append(f"missing required CI job: {name}")
            continue
        conclusion = job.get("conclusion")
        if conclusion != "success":
            errors.append(
                f"CI job {name!r} conclusion is {conclusion!r} (expected 'success'; skipped does not count)"
            )
    return errors


def check_runs(runs: list[dict], fetch_jobs) -> tuple[bool, list[str]]:
    if not runs:
        return False, ["no ci.yml workflow runs found for commit"]

    last_errors: list[str] = []
    # Prefer the most recent runs first
    sorted_runs = sorted(runs, key=lambda r: r.get("createdAt", ""), reverse=True)
    for run in sorted_runs:
        run_id = run.get("databaseId")
        if run.get("status") != "completed":
            last_errors = [
                f"ci.yml run {run_id} has status {run.get('status')!r} (not completed)"
            ]
            continue
        jobs = fetch_jobs(run_id)
        errs = evaluate_jobs(jobs)
        if not errs:
            return True, [f"ci.yml run {run_id}: all {len(REQUIRED_JOBS)} required jobs succeeded"]
        last_errors = [f"ci.yml run {run_id}: {e}" for e in errs]

    return False, last_errors


def _extract_job_block(ci_text: str, job_key: str) -> str:
    lines = ci_text.splitlines()
    marker = f"  {job_key}:"
    start = None
    for idx, line in enumerate(lines):
        if line == marker:
            start = idx
            break
    if start is None:
        return ""
    end = len(lines)
    for idx in range(start + 1, len(lines)):
        line = lines[idx]
        if line and not line.startswith("    ") and not line.lstrip().startswith("#"):
            end = idx
            break
    return "\n".join(lines[start:end])


def check_ci_workflow_accept_tools(ci_text: str) -> list[str]:
    accept_block = _extract_job_block(ci_text, "accept")
    if not accept_block:
        return ["ci.yml is missing 'accept' job"]
    errors: list[str] = []
    for tool in ("stylua", "ast-grep", "lua-language-server"):
        if tool not in accept_block:
            errors.append(f"ci.yml accept job must install {tool} so accept.sh --release never skips it")
    if "--allow-missing-tools" in accept_block:
        errors.append("ci.yml accept job must not pass --allow-missing-tools")
    if "scripts/accept.sh --release" not in accept_block:
        errors.append("ci.yml accept job must run scripts/accept.sh --release")
    return errors


def gh_json(args: list[str]) -> object:
    proc = subprocess.run(
        ["gh", *args],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)} failed (rc={proc.returncode}): {proc.stderr.strip()}")
    return json.loads(proc.stdout)


class ReleaseGateSelfTests(unittest.TestCase):
    def _all_ok_jobs(self) -> list[dict]:
        return [{"name": n, "conclusion": "success"} for n in REQUIRED_JOBS]

    def test_all_required_jobs_success_passes(self):
        runs = [{"databaseId": 101, "status": "completed", "createdAt": "2026-11-15T10:00:00Z"}]
        ok, msgs = check_runs(runs, lambda _id: self._all_ok_jobs())
        self.assertTrue(ok, msgs)

    def test_no_runs_fails(self):
        ok, errs = check_runs([], lambda _id: [])
        self.assertFalse(ok)
        self.assertTrue(any("no ci.yml workflow runs" in e for e in errs), errs)

    def test_skipped_job_fails(self):
        jobs = self._all_ok_jobs()
        jobs[1]["conclusion"] = "skipped"
        runs = [{"databaseId": 102, "status": "completed", "createdAt": "2026-11-15T10:00:00Z"}]
        ok, errs = check_runs(runs, lambda _id: jobs)
        self.assertFalse(ok)
        self.assertTrue(any("skipped" in e for e in errs), errs)

    def test_missing_job_fails(self):
        jobs = self._all_ok_jobs()[:-1]
        runs = [{"databaseId": 103, "status": "completed", "createdAt": "2026-11-15T10:00:00Z"}]
        ok, errs = check_runs(runs, lambda _id: jobs)
        self.assertFalse(ok)
        self.assertTrue(any("missing required CI job" in e for e in errs), errs)

    def test_ci_success_without_accept_jobs_fails(self):
        non_accept = [
            {"name": n, "conclusion": "success"}
            for n in REQUIRED_JOBS
            if not n.startswith("accept (")
        ]
        runs = [{"databaseId": 104, "status": "completed", "createdAt": "2026-11-15T10:00:00Z"}]
        ok, errs = check_runs(runs, lambda _id: non_accept)
        self.assertFalse(ok)
        self.assertTrue(any("missing required CI job: accept (" in e for e in errs), errs)

        with_skipped_accept = non_accept + [
            {"name": "accept (macos-latest)", "conclusion": "success"},
            {"name": "accept (ubuntu-latest)", "conclusion": "skipped"},
            {"name": "accept (windows-latest)", "conclusion": "success"},
        ]
        ok2, errs2 = check_runs(runs, lambda _id: with_skipped_accept)
        self.assertFalse(ok2)
        self.assertTrue(any("accept (ubuntu-latest)" in e and "skipped" in e for e in errs2), errs2)

    def test_required_jobs_match_ci_workflow(self):
        ci_path = pathlib.Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
        if not ci_path.is_file():
            self.skipTest("ci.yml not present")
        ci_text = ci_path.read_text(encoding="utf-8")
        for job in REQUIRED_JOBS:
            if job.endswith(")"):
                prefix, os_part = job.rsplit(" (", 1)
                os_name = os_part[:-1]
                self.assertIn(f"{prefix} (${{{{ matrix.os }}}})", ci_text)
                self.assertIn(os_name, ci_text)
            else:
                self.assertIn(f"name: {job}", ci_text)

    def test_accept_job_requires_lua_tools_and_no_allow_missing_tools(self):
        ci_path = pathlib.Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
        if not ci_path.is_file():
            self.skipTest("ci.yml not present")
        ci_text = ci_path.read_text(encoding="utf-8")
        self.assertEqual(check_ci_workflow_accept_tools(ci_text), [])
        for tool in ("stylua", "ast-grep", "lua-language-server"):
            broken = ci_text.replace(tool, "removed-tool")
            errs = check_ci_workflow_accept_tools(broken)
            self.assertTrue(
                any(tool in e for e in errs),
                f"expected error mentioning missing {tool}, got: {errs}",
            )
        with_allow = ci_text.replace(
            "sh scripts/accept.sh --release",
            "sh scripts/accept.sh --release --allow-missing-tools",
        )
        errs = check_ci_workflow_accept_tools(with_allow)
        self.assertTrue(
            any("--allow-missing-tools" in e for e in errs),
            f"expected error mentioning --allow-missing-tools, got: {errs}",
        )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--commit", help="Commit SHA to verify")
    parser.add_argument("--repo", help="GitHub repository (owner/name)")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(ReleaseGateSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if not args.commit:
        print("--commit is required", file=sys.stderr)
        return 2

    ci_path = pathlib.Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
    if ci_path.is_file():
        wf_errors = check_ci_workflow_accept_tools(ci_path.read_text(encoding="utf-8"))
        if wf_errors:
            for err in wf_errors:
                print(f"release gate error: {err}", file=sys.stderr)
            return 1

    repo_args = ["--repo", args.repo] if args.repo else []
    try:
        runs = gh_json([
            "run", "list",
            "--workflow", "ci.yml",
            "--commit", args.commit,
            "--json", "databaseId,status,conclusion,createdAt",
            *repo_args,
        ])
        ok, msgs = check_runs(
            runs,
            lambda run_id: gh_json([
                "run", "view", str(run_id),
                "--json", "jobs",
                *repo_args,
            ]).get("jobs", []),
        )
    except RuntimeError as exc:
        print(f"release gate error: {exc}", file=sys.stderr)
        return 1

    for m in msgs:
        print(m, file=sys.stdout if ok else sys.stderr)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
