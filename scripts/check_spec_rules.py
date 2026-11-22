#!/usr/bin/env python3
"""Verify SPEC.md §3.7.1 rules match scripts/accept.sh steps and the current run table."""

import argparse
import pathlib
import re
import sys
import tempfile
import unittest

STEP_CALL_RE = re.compile(r'\bstep\s+"([^"]+)"')
BACKTICK_RE = re.compile(r"`([^`]+)`")
RUST_TOKENS_RE = re.compile(r'''(?P<string>(?:br|r)(?P<hash>\#*)".*?"(?P=hash)|(?:b|c)?"(?:\\.|[^"\\])*"|b?'(?:\\.|[^'\\])')|(?P<comment>//[^\n]*|/\*.*?\*/)''', re.S)
INVENTORY_TESTS = {
    "lua spec inventory": ("crates/mare-cli/tests/suite/lua_specs.rs", r"lua_spec_inventory\s*\(", "'lua_spec_inventory' test not found"),
    "replay corpus": ("crates/mare-cli/tests/suite/replay_corpus/mod.rs", r"replay_corpus_\w*\s*\(", "replay corpus tests not found"),
}


def mask_literals(text: str, tokens: re.Pattern[str]) -> str:
    return tokens.sub(lambda m: re.sub(r"[^\n]", " ", m.group()) if m.group("string") else m.group(), text)


def strip_rust_comments(text: str) -> list[str]:
    out, pos = [], 0
    while m := RUST_TOKENS_RE.search(text, pos):
        out.append(text[pos : m.start()])
        end = m.end()
        if m.group("comment") and text.startswith("/*", m.start()):
            depth, end = 1, m.start() + 2
            while depth and end < len(text):
                opening, closing = text.find("/*", end), text.find("*/", end)
                if closing < 0:
                    end = len(text)
                    break
                if 0 <= opening < closing:
                    depth, end = depth + 1, opening + 2
                else:
                    depth, end = depth - 1, closing + 2
        part = text[m.start() : end]
        out.append(re.sub(r"[^\n]", " ", part) if m.group("comment") else part)
        pos = end
    return ("".join(out) + text[pos:]).splitlines()


def strip_cn_parens(text: str) -> str:
    return re.sub(r"（[^）]*）", "", text)


def parse_markdown_row(line: str) -> list[str]:
    stripped = line.strip()
    if not (stripped.startswith("|") and stripped.endswith("|")):
        return []
    return [cell.strip() for cell in stripped[1:-1].split("|")]


def parse_milestone_status(spec_text: str, milestone: str) -> str:
    for line in spec_text.splitlines():
        cols = parse_markdown_row(line)
        if len(cols) >= 5 and cols[0] == milestone:
            return cols[4]
    return ""


def parse_371_rows(spec_text: str) -> list[dict]:
    rows: list[dict] = []
    in_section = False
    in_table = False
    for line in spec_text.splitlines():
        if line.startswith("### 3.7.1 "):
            in_section = True
            continue
        if in_section and line.startswith("##"):
            break
        if not in_section:
            continue
        cols = parse_markdown_row(line)
        if len(cols) == 5:
            if cols[0] == "#" or set(cols[0]) <= {"-"}:
                in_table = True
                continue
            if in_table and cols[0].isdigit():
                rows.append(dict(zip(("id", "rule", "means", "platform", "status"), cols)))
        elif in_table and line.strip() == "":
            break
    return rows


def parse_accept_steps(accept_text: str) -> set[str]:
    return set(STEP_CALL_RE.findall(accept_text))


def parse_run_table(table_text: str) -> dict[str, str]:
    results: dict[str, str] = {}
    for line in table_text.splitlines():
        cols = parse_markdown_row(line)
        if len(cols) >= 2:
            results[cols[0]] = cols[1]
    return results


def platform_applies(rule_platform: str, current_platform: str) -> bool:
    if rule_platform == "全部":
        return True
    if rule_platform == "—":
        return False
    parts = [p.strip().lower() for p in re.split(r"[、,]", rule_platform) if p.strip()]
    return current_platform.lower() in parts


