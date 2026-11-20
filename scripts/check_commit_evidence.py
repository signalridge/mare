#!/usr/bin/env python3
"""Verify commit message evidence against changed files per SPEC 3.7.1 row 16."""

from __future__ import annotations

import argparse
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib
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
    "crates/mare-binding/src/ui",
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
    "crates/mare-plugin/preset/plugins/lua/session/picker_ui.lua",
    "crates/mare-plugin/preset/plugins/lua/session/picker_rows.lua",
    "crates/mare-plugin/preset/plugins/lua/session/pickers.lua",
    "crates/mare-plugin/preset/plugins/lua/review/viewer.lua",
    "crates/mare-plugin/preset/plugins/lua/jobs/view.lua",
    "crates/mare-plugin/preset/plugins/lua/images/render.lua",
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
    "crates/mare-shared/src/flags.rs",
    "crates/mare-plugin/preset/types/mare/flags.lua",
}
GLOBAL_FLAG_PREFIXES = (
    "crates/mare-config/",
)

FILE_LINE_RE = re.compile(
    r"(?:^|[\s(`\[,])([A-Za-z0-9_./-]+\.[A-Za-z0-9_]+:\d+(?:-\d+)?)"
)
INTEGRATION_SUBJECT_RE = re.compile(
    r"^(?:(?:fix|chore|test)\(r\d+\)|(?:chore|test)\(merge\))\s*:"
)
REF_HEADER_RE = re.compile(r"(?im)^(?:Reference|Refs)\s*:")
TESTS_HEADER_RE = re.compile(r"(?im)^(?:Tests run|Tests|Verified)\b[^:\n]*:")
SECTION_HEADER_RE = re.compile(
    r"(?i)^(?:Net diff|Reference|Refs|Known-failures?|Counter-proofs(?:\s*/\s*TDD)?|Signed-off-by)\s*:"
)
TEST_CMD_RE = re.compile(
    r"(?i)(?:"
    r"\bcargo(?:-slot)?\s+test\b"
    r"|\bcargo(?:-slot)?\s+nextest\s+run\b"
    r"|\bnextest\s+run\b"
    r"|\b(?:pytest|unittest)\b"
    r"|\bpython3?\s+(?:-m\s+(?:unittest|pytest)\b|[^\s;|&]*(?:test_[^\s;|&]*|_test)\.py\b|[^\s;|&]+\.py\b(?=[^;&|]*\s--self-test\b))"
    r"|\bjust\s+(?:test|check|accept|live|eval|tui-e2e)\b"
    r"|^(?:(?:ba)?sh\s+(?:\./)?|\./)?scripts/accept\.sh\b"
    r")"
)
UNEXECUTED_TEST_FLAG_RE = re.compile(
    r"(?i)(?:(?:^|[\s(])(?:--no-run|--list|--help|-h|--collect-only|--co|--dry-run)(?=$|[\s:,)])|\bnextest\s+(?:list|archive|show-config)\b)"
)
JUST_DRY_RUN_N_RE = re.compile(r"(?:^|[\s(])-n(?=$|[\s:,)])")
SKIPPABLE_TEST_CMD_RE = re.compile(r"(?i)\bjust\s+tui-e2e\b")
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
    r"|\bjust\s+[A-Za-z_][A-Za-z0-9_-]*\b"
    r"|(?:^|(?<=[\s(`\[,;]))(?:(?:ba)?sh\s+(?:\./)?|\./)?scripts/accept\.sh\b"
    r")"
)
JUST_RECIPE_HEADER_RE = re.compile(
    r"^([A-Za-z_][A-Za-z0-9_-]*)(?:\s+(.*?))?:(?!=)\s*(.*)$"
)
JUST_SHELL_PREFIX_RE = re.compile(r"^(?:then|else|elif|do|exec)\s+")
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
    has_cargo_feature_change: bool = False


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


def classify_change_types(
    files: tuple[str, ...],
    has_cargo_feature_change: bool = False,
) -> set[str]:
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
        if path in GLOBAL_FLAG_EXACT or path.startswith(GLOBAL_FLAG_PREFIXES):
            types.add("global_flag")
    if has_cargo_feature_change:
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
    clean_line = line.replace("`", "")
    if SKIPPABLE_TEST_CMD_RE.search(clean_line):
        if PASS_COUNT_RE.search(clean_line) or ZERO_FAILED_RE.search(clean_line):
            return True
        if re.search(r"(?i)(?<![-\w])passed(?![-\w])", clean_line):
            return True
        for match in FRACTION_RE.finditer(clean_line):
            num, den = int(match.group(1)), int(match.group(2))
            if num > 0 and num == den:
                return True
        return False
    if PASS_COUNT_RE.search(clean_line) or ZERO_FAILED_RE.search(clean_line) or EXIT_ZERO_RE.search(clean_line):
        return True
    if PASS_WORD_RE.search(clean_line):
        return True
    for match in FRACTION_RE.finditer(clean_line):
        num, den = int(match.group(1)), int(match.group(2))
        if num > 0 and num == den:
            return True
    return False


def _is_unexecuted_command_segment(seg: str) -> bool:
    if UNEXECUTED_TEST_FLAG_RE.search(seg):
        return True
    if re.search(r"(?i)\bjust\b", seg) and JUST_DRY_RUN_N_RE.search(seg):
        return True
    return False


def _just_recipe_runs_tests(
    recipe_name: str,
    recipes: dict[str, JustRecipe],
    visited: frozenset[str] = frozenset(),
) -> bool:
    if recipe_name in visited:
        return False
    recipe = recipes.get(recipe_name)
    if recipe is None:
        return False
    next_visited = visited | {recipe_name}
    for body_line in recipe.body:
        if body_line.startswith("#"):
            continue
        for segment in re.split(r";|&&|\|\|", body_line):
            sub_cmd = JUST_SHELL_PREFIX_RE.sub("", segment.strip()).strip()
            if sub_cmd and TEST_CMD_RE.search(sub_cmd) and not _is_unexecuted_command_segment(sub_cmd):
                return True
    return any(_just_recipe_runs_tests(dep, recipes, next_visited) for dep in recipe.deps)


