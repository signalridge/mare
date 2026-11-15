#!/usr/bin/env python3
"""Verify commit message evidence against changed files per SPEC 3.7.1 row 16."""

from __future__ import annotations

import argparse
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

DOCS_EXTENSIONS = {".md", ".txt", ".rst"}
DOCS_PREFIXES = ("docs/", "review/")

UI_PREFIXES = (
    "crates/mare-tui/",
    "crates/mare-cli/src/app/view/",
    "crates/mare-cli/tests/suite/tui/",
    "crates/mare-plugin/preset/plugins/lua/ui/",
    "crates/mare-plugin/preset/plugins/lua/statusline/",
    "crates/mare-plugin/preset/plugins/lua/theme-default/",
)
UI_EXACT_FILES = {
    "crates/mare-plugin/preset/plugins/ui.lua",
    "crates/mare-plugin/preset/plugins/theme-default.lua",
    "crates/mare-plugin/preset/plugins/statusline.lua",
    "crates/mare-plugin/preset/plugins/status.lua",
    "crates/mare-plugin/preset/plugins/onboarding.lua",
    "crates/mare-plugin/preset/plugins/terminal.lua",
    "crates/mare-plugin/preset/plugins/changes.lua",
    "crates/mare-plugin/preset/ui_components.lua",
    "crates/mare-plugin/preset/ui_prelude.lua",
    "crates/mare-plugin/preset/ui_shell.lua",
}

PROVIDER_PROTOCOL_PREFIXES = (
    "crates/mare-protocol/",
    "crates/mare-plugin/preset/plugins/provider-",
    "crates/mare-plugin/preset/plugins/lua/provider-",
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
    "crates/mare-plugin/preset/plugins/lua/session/",
)
PERSISTENCE_EXACT = {
    "crates/mare-plugin/preset/plugins/session.lua",
}

GLOBAL_FLAG_EXACT = {
    "Cargo.toml",
    "Cargo.lock",
    "crates/mare-plugin/preset/types/mare/flags.lua",
}
GLOBAL_FLAG_PREFIXES = (
    "crates/mare-config/",
)

FILE_LINE_RE = re.compile(
    r"(?:^|[\s(`\[,])([A-Za-z0-9_./-]+\.[A-Za-z0-9_]+:\d+(?:-\d+)?)"
)
REF_HEADER_RE = re.compile(r"(?im)^(?:Reference|Refs)\s*:")
TESTS_HEADER_RE = re.compile(r"(?im)^(?:Tests run|Tests|Verified)\b[^:\n]*:")
SECTION_HEADER_RE = re.compile(
    r"(?i)^(?:Net diff|Reference|Refs|Counter-proofs(?:\s*/\s*TDD)?|Signed-off-by)\s*:"
)
TEST_CMD_RE = re.compile(
    r"(?i)\b(?:cargo-slot|cargo\s+(?:test|nextest|clippy|fmt|check|deny)|nextest|python3?|pytest|unittest|just\b|stylua|shellcheck|(?:ba)?sh\s+scripts/|git\s+diff\b|mare\b)"
)
NET_DIFF_RE = re.compile(r"(?im)^Net diff:\s*\+(\d+)\s*/\s*-(\d+)\b")

SNAPSHOT_RE = re.compile(r"(?i)(?:snapshot|insta_update|pending snapshots|快照)")
REPLAY_RE = re.compile(r"(?i)(?:replay|golden-wire|回放)")
LIVE_RE = re.compile(r"(?i)(?:\blive\b|suite::live|just live|真实接口)")
ROUNDTRIP_RE = re.compile(
    r"(?i)(?:roundtrip|round-trip|proptest|boundary|往返|生成式)"
)
FULL_SUITE_RE = re.compile(
    r"(?i)(?:"
    r"\bcargo(?:-slot)?\s+test\b[^;&|\n]*\s--workspace\b"
    r"|\b(?:cargo(?:-slot)?\s+)?nextest\s+run\b[^;&|\n]*\s--workspace\b"
    r"|\bjust\s+(?:accept|test|check)\b"
    r"|\b(?:ba)?sh\s+scripts/accept\.sh\b"
    r")"
)
FULL_SUITE_DISALLOWED_FLAGS = {
    "--no-run",
    "-E",
    "--filter-expr",
    "--filter",
    "--lib",
    "--bin",
    "--bins",
    "--test",
    "--tests",
    "--doc",
    "--example",
    "--examples",
    "--bench",
    "--benches",
    "-p",
    "--package",
    "--exclude",
    "--ignored",
}
CARGO_VALUE_FLAGS = {
    "--target",
    "--features",
    "-F",
    "--profile",
    "-P",
    "--jobs",
    "-j",
    "--manifest-path",
    "--color",
    "--message-format",
    "--config",
    "--target-dir",
    "--cargo-profile",
    "--test-threads",
    "--retries",
    "--status-level",
    "--final-status-level",
    "--failure-output",
    "--success-output",
    "--archive-file",
    "--workspace-remap",
    "--run-ignored",
}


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