def check_spec_rules(
    root: pathlib.Path,
    spec_rel: str = "SPEC.md",
    accept_rel: str = "scripts/accept.sh",
    table_path: pathlib.Path | None = None,
    platform: str = "linux",
    mode: str = "standard",
) -> list[str]:
    errors: list[str] = []
    spec_file = root / spec_rel
    accept_file = root / accept_rel
    if not spec_file.is_file():
        return [f"missing spec file: {spec_rel}"]
    if not accept_file.is_file():
        return [f"missing accept script: {accept_rel}"]

    spec_text = spec_file.read_text(encoding="utf-8")
    accept_text = accept_file.read_text(encoding="utf-8")
    accept_steps = parse_accept_steps(accept_text)
    rows = parse_371_rows(spec_text)
    if not rows:
        return ["failed to parse §3.7.1 rule table in SPEC.md"]

    milestone_status = parse_milestone_status(spec_text, "M11")
    pending_rows = [r["id"] for r in rows if "执行待落地" in r["status"]]
    if "已定稿" in milestone_status and pending_rows:
        errors.append(f"§3.7 M11 is marked '已定稿' while §3.7.1 still has pending rows: {', '.join(pending_rows)}")

    landed_rows = [r for r in rows if "已落地" in r["status"]]
    if not landed_rows:
        errors.append("§3.7.1 has 0 rows marked '已落地'; spec rules check cannot pass with nothing active")
        return errors

    table_results: dict[str, str] | None = None
    if table_path is not None:
        if not table_path.is_file():
            return [f"missing run table: {table_path}"]
        table_results = parse_run_table(table_path.read_text(encoding="utf-8"))

    for row in landed_rows:
        rid = row["id"]
        means = row["means"]
        if row["platform"] == "—":
            if "release.yml" in means:
                rel_wf = root / ".github" / "workflows" / "release.yml"
                if not rel_wf.is_file() or "gate:" not in rel_wf.read_text(encoding="utf-8"):
                    errors.append(f"§3.7.1 #{rid}: marked 已落地 but .github/workflows/release.yml has no gate job")
            elif "commit evidence" in means:
                ev_script = root / "scripts" / "check_commit_evidence.py"
                if not ev_script.is_file():
                    errors.append(f"§3.7.1 #{rid}: marked 已落地 but scripts/check_commit_evidence.py is missing")
                if not re.search(r'\b(?:advisory_)?step\s+"commit evidence"', accept_text):
                    errors.append(f"§3.7.1 #{rid}: 'commit evidence' step not found in {accept_rel}")
            else:
                errors.append(
                    f"§3.7.1 #{rid}: marked 已落地 with platform '—' but has no recognized enforcement check"
                )
            continue

        is_release_only = "just accept --release" in means
        step_names = BACKTICK_RE.findall(strip_cn_parens(means))
        if not step_names:
            errors.append(f"§3.7.1 #{rid}: marked 已落地 but has no backticked step name")
            continue

        for step_name in step_names:
            if step_name in INVENTORY_TESTS:
                rel, name_pattern, missing = INVENTORY_TESTS[step_name]
                source = root / rel
                text = source.read_text(encoding="utf-8") if source.is_file() else ""
                code = mask_literals("\n".join(strip_rust_comments(text)), RUST_TOKENS_RE)
                if not re.search(rf"(?m)^\s*(?:pub\s+)?(?:async\s+)?fn\s+{name_pattern}", code):
                    errors.append(f"§3.7.1 #{rid}: {missing} in {rel}")
                    continue
                if "nextest" not in accept_steps:
                    errors.append(
                        f"§3.7.1 #{rid}: 'nextest' step required for {step_name!r} not found in {accept_rel}"
                    )
                elif table_results is not None and platform_applies(row["platform"], platform):
                    res = table_results.get("nextest")
                    if res != "pass":
                        errors.append(
                            f"§3.7.1 #{rid}: step 'nextest' (for {step_name!r}) on {platform} has result {res!r} (expected 'pass')"
                        )
                continue

            if step_name in ("record", "live") and f"`{step_name}`" in means and "手动" in means:
                justfile = root / "justfile"
                if not justfile.is_file() or not re.search(
                    rf"(?m)^{re.escape(step_name)}\b[^:]*:",
                    justfile.read_text(encoding="utf-8"),
                ):
                    errors.append(
                        f"§3.7.1 #{rid}: manual recipe `{step_name}` not found in justfile"
                    )
                continue

            if step_name not in accept_steps:
                errors.append(
                    f"§3.7.1 #{rid}: step {step_name!r} not found as `step \"{step_name}\"` in {accept_rel}"
                )
                continue
            if table_results is not None and platform_applies(row["platform"], platform):
                if is_release_only and mode != "release":
                    continue
                res = table_results.get(step_name)
                if res != "pass":
                    errors.append(
                        f"§3.7.1 #{rid}: step {step_name!r} on {platform} has result {res!r} (expected 'pass')"
                    )

    return errors