def is_executed_test_command(line: str, repo_root: Path = ROOT) -> bool:
    """Return True if at least one command segment in line executes tests (not fmt/lint/--no-run)."""
    clean_line = line.replace("`", "")
    for segment in re.split(r"&&|\|\||;", clean_line):
        seg = segment.strip().lstrip("(")
        if not seg:
            continue
        if _is_unexecuted_command_segment(seg):
            continue
        if TEST_CMD_RE.search(seg):
            return True
        if re.match(r"(?i)^just\s+", seg):
            inv = _extract_just_invocation(seg)
            if inv is not None and inv[0] not in {
                "fmt",
                "lint",
                "clippy",
                "deny",
                "shear",
                "release",
                "build",
                "bench",
                "run",
                "accept-remote",
            }:
                recipes = parse_justfile(repo_root / "justfile")
                if _just_recipe_runs_tests(inv[0], recipes):
                    return True
    return False


def is_passing_command_line(line: str, repo_root: Path = ROOT) -> bool:
    return is_executed_test_command(line, repo_root=repo_root) and has_passing_result(line)


@dataclass(frozen=True)
class JustRecipe:
    name: str
    params: tuple[str, ...]
    deps: tuple[str, ...]
    body: tuple[str, ...]

    @property
    def has_variadic(self) -> bool:
        return any(p.startswith(("*", "+")) for p in self.params)


def parse_justfile(justfile_path: Path) -> dict[str, JustRecipe]:
    """Parse recipes, parameters, dependencies, and body lines from a justfile."""
    if not justfile_path.is_file():
        return {}

    recipes: dict[str, JustRecipe] = {}
    cur_name: str | None = None
    cur_params: tuple[str, ...] = ()
    cur_deps: tuple[str, ...] = ()
    cur_body: list[str] = []

    def flush() -> None:
        if cur_name is not None:
            recipes[cur_name] = JustRecipe(
                name=cur_name,
                params=cur_params,
                deps=cur_deps,
                body=tuple(cur_body),
            )

    for raw_line in justfile_path.read_text(encoding="utf-8").splitlines():
        if cur_name is not None and raw_line[:1] in (" ", "\t"):
            stripped = raw_line.strip()
            if stripped and not stripped.startswith("#"):
                cur_body.append(stripped)
            continue
        if not raw_line.strip():
            continue
        if raw_line.lstrip().startswith("#"):
            flush()
            cur_name = None
            continue
        if raw_line[:1] not in (" ", "\t"):
            flush()
            cur_name = None
            header_prefix = raw_line.split(":", 1)[0]
            if ":=" not in header_prefix:
                m = JUST_RECIPE_HEADER_RE.match(raw_line)
                if m:
                    cur_name = m.group(1)
                    params_str = (m.group(2) or "").strip()
                    deps_str = m.group(3).split("#", 1)[0].strip()
                    cur_params = tuple(params_str.split()) if params_str else ()
                    cur_deps = tuple(deps_str.split()) if deps_str else ()
                    cur_body = []

    flush()
    return recipes


def _split_tokens(cmd: str) -> list[str]:
    try:
        return shlex.split(cmd)
    except ValueError:
        return cmd.split()


def _extract_just_invocation(cmd_tail: str) -> tuple[str, list[str]] | None:
    tokens = _split_tokens(cmd_tail)
    if len(tokens) < 2 or tokens[0].lower() != "just":
        return None
    raw_recipe = tokens[1]
    if raw_recipe.startswith("-"):
        return None
    ended_with_colon = raw_recipe.endswith(":")
    recipe_name = raw_recipe.rstrip(":,")
    if not recipe_name:
        return None

    args: list[str] = []
    if ended_with_colon:
        return recipe_name, args

    idx = 2
    while idx < len(tokens):
        raw_tok = tokens[idx]
        idx += 1
        if raw_tok.startswith(("(", "[", ";", "&&", "||", "|")):
            break
        tok_colon = raw_tok.endswith(":")
        tok = raw_tok.rstrip(":,")
        if not tok:
            break
        if tok.lower() in {"pass", "passed", "ok", "exit", "rc"} or tok == "-":
            break
        if (
            tok.isdigit()
            and idx < len(tokens)
            and tokens[idx].rstrip(":,").lower() in {"passed", "failed", "skipped"}
        ):
            break
        args.append(tok)
        if tok_colon:
            break
    return recipe_name, args


def _just_recipe_runs_full_suite(
    recipe_name: str,
    args: list[str],
    recipes: dict[str, JustRecipe],
    repo_root: Path,
    visited: frozenset[str],
) -> bool:
    if recipe_name in visited:
        return False
    recipe = recipes.get(recipe_name)
    if recipe is None:
        return False
    if args and not recipe.has_variadic:
        return False

    next_visited = visited | {recipe_name}
    args_str = shlex.join(args) if args else ""

    for body_line in recipe.body:
        if body_line.startswith("#"):
            continue
        expanded = body_line
        for param in recipe.params:
            pname = param.lstrip("*+").split("=", 1)[0]
            expanded = re.sub(
                r"\{\{\s*" + re.escape(pname) + r"\s*\}\}",
                args_str,
                expanded,
            )
        for segment in re.split(r";|&&|\|\|", expanded):
            sub_cmd = JUST_SHELL_PREFIX_RE.sub("", segment.strip()).strip()
            if not sub_cmd or not FULL_SUITE_RE.search(sub_cmd):
                continue
            if _is_full_suite_command_impl(
                sub_cmd,
                repo_root=repo_root,
                recipes=recipes,
                visited=next_visited,
            ):
                return True

    for dep in recipe.deps:
        if _just_recipe_runs_full_suite(dep, [], recipes, repo_root, next_visited):
            return True

    return False


def _accept_sh_runs_full_suite(tokens: list[str]) -> bool:
    """Return True only when accept.sh is invoked without partial/skipping flags or extra args."""
    idx = 0
    if idx < len(tokens) and tokens[idx].lower() in ("sh", "bash"):
        idx += 1
    if idx >= len(tokens):
        return False
    script_tok = tokens[idx]
    idx += 1
    if script_tok.rstrip(":,`").lower() not in ("scripts/accept.sh", "./scripts/accept.sh"):
        return False
    if script_tok.endswith(":"):
        return True

    while idx < len(tokens):
        raw_tok = tokens[idx]
        idx += 1
        if raw_tok.startswith(("(", "[", ";", "&&", "||", "|")):
            break
        tok = raw_tok.rstrip(":,`")
        if not tok:
            break
        if tok.lower() in {"pass", "passed", "ok", "exit", "rc"} or tok == "-":
            break
        if (
            tok.isdigit()
            and idx < len(tokens)
            and tokens[idx].rstrip(":,").lower() in {"passed", "failed", "skipped"}
        ):
            break
        # Any flag (--steps, --allow-missing-tools, --no-git, --help, -h, etc.)
        # or positional argument disqualifies accept.sh as a full-suite run.
        return False

    return True