NOT_RUN_RE = re.compile(r"(?i)\b(?:not\s+run|unrun)\b|未运行|未跑")
SKIPPED_RE = re.compile(r"(?i)\b(?:skipped|skip)\b")
ZERO_SKIPPED_RE = re.compile(r"(?i)\b0\s+skipped\b")
FAIL_TOKEN_RE = re.compile(r"(?i)(?<![-\w])(?:(\d+)\s+)?fail(?:ed|ure)?(?![-\w])")
ZERO_PASSED_RE = re.compile(r"(?i)\b0\s+passed\b")
NONZERO_EXIT_RE = re.compile(r"(?i)\b(?:exit|rc)\s*[=:]?\s*[1-9]\d*\b")
PENDING_RE = re.compile(r"(?i)\b(?:pending|blocked|timed?\s*out)\b")

PASS_COUNT_RE = re.compile(r"(?i)\b[1-9]\d*\s+passed\b")
ZERO_FAILED_RE = re.compile(r"(?i)\b0\s+failed\b")
EXIT_ZERO_RE = re.compile(r"(?i)\b(?:exit|rc)\s*[=:]?\s*0\b")
PASS_WORD_RE = re.compile(r"(?i)(?<![-\w])(?:passed|pass|ok)(?![-\w])")
FRACTION_RE = re.compile(r"(?<!\d/)\b(\d+)/(\d+)\b(?!/\d)")


def extract_tests_lines(msg: str) -> list[str]:
    tests_match = TESTS_HEADER_RE.search(msg)
    if not tests_match:
        return []
    tail = msg[tests_match.start() :]
    lines = tail.splitlines()
    result: list[str] = []
    first = lines[0]
    colon_idx = first.find(":")
    if colon_idx != -1:
        inline = first[colon_idx + 1 :].strip()
        if inline:
            result.append(inline)
    for raw in lines[1:]:
        stripped = raw.strip()
        if not stripped:
            continue
        if SECTION_HEADER_RE.match(stripped):
            break
        if stripped.startswith(("- ", "* ")):
            stripped = stripped[2:].strip()
        if stripped:
            result.append(stripped)
    return result


def has_non_passing_result(line: str) -> str | None:
    if NOT_RUN_RE.search(line):
        return "not run"
    if SKIPPED_RE.search(line) and not ZERO_SKIPPED_RE.search(line):
        return "skipped"
    for match in FAIL_TOKEN_RE.finditer(line):
        count_str = match.group(1)
        if count_str is None or int(count_str) > 0:
            return match.group(0).strip()
    if ZERO_PASSED_RE.search(line):
        return "0 passed"
    if NONZERO_EXIT_RE.search(line):
        return "non-zero exit"
    if PENDING_RE.search(line):
        return "pending/blocked/timeout"
    for match in FRACTION_RE.finditer(line):
        num, den = int(match.group(1)), int(match.group(2))
        if den > 0 and num < den:
            return f"{num}/{den}"
    return None


def has_passing_result(line: str) -> bool:
    if has_non_passing_result(line) is not None:
        return False
    if PASS_COUNT_RE.search(line) or ZERO_FAILED_RE.search(line) or EXIT_ZERO_RE.search(line):
        return True
    if PASS_WORD_RE.search(line):
        return True
    for match in FRACTION_RE.finditer(line):
        num, den = int(match.group(1)), int(match.group(2))
        if num > 0 and num == den:
            return True
    return False


def is_passing_command_line(line: str) -> bool:
    return bool(TEST_CMD_RE.search(line)) and has_passing_result(line)