class SpecRulesSelfTests(unittest.TestCase):
    def _make_tree(
        self, tmp: str, m11_status: str, row_spec: str, accept_body: str, table_body: str
    ) -> tuple[pathlib.Path, pathlib.Path]:
        root = pathlib.Path(tmp)
        (root / "scripts").mkdir(parents=True, exist_ok=True)
        (root / "scripts" / "accept.sh").write_text(accept_body, encoding="utf-8")
        spec = (
            "### 3.7 机制\n\n"
            "| ID | 机制 | 唯一真相 | 执行手段 | 审查 |\n"
            "|---|---|---|---|---|\n"
            f"| M11 | 质量 | 3.7.1 | 见下 | {m11_status} |\n\n"
            "### 3.7.1 质量基础设施（M11）\n\n"
            "| # | 规则 | 执行手段 | 平台 | 状态 |\n"
            "|---|---|---|---|---|\n"
            f"{row_spec}\n"
        )
        (root / "SPEC.md").write_text(spec, encoding="utf-8")
        table = root / "table"
        table.write_text(table_body, encoding="utf-8")
        return root, table

    def test_valid_landed_rule_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 8 | 行数 | `file size` | linux、macos | 已落地 |\n| 9 | sleep | `new sleeps` | linux | 执行待落地 |",
                'step "file size" python3 scripts/check_file_size.py\n',
                "| file size | pass | 0s |\n",
            )
            self.assertEqual(
                check_spec_rules(root, table_path=table, platform="linux"), []
            )

    def test_nonexistent_accept_step_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 8 | 行数 | `missing step` | linux | 已落地 |",
                'step "file size" true\n',
                "| file size | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("not found as" in e for e in errs), errs)

    def test_landed_rule_missing_from_run_table_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 8 | 行数 | `file size` | linux | 已落地 |",
                'step "file size" true\n',
                "| other step | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("has result None" in e for e in errs), errs)

    def test_finalized_milestone_with_pending_row_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "已定稿",
                "| 8 | 行数 | `file size` | linux | 执行待落地 |",
                'step "file size" true\n',
                "",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("已定稿" in e for e in errs), errs)

    def test_zero_landed_rules_fails(self):
        # Negative test: a table where all rows are 执行待落地 must not pass.
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 5 | 接缝 | `seam inventory` | linux、macos | 执行待落地 |\n"
                "| 8 | 行数 | `file size` | linux、macos | 执行待落地 |",
                'step "file size" true\n',
                "| file size | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("0 rows marked" in e for e in errs), errs)

    def test_landed_rule_failed_in_run_table_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 8 | 行数 | `file size` | linux、macos | 已落地 |",
                'step "file size" true\n',
                "| file size | fail | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("has result 'fail'" in e for e in errs), errs)

    def test_advisory_step_does_not_satisfy_blocking_landed_rule(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 14 | 覆盖率 | `coverage floors` | linux | 已落地 |",
                'advisory_step "coverage floors" true\n',
                "| coverage floors | warn | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("not found as" in e for e in errs), errs)

    def test_dash_platform_landed_rule_without_enforcement_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 99 | 未知 | `unknown` | — | 已落地 |",
                'step "file size" true\n',
                "",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("no recognized enforcement" in e for e in errs), errs)

    def test_commit_evidence_dash_platform_rule_enforced(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 16 | 证据 | `commit evidence`（2026-11-16 起先只提醒） | — | 已落地 |",
                'advisory_step "commit evidence" python3 scripts/check_commit_evidence.py\n',
                "",
            )
            # Missing scripts/check_commit_evidence.py must fail
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("check_commit_evidence.py" in e for e in errs), errs)
            # Present script + accept.sh invocation must pass
            (root / "scripts" / "check_commit_evidence.py").write_text("#!/usr/bin/env python3\n", encoding="utf-8")
            self.assertEqual(check_spec_rules(root, table_path=table, platform="linux"), [])

    def test_release_rule_missing_debug_seams_active_step_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 6 | 接缝 | `release tests compile`、`release seams inert`、`release faux absent`、`debug seams active`（`just accept --release`） | 全部 | 已落地 |",
                'step "release tests compile" true\n'
                'step "release seams inert" true\n'
                'step "release faux absent" true\n'
                'step "debug seams active" true\n',
                "| release tests compile | pass | 0s |\n"
                "| release seams inert | pass | 0s |\n"
                "| release faux absent | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux", mode="release")
            self.assertTrue(any("debug seams active" in e for e in errs), errs)

    def test_lua_spec_inventory_requires_test_fn_and_nextest_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 12 | Lua spec | `nextest`（`lua_specs` 测试组）、`lua spec inventory` | 全部 | 已落地 |",
                'step "nextest" true\n',
                "| nextest | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("lua_spec_inventory" in e for e in errs), errs)

            lua_specs = root / "crates" / "mare-cli" / "tests" / "suite" / "lua_specs.rs"
            lua_specs.parent.mkdir(parents=True, exist_ok=True)
            for comment in ("// fn lua_spec_inventory() {}\n", "/*\nfn lua_spec_inventory() {}\n*/\n", "/* outer /* inner */\nfn lua_spec_inventory() {}\n*/\n"):
                lua_specs.write_text(comment, encoding="utf-8")
                self.assertTrue(any("lua_spec_inventory" in e for e in check_spec_rules(root, table_path=table, platform="linux")))
            lua_specs.write_text("#[test]\npub async fn lua_spec_inventory() {}\n", encoding="utf-8")
            self.assertEqual(check_spec_rules(root, table_path=table, platform="linux"), [])

    def test_replay_corpus_and_manual_recipes_enforced(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, table = self._make_tree(
                tmp,
                "设计已审，执行待落地",
                "| 15 | 回放 | `replay corpus`（①）；`record`、`live` 手动 | 全部（①） | 已落地 |",
                'step "nextest" true\n',
                "| nextest | pass | 0s |\n",
            )
            errs = check_spec_rules(root, table_path=table, platform="linux")
            self.assertTrue(any("replay corpus tests" in e for e in errs), errs)
            self.assertTrue(any("manual recipe `record`" in e for e in errs), errs)
            self.assertTrue(any("manual recipe `live`" in e for e in errs), errs)

            replay_mod = root / "crates" / "mare-cli" / "tests" / "suite" / "replay_corpus" / "mod.rs"
            replay_mod.parent.mkdir(parents=True, exist_ok=True)
            (root / "justfile").write_text("record:\n\ttrue\nlive *args:\n\ttrue\n", encoding="utf-8")
            for comment in ("// fn replay_corpus_demo() {}\n", "/*\nfn replay_corpus_demo() {}\n*/\n", "/* outer /* inner */\nfn replay_corpus_demo() {}\n*/\n"):
                replay_mod.write_text(comment, encoding="utf-8")
                self.assertTrue(any("replay corpus tests" in e for e in check_spec_rules(root, table_path=table, platform="linux")))
            replay_mod.write_text("#[tokio::test]\npub async fn replay_corpus_demo() {}\n", encoding="utf-8")
            self.assertEqual(check_spec_rules(root, table_path=table, platform="linux"), [])

    def test_repo_real_spec_rules_pass(self):
        repo_root = pathlib.Path(__file__).resolve().parent.parent
        if not (repo_root / "SPEC.md").is_file():
            self.skipTest("repo SPEC.md not present")
        self.assertEqual(check_spec_rules(repo_root, platform="linux", mode="standard"), [])
        self.assertEqual(check_spec_rules(repo_root, platform="linux", mode="release"), [])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--spec", default="SPEC.md", help="SPEC.md path relative to root")
    parser.add_argument("--accept", default="scripts/accept.sh", help="accept.sh path relative to root")
    parser.add_argument("--table", type=pathlib.Path, help="Current run table file ($work/table)")
    parser.add_argument("--platform", default="linux", help="Current platform (linux|macos|windows)")
    parser.add_argument("--mode", default="standard", choices=("standard", "release"))
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SpecRulesSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = pathlib.Path(args.root).resolve()
    errors = check_spec_rules(
        root,
        spec_rel=args.spec,
        accept_rel=args.accept,
        table_path=args.table,
        platform=args.platform,
        mode=args.mode,
    )
    if errors:
        for err in errors:
            print(f"spec rules check failed: {err}", file=sys.stderr)
        return 1
    print("spec rules check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
