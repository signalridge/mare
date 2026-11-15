#!/usr/bin/env python3
"""Verify that ci.yml ran and succeeded for all required jobs on the release commit."""

import argparse
import json
import subprocess
import sys
import unittest

REQUIRED_JOBS = (
    "fmt · clippy · test (macos-latest)",
    "fmt · clippy · test (ubuntu-latest)",
    "fmt · clippy · test (windows-latest)",
    "cargo-deny",
    "stylua · public-api-lint",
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
