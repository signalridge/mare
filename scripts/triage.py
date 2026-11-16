#!/usr/bin/env python3
"""Baseline triage: classify this run's test failures against .config/known-failures.toml.

    python3 scripts/triage.py <junit.xml> --run-id <nextest run id> [--known .config/known-failures.toml]
                              [--today YYYY-MM-DD]
    python3 scripts/triage.py --self-test

Prints a Markdown "baseline triage" section. Failures fall into: new; known with the recorded
symptom; known but the symptom changed. Entry problems are listed apart: expired (or longer
than 14 days), zero matches (the test is gone or passed: delete the entry), several matches.

The triage never turns a failed run into a pass: accept fails on any test failure. Exit status
is 1 only for entry problems (or bad input), so a stale ledger cannot linger; "known with the
recorded symptom" is a hint that still needs a person to judge it.

Every failed attempt of a test is compared on its own (the gate retries once, and nextest keeps
each attempt as its own element of one testcase): the test is "known" only if every attempt shows
the recorded symptom; one attempt without it makes it "changed". Several testcase records with
the same name are one test (their attempts are pooled). The report must carry the run id
`accept.sh` read from this run's nextest output, so a report another run left in the shared
target directory is refused rather than triaged.
"""

from __future__ import annotations

import argparse
import datetime as dt
import re
import sys
import tempfile
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

MAX_DAYS = 14
FIELDS = ("test", "platforms", "symptom", "reason", "since", "ledger", "expires")
PLATFORMS = {"linux", "macos", "windows"}


def platform() -> str:
    return {"darwin": "macos", "win32": "windows"}.get(sys.platform, "linux")


def load_known(path: Path) -> list[dict]:
    if not path.exists():
        return []
    entries = tomllib.loads(path.read_text(encoding="utf-8")).get("known", [])
    for i, e in enumerate(entries):
        missing = [f for f in FIELDS if f not in e]
        if missing:
            raise ValueError(f"{path}: entry {i + 1} lacks {', '.join(missing)}")
        blank = [f for f in ("test", "symptom", "reason", "since", "ledger") if not str(e[f]).strip()]
        if blank:
            # an empty symptom would be a substring of every failure: it would mark any failure known
            raise ValueError(f"{path}: entry {i + 1}: {', '.join(blank)} must not be blank")
        if "$" not in e["test"]:
            raise ValueError(
                f"{path}: entry {i + 1}: test must be <package>::<binary>$<test path>"
            )
        bad = set(e["platforms"]) - PLATFORMS
        if bad or not e["platforms"]:
            raise ValueError(
                f"{path}: entry {i + 1}: platforms must be from {sorted(PLATFORMS)}"
            )
        if not isinstance(e["expires"], dt.date):
            raise ValueError(
                f"{path}: entry {i + 1}: expires must be a TOML date (YYYY-MM-DD)"
            )
    return entries


FAILED_ATTEMPT = ("failure", "error", "flakyFailure", "flakyError", "rerunFailure", "rerunError")
FINAL_FAILURE = ("failure", "error")


def element_text(el: ET.Element) -> str:
    """The message, text and nested output of one element."""
    return "\n".join(part for e in el.iter() for part in (e.get("message") or "", e.text or "") if part)


def read_junit(path: Path) -> dict[str, dict]:
    """Every test: {id: {"failed": bool, "attempts": [text of each failed attempt]}};
    id = <binary id>$<test name>. Records with the same id are one test."""
    cases: dict[str, dict] = {}
    for case in ET.parse(path).getroot().iter("testcase"):
        test_id = f"{case.get('classname', '')}${case.get('name', '')}"
        # the gate profile retries once and fails flaky tests (flaky-result = "fail"): a test that
        # passed only on retry carries <flakyFailure>/<flakyError> and is a failure of this run
        attempts = []
        # flaky-result = "fail": nextest writes one summary <failure type="flaky failure"> (its
        # message says the test passed on retry; the testcase-level output is the passing
        # attempt's) beside the real failed attempts, each a <flakyFailure>/<flakyError>
        # (nextest-runner reporter/aggregator/junit.rs). Only those attempts are judged.
        flaky = any(el.tag in ("flakyFailure", "flakyError") for el in case)
        for el in case:
            if flaky and el.tag in FINAL_FAILURE and "flaky" in (el.get("type") or ""):
                attempts.append(None)  # failed this run, but no attempt of its own
                continue
            if el.tag in FAILED_ATTEMPT:
                text = element_text(el)
                if el.tag in FINAL_FAILURE:
                    # the final attempt's output sits beside its element, at the testcase level
                    text += "".join(
                        "\n" + element_text(o) for o in case if o.tag in ("system-out", "system-err")
                    )
                attempts.append(text)
        entry = cases.setdefault(test_id, {"failed": False, "attempts": []})
        entry["failed"] |= bool(attempts)
        entry["attempts"] += [a for a in attempts if a is not None]
    return cases