def is_full_suite_command_line(line: str) -> bool:
    if not is_passing_command_line(line):
        return False
    match = FULL_SUITE_RE.search(line)
    if not match:
        return False

    matched_cmd = match.group(0).lstrip().lower()
    if matched_cmd.startswith(("just ", "sh ", "bash ")):
        return True

    cmd_tail = line[match.start() :]
    try:
        tokens = shlex.split(cmd_tail)
    except ValueError:
        tokens = cmd_tail.split()

    # Skip the leading command/subcommand words (e.g. cargo, test / nextest, run).
    idx = 0
    for expected in ("cargo", "cargo-slot", "nextest", "test", "run"):
        if idx < len(tokens) and tokens[idx].lower() == expected:
            idx += 1
            if expected in ("cargo", "cargo-slot") and idx < len(tokens) and tokens[idx].lower() == "nextest":
                idx += 1
            if idx < len(tokens) and tokens[idx].lower() in ("test", "run"):
                idx += 1
            break

    expect_flag_value = False
    after_double_dash = False
    while idx < len(tokens):
        raw_tok = tokens[idx]
        idx += 1
        if raw_tok.startswith(("(", "[", ";", "&&", "||", "|")):
            break
        ended_with_colon = raw_tok.endswith(":")
        tok = raw_tok.rstrip(":,")
        if not tok:
            break
        if expect_flag_value:
            expect_flag_value = False
            if ended_with_colon:
                break
            continue
        if tok == "--":
            after_double_dash = True
            continue
        if tok.lower() in {"pass", "passed", "ok", "exit", "rc"} or tok == "-":
            break
        if (
            tok.isdigit()
            and idx < len(tokens)
            and tokens[idx].rstrip(":,").lower() in {"passed", "failed", "skipped"}
        ):
            break

        flag_name = tok.split("=", 1)[0]
        if flag_name in FULL_SUITE_DISALLOWED_FLAGS:
            return False
        if not tok.startswith("-"):
            # Positional test-name filter (either before or after `--`).
            return False
        if not after_double_dash and flag_name in CARGO_VALUE_FLAGS and "=" not in tok:
            expect_flag_value = True
        if ended_with_colon:
            break

    return True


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

    # 2. Tests run with actual command and passing result (reject non-passing results)
    tests_match = TESTS_HEADER_RE.search(msg)
    tests_lines: list[str] = []
    if not tests_match:
        errors.append("missing 'Tests run:' / 'Tests:' / 'Verified:' section")
    else:
        tests_lines = extract_tests_lines(msg)
        bad_lines = [
            (line, reason)
            for line in tests_lines
            if (reason := has_non_passing_result(line)) is not None
        ]
        for line, reason in bad_lines:
            errors.append(f"tests section contains non-passing result ({reason}): {line}")
        if not any(TEST_CMD_RE.search(line) for line in tests_lines):
            errors.append("tests section missing an executed test command")
        if not any(is_passing_command_line(line) for line in tests_lines):
            errors.append("tests section missing an observed passing test result (e.g. passed, exit 0)")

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

    # 4. Change-type-specific evidence (SPEC 3.7.1 row 16) — requires executed command + passing result
    def has_category_evidence(pattern: re.Pattern[str]) -> bool:
        return any(is_passing_command_line(line) and pattern.search(line) for line in tests_lines)

    if "ui" in change_types and not has_category_evidence(SNAPSHOT_RE):
        errors.append("UI change missing passing snapshot command evidence (SPEC 3.7.1 row 13/16)")

    if "provider_protocol" in change_types:
        if not has_category_evidence(REPLAY_RE):
            errors.append(
                "provider/protocol change missing passing replay command evidence (SPEC 3.7.1 row 15/16)"
            )
        if not has_category_evidence(LIVE_RE):
            errors.append(
                "provider/protocol change missing passing live command evidence (SPEC 3.7.1 row 15/16)"
            )

    if "persistence" in change_types and not has_category_evidence(ROUNDTRIP_RE):
        errors.append(
            "session/persistence change missing passing roundtrip/boundary command evidence (SPEC 3.7.1 row 16)"
        )

    if "global_flag" in change_types:
        if not any(is_full_suite_command_line(line) for line in tests_lines):
            errors.append(
                "global feature/config change missing passing full test suite command evidence (SPEC 3.7.1 row 16)"
            )
        if not has_category_evidence(REPLAY_RE):
            errors.append(
                "global feature/config change missing passing replay command evidence (SPEC 3.7.1 row 16)"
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


def resolve_commit_revs(
    revs: list[str],
    rev_range: str | None,
    repo_root: Path = ROOT,
) -> list[str]:
    if rev_range:
        out = subprocess.check_output(
            ["git", "rev-list", "--reverse", rev_range],
            cwd=repo_root,
            text=True,
        )
        resolved = [line.strip() for line in out.splitlines() if line.strip()]
        if not resolved:
            raise ValueError(f"commit range '{rev_range}' resolved to 0 commits")
        return resolved
    return revs if revs else ["HEAD"]


def check_revs(revs: list[str], repo_root: Path = ROOT) -> int:
    any_failed = False
    for rev in revs:
        commit = load_git_commit(rev, repo_root)
        errors = validate_commit_evidence(commit)
        change_types = sorted(classify_change_types(commit.files))
        if errors:
            any_failed = True
            print(
                f"commit evidence FAIL ({rev}, types={','.join(change_types)}):",
                file=sys.stderr,
            )
            for err in errors:
                print(f"  - {err}", file=sys.stderr)
        else:
            print(
                f"commit evidence OK ({rev}, types={','.join(change_types)}, "
                f"+{commit.added}/-{commit.deleted}, {len(commit.files)} file(s))"
            )
    return 1 if any_failed else 0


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
        self.assertTrue(any("observed passing test result" in e for e in errors), errors)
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
            message=self._base_msg("- INSTA_UPDATE=no cargo-slot test -p mare-tui snapshot (4 passed)"),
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
            message=self._base_msg("- cargo-slot test -p mare-cli replay (10 passed)"),
            files=files,
            added=12,
            deleted=4,
        )
        errs = validate_commit_evidence(only_replay)
        self.assertFalse(any("replay" in e for e in errs), errs)
        self.assertTrue(any("live" in e for e in errs), errs)

        both = CommitData(
            message=self._base_msg(
                "- cargo-slot test -p mare-cli replay (10 passed)\n- just live (1 passed)"
            ),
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
            message=self._base_msg(
                "- cargo-slot test -p mare-store proptest roundtrip boundary (8 passed)"
            ),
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
                "- cargo nextest run --workspace (500 passed)\n"
                "- cargo-slot test -p mare-cli replay (10 passed)"
            ),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(good), [])

    def test_global_flag_rejects_clippy_fmt_check_as_full_suite(self) -> None:
        files = ("Cargo.toml",)
        non_test_workspace_cmds = (
            "- cargo clippy --workspace --all-targets -- -D warnings (0 warnings, exit 0)",
            "- cargo-slot clippy --workspace (exit 0)",
            "- cargo check --workspace (exit 0)",
            "- cargo fmt --all --check (exit 0)",
            "- cargo-slot test -p mare-shared && cargo clippy --workspace (1 passed, exit 0)",
        )
        for cmd in non_test_workspace_cmds:
            with self.subTest(cmd=cmd):
                bad = CommitData(
                    message=self._base_msg(
                        f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
                    ),
                    files=files,
                    added=12,
                    deleted=4,
                )
                errs = validate_commit_evidence(bad)
                self.assertTrue(
                    any("full test suite" in e for e in errs),
                    f"expected full test suite rejection for {cmd!r}, got {errs}",
                )

        real_full_suite_cmds = (
            "- cargo test --workspace (100 passed)",
            "- cargo-slot test --workspace (100 passed)",
            "- just test (100 passed)",
            "- just accept (exit 0)",
        )
        for cmd in real_full_suite_cmds:
            with self.subTest(cmd=cmd):
                good = CommitData(
                    message=self._base_msg(
                        f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
                    ),
                    files=files,
                    added=12,
                    deleted=4,
                )
                self.assertEqual(validate_commit_evidence(good), [])

    def test_global_flag_rejects_non_full_suite_cargo_forms(self) -> None:
        files = ("Cargo.toml",)
        non_full_suite_cmds = (
            "- cargo test --workspace --no-run: PASS",
            "- cargo-slot test --workspace --no-run (exit 0)",
            "- cargo nextest run --workspace --no-run: PASS",
            "- cargo nextest run --workspace -E 'test(foo)': PASS",
            "- cargo nextest run --workspace --filter-expr 'package(mare-cli)' (5 passed)",
            "- cargo test --workspace --filter foo: PASS",
            "- cargo test --workspace foo_test: PASS",
            "- cargo test --workspace -- foo_test (1 passed)",
            "- cargo test --workspace --lib: PASS",
            "- cargo test --workspace --bin mare (10 passed)",
            "- cargo test --workspace --bins (10 passed)",
            "- cargo test --workspace -p mare-shared (10 passed)",
            "- cargo test --workspace --doc (10 passed)",
            "- cargo test --workspace --exclude mare-cli (90 passed)",
        )
        for cmd in non_full_suite_cmds:
            with self.subTest(cmd=cmd):
                bad = CommitData(
                    message=self._base_msg(
                        f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
                    ),
                    files=files,
                    added=12,
                    deleted=4,
                )
                errs = validate_commit_evidence(bad)
                self.assertTrue(
                    any("full test suite" in e for e in errs),
                    f"expected full test suite rejection for {cmd!r}, got {errs}",
                )

        valid_full_suite_cmds = (
            "- cargo test --workspace --all-targets (100 passed)",
            "- cargo test --workspace --all-features -- --nocapture (100 passed)",
            "- cargo-slot nextest run --workspace --profile ci --no-fail-fast (500 passed, 0 failed)",
            "- sh scripts/accept.sh (exit 0)",
        )
        for cmd in valid_full_suite_cmds:
            with self.subTest(cmd=cmd):
                good = CommitData(
                    message=self._base_msg(
                        f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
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

    def test_counter_rejects_failed_test_result(self) -> None:
        msg_fmt_failed = (
            "fix(core): sample\n\n"
            "Reference: crates/mare-shared/src/lib.rs:10\n\n"
            "Tests: cargo fmt (failed)\n\n"
            "Net diff: +1/-1\n"
        )
        errs = validate_commit_evidence(
            CommitData(
                message=msg_fmt_failed,
                files=("crates/mare-shared/src/lib.rs",),
                added=1,
                deleted=1,
            )
        )
        self.assertTrue(errs, "expected 'cargo fmt (failed)' to be rejected")

        msg_partial_fail = (
            "fix(core): sample\n\n"
            "Reference: crates/mare-shared/src/lib.rs:10\n\n"
            "Tests run:\n"
            "- cargo-slot test -p mare-shared (2 passed, 1 failed)\n\n"
            "Net diff: +1/-1\n"
        )
        errs2 = validate_commit_evidence(
            CommitData(
                message=msg_partial_fail,
                files=("crates/mare-shared/src/lib.rs",),
                added=1,
                deleted=1,
            )
        )
        self.assertTrue(errs2, "expected '1 failed' to be rejected")

    def test_counter_rejects_not_run_and_skipped(self) -> None:
        files = ("crates/mare-plugin/preset/plugins/provider-openai.lua",)
        not_run = CommitData(
            message=self._base_msg(
                "- cargo-slot test -p mare-cli replay (10 passed)\n- just live (not run)"
            ),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertTrue(
            validate_commit_evidence(not_run),
            "expected 'not run' live test to be rejected",
        )

        skipped = CommitData(
            message=self._base_msg(
                "- cargo-slot test -p mare-cli replay (10 passed)\n- just live (skipped)"
            ),
            files=files,
            added=12,
            deleted=4,
        )
        self.assertTrue(
            validate_commit_evidence(skipped),
            "expected 'skipped' live test to be rejected",
        )

    def test_counter_rejects_zero_passed_and_keyword_without_command(self) -> None:
        zero_passed = CommitData(
            message=(
                "fix(core): zero passed\n\n"
                "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                "Tests run:\n"
                "- cargo-slot test -p mare-shared (0 passed, 0 failed)\n\n"
                "Net diff: +1/-1\n"
            ),
            files=("crates/mare-shared/src/lib.rs",),
            added=1,
            deleted=1,
        )
        self.assertTrue(
            validate_commit_evidence(zero_passed),
            "expected '0 passed' to be rejected",
        )

        keyword_only = CommitData(
            message=self._base_msg("- replay and live verified manually"),
            files=("crates/mare-plugin/preset/plugins/provider-openai.lua",),
            added=12,
            deleted=4,
        )
        self.assertTrue(
            validate_commit_evidence(keyword_only),
            "expected replay/live without actual executed command + pass result to be rejected",
        )

    def test_allows_zero_failed_and_no_fail_fast(self) -> None:
        good = CommitData(
            message=self._base_msg(
                "- cargo-slot nextest run --workspace --no-fail-fast (500 passed, 0 failed)\n"
                "- cargo-slot test -p mare-cli replay (10 passed, 0 failed)"
            ),
            files=("Cargo.toml",),
            added=12,
            deleted=4,
        )
        self.assertEqual(validate_commit_evidence(good), [])

    def test_ui_classifies_app_view_and_lua_ui(self) -> None:
        for path in (
            "crates/mare-cli/src/app/view/render.rs",
            "crates/mare-plugin/preset/plugins/lua/ui/transcript.lua",
        ):
            bad = CommitData(
                message=self._base_msg(),
                files=(path,),
                added=12,
                deleted=4,
            )
            errs = validate_commit_evidence(bad)
            self.assertTrue(
                any("snapshot" in e.lower() for e in errs),
                f"expected snapshot requirement for {path}, got {errs}",
            )

    def test_provider_classifies_lua_provider_subdirs(self) -> None:
        path = "crates/mare-plugin/preset/plugins/lua/provider-openai/requests.lua"
        bad = CommitData(message=self._base_msg(), files=(path,), added=12, deleted=4)
        errs = validate_commit_evidence(bad)
        self.assertTrue(any("replay" in e for e in errs), errs)
        self.assertTrue(any("live" in e for e in errs), errs)

    def test_persistence_classifies_lua_session_subdirs(self) -> None:
        path = "crates/mare-plugin/preset/plugins/lua/session/lifecycle.lua"
        bad = CommitData(message=self._base_msg(), files=(path,), added=12, deleted=4)
        errs = validate_commit_evidence(bad)
        self.assertTrue(any("roundtrip" in e for e in errs), errs)

    def test_local_config_not_treated_as_global_flag(self) -> None:
        local_cfg = CommitData(
            message=self._base_msg(),
            files=(".config/nextest.toml",),
            added=12,
            deleted=4,
        )
        self.assertEqual(
            validate_commit_evidence(local_cfg),
            [],
            ".config/nextest.toml is local runner config, not global_flag",
        )

    def test_range_and_multiple_revs_validation(self) -> None:
        # Scenario adapted from dsh scripts/change-scope.spec.ts:50-76,129-143
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=repo, check=True)

            (repo / "README.md").write_text("init\n")
            subprocess.run(["git", "add", "README.md"], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "docs: init\n\nTests: docs only\n"],
                cwd=repo,
                check=True,
            )
            c1 = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "a.rs").write_text("fn a() {}\n")
            subprocess.run(["git", "add", "a.rs"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat: add a\n\n"
                        "Reference: a.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p a (1 passed, 0 failed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            c2 = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "b.rs").write_text("fn b() {}\n")
            subprocess.run(["git", "add", "b.rs"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat: add b\n\n"
                        "Reference: b.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p b (not run)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            c3 = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            revs_ok = resolve_commit_revs(revs=[], rev_range=f"{c1}..{c2}", repo_root=repo)
            self.assertEqual(revs_ok, [c2])
            self.assertEqual(check_revs(revs_ok, repo_root=repo), 0)

            revs_bad = resolve_commit_revs(revs=[], rev_range=f"{c1}..{c3}", repo_root=repo)
            self.assertEqual(revs_bad, [c2, c3])
            self.assertEqual(check_revs(revs_bad, repo_root=repo), 1)

            self.assertEqual(check_revs([c2, c3], repo_root=repo), 1)


def run_self_test() -> int:
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(CommitEvidenceSelfTests)
    runner = unittest.TextTestRunner(verbosity=2)
    result = runner.run(suite)
    return 0 if result.wasSuccessful() else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    target_group = parser.add_mutually_exclusive_group()
    target_group.add_argument(
        "--rev",
        action="append",
        dest="revs",
        default=[],
        help="git revision to inspect (repeatable; default: HEAD)",
    )
    target_group.add_argument(
        "--range",
        dest="rev_range",
        default=None,
        help="git revision range to inspect (e.g. A..B)",
    )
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

    try:
        revs = resolve_commit_revs(revs=args.revs, rev_range=args.rev_range, repo_root=ROOT)
    except (subprocess.CalledProcessError, ValueError) as exc:
        print(f"commit evidence: error: {exc}", file=sys.stderr)
        return 2

    return check_revs(revs, repo_root=ROOT)


if __name__ == "__main__":
    raise SystemExit(main())