def _is_full_suite_command_impl(
    cmd: str,
    repo_root: Path = ROOT,
    recipes: dict[str, JustRecipe] | None = None,
    visited: frozenset[str] = frozenset(),
) -> bool:
    clean_cmd = cmd.replace("`", "")
    match = FULL_SUITE_RE.search(clean_cmd)
    if not match:
        return False

    cmd_tail = clean_cmd[match.start() :]
    matched_cmd = match.group(0).lstrip().lower()
    if matched_cmd.endswith("scripts/accept.sh"):
        return _accept_sh_runs_full_suite(_split_tokens(cmd_tail))
    if matched_cmd.startswith("just "):
        invocation = _extract_just_invocation(cmd_tail)
        if invocation is None:
            return False
        recipe_name, recipe_args = invocation
        loaded_recipes = recipes if recipes is not None else parse_justfile(repo_root / "justfile")
        return _just_recipe_runs_full_suite(
            recipe_name,
            recipe_args,
            loaded_recipes,
            repo_root,
            visited,
        )

    tokens = _split_tokens(cmd_tail)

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
    expect_run_ignored_value = False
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
        if expect_run_ignored_value:
            expect_run_ignored_value = False
            if tok.lower() not in {"default", "all"}:
                return False
            if ended_with_colon:
                break
            continue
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
        if flag_name == "--run-ignored":
            if "=" in tok:
                val = tok.split("=", 1)[1].lower()
                if val not in {"default", "all"}:
                    return False
            else:
                expect_run_ignored_value = True
        elif not tok.startswith("-"):
            # Positional test-name filter (either before or after `--`).
            return False
        elif not after_double_dash and flag_name in CARGO_VALUE_FLAGS and "=" not in tok:
            expect_flag_value = True
        if ended_with_colon:
            break

    return not expect_run_ignored_value


def is_full_suite_command_line(line: str, repo_root: Path = ROOT) -> bool:
    if not is_passing_command_line(line, repo_root=repo_root):
        return False
    return _is_full_suite_command_impl(line, repo_root=repo_root)


def is_integration_commit(message: str) -> bool:
    """Return True when the commit subject uses a merge-session integration prefix."""
    subject = message.lstrip().splitlines()[0].strip() if message.strip() else ""
    return bool(INTEGRATION_SUBJECT_RE.match(subject))


def _validate_tests_section(msg: str, repo_root: Path) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    tests_match = TESTS_HEADER_RE.search(msg)
    tests_lines: list[str] = []
    if not tests_match:
        errors.append("missing 'Tests run:' / 'Tests:' / 'Verified:' section")
        return errors, tests_lines
    tests_lines = extract_tests_lines(msg)
    bad_lines = [
        (line, reason)
        for line in tests_lines
        if (reason := has_non_passing_result(line)) is not None
    ]
    for line, reason in bad_lines:
        errors.append(f"tests section contains non-passing result ({reason}): {line}")
    if not any(is_executed_test_command(line, repo_root=repo_root) for line in tests_lines):
        errors.append("tests section missing an executed test command")
    if not any(is_passing_command_line(line, repo_root=repo_root) for line in tests_lines):
        errors.append("tests section missing an observed passing test result (e.g. passed, exit 0)")
    return errors, tests_lines


def validate_commit_evidence(commit: CommitData, repo_root: Path = ROOT) -> list[str]:
    """Return a list of violation messages; empty list means valid."""
    errors: list[str] = []
    msg = commit.message
    if is_integration_commit(msg):
        test_errors, _ = _validate_tests_section(msg, repo_root=repo_root)
        return test_errors

    change_types = classify_change_types(
        commit.files,
        has_cargo_feature_change=commit.has_cargo_feature_change,
    )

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
    test_errors, tests_lines = _validate_tests_section(msg, repo_root=repo_root)
    errors.extend(test_errors)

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
        return any(
            is_passing_command_line(line, repo_root=repo_root) and pattern.search(line)
            for line in tests_lines
        )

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
        if not any(is_full_suite_command_line(line, repo_root=repo_root) for line in tests_lines):
            errors.append(
                "global feature/config change missing passing full test suite command evidence (SPEC 3.7.1 row 16)"
            )
        if not has_category_evidence(REPLAY_RE):
            errors.append(
                "global feature/config change missing passing replay command evidence (SPEC 3.7.1 row 16)"
            )

    return errors


CARGO_FEATURE_ATTR_RE = re.compile(
    r"(?i)\b(?:default-)?features\s*=\s*(?:\[[^\]]*\]|true|false)"
)
CARGO_FEATURES_HEADER_RE = re.compile(r"^\s*\[features\]\s*(?:#.*)?$")


def _is_cargo_manifest(path: str) -> bool:
    return path == "Cargo.toml" or (path.startswith("crates/") and path.endswith("/Cargo.toml"))


def _patch_has_cargo_feature_change(patch: str) -> bool:
    in_features_section = False
    in_multiline_features = False
    minus_feats: list[str] = []
    plus_feats: list[str] = []

    def flush_hunk() -> bool:
        nonlocal minus_feats, plus_feats
        changed = sorted(minus_feats) != sorted(plus_feats)
        minus_feats = []
        plus_feats = []
        return changed

    for raw in patch.splitlines():
        if raw.startswith("@@"):
            if flush_hunk():
                return True
            in_features_section = "[features]" in raw
            in_multiline_features = False
            continue
        if raw.startswith(("--- ", "+++ ", "diff ", "index ")):
            continue
        if raw.startswith(" "):
            ctx = raw[1:]
            stripped = ctx.strip()
            if stripped.startswith("[") and stripped.endswith("]"):
                in_features_section = bool(CARGO_FEATURES_HEADER_RE.match(stripped))
                in_multiline_features = False
            elif re.search(r"\bfeatures\s*=\s*\[[^\]]*$", stripped):
                in_multiline_features = True
            elif in_multiline_features and "]" in stripped:
                in_multiline_features = False
            continue
        if raw.startswith(("-", "+")):
            sign = raw[0]
            body = raw[1:]
            stripped = body.strip()
            if CARGO_FEATURES_HEADER_RE.match(stripped) or in_features_section or in_multiline_features:
                return True
            feats = [re.sub(r"\s+", "", m.group(0)) for m in CARGO_FEATURE_ATTR_RE.finditer(body)]
            if sign == "-":
                minus_feats.extend(feats)
            else:
                plus_feats.extend(feats)
    return flush_hunk()