def run_mismatch(path: Path, expected: str) -> str | None:
    """Why the report at `path` is not this run's (nextest writes its run id as the root `uuid`)."""
    if not expected:
        return "no nextest run id: triage needs this run's gate nextest"
    found = ET.parse(path).getroot().get("uuid") or ""
    if found != expected:
        return (
            f"{path} is from nextest run {found or '?'}, not this run's {expected}"
            " (another run overwrote it, or it is left over)"
        )
    return None


def triage(
    cases: dict[str, dict], known: list[dict], today: dt.date, plat: str
) -> dict[str, list]:
    out: dict[str, list] = {
        k: [] for k in ("new", "known", "changed", "expired", "zero", "multiple")
    }
    here = [e for e in known if plat in e["platforms"]]
    by_test: dict[str, list[dict]] = {}
    for e in here:
        by_test.setdefault(e["test"], []).append(e)
        if e["expires"] < today or (e["expires"] - today).days > MAX_DAYS:
            out["expired"].append(e)
    for test, entries in by_test.items():
        case = cases.get(test)
        if len(entries) > 1:
            out["multiple"].append(entries[0])
            continue
        if not case or not case["failed"]:
            out["zero"].append(entries[0])
    for test, case in sorted(cases.items()):
        if not case["failed"]:
            continue
        entries = by_test.get(test)
        if not entries:
            out["new"].append({"test": test})
        elif len(entries) == 1:
            e = entries[0]
            every = all(e["symptom"] in text for text in case["attempts"])
            (out["known"] if every else out["changed"]).append(e)
    return out


def report(out: dict[str, list]) -> str:
    titles = {
        "new": "new failures",
        "known": "known, recorded symptom present (a person still judges it)",
        "changed": "known, but the symptom changed",
        "expired": "entry expired or longer than 14 days",
        "zero": "entry matches no failure (test gone or passing): delete it",
        "multiple": "entry matches more than once",
    }
    lines = ["## baseline triage", ""]
    for key, title in titles.items():
        items = out[key]
        lines.append(f"- {title}: {len(items)}")
        for e in items:
            extra = (
                f" ({e['ledger']}, since {e['since']}, expires {e['expires']})"
                if "ledger" in e
                else ""
            )
            lines.append(f"  - `{e['test']}`{extra}")
            if "symptom" in e:
                lines.append(f"    symptom: {e['symptom']}; reason: {e['reason']}")
    return "\n".join(lines) + "\n"


def entry_problems(out: dict[str, list]) -> bool:
    return bool(out["expired"] or out["zero"] or out["multiple"])


