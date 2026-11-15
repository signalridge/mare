#!/usr/bin/env python3
"""Verify commit message evidence against changed files per SPEC 3.7.1 row 16."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import unittest
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

DOCS_EXTENSIONS = {".md", ".txt", ".rst"}
DOCS_PREFIXES = ("docs/", "review/")

UI_PREFIXES = (
    "crates/mare-tui/",
)
UI_EXACT_FILES = {
    "crates/mare-plugin/preset/plugins/ui.lua",
    "crates/mare-plugin/preset/plugins/theme-default.lua",
    "crates/mare-plugin/preset/plugins/statusline.lua",
    "crates/mare-plugin/preset/plugins/status.lua",
    "crates/mare-plugin/preset/plugins/onboarding.lua",
    "crates/mare-plugin/preset/plugins/terminal.lua",
    "crates/mare-plugin/preset/plugins/changes.lua",
}

PROVIDER_PROTOCOL_PREFIXES = (
    "crates/mare-protocol/",
    "crates/mare-plugin/preset/plugins/provider-",
    "crates/mare-plugin/preset/plugins/lua/llm/",
    "crates/mare-cli/src/rpc/",
    "crates/mare-cli/src/acp/",
    "crates/mare-binding/src/sse/",
)
PROVIDER_PROTOCOL_EXACT = {
    "crates/mare-plugin/preset/plugins/llm.lua",
}

PERSISTENCE_PREFIXES = (
    "crates/mare-store/",
    "crates/mare-binding/src/store/",
    "crates/mare-binding/src/session_query/",
    "crates/mare-binding/src/state_namespace/",
)
PERSISTENCE_EXACT = {
    "crates/mare-plugin/preset/plugins/session.lua",
}

GLOBAL_FLAG_EXACT = {
    "Cargo.toml",
    "Cargo.lock",
}
GLOBAL_FLAG_PREFIXES = (
    "crates/mare-config/",
    ".config/",
)

FILE_LINE_RE = re.compile(
    r"(?:^|[\s(`\[,])([A-Za-z0-9_./-]+\.[A-Za-z0-9_]+:\d+(?:-\d+)?)"
)
REF_HEADER_RE = re.compile(r"(?im)^(?:Reference|Refs)\s*:")
TESTS_HEADER_RE = re.compile(r"(?im)^(?:Tests run|Tests|Verified)\b[^:\n]*:")
TEST_CMD_RE = re.compile(
    r"(?i)\b(?:cargo-slot|cargo\s+(?:test|nextest|clippy|fmt|check)|nextest|python3?|pytest|unittest|just\b|stylua|sh\s+scripts/|mare\b)"
)
TEST_RESULT_RE = re.compile(
    r"(?i)(?:\b(?:passed|failed|pass|ok)\b|\bexit\s+0\b|\b\d+/\d+\b|\b0\s+failed\b)"
)
NET_DIFF_RE = re.compile(r"(?im)^Net diff:\s*\+(\d+)\s*/\s*-(\d+)\b")

SNAPSHOT_RE = re.compile(r"(?i)(?:snapshot|insta_update|pending snapshots|快照)")
REPLAY_RE = re.compile(r"(?i)(?:replay|golden-wire|回放)")
LIVE_RE = re.compile(r"(?i)(?:\blive\b|suite::live|just live|真实接口)")
ROUNDTRIP_RE = re.compile(
    r"(?i)(?:roundtrip|round-trip|proptest|boundary|往返|生成式)"
)
FULL_SUITE_RE = re.compile(
    r"(?i)(?:--workspace|just accept|nextest\s+run\s+--workspace|完整测试集)"
)


@dataclass(frozen=True)
class CommitData:
    message: str
    files: tuple[str, ...]
    added: int
    deleted: int


def is_docs_only(files: tuple[str, ...]) -> bool:
    if not files:
        return True
    for path in files:
        if path.startswith(DOCS_PREFIXES):
            continue
        if Path(path).suffix.lower() in DOCS_EXTENSIONS:
            continue
        return False
    return True


def classify_change_types(files: tuple[str, ...]) -> set[str]:
    if is_docs_only(files):
        return {"docs"}

    types: set[str] = {"behavior"}
    for path in files:
        if (
            path.startswith(UI_PREFIXES)
            or path in UI_EXACT_FILES
            or "/snapshots/" in path
        ):
            types.add("ui")
        if path.startswith(PROVIDER_PROTOCOL_PREFIXES) or path in PROVIDER_PROTOCOL_EXACT:
            types.add("provider_protocol")
        if path.startswith(PERSISTENCE_PREFIXES) or path in PERSISTENCE_EXACT:
            types.add("persistence")
        if (
            path in GLOBAL_FLAG_EXACT
            or path.startswith(GLOBAL_FLAG_PREFIXES)
            or (path.startswith("crates/") and path.endswith("/Cargo.toml"))
        ):
            types.add("global_flag")
    return types


def validate_commit_evidence(commit: CommitData) -> list[str]:
    """Return a list of violation messages; empty list means valid."""
    errors: list[str] = []
    msg = commit.message
    change_types = classify_change_types(commit.files)

    if change_types == {"docs"}:
        if not TESTS_HEADER_RE.search(msg):
            errors.append("docs/spec commit missing 'Tests:' or 'Tests run:' line")
        return errors

    # 1. Reference + file:line
    if not REF_HEADER_RE.search(msg):
        errors.append("missing 'Reference:' or 'Refs:' line")
    if not FILE_LINE_RE.search(msg):
        errors.append("missing file:line reference (e.g. path/to/file.rs:42)")

    # 2. Tests run with command and result
    tests_match = TESTS_HEADER_RE.search(msg)
    if not tests_match:
        errors.append("missing 'Tests run:' / 'Tests:' / 'Verified:' section")
    else:
        tests_tail = msg[tests_match.start() :]
        if not TEST_CMD_RE.search(tests_tail):
            errors.append("tests section missing an executed test command")
        if not TEST_RESULT_RE.search(tests_tail):
            errors.append("tests section missing an observed test result (e.g. passed, exit 0)")

    # 3. Net diff
    net_match = NET_DIFF_RE.search(msg)
    if not net_match:
        errors.append(
            f"missing 'Net diff: +<added>/-<deleted>' line (expected +{commit.added}/-{commit.deleted})"
        )
    else:
        msg_added = int(net_match.group(1))
        msg_deleted = int(net_match.group(2))
        if (msg_added, msg_deleted) != (commit.added, commit.deleted):
            errors.append(
                f"Net diff mismatch: message says +{msg_added}/-{msg_deleted}, "
                f"actual git diff is +{commit.added}/-{commit.deleted}"
            )

    # 4. Change-type-specific evidence (SPEC 3.7.1 row 16)
    if "ui" in change_types and not SNAPSHOT_RE.search(msg):
        errors.append("UI change missing snapshot evidence (SPEC 3.7.1 row 13/16)")

    if "provider_protocol" in change_types:
        if not REPLAY_RE.search(msg):
            errors.append(
                "provider/protocol change missing replay test evidence (SPEC 3.7.1 row 15/16)"
            )
        if not LIVE_RE.search(msg):
            errors.append(
                "provider/protocol change missing live test evidence (SPEC 3.7.1 row 15/16)"
            )

    if "persistence" in change_types and not ROUNDTRIP_RE.search(msg):
        errors.append(
            "session/persistence change missing roundtrip/boundary test evidence (SPEC 3.7.1 row 16)"
        )

    if "global_flag" in change_types:
        if not FULL_SUITE_RE.search(msg):
            errors.append(
                "global feature/config change missing full test suite evidence (SPEC 3.7.1 row 16)"
            )
        if not REPLAY_RE.search(msg):
            errors.append(
                "global feature/config change missing replay test evidence (SPEC 3.7.1 row 16)"
            )

    return errors


def load_git_commit(rev: str, repo_root: Path = ROOT) -> CommitData:
    message = subprocess.check_output(
        ["git", "log", "-1", "--format=%B", rev],
        cwd=repo_root,
        text=True,
    )
    numstat = subprocess.check_output(
        [
            "git",
            "diff-tree",
            "--no-commit-id",
            "--numstat",
            "-r",
            "--root",
            "--first-parent",
            rev,
        ],
        cwd=repo_root,
        text=True,
    )
    files: list[str] = []
    added = 0
    deleted = 0
    for line in numstat.splitlines():
        if not line.strip():
            continue
        parts = line.split("\t", 2)
        if len(parts) != 3:
            continue
        ins, dels, path = parts
        files.append(path)
        if ins != "-":
            added += int(ins)
        if dels != "-":
            deleted += int(dels)
    return CommitData(
        message=message,
        files=tuple(files),
        added=added,
        deleted=deleted,
    )


class CommitEvidenceSelfTests(unittest.TestCase):
    def _base_msg(self, extra: str = "") -> str:
        return (
            "fix(core): sample change\n\n"
            "Reference: crates/mare-shared/src/lib.rs:10-20, SPEC.md:809\n\n"
            "Tests run:\n"
            "- cargo-slot test -p mare-shared (5 passed, 0 failed)\n"
            f"{extra}\n"
            "Net diff: +12/-4 lines (1 file)\n"
        )

    def test_behavior_valid(self) -> None:
        commit = CommitData(
            message=self._base_msg(),
            files=("crates/mare-shared/src/lib.rs",),
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(commit), [])

    def test_counter_missing_reference_and_file_line(self) -> None:
        msg = (
            "fix(core): missing ref\n\n"
            "Tests run:\n"
            "- cargo-slot test -p mare-shared (5 passed)\n\n"
            "Net diff: +1/-1\n"
        )
        commit = CommitData(
            message=msg,
            files=("crates/mare-shared/src/lib.rs",),
            added=1,
            deleted=1,
        )
        errors = validate_commit_evidence(commit)
        self.assertTrue(any("Reference:" in e for e in errors), errors)
        self.assertTrue(any("file:line" in e for e in errors), errors)

    def test_counter_missing_test_result_and_net_diff_mismatch(self) -> None:
        msg = (
            "fix(core): bad net diff\n\n"
            "Reference: crates/mare-shared/src/lib.rs:10\n\n"
            "Tests run:\n"
            "- cargo-slot test -p mare-shared\n\n"
            "Net diff: +99/-0\n"
        )
        commit = CommitData(
            message=msg,
            files=("crates/mare-shared/src/lib.rs",),
            added=12,
            deleted=4,
        )
        errors = validate_commit_evidence(commit)
        self.assertTrue(any("observed test result" in e for e in errors), errors)
        self.assertTrue(any("Net diff mismatch" in e for e in errors), errors)

    def test_ui_requires_snapshot_evidence(self) -> None:
        bad = CommitData(
            message=self._base_msg(),
            files=("crates/mare-tui/src/editor/mod.rs",),
            added=12,
            deleted=4,
        )
        self.assertTrue(
            any("snapshot" in e.lower() for e in validate_commit_evidence(bad))
        )
        good = CommitData(
            message=self._base_msg("- INSTA_UPDATE=no snapshot tests (4 passed)"),
            files=("crates/mare-tui/src/editor/mod.rs",),
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(good), [])

    def test_provider_protocol_requires_replay_and_live(self) -> None:
        files = ("crates/mare-plugin/preset/plugins/provider-openai.lua",)
        missing_both = CommitData(message=self._base_msg(), files=files, added=12, deleted=4)
        errs = validate_commit_evidence(missing_both)
        self.assertTrue(any("replay" in e for e in errs), errs)
        self.assertTrue(any("live" in e for e in errs), errs)

        only_replay = CommitData(
            message=self._base_msg("- replay corpus (10 passed)"),
            files=files,
            added=12,
            deleted=4,
        )
        errs = validate_commit_evidence(only_replay)
        self.assertFalse(any("replay" in e for e in errs), errs)
        self.assertTrue(any("live" in e for e in errs), errs)

        both = CommitData(
            message=self._base_msg("- replay corpus (10 passed)\n- just live (1 passed)"),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(both), [])

    def test_persistence_requires_roundtrip(self) -> None:
        files = ("crates/mare-store/src/lib.rs",)
        bad = CommitData(message=self._base_msg(), files=files, added=12, deleted=4)
        self.assertTrue(
            any("roundtrip" in e for e in validate_commit_evidence(bad))
        )
        good = CommitData(
            message=self._base_msg("- proptest roundtrip boundary tests (8 passed)"),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(good), [])

    def test_global_flag_requires_full_suite_and_replay(self) -> None:
        files = ("Cargo.toml",)
        bad = CommitData(message=self._base_msg(), files=files, added=12, deleted=4)
        errs = validate_commit_evidence(bad)
        self.assertTrue(any("full test suite" in e for e in errs), errs)
        self.assertTrue(any("replay" in e for e in errs), errs)

        good = CommitData(
            message=self._base_msg(
                "- cargo nextest run --workspace (500 passed)\n- replay corpus (10 passed)"
            ),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(good), [])

    def test_docs_only_commit(self) -> None:
        good = CommitData(
            message="spec(M11): update\n\nTests: SPEC-only change; no code touched.\n",
            files=("SPEC.md",),
            added=10,
            deleted=2,
        )
        self.assertEqual(validate_commit_evidence(good), [])


def run_self_test() -> int:
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(CommitEvidenceSelfTests)
    runner = unittest.TextTestRunner(verbosity=2)
    result = runner.run(suite)
    return 0 if result.wasSuccessful() else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rev", default="HEAD", help="git revision to inspect (default: HEAD)")
    parser.add_argument("--self-test", action="store_true", help="run positive and counter-proof self-tests")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    if not (ROOT / ".git").exists():
        if (ROOT / ".shipped-sha").is_file():
            print("commit evidence: skipped (no .git metadata in .shipped-sha archive)")
            return 0
        print("commit evidence: error: neither .git nor .shipped-sha found", file=sys.stderr)
        return 2

    commit = load_git_commit(args.rev, ROOT)
    errors = validate_commit_evidence(commit)
    change_types = sorted(classify_change_types(commit.files))
    if errors:
        print(
            f"commit evidence FAIL ({args.rev}, types={','.join(change_types)}):",
            file=sys.stderr,
        )
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"commit evidence OK ({args.rev}, types={','.join(change_types)}, "
        f"+{commit.added}/-{commit.deleted}, {len(commit.files)} file(s))"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