def _commit_diff_base_args(rev: str, repo_root: Path) -> list[str]:
    out = subprocess.check_output(
        ["git", "rev-list", "--parents", "-n", "1", rev],
        cwd=repo_root,
        text=True,
    ).strip()
    parts = out.split()
    if len(parts) > 1:
        # Compare explicitly against the first parent only (handles merge commits accurately).
        return [parts[1], rev]
    return ["--root", rev]


def _toml_feature_signature(toml_text: str | None) -> tuple[dict[str, object], dict[tuple[str, str], tuple[tuple[str, ...], object]]]:
    """Extract normalized [features] and per-dependency feature settings from a Cargo.toml."""
    if not toml_text:
        return {}, {}
    data = tomllib.loads(toml_text)
    raw_features = data.get("features")
    features: dict[str, object] = {}
    if isinstance(raw_features, dict):
        for key, val in raw_features.items():
            if isinstance(val, list) and all(isinstance(item, str) for item in val):
                features[str(key)] = tuple(sorted(val))
            else:
                features[str(key)] = val

    deps: dict[tuple[str, str], tuple[tuple[str, ...], object]] = {}

    def record_dep_table(section: str, table: object) -> None:
        if not isinstance(table, dict):
            return
        for dep_name, dep_val in table.items():
            if not isinstance(dep_val, dict):
                continue
            raw_dep_feats = dep_val.get("features")
            dep_feats = (
                tuple(sorted(str(item) for item in raw_dep_feats))
                if isinstance(raw_dep_feats, list)
                else ()
            )
            default_features = dep_val.get("default-features", True)
            if dep_feats or default_features is not True:
                deps[(section, str(dep_name))] = (dep_feats, default_features)

    for dep_kind in ("dependencies", "dev-dependencies", "build-dependencies"):
        record_dep_table(dep_kind, data.get(dep_kind))
    workspace_tbl = data.get("workspace")
    if isinstance(workspace_tbl, dict):
        record_dep_table("workspace.dependencies", workspace_tbl.get("dependencies"))
    target_tbl = data.get("target")
    if isinstance(target_tbl, dict):
        for target_cfg, target_entry in target_tbl.items():
            if isinstance(target_entry, dict):
                for dep_kind in ("dependencies", "dev-dependencies", "build-dependencies"):
                    record_dep_table(f"target.{target_cfg}.{dep_kind}", target_entry.get(dep_kind))

    return features, deps


