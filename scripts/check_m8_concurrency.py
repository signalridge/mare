#!/usr/bin/env python3
"""Check repo-wide M8 concurrency & duration ratchet across production Rust code.

SPEC §3.6 seventh part & §3.7 M8 require structured ownership for spawned tasks,
bounded channels, no unbudgeted production sleeps, and named `const` durations
instead of ad-hoc inline `Duration::from_*` literals in production code.

This gate enforces per-file monotonic ratchets under `.config/m8-concurrency-ratchet.toml`
across `crates/*/src/**/*.rs` (excluding `#[cfg(test)]` blocks, comments, test files,
and `const` duration definitions).
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import pathlib
import re
import sys
import tempfile
import tomllib

CATEGORIES = ("spawn", "unbounded_channel", "sleep", "inline_duration")

PATTERNS: dict[str, re.Pattern[str]] = {
    "spawn": re.compile(
        r"\btokio::(?:task::)?spawn(?:_local|_blocking)?\s*\(|\bstd::thread::spawn\s*\("
    ),
    "unbounded_channel": re.compile(r"\bunbounded_channel\b"),
    "sleep": re.compile(
        r"\btokio::time::sleep(?:_until)?\s*\(|\bstd::thread::sleep\s*\("
    ),
    "inline_duration": re.compile(
        r"\bDuration::from_(?:secs|secs_f32|secs_f64|millis|micros|nanos)\s*\("
    ),
}

CFG_TEST_RE = re.compile(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
CONST_DECL_RE = re.compile(r"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?const\b")
TEST_SEGMENT_RE = re.compile(r"(?:^|/)(?:tests?|.*_tests?)(?:/|\.rs$|_[^/]*\.rs$)")


@dataclass(frozen=True)
class Finding:
    category: str
    path: str
    observed: int
    allowed: int


def is_test_source(rel_posix: str) -> bool:
    parts = pathlib.PurePosixPath(rel_posix).parts
    # Strip leading crates/<crate>/src/
    inner = "/".join(parts[3:]) if len(parts) > 3 else rel_posix
    if TEST_SEGMENT_RE.search(inner):
        return True
    return False


def strip_line_comments_and_cfg_test(text: str) -> list[str]:
    """Return non-test production lines with `//` comments stripped."""
    lines = text.splitlines()
    out: list[str] = []
    in_block_comment = False
    i = 0
    while i < len(lines):
        raw = lines[i]
        if CFG_TEST_RE.match(raw):
            j = i + 1
            depth = 0
            started = False
            while j < len(lines):
                candidate = lines[j]
                if "{" in candidate or "}" in candidate:
                    depth += candidate.count("{") - candidate.count("}")
                    started = True
                if started and depth <= 0:
                    j += 1
                    break
                if not started and candidate.strip().endswith(";"):
                    j += 1
                    break
                j += 1
            i = j
            continue

        # Strip /* ... */ and // comments per line so commented mentions are ignored.
        cleaned_chars: list[str] = []
        idx = 0
        n = len(raw)
        while idx < n:
            if in_block_comment:
                end = raw.find("*/", idx)
                if end == -1:
                    idx = n
                    break
                in_block_comment = False
                idx = end + 2
                continue
            if raw.startswith("//", idx):
                break
            if raw.startswith("/*", idx):
                in_block_comment = True
                idx += 2
                continue
            cleaned_chars.append(raw[idx])
            idx += 1
        out.append("".join(cleaned_chars))
        i += 1
    return out


def scan_file(path: pathlib.Path) -> dict[str, int]:
    text = path.read_text(encoding="utf-8")
    lines = strip_line_comments_and_cfg_test(text)
    counts = {cat: 0 for cat in CATEGORIES}
    const_continuation = False
    for line in lines:
        stripped = line.strip()
        is_const_line = bool(CONST_DECL_RE.match(line)) or const_continuation
        for cat in CATEGORIES:
            matches = PATTERNS[cat].findall(line)
            if not matches:
                continue
            if cat == "inline_duration" and is_const_line:
                continue
            counts[cat] += len(matches)
        if CONST_DECL_RE.match(line) and ";" not in stripped:
            const_continuation = True
        elif const_continuation and ";" in stripped:
            const_continuation = False
    return {cat: n for cat, n in counts.items() if n > 0}


def collect_repo_counts(root: pathlib.Path) -> dict[str, dict[str, int]]:
    results: dict[str, dict[str, int]] = {cat: {} for cat in CATEGORIES}
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return results
    for rs_path in sorted(crates_dir.glob("*/src/**/*.rs")):
        rel = rs_path.relative_to(root).as_posix()
        if is_test_source(rel):
            continue
        file_counts = scan_file(rs_path)
        for cat, n in file_counts.items():
            results[cat][rel] = n
    return results


def format_ratchet_toml(counts: dict[str, dict[str, int]]) -> str:
    lines = [
        "# M8 concurrency & duration ratchet baseline (SPEC §3.6 seventh part, §3.7 M8).",
        "# Enforced by `scripts/check_m8_concurrency.py` in `scripts/accept.sh`.",
        "# Categories track production `crates/*/src/**/*.rs` (excluding `#[cfg(test)]`",
        "# blocks, test files, comments, and `const` Duration definitions):",
        "#   [spawn]             - tokio::spawn / tokio::task::spawn* / std::thread::spawn",
        "#   [unbounded_channel] - unbounded_channel calls",
        "#   [sleep]             - tokio::time::sleep* / std::thread::sleep calls",
        "#   [inline_duration]   - non-const inline Duration::from_* literals",
        "# Values may stay equal or decrease; new files or increases fail `just accept`.",
        "",
    ]
    for cat in CATEGORIES:
        lines.append(f"[{cat}]")
        for rel, n in sorted(counts[cat].items()):
            lines.append(f'"{rel}" = {n}')
        lines.append("")
    return "\n".join(lines)


def load_ratchet(config_path: pathlib.Path) -> dict[str, dict[str, int]]:
    data = tomllib.loads(config_path.read_text(encoding="utf-8"))
    ratchet: dict[str, dict[str, int]] = {}
    for cat in CATEGORIES:
        raw_section = data.get(cat, {})
        if not isinstance(raw_section, dict):
            raise ValueError(f"[{cat}] in {config_path} must be a table")
        parsed: dict[str, int] = {}
        for rel, val in raw_section.items():
            if not isinstance(val, int) or val < 0:
                raise ValueError(f"{cat}.{rel} in {config_path} must be a non-negative int")
            parsed[str(rel)] = val
        ratchet[cat] = parsed
    return ratchet


def compare_against_ratchet(
    observed: dict[str, dict[str, int]],
    ratchet: dict[str, dict[str, int]],
) -> tuple[list[Finding], dict[str, tuple[int, int]]]:
    findings: list[Finding] = []
    totals: dict[str, tuple[int, int]] = {}
    for cat in CATEGORIES:
        obs_map = observed.get(cat, {})
        cap_map = ratchet.get(cat, {})
        totals[cat] = (sum(obs_map.values()), sum(cap_map.values()))
        for rel, obs in sorted(obs_map.items()):
            allowed = cap_map.get(rel, 0)
            if obs > allowed:
                findings.append(Finding(cat, rel, obs, allowed))
    return findings, totals


def run_check(root: pathlib.Path, config_path: pathlib.Path) -> int:
    if not config_path.is_file():
        print(f"m8 concurrency error: missing config {config_path}", file=sys.stderr)
        return 2
    ratchet = load_ratchet(config_path)
    observed = collect_repo_counts(root)
    findings, totals = compare_against_ratchet(observed, ratchet)
    if findings:
        print("m8 concurrency check FAILED (production ratchet exceeded):", file=sys.stderr)
        for item in findings:
            print(
                f"  - [{item.category}] {item.path}: observed {item.observed} > allowed {item.allowed}",
                file=sys.stderr,
            )
        return 1
    summary = ", ".join(f"{cat}={totals[cat][0]}/{totals[cat][1]}" for cat in CATEGORIES)
    print(f"m8 concurrency: ok ({summary})")
    return 0


def run_self_test() -> int:
    with tempfile.TemporaryDirectory(prefix="mare_m8_selftest_") as tmp:
        root = pathlib.Path(tmp)
        prod = root / "crates" / "demo" / "src" / "lib.rs"
        prod.parent.mkdir(parents=True, exist_ok=True)
        cfg = root / ".config" / "m8-concurrency-ratchet.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)

        clean_src = """