def self_test() -> int:
    junit = """<?xml version="1.0"?>
<testsuites><testsuite name="mare-cli::all">
  <testcase classname="mare-cli::all" name="suite::a::new_one"><failure message="boom"/></testcase>
  <testcase classname="mare-cli::all" name="suite::a::known_same"><failure>x</failure>
    <system-err>error: no model configured</system-err></testcase>
  <testcase classname="mare-cli::all" name="suite::a::known_changed"><failure>other panic</failure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::now_passes"/>
  <testcase classname="mare-cli::all" name="suite::a::expired"><failure>old</failure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::twice"><failure>t</failure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::flaky"><flakyFailure message="first try"/></testcase>
  <testcase classname="mare-cli::all" name="suite::a::failed_twice"><failure>again</failure>
    <rerunFailure>first</rerunFailure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::retry_new_symptom"><failure>a new assertion</failure>
    <rerunFailure>error: no model configured</rerunFailure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::retry_same_symptom"><failure>no model configured</failure>
    <rerunFailure><system-err>error: no model configured</system-err></rerunFailure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::split"><rerunFailure>no model configured</rerunFailure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::split"><failure>no model configured</failure></testcase>
  <testcase classname="mare-cli::all" name="suite::a::flaky_known"><failure type="flaky failure"
    message="test passed on attempt 2/2 but flaky-result is fail"/>
    <flakyFailure type="test failure">error: no model configured</flakyFailure>
    <system-out>passing attempt output</system-out></testcase>
  <testcase classname="mare-cli::all" name="suite::a::flaky_changed"><failure type="flaky failure"
    message="test passed on attempt 2/2 but flaky-result is fail"/>
    <flakyFailure type="test failure">a different panic</flakyFailure></testcase>
</testsuite></testsuites>"""
    today = dt.date(2026, 11, 16)
    soon = "2026-11-20"

    def entry(
        name: str,
        symptom: str,
        expires: str = soon,
        platforms: str = '["linux", "macos", "windows"]',
    ) -> str:
        return (
            f'[[known]]\ntest = "mare-cli::all$suite::a::{name}"\nplatforms = {platforms}\n'
            f'symptom = "{symptom}"\nreason = "not located"\nsince = "abc"\nledger = "MG1"\nexpires = {expires}\n'
        )

    toml = "".join(
        [
            entry("known_same", "no model configured"),
            entry("known_changed", "no model configured"),
            entry("now_passes", "x"),
            entry("missing_test", "x"),
            entry("expired", "old", "2026-11-01"),
            entry("twice", "t"),
            entry("twice", "t"),
            entry("other_platform", "x", platforms='["windows"]'),
            # every attempt is judged: one attempt without the symptom is a change
            entry("retry_new_symptom", "no model configured"),
            entry("retry_same_symptom", "no model configured"),
            # several records of one test are one test (lazy audit #16), not several matches
            entry("split", "no model configured"),
            # nextest's flaky-as-fail shape: only the real failed attempt is judged (lazy#48 #3)
            entry("flaky_known", "no model configured"),
            entry("flaky_changed", "no model configured"),
        ]
    )
    with tempfile.TemporaryDirectory() as tmp:
        j, k = Path(tmp, "junit.xml"), Path(tmp, "known.toml")
        j.write_text(junit)
        k.write_text(toml)
        out = triage(read_junit(j), load_known(k), today, "linux")
    names = {
        key: sorted(e["test"].rsplit("::", 1)[1] for e in v) for key, v in out.items()
    }
    want = {
        # a test that passed only on retry is a failure; one failing both tries is one test
        "new": ["failed_twice", "flaky", "new_one"],
        "known": ["flaky_known", "known_same", "retry_same_symptom", "split"],
        "changed": ["flaky_changed", "known_changed", "retry_new_symptom"],
        "expired": ["expired"],
        "zero": ["missing_test", "now_passes"],
        "multiple": ["twice"],
    }
    # the expired entry still matches its failure: it is listed as expired *and* known
    want["known"] = ["expired", "flaky_known", "known_same", "retry_same_symptom", "split"]
    if names != want:
        print(f"triage self-test FAILED:\n got  {names}\n want {want}", file=sys.stderr)
        return 1
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "a.rs").write_text('#[test]\n#[ignore = "known: X1"]\nfn t() {}\n#[ignore = "slow"]\nfn u() {}\n')
        (root / "target").mkdir()
        (root / "target" / "b.rs").write_text('#[ignore = "known: X2"]\n')
        hits = ignored_known(root)
    if hits != [f"{root / 'a.rs'}:2"]:
        print(f"triage self-test FAILED: ignored known {hits}", file=sys.stderr)
        return 1
    # blank identity fields are refused: an empty symptom would match every failure
    for field in ("symptom", "reason", "ledger", "since", "test"):
        bad = entry("known_same", "no model configured").replace(
            f'{field} = "', f'{field} = "  " #', 1
        )
        with tempfile.TemporaryDirectory() as tmp:
            k = Path(tmp, "known.toml")
            k.write_text(bad)
            try:
                load_known(k)
            except ValueError as e:
                if "must not be blank" not in str(e):
                    print(f"triage self-test FAILED: blank {field}: {e}", file=sys.stderr)
                    return 1
            else:
                print(f"triage self-test FAILED: a blank {field} was accepted", file=sys.stderr)
                return 1
    # only this run's report: the root uuid must be the run id accept.sh read
    with tempfile.TemporaryDirectory() as tmp:
        j = Path(tmp, "junit.xml")
        j.write_text('<?xml version="1.0"?><testsuites name="nextest-run" uuid="run-1"/>')
        if run_mismatch(j, "run-1") or not run_mismatch(j, "run-2") or not run_mismatch(j, ""):
            print("triage self-test FAILED: run id check", file=sys.stderr)
            return 1
    if not entry_problems(out) or entry_problems({k: [] for k in out}):
        print("triage self-test FAILED: exit status rule", file=sys.stderr)
        return 1
    print("triage self-test: ok")
    return 0


IGNORE_KNOWN = re.compile(r'#\[ignore\s*=\s*"known:')


def ignored_known(root: Path) -> list[str]:
    """`#[ignore = "known: …"]` was the stop-gap before this table (design v2.1 §7.2); a known
    failure now runs and is listed here, so any such attribute left in the sources is an error."""
    hits = []
    for path in sorted(root.rglob("*.rs")):
        if "target" in path.parts:
            continue
        for n, line in enumerate(path.read_text(errors="replace").splitlines(), 1):
            if IGNORE_KNOWN.search(line):
                hits.append(f"{path}:{n}")
    return hits


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("junit", nargs="?", type=Path)
    ap.add_argument("--known", type=Path, default=Path(".config/known-failures.toml"))
    ap.add_argument("--today", type=dt.date.fromisoformat, default=dt.date.today())
    ap.add_argument("--run-id", default="", help="this run's nextest run id (from its output)")
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()
    if args.self_test:
        return self_test()
    if not args.junit:
        ap.error("junit path required")
    if not args.run_id:
        print("## baseline triage\n\nno nextest run id: triage needs this run's gate nextest", file=sys.stderr)
        return 1
    if not args.junit.exists():
        print(f"## baseline triage\n\nno junit report at {args.junit}", file=sys.stderr)
        return 1
    mismatch = run_mismatch(args.junit, args.run_id)
    if mismatch:
        print(f"## baseline triage\n\n{mismatch}", file=sys.stderr)
        return 1
    out = triage(read_junit(args.junit), load_known(args.known), args.today, platform())
    print(report(out), end="")
    residue = ignored_known(Path("crates"))
    if residue:
        print("\n### ignored known failures (run them and list them in .config/known-failures.toml)\n")
        print("\n".join(f"- {h}" for h in residue))
    return 1 if entry_problems(out) or residue else 0


if __name__ == "__main__":
    sys.exit(main())