def _git_show_optional(rev: str, path: str, repo_root: Path) -> str | None:
    proc = subprocess.run(
        ["git", "show", f"{rev}:{path}"],
        cwd=repo_root,
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout


def _manifest_files_have_feature_change(
    rev: str,
    diff_target: list[str],
    manifest_files: list[str],
    repo_root: Path,
) -> bool:
    parent_rev = None if diff_target[0] == "--root" else diff_target[0]
    fallback_files: list[str] = []
    for path in manifest_files:
        old_text = _git_show_optional(parent_rev, path, repo_root) if parent_rev else None
        new_text = _git_show_optional(rev, path, repo_root)
        try:
            if _toml_feature_signature(old_text) != _toml_feature_signature(new_text):
                return True
        except tomllib.TOMLDecodeError:
            fallback_files.append(path)

    if fallback_files:
        patch = subprocess.check_output(
            [
                "git",
                "diff-tree",
                "--no-commit-id",
                "-p",
                "-U3",
                *diff_target,
                "--",
                *fallback_files,
            ],
            cwd=repo_root,
            text=True,
        )
        return _patch_has_cargo_feature_change(patch)
    return False


def load_git_commit(rev: str, repo_root: Path = ROOT) -> CommitData:
    message = subprocess.check_output(
        ["git", "log", "-1", "--format=%B", rev],
        cwd=repo_root,
        text=True,
    )
    diff_target = _commit_diff_base_args(rev, repo_root)
    numstat = subprocess.check_output(
        [
            "git",
            "diff-tree",
            "--no-commit-id",
            "--numstat",
            "-r",
            *diff_target,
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

    manifest_files = [p for p in files if _is_cargo_manifest(p)]
    has_cargo_feature_change = False
    if manifest_files:
        has_cargo_feature_change = _manifest_files_have_feature_change(
            rev, diff_target, manifest_files, repo_root
        )

    return CommitData(
        message=message,
        files=tuple(files),
        added=added,
        deleted=deleted,
        has_cargo_feature_change=has_cargo_feature_change,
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
        errors = validate_commit_evidence(commit, repo_root=repo_root)
        change_types = sorted(
            classify_change_types(
                commit.files,
                has_cargo_feature_change=commit.has_cargo_feature_change,
            )
        )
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

    def _write_sample_justfile(self, tmp: str) -> Path:
        repo = Path(tmp)
        (repo / "justfile").write_text(
            "lint:\n"
            "    cargo clippy --workspace --all-targets -- -D warnings\n\n"
            "test *args:\n"
            "    if command -v cargo-nextest >/dev/null; then cargo nextest run --workspace {{args}}; else cargo test --workspace {{args}}; fi\n"
            "    cargo test --workspace --doc\n\n"
            "check: lint test\n\n"
            "accept:\n"
            "    #!/usr/bin/env sh\n"
            "    exec sh scripts/accept.sh\n\n"
            "live:\n"
            "    cargo test --workspace -- --ignored\n",
            encoding="utf-8",
        )
        return repo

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
        files = ("crates/mare-config/src/lib.rs",)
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
        files = ("crates/mare-config/src/lib.rs",)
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
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._write_sample_justfile(tmp)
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
                    self.assertEqual(validate_commit_evidence(good, repo_root=repo), [])

    def test_global_flag_rejects_non_full_suite_cargo_forms(self) -> None:
        files = ("crates/mare-config/src/lib.rs",)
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

    def test_global_flag_rejects_run_ignored_only_and_filtered_just(self) -> None:
        files = ("crates/mare-config/src/lib.rs",)
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._write_sample_justfile(tmp)
            rejected_cmds = (
                "- cargo nextest run --workspace --run-ignored only: PASS",
                "- cargo nextest run --workspace --run-ignored=only (5 passed)",
                "- cargo nextest run --workspace --run-ignored: PASS",
                "- cargo test --workspace -- --ignored (5 passed)",
                "- just test selected_test: PASS",
                "- just test -p mare-cli (10 passed)",
                "- just test -E 'test(foo)' (5 passed)",
                "- just test --run-ignored only (5 passed)",
                "- just test --no-run: PASS",
                "- just lint (exit 0)",
                "- just live (1 passed)",
                "- just check selected_test (100 passed)",
                "- just accept --extra (exit 0)",
                "- just unknown_recipe (100 passed)",
            )
            for cmd in rejected_cmds:
                with self.subTest(cmd=cmd):
                    bad = CommitData(
                        message=self._base_msg(
                            f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
                        ),
                        files=files,
                        added=12,
                        deleted=4,
                    )
                    errs = validate_commit_evidence(bad, repo_root=repo)
                    self.assertTrue(
                        any("full test suite" in e for e in errs),
                        f"expected full test suite rejection for {cmd!r}, got {errs}",
                    )

            accepted_cmds = (
                "- cargo nextest run --workspace --run-ignored all (500 passed)",
                "- cargo nextest run --workspace --run-ignored=default (500 passed)",
                "- just test (100 passed)",
                "- just test: PASS",
                "- just test --no-fail-fast (100 passed)",
                "- just check (100 passed)",
                "- just accept (exit 0)",
            )
            for cmd in accepted_cmds:
                with self.subTest(cmd=cmd):
                    good = CommitData(
                        message=self._base_msg(
                            f"{cmd}\n- cargo-slot test -p mare-cli replay (10 passed)"
                        ),
                        files=files,
                        added=12,
                        deleted=4,
                    )
                    self.assertEqual(validate_commit_evidence(good, repo_root=repo), [])

    def test_global_flag_rejects_partial_accept_sh(self) -> None:
        files = ("crates/mare-config/src/lib.rs",)
        rejected_cmds = (
            '- sh scripts/accept.sh --steps "cargo fmt --check": exit 0',
            "- sh scripts/accept.sh --steps nextest (exit 0)",
            "- sh scripts/accept.sh --steps=fmt,clippy (exit 0)",
            "- bash scripts/accept.sh --steps nextest (exit 0)",
            "- ./scripts/accept.sh --steps nextest (exit 0)",
            "- sh scripts/accept.sh --allow-missing-tools (exit 0)",
            "- sh scripts/accept.sh --no-git (exit 0)",
            "- sh scripts/accept.sh --help (exit 0)",
            "- sh scripts/accept.sh -h (exit 0)",
            "- bash scripts/accept.sh --allow-missing-tools --no-git (exit 0)",
            "- ./scripts/accept.sh --no-git (exit 0)",
            "- scripts/accept.sh --steps fmt (exit 0)",
        )
        for cmd in rejected_cmds:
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

        accepted_cmds = (
            "- sh scripts/accept.sh (exit 0)",
            "- bash scripts/accept.sh (exit 0)",
            "- ./scripts/accept.sh (exit 0)",
            "- sh ./scripts/accept.sh (exit 0)",
            "- sh scripts/accept.sh: PASS",
            "- scripts/accept.sh (exit 0)",
        )
        for cmd in accepted_cmds:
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

    def test_just_recipe_expansion_uses_repo_justfile(self) -> None:
        files = ("crates/mare-config/src/lib.rs",)
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "justfile").write_text(
                "custom-lint:\n"
                "    cargo clippy --workspace\n\n"
                "custom-full *args:\n"
                "    cargo test --workspace {{args}}\n",
                encoding="utf-8",
            )
            bad_lint = CommitData(
                message=self._base_msg(
                    "- just custom-lint (exit 0)\n- cargo-slot test -p mare-cli replay (10 passed)"
                ),
                files=files,
                added=12,
                deleted=4,
            )
            self.assertTrue(
                any("full test suite" in e for e in validate_commit_evidence(bad_lint, repo_root=repo))
            )

            bad_missing = CommitData(
                message=self._base_msg(
                    "- just test (100 passed)\n- cargo-slot test -p mare-cli replay (10 passed)"
                ),
                files=files,
                added=12,
                deleted=4,
            )
            self.assertTrue(
                any("full test suite" in e for e in validate_commit_evidence(bad_missing, repo_root=repo))
            )

            good_custom = CommitData(
                message=self._base_msg(
                    "- just custom-full (100 passed)\n- cargo-slot test -p mare-cli replay (10 passed)"
                ),
                files=files,
                added=12,
                deleted=4,
            )
            self.assertEqual(validate_commit_evidence(good_custom, repo_root=repo), [])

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
            files=("crates/mare-config/src/lib.rs",),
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

    def _init_git_repo(self, repo: Path) -> None:
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
        subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=repo, check=True)

    def test_counter_rejects_fmt_and_static_checks_as_only_test(self) -> None:
        cmds = (
            "- cargo fmt --all --check (exit 0)",
            "- cargo-slot fmt --check (exit 0)",
            "- cargo-slot clippy --workspace (exit 0)",
            "- cargo check --workspace (exit 0)",
            "- stylua --check crates/mare-plugin/preset (exit 0)",
            "- shellcheck scripts/accept.sh (exit 0)",
            "- just lint (exit 0)",
        )
        for cmd in cmds:
            with self.subTest(cmd=cmd):
                commit = CommitData(
                    message=(
                        "fix(core): sample\n\n"
                        "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                        f"Tests run:\n{cmd}\n\n"
                        "Net diff: +1/-1\n"
                    ),
                    files=("crates/mare-shared/src/lib.rs",),
                    added=1,
                    deleted=1,
                )
                errs = validate_commit_evidence(commit)
                self.assertTrue(errs, f"expected non-test command {cmd!r} to be rejected")

    def test_counter_rejects_no_run_for_behavior_and_categories(self) -> None:
        behavior = CommitData(
            message=(
                "fix(core): sample\n\n"
                "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                "Tests run:\n"
                "- cargo-slot test -p mare-shared --no-run (exit 0)\n\n"
                "Net diff: +1/-1\n"
            ),
            files=("crates/mare-shared/src/lib.rs",),
            added=1,
            deleted=1,
        )
        self.assertTrue(validate_commit_evidence(behavior), "expected --no-run behavior test to fail")

        provider = CommitData(
            message=self._base_msg(
                "- cargo-slot test -p mare-cli replay --no-run (exit 0)\n"
                "- cargo-slot test -p mare-cli live --no-run (exit 0)"
            ),
            files=("crates/mare-plugin/preset/plugins/provider-openai.lua",),
            added=12,
            deleted=4,
        )
        errs = validate_commit_evidence(provider)
        self.assertTrue(any("replay" in e for e in errs), errs)
        self.assertTrue(any("live" in e for e in errs), errs)

        ui = CommitData(
            message=self._base_msg("- cargo-slot test -p mare-tui snapshot --no-run (exit 0)"),
            files=("crates/mare-tui/src/editor/mod.rs",),
            added=12,
            deleted=4,
        )
        self.assertTrue(any("snapshot" in e.lower() for e in validate_commit_evidence(ui)))

        persistence = CommitData(
            message=self._base_msg("- cargo-slot test -p mare-store roundtrip --no-run (exit 0)"),
            files=("crates/mare-store/src/lib.rs",),
            added=12,
            deleted=4,
        )
        self.assertTrue(any("roundtrip" in e for e in validate_commit_evidence(persistence)))

    def test_cli_real_commit_rejects_no_run_and_fmt_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            (repo / "crates/mare-plugin/preset/plugins").mkdir(parents=True)
            target = repo / "crates/mare-plugin/preset/plugins/provider-openai.lua"
            target.write_text("-- init\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "fix(provider): no-run only\n\n"
                        "Reference: crates/mare-plugin/preset/plugins/provider-openai.lua:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-shared (5 passed, 0 failed)\n"
                        "- cargo-slot test -p mare-cli replay --no-run (exit 0)\n"
                        "- cargo-slot test -p mare-cli live --no-run (exit 0)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 1)

            (repo / "crates/mare-shared/src").mkdir(parents=True)
            (repo / "crates/mare-shared/src/lib.rs").write_text("pub fn x() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "fix(core): fmt only\n\n"
                        "Reference: crates/mare-shared/src/lib.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo fmt --all --check (exit 0)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 1)

    def test_merge_commit_loads_first_parent_diff(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            (repo / "README.md").write_text("base\n", encoding="utf-8")
            subprocess.run(["git", "add", "README.md"], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "docs: base\n\nTests: docs only\n"],
                cwd=repo,
                check=True,
            )
            subprocess.run(["git", "checkout", "-q", "-b", "feat/ui"], cwd=repo, check=True)
            (repo / "crates/mare-tui/src").mkdir(parents=True)
            (repo / "crates/mare-tui/src/widget.rs").write_text("pub fn w() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(ui): widget\n\n"
                        "Reference: crates/mare-tui/src/widget.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-tui snapshot (1 passed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            subprocess.run(["git", "checkout", "-q", "main"], cwd=repo, check=True)
            (repo / "crates/mare-store/src").mkdir(parents=True)
            (repo / "crates/mare-store/src/main_only.rs").write_text("pub fn m() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(store): main only\n\n"
                        "Reference: crates/mare-store/src/main_only.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-store roundtrip (1 passed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                [
                    "git",
                    "merge",
                    "-q",
                    "--no-ff",
                    "feat/ui",
                    "-m",
                    "merge: feat/ui\n\nTests: docs only\n",
                ],
                cwd=repo,
                check=True,
            )
            merged = load_git_commit("HEAD", repo_root=repo)
            self.assertEqual(merged.files, ("crates/mare-tui/src/widget.rs",))
            self.assertEqual((merged.added, merged.deleted), (1, 0))
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 1)

    def test_ui_classifies_binding_ui_node_and_picker_ui(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            for rel in (
                "crates/mare-binding/src/ui_node.rs",
                "crates/mare-plugin/preset/plugins/lua/session/picker_ui.lua",
            ):
                p = repo / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("-- ui\n", encoding="utf-8")
                subprocess.run(["git", "add", rel], cwd=repo, check=True)
                subprocess.run(
                    [
                        "git",
                        "commit",
                        "-q",
                        "-m",
                        (
                            f"fix(ui): {rel}\n\n"
                            f"Reference: {rel}:1\n\n"
                            "Tests run:\n"
                            "- cargo-slot test -p mare-binding (3 passed, 0 failed)\n\n"
                            "Net diff: +1/-0\n"
                        ),
                    ],
                    cwd=repo,
                    check=True,
                )
                self.assertEqual(
                    check_revs(["HEAD"], repo_root=repo),
                    1,
                    f"expected {rel} without snapshot to fail",
                )

    def test_dependency_update_not_treated_as_global_flag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            (repo / "crates/mare-shared").mkdir(parents=True)
            (repo / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (repo / "Cargo.lock").write_text("# lock\n", encoding="utf-8")
            (repo / "crates/mare-shared/Cargo.toml").write_text("[package]\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "chore(deps): bump dep\n\n"
                        "Reference: crates/mare-shared/Cargo.toml:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +3/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 0)

    def test_cargo_toml_feature_change_requires_global_flag_while_version_bump_does_not(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            (repo / "Cargo.toml").write_text(
                '[workspace.dependencies]\n'
                'serde = { version = "1.0.1", features = ["derive"] }\n'
                'serde_json = { version = "1.0", features = ["preserve_order"] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "chore: init\n\nReference: Cargo.toml:1\n\nTests run:\n- cargo-slot test --workspace (1 passed)\n- cargo-slot test -p mare-cli replay (1 passed)\n\nNet diff: +3/-0\n"],
                cwd=repo,
                check=True,
            )

            # 1. Version bump only (features unchanged) -> NOT global_flag
            (repo / "Cargo.toml").write_text(
                '[workspace.dependencies]\n'
                'serde = { version = "1.0.2", features = ["derive"] }\n'
                'serde_json = { version = "1.0", features = ["preserve_order"] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "chore(deps): bump serde version\n\n"
                        "Reference: Cargo.toml:2\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +1/-1\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 0)

            # 2. Workspace-level feature change (arbitrary_precision) -> IS global_flag
            (repo / "Cargo.toml").write_text(
                '[workspace.dependencies]\n'
                'serde = { version = "1.0.2", features = ["derive"] }\n'
                'serde_json = { version = "1.0", features = ["preserve_order", "arbitrary_precision"] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(deps): enable arbitrary_precision\n\n"
                        "Reference: Cargo.toml:3\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +1/-1\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(check_revs(["HEAD"], repo_root=repo), 1)

    def test_counter_rejects_non_test_python_just_and_nextest_subcommands(self) -> None:
        cmds = (
            "- python3 scripts/gen_options.py --check (exit 0)",
            "- python3 scripts/gen_docs.py --check (exit 0)",
            "- just bench --check (exit 0)",
            "- just test --dry-run (exit 0)",
            "- cargo nextest archive --archive-file out.tar.zst (exit 0)",
            "- cargo nextest list --workspace (exit 0)",
            "- cargo nextest run --help (exit 0)",
            "- cargo test -- --list (exit 0)",
            "- pytest --collect-only (exit 0)",
        )
        for cmd in cmds:
            with self.subTest(cmd=cmd):
                commit = CommitData(
                    message=(
                        "fix(core): sample\n\n"
                        "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                        f"Tests run:\n{cmd}\n\n"
                        "Net diff: +1/-1\n"
                    ),
                    files=("crates/mare-shared/src/lib.rs",),
                    added=1,
                    deleted=1,
                )
                errs = validate_commit_evidence(commit)
                self.assertTrue(errs, f"expected non-test command {cmd!r} to be rejected")

    def test_multiline_cargo_features_middle_edit_and_dependency_swap(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            self._init_git_repo(repo)
            (repo / "Cargo.toml").write_text(
                '[workspace]\n'
                'members = []\n\n'
                '[features]\n'
                'default = [\n'
                '    "feat-a",\n'
                '    "feat-b",\n'
                '    "feat-c",\n'
                '    "feat-d",\n'
                '    "feat-e",\n'
                ']\n\n'
                '[workspace.dependencies]\n'
                'serde_json = { version = "1.0", features = ["preserve_order"] }\n\n'
                '[workspace.dependencies.serde]\n'
                'version = "1.0.1"\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "chore: init\n\nReference: Cargo.toml:1\n\n"
                        "Tests run:\n- cargo-slot test --workspace (1 passed)\n"
                        "- cargo-slot test -p mare-cli replay (1 passed)\n\n"
                        "Net diff: +17/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )

            # 1. Adding multiline features = [...] under [workspace.dependencies.serde]
            (repo / "Cargo.toml").write_text(
                '[workspace]\n'
                'members = []\n\n'
                '[features]\n'
                'default = [\n'
                '    "feat-a",\n'
                '    "feat-b",\n'
                '    "feat-c",\n'
                '    "feat-d",\n'
                '    "feat-e",\n'
                ']\n\n'
                '[workspace.dependencies]\n'
                'serde_json = { version = "1.0", features = ["preserve_order"] }\n\n'
                '[workspace.dependencies.serde]\n'
                'version = "1.0.1"\n'
                'features = [\n'
                '    "derive",\n'
                ']\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(deps): add multiline serde features\n\nReference: Cargo.toml:18\n\n"
                        "Tests run:\n- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +3/-0\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(
                check_revs(["HEAD"], repo_root=repo),
                1,
                "expected adding multiline workspace dependency features to require global_flag evidence",
            )

            # 2. Modifying middle line of multiline [features] array outside -U3 header context
            (repo / "Cargo.toml").write_text(
                '[workspace]\n'
                'members = []\n\n'
                '[features]\n'
                'default = [\n'
                '    "feat-a",\n'
                '    "feat-b",\n'
                '    "feat-x",\n'
                '    "feat-d",\n'
                '    "feat-e",\n'
                ']\n\n'
                '[workspace.dependencies]\n'
                'serde_json = { version = "1.0", features = ["preserve_order"] }\n\n'
                '[workspace.dependencies.serde]\n'
                'version = "1.0.1"\n'
                'features = [\n'
                '    "derive",\n'
                ']\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(features): edit middle line of multiline feature\n\nReference: Cargo.toml:8\n\n"
                        "Tests run:\n- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +1/-1\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(
                check_revs(["HEAD"], repo_root=repo),
                1,
                "expected middle-line edit in multiline [features] to require global_flag evidence",
            )

            # 3. Swapping features between two dependencies in the same hunk
            (repo / "Cargo.toml").write_text(
                '[workspace]\n'
                'members = []\n\n'
                '[features]\n'
                'default = [\n'
                '    "feat-a",\n'
                '    "feat-b",\n'
                '    "feat-x",\n'
                '    "feat-d",\n'
                '    "feat-e",\n'
                ']\n\n'
                '[workspace.dependencies]\n'
                'serde_json = { version = "1.0", features = ["derive"] }\n\n'
                '[workspace.dependencies.serde]\n'
                'version = "1.0.1"\n'
                'features = [\n'
                '    "preserve_order",\n'
                ']\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat(deps): swap features between dependencies\n\nReference: Cargo.toml:14\n\n"
                        "Tests run:\n- cargo-slot test -p mare-shared (5 passed, 0 failed)\n\n"
                        "Net diff: +2/-2\n"
                    ),
                ],
                cwd=repo,
                check=True,
            )
            self.assertEqual(
                check_revs(["HEAD"], repo_root=repo),
                1,
                "expected swapping features between dependencies to require global_flag evidence",
            )

    def test_just_tui_e2e_exit_zero_without_execution_count_rejected(self) -> None:
        for bad_line in ("- just tui-e2e (exit 0)", "- just tui-e2e (skipped, exit 0)"):
            with self.subTest(line=bad_line):
                solo_commit = CommitData(
                    message=(
                        "fix(core): sample\n\n"
                        "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                        f"Tests run:\n{bad_line}\n\n"
                        "Net diff: +1/-1\n"
                    ),
                    files=("crates/mare-shared/src/lib.rs",),
                    added=1,
                    deleted=1,
                )
                errs = validate_commit_evidence(solo_commit)
                self.assertTrue(errs, f"expected {bad_line!r} alone to be rejected")

        good_commit = CommitData(
            message=(
                "fix(core): sample\n\n"
                "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                "Tests run:\n- just tui-e2e (3 passed, 0 failed)\n\n"
                "Net diff: +1/-1\n"
            ),
            files=("crates/mare-shared/src/lib.rs",),
            added=1,
            deleted=1,
        )
        self.assertEqual(validate_commit_evidence(good_commit), [])

    def test_backtick_quoted_just_recipe_and_pytest_xdist_n_accepted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "justfile").write_text(
                "default: check\n"
                "check: test\n"
                "test *args:\n"
                "    cargo nextest run --workspace {{args}}\n",
                encoding="utf-8",
            )
            for test_line in (
                "- `just default` (exit 0)",
                "- `just test` (5 passed, 0 failed)",
                "- pytest -n 2 (4 passed, 0 failed)",
            ):
                with self.subTest(line=test_line):
                    commit = CommitData(
                        message=(
                            "fix(core): sample\n\n"
                            "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                            f"Tests run:\n{test_line}\n\n"
                            "Net diff: +1/-1\n"
                        ),
                        files=("crates/mare-shared/src/lib.rs",),
                        added=1,
                        deleted=1,
                    )
                    self.assertEqual(
                        validate_commit_evidence(commit, repo_root=repo),
                        [],
                        f"expected {test_line!r} to be accepted",
                    )

            self.assertTrue(
                is_full_suite_command_line("`just default` (exit 0)", repo_root=repo),
                "expected backtick-quoted `just default` to count as full suite",
            )

            dry_run_commit = CommitData(
                message=(
                    "fix(core): sample\n\n"
                    "Reference: crates/mare-shared/src/lib.rs:10\n\n"
                    "Tests run:\n- just -n test (exit 0)\n\n"
                    "Net diff: +1/-1\n"
                ),
                files=("crates/mare-shared/src/lib.rs",),
                added=1,
                deleted=1,
            )
            self.assertTrue(
                validate_commit_evidence(dry_run_commit, repo_root=repo),
                "expected `just -n test` to be rejected as dry-run",
            )

    def test_integration_commit_prefixes_require_only_passing_tests_section(self) -> None:
        valid_subjects = (
            "fix(r27): replace output/backends-changed with spill/backends-changed",
            "chore(r29): sync schema and coverage floors",
            "test(r29): align integration tests",
            "chore(merge): sync R29 contract-schema",
            "test(merge): align R29 tests",
        )
        for subject in valid_subjects:
            with self.subTest(subject=subject):
                commit = CommitData(
                    message=f"{subject}\n\nTests: cargo-slot nextest run -p mare-cli --test all (2 passed)\n",
                    files=("crates/mare-cli/src/rpc/serve.rs",),
                    added=6,
                    deleted=11,
                )
                self.assertEqual(validate_commit_evidence(commit), [], subject)

        bad_cases = (
            "fix(r29): missing tests section\n\nsync only\n",
            "chore(r29): failed test\n\nTests: cargo nextest run --workspace (1 failed)\n",
            "test(r29): unexecuted list\n\nTests: cargo nextest list (exit 0)\n",
            "chore(merge): non-command ok\n\nTests: everything ok\n",
            "test(merge): skipped test\n\nTests: cargo test (1 passed, 1 skipped)\n",
            "chore(r31): partial fraction in Tests\n\nTests:\n- cargo-slot nextest run --workspace -> 12/13 passed\nKnown-failures: headless_pressure::resumed_stdout_preserves_required_records_and_exact_lagged_order (known-failures.toml, 2026-11-30)\n",
            "chore(r31): known-failures without Tests\n\nKnown-failures: headless_pressure::resumed_stdout_preserves_required_records_and_exact_lagged_order (known-failures.toml, 2026-11-30)\n",
        )
        for bad_msg in bad_cases:
            with self.subTest(msg=bad_msg.splitlines()[0]):
                commit = CommitData(
                    message=bad_msg,
                    files=("crates/mare-cli/tests/suite/event_registry.rs",),
                    added=1,
                    deleted=1,
                )
                self.assertTrue(validate_commit_evidence(commit), bad_msg)

        known_failure_ok_cases = (
            (
                "chore(r31): integration with inline Known-failures\n\n"
                "Tests:\n"
                "- cargo-slot nextest run -p mare-cli --test all (12/12 passed)\n"
                "Known-failures: headless_pressure::resumed_stdout_preserves_required_records_and_exact_lagged_order (known-failures.toml, 2026-11-30)\n"
            ),
            (
                "chore(r31): integration with multiline Known-failures containing non-pass tokens\n\n"
                "Tests:\n"
                "- cargo-slot nextest run --workspace -> 12/12 passed\n\n"
                "Known-failures:\n"
                "- suite::headless_pressure::resumed_stdout_preserves_required_records_and_exact_lagged_order (known-failures.toml, expires 2026-11-30, 0/1 failed)\n"
            ),
        )
        for ok_msg in known_failure_ok_cases:
            with self.subTest(msg=ok_msg.splitlines()[0]):
                commit = CommitData(
                    message=ok_msg,
                    files=("crates/mare-cli/src/rpc/serve.rs",),
                    added=1,
                    deleted=1,
                )
                self.assertEqual(validate_commit_evidence(commit), [], ok_msg)

        # Normal non-integration commits still require Reference/file:line/Net diff.
        normal_commit = CommitData(
            message="fix(core): non-integration commit\n\nTests: cargo test -p mare-shared (5 passed)\n",
            files=("crates/mare-shared/src/lib.rs",),
            added=1,
            deleted=1,
        )
        errs = validate_commit_evidence(normal_commit)
        self.assertTrue(any("Reference" in e for e in errs), errs)
        self.assertTrue(any("Net diff" in e for e in errs), errs)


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