const RETRY_DELAY: Duration = Duration::from_millis(250);
// tokio::spawn(async {});
pub fn ok() -> Duration { RETRY_DELAY }

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let _ = tokio::spawn(async {});
        let _ = tokio::time::sleep(Duration::from_secs(1));
    }
}
"""
        prod.write_text(clean_src, encoding="utf-8")
        cfg.write_text(format_ratchet_toml({cat: {} for cat in CATEGORIES}), encoding="utf-8")
        if run_check(root, cfg) != 0:
            print("self-test failed: clean source with const Duration & #[cfg(test)] should pass", file=sys.stderr)
            return 1

        mutations = [
            ("spawn", "pub fn bad() { tokio::spawn(async {}); }\n"),
            ("unbounded_channel", "pub fn bad() { let _ = mpsc::unbounded_channel::<u8>(); }\n"),
            ("sleep", "pub async fn bad() { tokio::time::sleep(RETRY_DELAY).await; }\n"),
            ("inline_duration", "pub fn bad() -> Duration { Duration::from_millis(42) }\n"),
        ]
        for cat, extra in mutations:
            prod.write_text(clean_src + extra, encoding="utf-8")
            rc = run_check(root, cfg)
            if rc != 1:
                print(f"self-test failed: {cat} mutation expected exit 1, got {rc}", file=sys.stderr)
                return 1

        prod.write_text(clean_src, encoding="utf-8")
        if run_check(root, cfg) != 0:
            print("self-test failed: restored clean source did not pass", file=sys.stderr)
            return 1
    print("m8 concurrency self-test: ok")
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parent.parent)
    parser.add_argument("--config", type=pathlib.Path, default=None)
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    root = args.root.resolve()
    config = args.config.resolve() if args.config else root / ".config" / "m8-concurrency-ratchet.toml"
    if args.write_baseline:
        counts = collect_repo_counts(root)
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(format_ratchet_toml(counts), encoding="utf-8")
        print(f"wrote {config}")
        return 0
    return run_check(root, config)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
