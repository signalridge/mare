#!/usr/bin/env python3
"""Check per-file line coverage against .config/coverage-floors.toml.

SPEC §3.7.1 #14 (inspired by dsh `test:coverage` per-file thresholds):
- Every Rust source file under `crates/*/src/**/*.rs` and every built-in preset
  Lua file under `crates/mare-plugin/preset/` has a line-coverage floor in
  `.config/coverage-floors.toml`.
- Any file below its floor fails.
- New files not yet listed in `.config/coverage-floors.toml` must meet the
  median of existing floors. A new file may be registered below it only with an explicit
  per-file entry in `[median_waivers]` (`"path" = "reason"`): the reason is required, the path
  must be a registered floor, and there is no wildcard or global switch.
- Floors are ratchet-only (may only increase, never decrease).

Bootstrap rule (first merge):
- When `--prev-floors` is not provided, the checker compares against
  `--git-ratchet-ref` (default `main`).
- If that base ref resolves to a valid git commit and does not yet contain
  `.config/coverage-floors.toml`, the checker enters the explicit **bootstrap**
  branch: the current commit establishes the initial baseline, all discovered
  sources must meet their declared floors (or the baseline median if unlisted),
  and subsequent commits once the base ref has the baseline can only raise or
  keep floors, never lower.
- Any non-bootstrap bypass when a base baseline exists (empty
  `--git-ratchet-ref`, nonexistent git ref, missing `--prev-floors` file, or
  pointing `--git-ratchet-ref` at an older ref without a baseline while `main`
  already has one) is rejected with exit code 1.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import tomllib
import unittest
from collections.abc import Collection
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FLOORS_PATH = REPO_ROOT / ".config" / "coverage-floors.toml"

LUAC_LINE_RE = re.compile(r"^\s*\d+\s+\[(\d+)\]\s+")
EXPECTED_LUAC_VERSION = "Lua 5.4"

# Core preset Lua files unconditionally executed during workspace/acceptance runs.
# Missing `.luacov` records for these files indicate a collection failure rather than 0% coverage.
CORE_LUA_COV_FILES: frozenset[str] = frozenset(
    {
        "crates/mare-plugin/preset/plugins/agent.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/activity.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/admission.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/inputs.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/loop.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/loop_preflight.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/loop_request.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/loop_tools.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/model_snapshot.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/outcome.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/persist.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/service.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/service_events.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/service_session.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/service_validate.lua",
        "crates/mare-plugin/preset/plugins/lua/agent/tool_exec.lua",
        "crates/mare-plugin/preset/plugins/llm.lua",
        "crates/mare-plugin/preset/plugins/lua/mare_lib.lua",
        "crates/mare-plugin/preset/plugins/lua/mare_lib/table_revision.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/api_errors.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/api_keys.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/auth_store.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/catalog.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/credentials.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/errors.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/history.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/login.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/models.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/params.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/params_api.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/params_wire.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/routes.lua",
        "crates/mare-plugin/preset/plugins/lua/llm/stream.lua",
        "crates/mare-plugin/preset/plugins/session.lua",
        "crates/mare-plugin/preset/plugins/lua/session/children.lua",
        "crates/mare-plugin/preset/plugins/lua/session/commands.lua",
        "crates/mare-plugin/preset/plugins/lua/session/compaction.lua",
        "crates/mare-plugin/preset/plugins/lua/session/fork.lua",
        "crates/mare-plugin/preset/plugins/lua/session/history.lua",
        "crates/mare-plugin/preset/plugins/lua/session/lifecycle.lua",
        "crates/mare-plugin/preset/plugins/lua/session/load_helpers.lua",
        "crates/mare-plugin/preset/plugins/lua/session/metadata.lua",
        "crates/mare-plugin/preset/plugins/lua/session/operations.lua",
        "crates/mare-plugin/preset/plugins/lua/session/pickers.lua",
        "crates/mare-plugin/preset/plugins/lua/session/queries.lua",
        "crates/mare-plugin/preset/plugins/lua/session/recorder.lua",
        "crates/mare-plugin/preset/plugins/lua/session/rewind.lua",
        "crates/mare-plugin/preset/plugins/lua/session/snapshots.lua",
        "crates/mare-plugin/preset/plugins/lua/session/startup.lua",
        "crates/mare-plugin/preset/plugins/lua/session/store.lua",
        "crates/mare-plugin/preset/plugins/lua/session/store_switch.lua",
        "crates/mare-plugin/preset/plugins/lua/session/tool_state.lua",
        "crates/mare-plugin/preset/plugins/lua/session/transition_initial.lua",
        "crates/mare-plugin/preset/plugins/lua/session/transitions.lua",
        "crates/mare-plugin/preset/plugins/commands.lua",
        "crates/mare-plugin/preset/plugins/lua/commands/availability.lua",
        "crates/mare-plugin/preset/plugins/lua/commands/builtins.lua",
        "crates/mare-plugin/preset/plugins/lua/commands/completion.lua",
        "crates/mare-plugin/preset/plugins/lua/commands/keymaps.lua",
        "crates/mare-plugin/preset/plugins/lua/commands/registry.lua",
        "crates/mare-plugin/preset/plugins/tools.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/approval.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/bash_output.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/bash_persistent.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/bash_run.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/command_tools.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/executors.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/file_guard.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/file_tools.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/nested.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/pipeline.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/prompt.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/registry.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/results.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/shell_env.lua",
        "crates/mare-plugin/preset/plugins/lua/tools/shell_tools.lua",
        "crates/mare-plugin/preset/plugins/ui.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/classify.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/images.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/input.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/presentations.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/queue_edit.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/service.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/tool_nodes.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/transcript.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/working.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/working_draw.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/working_looks.lua",
        "crates/mare-plugin/preset/keymap.lua",
        "crates/mare-plugin/preset/test.lua",
        "crates/mare-plugin/preset/ui_components.lua",
        "crates/mare-plugin/preset/ui_shell.lua",
        "crates/mare-plugin/preset/ui_prelude.lua",
    }
)

# Per-file noise margins are stored in `.config/coverage-floors.toml` under `[noise_margins]`
# based on empirically measured run-to-run spread (default 0.00% for stable files).
FLOORS_SCHEMA_VERSION = 2


def current_host_platform() -> str:
    if sys.platform.startswith("win"):
        return "windows"
    if sys.platform == "darwin":
        return "macos"
    return "linux"


def is_rust_test_file(rel_posix: str) -> bool:
    parts = rel_posix.split("/")
    name = parts[-1]
    return name == "tests.rs" or name.endswith("_tests.rs") or any(p == "tests" or p.endswith("_tests") for p in parts[:-1])


def is_tracked_source_path(rel_posix: str) -> bool:
    parts = rel_posix.split("/")
    if len(parts) >= 4 and parts[0] == "crates" and parts[2] == "src" and rel_posix.endswith(".rs"):
        return not is_rust_test_file(rel_posix)
    if len(parts) == 4 and parts[:3] == ["crates", "mare-plugin", "preset"] and rel_posix.endswith(".lua"):
        return True
    return rel_posix.startswith("crates/mare-plugin/preset/plugins/") and rel_posix.endswith(".lua")


def discover_rust_sources(repo_root: Path) -> list[str]:
    files: list[str] = []
    crates_dir = repo_root / "crates"
    if not crates_dir.is_dir():
        return files
    for crate_dir in sorted(crates_dir.iterdir()):
        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue
        for path in sorted(src_dir.rglob("*.rs")):
            rel = path.relative_to(repo_root).as_posix()
            if not is_rust_test_file(rel):
                files.append(rel)
    return files


def discover_lua_sources(repo_root: Path) -> list[str]:
    preset_dir = repo_root / "crates" / "mare-plugin" / "preset"
    if not preset_dir.is_dir():
        return []
    files: list[str] = []
    for path in sorted(preset_dir.glob("*.lua")):
        files.append(path.relative_to(repo_root).as_posix())
    plugins_dir = preset_dir / "plugins"
    if plugins_dir.is_dir():
        for path in sorted(plugins_dir.rglob("*.lua")):
            files.append(path.relative_to(repo_root).as_posix())
    return files


def discover_all_sources(repo_root: Path) -> list[str]:
    return sorted(set(discover_rust_sources(repo_root) + discover_lua_sources(repo_root)))


def parse_llvm_cov_json(json_path: Path, repo_root: Path) -> dict[str, float]:
    raw = json.loads(json_path.read_text(encoding="utf-8"))
    root_resolved = repo_root.resolve()
    result: dict[str, float] = {}
    for entry in raw.get("data", []):
        for file_entry in entry.get("files", []):
            filename = file_entry.get("filename", "")
            if not filename:
                continue
            p = Path(filename)
            try:
                rel = p.resolve().relative_to(root_resolved).as_posix()
            except ValueError:
                # Fallback for non-existent paths in unit tests or different mount prefixes
                norm = filename.replace("\\", "/")
                marker = "/crates/"
                idx = norm.find(marker)
                if idx == -1:
                    continue
                rel = norm[idx + 1 :]
            if not (rel.startswith("crates/") and "/src/" in rel and rel.endswith(".rs")):
                continue
            lines = file_entry.get("summary", {}).get("lines", {})
            count = int(lines.get("count", 0))
            covered = int(lines.get("covered", 0))
            pct = 100.0 if count == 0 else (100.0 * covered / count)
            result[rel] = pct
    return result


def require_luac(luac_bin: str | None = None) -> str:
    luac = luac_bin if luac_bin is not None else (os.environ.get("MARE_LUAC") or shutil.which("luac"))
    if not luac:
        raise RuntimeError(
            "luac (Lua 5.4) is required for Lua coverage line counting; refusing heuristic fallback"
        )
    try:
        proc = subprocess.run([luac, "-v"], capture_output=True, text=True, check=False)
    except OSError as exc:
        raise RuntimeError(f"failed to execute luac {luac!r}: {exc}") from exc
    version_out = f"{proc.stdout}\n{proc.stderr}".strip()
    if proc.returncode != 0 or EXPECTED_LUAC_VERSION not in version_out:
        raise RuntimeError(
            f"unsupported luac {luac!r} (expected {EXPECTED_LUAC_VERSION}, rc={proc.returncode}): {version_out!r}"
        )
    return luac


def lua_executable_lines(path: Path, luac_bin: str | None = None, *, validated: bool = False) -> set[int]:
    luac = luac_bin if (validated and luac_bin) else require_luac(luac_bin)
    proc = subprocess.run(
        [luac, "-l", "-p", str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"luac failed on {path} (exit {proc.returncode}): {proc.stderr.strip()}")
    lines: set[int] = set()
    for row in proc.stdout.splitlines():
        m = LUAC_LINE_RE.match(row)
        if m:
            ln = int(m.group(1))
            if ln > 0:
                lines.add(ln)
    return lines


def parse_lua_cov_dir(
    lua_cov_dir: Path,
    repo_root: Path,
    lua_files: list[str],
    luac_bin: str | None = None,
    required_files: Collection[str] | None = None,
) -> dict[str, float]:
    """Parse `.luacov` line-hit files and fail if required Lua coverage records are missing."""
    luac = require_luac(luac_bin)
    records_by_file: dict[str, list[set[int]]] = {}
    invalid_records: set[str] = set()
    cov_files = sorted(lua_cov_dir.glob("*.luacov")) if lua_cov_dir.is_dir() else []
    for cov_file in cov_files:
        file_has_records = False
        for line in cov_file.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            file_has_records = True
            parts = line.split("\t", 1)
            if len(parts) != 2:
                invalid_records.add(f"{cov_file.name}:<missing tab>")
                continue
            rel_path, nums_str = parts
            if not rel_path.strip():
                invalid_records.add(f"{cov_file.name}:<empty path>")
                continue
            segments = [raw.strip() for raw in nums_str.split(",")]
            if not nums_str.strip() or any(not (seg.isdigit() and int(seg) > 0) for seg in segments):
                invalid_records.add(rel_path)
                continue
            records_by_file.setdefault(rel_path, []).append({int(seg) for seg in segments})
        if not file_has_records:
            invalid_records.add(f"{cov_file.name}:<empty file>")

    if invalid_records:
        raise RuntimeError(
            f"invalid or empty Lua coverage records in {lua_cov_dir}: "
            f"{', '.join(sorted(invalid_records))}; refusing to silently establish 0% floors"
        )

    if lua_files and (not cov_files or not records_by_file):
        raise RuntimeError(
            f"no Lua coverage records found in {lua_cov_dir}; refusing to silently establish 0% floors"
        )

    effective_required = (set(required_files) if required_files is not None else set()) | (
        set(lua_files) & CORE_LUA_COV_FILES
    )
    missing_required: list[str] = []
    unmatched_required: list[str] = []
    result: dict[str, float] = {}
    for rel in lua_files:
        abs_path = repo_root / rel
        exec_lines = lua_executable_lines(abs_path, luac_bin=luac, validated=True)
        if not exec_lines:
            result[rel] = 100.0
            continue
        file_records = records_by_file.get(rel, [])
        if rel in effective_required:
            if not file_records:
                missing_required.append(rel)
                continue
            if any(not (rec_lines & exec_lines) for rec_lines in file_records):
                unmatched_required.append(rel)
                continue
            cov_lines = set().union(*file_records) & exec_lines
        else:
            cov_lines = (set().union(*file_records) if file_records else set()) & exec_lines
        result[rel] = 100.0 * len(cov_lines) / len(exec_lines)
    if unmatched_required:
        raise RuntimeError(
            f"Lua coverage records have no executable hit lines for required files in {lua_cov_dir}: "
            f"{', '.join(unmatched_required)}; refusing to silently establish 0% floors"
        )
    if missing_required:
        raise RuntimeError(
            f"missing Lua coverage records for required files in {lua_cov_dir}: "
            f"{', '.join(missing_required)}; refusing to silently establish 0% floors"
        )
    return result


def load_floors_version(floors_path: Path) -> int:
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    return int(data.get("meta", {}).get("version", 1))


def load_floors(floors_path: Path) -> dict[str, float]:
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    raw_files = data.get("files", {})
    return {str(k): float(v) for k, v in raw_files.items()}


def load_platform_exceptions(floors_path: Path) -> dict[str, str]:
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    raw_exceptions = data.get("platform_exceptions", {})
    return {str(k): str(v).strip().lower() for k, v in raw_exceptions.items()}


def load_noise_margins(floors_path: Path) -> dict[str, float]:
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    raw_margins = data.get("noise_margins", {})
    return {str(k): max(0.0, float(v)) for k, v in raw_margins.items()}


def load_median_waivers(floors_path: Path) -> dict[str, object]:
    """The `[median_waivers]` table as written: values are checked, not converted, so a
    non-string (`false`, `[]`, a number) cannot pass for a reason."""
    data = tomllib.loads(floors_path.read_text(encoding="utf-8"))
    raw = data.get("median_waivers", {})
    return {str(k): v for k, v in raw.items()}


def check_median_waivers(waivers: dict[str, object], floors: dict[str, float]) -> list[str]:
    """Each waiver names one registered file and says why (a TOML string, non-blank); no
    patterns, no blanket waiver."""
    errors: list[str] = []
    for path, reason in sorted(waivers.items()):
        if any(c in path for c in "*?[]") or not path.strip():
            errors.append(f"median_waivers: {path!r} is not one file (patterns are not allowed)")
        elif path not in floors:
            errors.append(f"median_waivers: {path} has no registered floor")
        if not isinstance(reason, str) or not reason.strip():
            errors.append(f"median_waivers: {path} has no reason (a non-blank string is required)")
    return errors


def is_platform_exempt(
    path: str,
    platform_exceptions: dict[str, str] | None,
    host_platform: str | None = None,
) -> bool:
    if not platform_exceptions:
        return False
    target = platform_exceptions.get(path)
    if not target:
        return False
    effective_host = current_host_platform() if host_platform is None else host_platform
    return target != effective_host


def compute_median_floor(floors: dict[str, float]) -> float:
    if not floors:
        return 0.0
    return float(statistics.median(floors.values()))


def check_completeness(floors: dict[str, float], all_sources: list[str]) -> list[str]:
    return [
        f"completeness: {path} is not registered in floors (every tracked source file must be registered)"
        for path in all_sources
        if path not in floors
    ]


def check_ratchet(
    current_floors: dict[str, float],
    prev_floors: dict[str, float],
    existing_sources: set[str] | None = None,
    prev_sources: set[str] | None = None,
    platform_exceptions: dict[str, str] | None = None,
    host_platform: str | None = None,
    noise_margins: dict[str, float] | None = None,
    prev_noise_margins: dict[str, float] | None = None,
    median_waivers: dict[str, object] | None = None,
) -> list[str]:
    errors: list[str] = []
    for path, prev_val in sorted(prev_floors.items()):
        if existing_sources is not None and path not in existing_sources:
            continue
        if path not in current_floors:
            errors.append(f"ratchet: {path} removed from floors while still present in repo (was {prev_val:.2f}%)")
        elif current_floors[path] + 1e-9 < prev_val:
            errors.append(f"ratchet: {path} floor decreased from {prev_val:.2f}% to {current_floors[path]:.2f}%")
    if prev_noise_margins is not None and noise_margins is not None:
        for path, curr_margin in sorted(noise_margins.items()):
            if existing_sources is not None and path not in existing_sources:
                continue
            prev_margin = prev_noise_margins.get(path, 0.0)
            if curr_margin > prev_margin + 1e-9:
                errors.append(
                    f"ratchet: {path} noise_margin increased from {prev_margin:.2f}% to {curr_margin:.2f}%"
                )
    baseline_median = compute_median_floor(prev_floors)
    if existing_sources is not None:
        for path in sorted(existing_sources):
            if path not in current_floors and path not in prev_floors:
                errors.append(
                    f"ratchet: new file {path} is not registered in floors "
                    f"(must register at least baseline median {baseline_median:.2f}%)"
                )
    for path, curr_val in sorted(current_floors.items()):
        if path in prev_floors:
            continue
        if prev_sources is not None and path in prev_sources:
            continue
        if existing_sources is not None and path not in existing_sources:
            continue
        if is_platform_exempt(path, platform_exceptions, host_platform):
            continue
        if path in (median_waivers or {}):
            continue
        if curr_val + 1e-9 < baseline_median:
            errors.append(
                f"ratchet: new file {path} floor {curr_val:.2f}% is below baseline median {baseline_median:.2f}%"
            )
    return errors


def check_coverage(
    measured: dict[str, float],
    floors: dict[str, float],
    all_sources: list[str],
    prev_floors: dict[str, float] | None = None,
    prev_sources: set[str] | None = None,
    noise_margins: dict[str, float] | None = None,
    platform_exceptions: dict[str, str] | None = None,
    host_platform: str | None = None,
    median_waivers: dict[str, object] | None = None,
) -> tuple[list[str], float]:
    median_floor = compute_median_floor(prev_floors if prev_floors is not None else floors)
    failures: list[str] = []
    for path in all_sources:
        actual = measured.get(path, 0.0)
        is_new_against_baseline = (
            prev_floors is not None
            and path not in prev_floors
            and (prev_sources is None or path not in prev_sources)
        )
        if is_platform_exempt(path, platform_exceptions, host_platform):
            required = floors.get(path, 0.0)
            kind = "platform-exception floor"
        elif is_new_against_baseline:
            registered = floors.get(path)
            if registered is not None and registered + 1e-9 >= median_floor:
                required = registered
                kind = "floor"
            elif registered is not None and path in (median_waivers or {}):
                required = registered
                kind = "floor, median waiver"
            else:
                required = median_floor
                kind = "new-file median"
        elif path in floors:
            required = floors[path]
            kind = "floor"
        else:
            required = median_floor
            kind = "new-file median"
        margin = (noise_margins or {}).get(path, 0.0)
        if actual + margin + 1e-6 < required:
            failures.append(f"{path}: {actual:.2f}% < {required:.2f}% ({kind})")
    return failures, median_floor


def toml_basic_string(text: str) -> str:
    """`text` as a TOML basic string: quote, backslash and every control character except tab
    escaped (TOML 1.0 basic strings), so any valid reason — multi-line included — reads back
    unchanged."""
    out = ['"']
    for ch in text:
        code = ord(ch)
        if ch == '"':
            out.append('\\"')
        elif ch == "\\":
            out.append("\\\\")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        elif code < 0x20 or code == 0x7F:
            out.append(f"\\u{code:04X}")
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


def write_floors_toml(
    floors_path: Path,
    floors: dict[str, float],
    platform_exceptions: dict[str, str] | None = None,
    noise_margins: dict[str, float] | None = None,
    median_waivers: dict[str, object] | None = None,
) -> None:
    lines = [
        "# Per-file line coverage floors (percentage, 0.0..=100.0).",
        "# Ratchet only: floors may only increase, never decrease.",
        "# New files not listed here default to the current median floor.",
        "",
        "[meta]",
        f"version = {FLOORS_SCHEMA_VERSION}",
    ]
    if platform_exceptions:
        lines.extend(["", "[platform_exceptions]"])
        for path in sorted(platform_exceptions):
            lines.append(f'"{path}" = "{platform_exceptions[path]}"')
    non_zero_margins = {k: v for k, v in (noise_margins or {}).items() if v > 0.0}
    if non_zero_margins:
        lines.extend(["", "[noise_margins]"])
        for path in sorted(non_zero_margins):
            lines.append(f'"{path}" = {non_zero_margins[path]:.2f}')
    if median_waivers:
        lines.extend(["", "[median_waivers]"])
        for path in sorted(median_waivers):
            reason = median_waivers[path]
            if not isinstance(reason, str) or not reason.strip():
                raise ValueError(f"median_waivers: {path} has no reason (a non-blank string is required)")
            lines.append(f'"{path}" = {toml_basic_string(reason)}')
    lines.extend(["", "[files]"])
    for path in sorted(floors):
        val = math.floor(floors[path] * 100.0) / 100.0
        lines.append(f'"{path}" = {val:.2f}')
    lines.append("")
    floors_path.parent.mkdir(parents=True, exist_ok=True)
    floors_path.write_text("\n".join(lines), encoding="utf-8")


def run_live_measurement(repo_root: Path, *, ignore_run_fail: bool = False) -> tuple[dict[str, float], list[str]]:
    cargo_bin = os.environ.get("MARE_CARGO", "cargo")
    all_sources = discover_all_sources(repo_root)
    lua_sources = discover_lua_sources(repo_root)
    with tempfile.TemporaryDirectory(prefix="mare-cov-") as tmp:
        tmp_path = Path(tmp)
        lua_cov_dir = tmp_path / "luacov"
        lua_cov_dir.mkdir()
        cov_json = tmp_path / "llvm-cov.json"
        env = dict(os.environ)
        env["MARE_LUA_COV_DIR"] = str(lua_cov_dir)
        cmd = [
            cargo_bin,
            "llvm-cov",
            "nextest",
            "--workspace",
            "--ignore-run-fail" if ignore_run_fail else "--no-fail-fast",
            "--json",
            "--summary-only",
            "--output-path",
            str(cov_json),
        ]
        proc = subprocess.run(cmd, cwd=repo_root, env=env, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"cargo llvm-cov failed with exit code {proc.returncode}")
        measured = parse_llvm_cov_json(cov_json, repo_root)
        measured.update(parse_lua_cov_dir(lua_cov_dir, repo_root, lua_sources))
        return measured, all_sources


def git_resolve_commit(repo_root: Path, git_ref: str) -> str | None:
    proc = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{git_ref}^{{commit}}"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout.strip()


def git_ref_exists(repo_root: Path, git_ref: str) -> bool:
    return git_resolve_commit(repo_root, git_ref) is not None


def git_has_uncommitted_diff(repo_root: Path, rel_path: str) -> bool:
    proc = subprocess.run(
        ["git", "status", "--porcelain", "--", rel_path],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    return bool(proc.stdout.strip())


def git_show_floors_data(repo_root: Path, git_ref: str, rel_path: str) -> dict | None:
    proc = subprocess.run(
        ["git", "show", f"{git_ref}:{rel_path}"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return tomllib.loads(proc.stdout)


def git_show_floors(repo_root: Path, git_ref: str, rel_path: str) -> dict[str, float] | None:
    data = git_show_floors_data(repo_root, git_ref, rel_path)
    if data is None:
        return None
    return {str(k): float(v) for k, v in data.get("files", {}).items()}


def git_list_sources(repo_root: Path, git_ref: str) -> set[str]:
    proc = subprocess.run(
        ["git", "ls-tree", "-r", "--name-only", git_ref, "--", "crates"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return set()
    return {line.strip() for line in proc.stdout.splitlines() if line.strip() and is_tracked_source_path(line.strip())}


def git_history_had_v2(repo_root: Path, git_ref: str, rel_path: str) -> bool:
    proc = subprocess.run(
        ["git", "log", "--format=%H", git_ref, "--", rel_path],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return False
    for sha in proc.stdout.splitlines():
        sha = sha.strip()
        if not sha:
            continue
        data = git_show_floors_data(repo_root, sha, rel_path)
        if data is not None and int(data.get("meta", {}).get("version", 1)) >= 2:
            return True
    return False


def resolve_prev_floors(
    repo_root: Path,
    floors_path: Path,
    prev_floors_path: Path | None,
    git_ratchet_ref: str,
) -> tuple[dict[str, float] | None, str, str | None]:
    """Resolve the prior baseline for ratchet checks, or enter explicit bootstrap mode."""
    if prev_floors_path is not None:
        if not prev_floors_path.exists():
            raise ValueError(f"previous floors file missing: {prev_floors_path}")
        prev_version = load_floors_version(prev_floors_path)
        curr_version = load_floors_version(floors_path) if floors_path.exists() else prev_version
        if curr_version < prev_version:
            raise ValueError(
                f"coverage floors version downgrade rejected: {prev_version} -> {curr_version}"
            )
        return load_floors(prev_floors_path), f"ratchet (prev-floors: {prev_floors_path})", None

    ref = git_ratchet_ref.strip()
    if not ref:
        raise ValueError("ratchet ref is empty; non-bootstrap bypass is not allowed without --prev-floors")
    ref_sha = git_resolve_commit(repo_root, ref)
    if ref_sha is None:
        raise ValueError(f"ratchet git ref {ref!r} does not exist; cannot verify baseline")

    try:
        rel_floors = floors_path.resolve().relative_to(repo_root.resolve()).as_posix()
    except ValueError as exc:
        raise ValueError(
            f"floors path {floors_path} is outside repo root {repo_root}; cannot resolve git baseline"
        ) from exc

    effective_ref = ref
    head_sha = git_resolve_commit(repo_root, "HEAD")
    if head_sha is not None and ref_sha == head_sha and not git_has_uncommitted_diff(repo_root, rel_floors):
        parent_ref = f"{ref}^1"
        if git_ref_exists(repo_root, parent_ref):
            effective_ref = parent_ref
        else:
            return None, f"bootstrap (root commit at {ref}; establishing initial baseline)", None

    prev_data = git_show_floors_data(repo_root, effective_ref, rel_path=rel_floors)
    if prev_data is not None:
        prev_version = int(prev_data.get("meta", {}).get("version", 1))
        curr_version = load_floors_version(floors_path) if floors_path.exists() else prev_version
        if curr_version < prev_version:
            raise ValueError(
                f"coverage floors version downgrade rejected: {prev_version} -> {curr_version}"
            )
        if curr_version > FLOORS_SCHEMA_VERSION or prev_version < 1:
            raise ValueError(
                f"unsupported coverage floors schema version transition: {prev_version} -> {curr_version}"
            )
        if prev_version == 1 and curr_version == 2:
            if ref != "main" and git_ref_exists(repo_root, "main"):
                main_data = git_show_floors_data(repo_root, "main", rel_path=rel_floors)
                if main_data is not None and int(main_data.get("meta", {}).get("version", 1)) >= 2:
                    raise ValueError(
                        "re-bootstrap rejected: 'main' already has v2 baseline"
                    )
            if git_history_had_v2(repo_root, effective_ref, rel_floors):
                raise ValueError(
                    f"re-bootstrap rejected: {effective_ref} history already contained a v2 baseline"
                )
            return (
                None,
                f"re-bootstrap ({effective_ref}:{rel_floors} v1 -> v2; full baseline reset)",
                effective_ref,
            )
        prev_floors = {str(k): float(v) for k, v in prev_data.get("files", {}).items()}
        return prev_floors, f"ratchet ({effective_ref}:{rel_floors})", effective_ref

    if (
        effective_ref == ref
        and ref != "main"
        and git_ref_exists(repo_root, "main")
        and git_show_floors(repo_root, "main", rel_floors) is not None
    ):
        raise ValueError(
            f"non-bootstrap bypass rejected: {ref!r} has no {rel_floors}, but 'main' already has a baseline"
        )

    # Bootstrap branch: base ref exists and has no baseline file yet.
    return None, f"bootstrap (no baseline at {effective_ref}:{rel_floors}; establishing initial baseline)", effective_ref


class CoverageFloorsSelfTests(unittest.TestCase):
    def test_baseline_passes(self) -> None:
        floors = {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 80.0}
        measured = {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 92.5}
        failures, median = check_coverage(measured, floors, sorted(floors))
        self.assertEqual(failures, [])
        self.assertAlmostEqual(median, 65.0)

    def test_below_floor_fails(self) -> None:
        floors = {"crates/a/src/lib.rs": 70.0, "crates/b/src/lib.rs": 80.0}
        measured = {"crates/a/src/lib.rs": 69.5, "crates/b/src/lib.rs": 85.0}
        failures, _ = check_coverage(measured, floors, sorted(floors))
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/a/src/lib.rs: 69.50% < 70.00% (floor)", failures[0])

    def test_new_file_below_median_fails_and_above_passes(self) -> None:
        floors = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
        }
        all_sources = sorted(list(floors) + ["crates/d/src/new.rs"])
        # Median is 60.0; 55.0 must fail.
        measured_fail = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
            "crates/d/src/new.rs": 55.0,
        }
        failures, median = check_coverage(measured_fail, floors, all_sources)
        self.assertAlmostEqual(median, 60.0)
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/d/src/new.rs: 55.00% < 60.00% (new-file median)", failures[0])

        # 60.0 meets median and must pass.
        measured_pass = dict(measured_fail, **{"crates/d/src/new.rs": 60.0})
        failures_ok, _ = check_coverage(measured_pass, floors, all_sources)
        self.assertEqual(failures_ok, [])

    def test_ratchet_rejects_lowered_floor(self) -> None:
        prev = {"crates/a/src/lib.rs": 75.0, "crates/b/src/lib.rs": 50.0}
        curr_bad = {"crates/a/src/lib.rs": 74.0, "crates/b/src/lib.rs": 55.0}
        errors = check_ratchet(curr_bad, prev, existing_sources=set(prev))
        self.assertEqual(len(errors), 1)
        self.assertIn("decreased from 75.00% to 74.00%", errors[0])

        curr_ok = {"crates/a/src/lib.rs": 75.0, "crates/b/src/lib.rs": 55.0}
        self.assertEqual(check_ratchet(curr_ok, prev, existing_sources=set(prev)), [])

    def test_new_file_registered_below_median_rejected(self) -> None:
        prev = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
        }
        all_sources = sorted(list(prev) + ["crates/d/src/new.rs"])

        # Registering 0% or any value below baseline median (60.0%) must be rejected by ratchet.
        for low_floor in (0.0, 55.0):
            curr_bad = dict(prev, **{"crates/d/src/new.rs": low_floor})
            errors = check_ratchet(curr_bad, prev, existing_sources=set(all_sources))
            self.assertEqual(len(errors), 1)
            self.assertIn("crates/d/src/new.rs", errors[0])
            self.assertIn("below baseline median 60.00%", errors[0])

        # Effective floor in check_coverage must also remain at least baseline median (60.0%).
        curr_zero = dict(prev, **{"crates/d/src/new.rs": 0.0})
        measured_low = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
            "crates/d/src/new.rs": 10.0,
        }
        failures, median = check_coverage(measured_low, curr_zero, all_sources, prev_floors=prev)
        self.assertAlmostEqual(median, 60.0)
        self.assertEqual(len(failures), 1)
        self.assertIn("crates/d/src/new.rs: 10.00% < 60.00% (new-file median)", failures[0])

        # Registering >= baseline median and meeting it passes.
        curr_ok = dict(prev, **{"crates/d/src/new.rs": 65.0})
        measured_ok = dict(measured_low, **{"crates/d/src/new.rs": 65.0})
        self.assertEqual(check_ratchet(curr_ok, prev, existing_sources=set(all_sources)), [])
        failures_ok, _ = check_coverage(measured_ok, curr_ok, all_sources, prev_floors=prev)
        self.assertEqual(failures_ok, [])

    def test_median_waiver_is_per_file_and_needs_a_reason(self) -> None:
        prev = {"crates/a/src/lib.rs": 40.0, "crates/b/src/lib.rs": 60.0, "crates/c/src/lib.rs": 80.0}
        all_sources = sorted(prev) + ["crates/d/src/new.rs", "crates/e/src/new.rs"]
        curr = dict(prev, **{"crates/d/src/new.rs": 30.0, "crates/e/src/new.rs": 30.0})
        measured = {**{p: 90.0 for p in prev}, "crates/d/src/new.rs": 31.0, "crates/e/src/new.rs": 31.0}
        waivers = {"crates/d/src/new.rs": "reverse-request paths have no caller yet"}
        # the waived file is held to its own registered floor; the other new file still to the median
        errors = check_ratchet(curr, prev, existing_sources=set(all_sources), median_waivers=waivers)
        self.assertEqual(errors, ["ratchet: new file crates/e/src/new.rs floor 30.00% is below baseline median 60.00%"])
        failures, _ = check_coverage(measured, curr, all_sources, prev_floors=prev, median_waivers=waivers)
        self.assertEqual(failures, ["crates/e/src/new.rs: 31.00% < 60.00% (new-file median)"])
        # a waived file below its own floor still fails
        low = dict(measured, **{"crates/d/src/new.rs": 29.0})
        failures, _ = check_coverage(low, curr, all_sources, prev_floors=prev, median_waivers=waivers)
        self.assertIn("crates/d/src/new.rs: 29.00% < 30.00% (floor, median waiver)", failures)
        # no reason, an unregistered path, a pattern: refused
        self.assertEqual(
            check_median_waivers({"crates/d/src/new.rs": " ", "crates/x/src/none.rs": "r", "crates/*/src/*.rs": "r"}, curr),
            [
                "median_waivers: 'crates/*/src/*.rs' is not one file (patterns are not allowed)",
                "median_waivers: crates/d/src/new.rs has no reason (a non-blank string is required)",
                "median_waivers: crates/x/src/none.rs has no registered floor",
            ],
        )

    def test_median_waiver_reason_must_be_a_non_blank_string_in_the_floors_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            floors_path = Path(tmp) / "coverage-floors.toml"
            floors_path.write_text(
                "[meta]\nversion = 2\n\n[median_waivers]\n"
                '"crates/a/src/a.rs" = false\n"crates/b/src/b.rs" = []\n"crates/c/src/c.rs" = "  "\n'
                '"crates/d/src/d.rs" = "no caller exercises the reverse-request path yet"\n\n[files]\n'
                '"crates/a/src/a.rs" = 10.0\n"crates/b/src/b.rs" = 10.0\n"crates/c/src/c.rs" = 10.0\n'
                '"crates/d/src/d.rs" = 10.0\n',
                encoding="utf-8",
            )
            errors = check_median_waivers(load_median_waivers(floors_path), load_floors(floors_path))
        self.assertEqual(
            errors,
            [
                f"median_waivers: crates/{c}/src/{c}.rs has no reason (a non-blank string is required)"
                for c in ("a", "b", "c")
            ],
        )

    def test_write_floors_round_trips_waiver_reasons_and_refuses_invalid_ones(self) -> None:
        reasons = {
            "crates/a/src/a.rs": "plain reason",
            "crates/b/src/b.rs": 'quote " and backslash \\ and tab\tinside',
            "crates/c/src/c.rs": "first line\nsecond line\r\nthird \u007f del",
        }
        floors = {p: 10.0 for p in reasons}
        with tempfile.TemporaryDirectory() as tmp:
            floors_path = Path(tmp) / "coverage-floors.toml"
            write_floors_toml(floors_path, floors, median_waivers=reasons)
            # read back through the config-reading entry point: same reasons, valid file
            self.assertEqual(load_median_waivers(floors_path), reasons)
            self.assertEqual(check_median_waivers(load_median_waivers(floors_path), load_floors(floors_path)), [])
            # write back what was read: unchanged again
            write_floors_toml(floors_path, load_floors(floors_path), median_waivers=load_median_waivers(floors_path))
            self.assertEqual(load_median_waivers(floors_path), reasons)
            # a non-string or blank reason is never written back as a string
            for bad in (False, [], "  "):
                with self.assertRaises(ValueError):
                    write_floors_toml(floors_path, floors, median_waivers={"crates/a/src/a.rs": bad})

    def test_parse_llvm_cov_json_and_luacov(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lua_file = root / "crates" / "mare-plugin" / "preset" / "demo.lua"
            lua_file.parent.mkdir(parents=True)
            lua_file.write_text("local x = 1\nlocal y = 2\nreturn x + y\n", encoding="utf-8")

            cov_dir = root / "luacov"
            cov_dir.mkdir()
            (cov_dir / "1-0.luacov").write_text(
                "crates/mare-plugin/preset/demo.lua\t1,2\n", encoding="utf-8"
            )
            lua_cov = parse_lua_cov_dir(cov_dir, root, ["crates/mare-plugin/preset/demo.lua"])
            self.assertAlmostEqual(lua_cov["crates/mare-plugin/preset/demo.lua"], 200.0 / 3.0, places=2)

            rs_file = root / "crates" / "mare-config" / "src" / "lib.rs"
            rs_file.parent.mkdir(parents=True)
            rs_file.write_text("pub fn f() {}\n", encoding="utf-8")
            cov_json = root / "cov.json"
            cov_json.write_text(
                json.dumps(
                    {
                        "data": [
                            {
                                "files": [
                                    {
                                        "filename": str(rs_file),
                                        "summary": {"lines": {"count": 10, "covered": 8, "percent": 80.0}},
                                    }
                                ]
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            rs_cov = parse_llvm_cov_json(cov_json, root)
            self.assertAlmostEqual(rs_cov["crates/mare-config/src/lib.rs"], 80.0)

    def test_bootstrap_missing_base_baseline_and_reject_bypass(self) -> None:
        import contextlib
        import io

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*git_args: str) -> str:
                proc = subprocess.run(
                    ["git", *git_args],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                return proc.stdout.strip()

            def write_cov_json(coverages: dict[str, tuple[int, int]]) -> Path:
                files = []
                for rel, (covered, count) in coverages.items():
                    files.append(
                        {
                            "filename": str(root / rel),
                            "summary": {
                                "lines": {
                                    "count": count,
                                    "covered": covered,
                                    "percent": 100.0 if count == 0 else (100.0 * covered / count),
                                }
                            },
                        }
                    )
                cov_path = root / "cov.json"
                cov_path.write_text(json.dumps({"data": [{"files": files}]}), encoding="utf-8")
                return cov_path

            def run_cli(cli_args: list[str]) -> tuple[int, str, str]:
                out = io.StringIO()
                err = io.StringIO()
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    rc = main(cli_args, repo_root=root)
                return rc, out.getvalue(), err.getvalue()

            git("init", "-b", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test User")

            rs_a = root / "crates" / "a" / "src" / "lib.rs"
            rs_a.parent.mkdir(parents=True)
            rs_a.write_text("pub fn a() {}\n", encoding="utf-8")
            git("add", "crates/a/src/lib.rs")
            git("commit", "-m", "initial commit without coverage floors")
            pre_baseline_sha = git("rev-parse", "HEAD")

            # Feature branch establishes initial baseline while main has no floors file.
            git("checkout", "-b", "feat/bootstrap")
            floors_path = root / ".config" / "coverage-floors.toml"
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 50.0})

            cov_ok = write_cov_json({"crates/a/src/lib.rs": (5, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_ok), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 0, msg=f"stdout={out}\nstderr={err}")
            self.assertIn("bootstrap", out)

            # During bootstrap, failing a declared floor still fails.
            cov_low = write_cov_json({"crates/a/src/lib.rs": (4, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_low), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1)
            self.assertIn("40.00% < 50.00% (floor)", err)

            # Merge initial baseline into main.
            git("add", ".config/coverage-floors.toml")
            git("commit", "-m", "establish initial coverage floors")
            git("checkout", "main")
            git("merge", "--ff-only", "feat/bootstrap")

            # Subsequent commit adds a new file with 0% coverage AND registers 0% in floors:
            # must be rejected at the CLI entry point when main already has a baseline.
            git("checkout", "-b", "feat/after-bootstrap")
            rs_b = root / "crates" / "b" / "src" / "lib.rs"
            rs_b.parent.mkdir(parents=True)
            rs_b.write_text("pub fn b() {}\n", encoding="utf-8")
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 0.0})
            cov_zero_new = write_cov_json({"crates/a/src/lib.rs": (5, 10), "crates/b/src/lib.rs": (0, 10)})

            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_zero_new), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1)
            self.assertIn("below baseline median 50.00%", err)
            self.assertIn("0.00% < 50.00% (new-file median)", err)

            # Non-bootstrap bypasses must be rejected when base baseline exists.
            for bypass_args in (
                ["--git-ratchet-ref", ""],
                ["--git-ratchet-ref", "nonexistent-ref"],
                ["--git-ratchet-ref", pre_baseline_sha],
                ["--prev-floors", str(root / "missing-prev.toml")],
            ):
                rc, out, err = run_cli(
                    ["--floors", str(floors_path), "--coverage-json", str(cov_zero_new), *bypass_args]
                )
                self.assertEqual(rc, 1, msg=f"expected bypass {bypass_args} to fail; stdout={out} stderr={err}")

            # Legitimate subsequent commit raising/meeting median passes in ratchet mode.
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 50.0, "crates/b/src/lib.rs": 60.0})
            cov_good_new = write_cov_json({"crates/a/src/lib.rs": (5, 10), "crates/b/src/lib.rs": (6, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_good_new), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 0, msg=f"stdout={out}\nstderr={err}")
            self.assertIn("ratchet", out)
            self.assertNotIn("bootstrap", out)

    def test_bootstrap_rejects_new_file_registered_below_existing_median(self) -> None:
        import contextlib
        import io

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*git_args: str) -> str:
                proc = subprocess.run(
                    ["git", *git_args],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                return proc.stdout.strip()

            def write_cov_json(coverages: dict[str, tuple[int, int]]) -> Path:
                files = []
                for rel, (covered, count) in coverages.items():
                    files.append(
                        {
                            "filename": str(root / rel),
                            "summary": {
                                "lines": {
                                    "count": count,
                                    "covered": covered,
                                    "percent": 100.0 if count == 0 else (100.0 * covered / count),
                                }
                            },
                        }
                    )
                cov_path = root / "cov.json"
                cov_path.write_text(json.dumps({"data": [{"files": files}]}), encoding="utf-8")
                return cov_path

            def run_cli(cli_args: list[str]) -> tuple[int, str, str]:
                out = io.StringIO()
                err = io.StringIO()
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    rc = main(cli_args, repo_root=root)
                return rc, out.getvalue(), err.getvalue()

            git("init", "-b", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test User")

            rs_a = root / "crates" / "a" / "src" / "lib.rs"
            rs_a.parent.mkdir(parents=True)
            rs_a.write_text("pub fn a() {}\n", encoding="utf-8")
            git("add", "crates/a/src/lib.rs")
            git("commit", "-m", "initial commit without coverage floors")

            # During initial bootstrap (main has no coverage-floors.toml), adding a new
            # source file with 0% coverage and registering 0% in floors while existing
            # file on main has 80% must be rejected at the CLI entry point.
            git("checkout", "-b", "feat/bootstrap-with-new-zero")
            rs_b = root / "crates" / "b" / "src" / "lib.rs"
            rs_b.parent.mkdir(parents=True)
            rs_b.write_text("pub fn b() {}\n", encoding="utf-8")
            floors_path = root / ".config" / "coverage-floors.toml"
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 80.0, "crates/b/src/lib.rs": 0.0})
            cov_zero_new = write_cov_json({"crates/a/src/lib.rs": (8, 10), "crates/b/src/lib.rs": (0, 10)})

            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_zero_new), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1, msg=f"expected bootstrap new-file 0% to fail; stdout={out} stderr={err}")
            self.assertIn("below", err)

            # Raising the new file to meet the existing-file median (80%) passes bootstrap.
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 80.0, "crates/b/src/lib.rs": 80.0})
            cov_ok_new = write_cov_json({"crates/a/src/lib.rs": (8, 10), "crates/b/src/lib.rs": (8, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_ok_new), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 0, msg=f"stdout={out}\nstderr={err}")
            self.assertIn("bootstrap", out)

    def test_main_branch_commit_compares_against_first_parent(self) -> None:
        import contextlib
        import io

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*git_args: str) -> str:
                proc = subprocess.run(
                    ["git", *git_args],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                return proc.stdout.strip()

            def write_cov_json(coverages: dict[str, tuple[int, int]]) -> Path:
                files = []
                for rel, (covered, count) in coverages.items():
                    files.append(
                        {
                            "filename": str(root / rel),
                            "summary": {
                                "lines": {
                                    "count": count,
                                    "covered": covered,
                                    "percent": 100.0 if count == 0 else (100.0 * covered / count),
                                }
                            },
                        }
                    )
                cov_path = root / "cov.json"
                cov_path.write_text(json.dumps({"data": [{"files": files}]}), encoding="utf-8")
                return cov_path

            def run_cli(cli_args: list[str]) -> tuple[int, str, str]:
                out = io.StringIO()
                err = io.StringIO()
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    rc = main(cli_args, repo_root=root)
                return rc, out.getvalue(), err.getvalue()

            git("init", "-b", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test User")

            rs_a = root / "crates" / "a" / "src" / "lib.rs"
            rs_a.parent.mkdir(parents=True)
            rs_a.write_text("pub fn a() {}\n", encoding="utf-8")
            floors_path = root / ".config" / "coverage-floors.toml"
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 80.0})
            git("add", "crates/a/src/lib.rs", ".config/coverage-floors.toml")
            git("commit", "-m", "initial baseline on main")

            # Developer commits a lowered floor directly on main and runs acceptance.
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 50.0})
            git("add", ".config/coverage-floors.toml")
            git("commit", "-m", "lower floor directly on main")

            cov_low = write_cov_json({"crates/a/src/lib.rs": (5, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_low), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1, msg=f"expected lowered floor on main to fail against main^1; stdout={out} stderr={err}")
            self.assertIn("decreased from 80.00% to 50.00%", err)

    def test_unregistered_new_file_rejected_across_commits(self) -> None:
        import contextlib
        import io

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*git_args: str) -> str:
                proc = subprocess.run(
                    ["git", *git_args],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                return proc.stdout.strip()

            def write_cov_json(coverages: dict[str, tuple[int, int]]) -> Path:
                files = []
                for rel, (covered, count) in coverages.items():
                    files.append(
                        {
                            "filename": str(root / rel),
                            "summary": {
                                "lines": {
                                    "count": count,
                                    "covered": covered,
                                    "percent": 100.0 if count == 0 else (100.0 * covered / count),
                                }
                            },
                        }
                    )
                cov_path = root / "cov.json"
                cov_path.write_text(json.dumps({"data": [{"files": files}]}), encoding="utf-8")
                return cov_path

            def run_cli(cli_args: list[str]) -> tuple[int, str, str]:
                out = io.StringIO()
                err = io.StringIO()
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    rc = main(cli_args, repo_root=root)
                return rc, out.getvalue(), err.getvalue()

            git("init", "-b", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test User")

            for name in ("a", "b", "c"):
                p = root / "crates" / name / "src" / "lib.rs"
                p.parent.mkdir(parents=True)
                p.write_text(f"pub fn {name}() {{}}\n", encoding="utf-8")
            floors_path = root / ".config" / "coverage-floors.toml"
            write_floors_toml(
                floors_path,
                {
                    "crates/a/src/lib.rs": 10.0,
                    "crates/b/src/lib.rs": 80.0,
                    "crates/c/src/lib.rs": 90.0,
                },
            )
            git("add", "crates", ".config/coverage-floors.toml")
            git("commit", "-m", "baseline with 10/80/90 (median 80)")

            # Commit 2: add d.rs with 80% coverage, WITHOUT registering d.rs in floors.
            git("checkout", "-b", "feat/add-d")
            rs_d = root / "crates" / "d" / "src" / "lib.rs"
            rs_d.parent.mkdir(parents=True)
            rs_d.write_text("pub fn d() {}\n", encoding="utf-8")
            cov_d_80 = write_cov_json(
                {
                    "crates/a/src/lib.rs": (1, 10),
                    "crates/b/src/lib.rs": (8, 10),
                    "crates/c/src/lib.rs": (9, 10),
                    "crates/d/src/lib.rs": (8, 10),
                }
            )
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_d_80), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1, msg=f"expected unregistered new file to fail; stdout={out} stderr={err}")
            self.assertIn("crates/d/src/lib.rs", err)

            # Register d.rs at 80.0% (meeting median), commit and merge to main.
            write_floors_toml(
                floors_path,
                {
                    "crates/a/src/lib.rs": 10.0,
                    "crates/b/src/lib.rs": 80.0,
                    "crates/c/src/lib.rs": 90.0,
                    "crates/d/src/lib.rs": 80.0,
                },
            )
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_d_80), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 0, msg=f"stdout={out}\nstderr={err}")
            git("add", "crates/d/src/lib.rs", ".config/coverage-floors.toml")
            git("commit", "-m", "add d.rs registered at 80%")
            git("checkout", "main")
            git("merge", "--ff-only", "feat/add-d")

            # Commit 3: delete b and c (median of remaining would be lower), d drops to 10% -> must fail.
            git("checkout", "-b", "feat/drop-d")
            git("rm", "-r", "crates/b", "crates/c")
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 10.0, "crates/d/src/lib.rs": 80.0})
            cov_d_10 = write_cov_json({"crates/a/src/lib.rs": (1, 10), "crates/d/src/lib.rs": (1, 10)})
            rc, out, err = run_cli(
                ["--floors", str(floors_path), "--coverage-json", str(cov_d_10), "--git-ratchet-ref", "main"]
            )
            self.assertEqual(rc, 1)
            self.assertIn("crates/d/src/lib.rs: 10.00% < 80.00% (floor)", err)

    def test_missing_or_broken_luac_fails_without_fallback(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lua_file = root / "crates" / "mare-plugin" / "preset" / "demo.lua"
            lua_file.parent.mkdir(parents=True)
            lua_file.write_text("local x = 1\n-- comment\nlocal y = 2\nreturn x + y\n", encoding="utf-8")
            cov_dir = root / "luacov"
            cov_dir.mkdir()
            (cov_dir / "1-0.luacov").write_text("crates/mare-plugin/preset/demo.lua\t1,3\n", encoding="utf-8")

            with mock.patch("shutil.which", return_value=None):
                with self.assertRaises(RuntimeError):
                    parse_lua_cov_dir(cov_dir, root, ["crates/mare-plugin/preset/demo.lua"])

    def test_repo_sources_all_registered(self) -> None:
        self.assertTrue(DEFAULT_FLOORS_PATH.exists(), f"missing {DEFAULT_FLOORS_PATH}")
        floors = load_floors(DEFAULT_FLOORS_PATH)
        all_sources = discover_all_sources(REPO_ROOT)
        missing = [path for path in all_sources if path not in floors]
        self.assertEqual(missing, [], f"unregistered source files in {DEFAULT_FLOORS_PATH}: {missing}")
        missing_core = sorted(path for path in CORE_LUA_COV_FILES if path not in all_sources)
        self.assertEqual(missing_core, [], f"CORE_LUA_COV_FILES contains unknown files: {missing_core}")

    def test_check_registered_cli_fails_when_source_unregistered(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rs_a = root / "crates" / "a" / "src" / "lib.rs"
            rs_a.parent.mkdir(parents=True)
            rs_a.write_text("pub fn a() {}\n", encoding="utf-8")
            lua_b = root / "crates" / "mare-plugin" / "preset" / "b.lua"
            lua_b.parent.mkdir(parents=True)
            lua_b.write_text("return 1\n", encoding="utf-8")

            floors_path = root / ".config" / "coverage-floors.toml"
            write_floors_toml(floors_path, {"crates/a/src/lib.rs": 80.0})

            err_buf = tempfile.SpooledTemporaryFile(mode="w+")
            out_buf = tempfile.SpooledTemporaryFile(mode="w+")
            orig_out, orig_err = sys.stdout, sys.stderr
            try:
                sys.stdout, sys.stderr = out_buf, err_buf
                rc = main(["--check-registered", "--floors", str(floors_path)], repo_root=root)
            finally:
                sys.stdout, sys.stderr = orig_out, orig_err
            err_buf.seek(0)
            err = err_buf.read()
            self.assertEqual(rc, 1, msg=f"expected --check-registered to fail on unregistered lua file; stderr={err}")
            self.assertIn("crates/mare-plugin/preset/b.lua", err)

            write_floors_toml(
                floors_path,
                {"crates/a/src/lib.rs": 80.0, "crates/mare-plugin/preset/b.lua": 90.0},
            )
            err_buf = tempfile.SpooledTemporaryFile(mode="w+")
            out_buf = tempfile.SpooledTemporaryFile(mode="w+")
            try:
                sys.stdout, sys.stderr = out_buf, err_buf
                rc = main(["--check-registered", "--floors", str(floors_path)], repo_root=root)
            finally:
                sys.stdout, sys.stderr = orig_out, orig_err
            self.assertEqual(rc, 0)

    def test_per_file_noise_margin_only_relaxes_configured_file(self) -> None:
        floors = {
            "crates/a/src/lib.rs": 97.29,
            "crates/b/src/lib.rs": 96.90,
        }
        # File a has 0.00% variance (not in noise_margins), file b has 3.54% measured spread.
        margins = {"crates/b/src/lib.rs": 3.55}
        # File a dropping from 97.29% to 94.00% MUST FAIL (no global 3.60% margin).
        measured_a_drop = {
            "crates/a/src/lib.rs": 94.00,
            "crates/b/src/lib.rs": 96.90,
        }
        failures_a, _ = check_coverage(
            measured_a_drop,
            floors,
            sorted(floors),
            noise_margins=margins,
        )
        self.assertEqual(len(failures_a), 1)
        self.assertIn("crates/a/src/lib.rs: 94.00% < 97.29%", failures_a[0])

        # File b dropping within its own 3.55% margin passes; dropping beyond it fails.
        measured_b_jitter = {
            "crates/a/src/lib.rs": 97.29,
            "crates/b/src/lib.rs": 93.36,
        }
        failures_b_ok, _ = check_coverage(
            measured_b_jitter,
            floors,
            sorted(floors),
            noise_margins=margins,
        )
        self.assertEqual(failures_b_ok, [])

        measured_b_drop = {
            "crates/a/src/lib.rs": 97.29,
            "crates/b/src/lib.rs": 93.00,
        }
        failures_b_bad, _ = check_coverage(
            measured_b_drop,
            floors,
            sorted(floors),
            noise_margins=margins,
        )
        self.assertEqual(len(failures_b_bad), 1)
        self.assertIn("crates/b/src/lib.rs: 93.00% < 96.90%", failures_b_bad[0])

    def test_ratchet_rejects_noise_margin_increase(self) -> None:
        prev = {"crates/a/src/lib.rs": 90.0}
        curr = {"crates/a/src/lib.rs": 90.0}
        errors = check_ratchet(
            curr,
            prev,
            existing_sources=set(prev),
            noise_margins={"crates/a/src/lib.rs": 5.0},
            prev_noise_margins={},
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("noise_margin", errors[0])

    def test_version_downgrade_and_rebootstrap_bypass_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-b", "main"], cwd=root, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True, capture_output=True)

            floors_path = root / ".config" / "coverage-floors.toml"
            floors_path.parent.mkdir(parents=True)
            # Commit 1: v1 baseline
            floors_path.write_text('[meta]\nversion = 1\n\n[files]\n"crates/a/src/lib.rs" = 90.00\n', encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=root, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "v1"], cwd=root, check=True, capture_output=True)

            # Commit 2: v1 -> v2 re-bootstrap on main
            floors_path.write_text('[meta]\nversion = 2\n\n[files]\n"crates/a/src/lib.rs" = 80.00\n', encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=root, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "v2"], cwd=root, check=True, capture_output=True)

            # Attempting v2 -> v1 downgrade in working tree must be rejected.
            floors_path.write_text('[meta]\nversion = 1\n\n[files]\n"crates/a/src/lib.rs" = 80.00\n', encoding="utf-8")
            with self.assertRaises(ValueError) as ctx_down:
                resolve_prev_floors(root, floors_path, None, "main")
            self.assertIn("downgrade", str(ctx_down.exception).lower())

            # Even if a v1 commit existed after v2 (e.g. forced), v1 -> v2 re-bootstrap must be rejected
            # when an ancestor or main already had v2.
            subprocess.run(["git", "add", "."], cwd=root, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "forced v1"], cwd=root, check=True, capture_output=True)
            floors_path.write_text('[meta]\nversion = 2\n\n[files]\n"crates/a/src/lib.rs" = 0.00\n', encoding="utf-8")
            with self.assertRaises(ValueError) as ctx_re:
                resolve_prev_floors(root, floors_path, None, "main")
            self.assertIn("re-bootstrap", str(ctx_re.exception).lower())

    def test_parse_lua_cov_dir_rejects_missing_records(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lua_file = root / "crates" / "mare-plugin" / "preset" / "demo.lua"
            lua_file.parent.mkdir(parents=True)
            lua_file.write_text("local x = 1\nreturn x\n", encoding="utf-8")
            empty_cov_dir = root / "luacov"
            empty_cov_dir.mkdir()
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(empty_cov_dir, root, ["crates/mare-plugin/preset/demo.lua"])
            self.assertIn("no Lua coverage records found", str(ctx.exception))

    def test_parse_lua_cov_dir_rejects_partial_missing_core_records(self) -> None:
        # 参考测试：dsh/Codex/Kimi Code 三家均无同类测试
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            service_rel = "crates/mare-plugin/preset/plugins/lua/agent/service.lua"
            loop_rel = "crates/mare-plugin/preset/plugins/lua/agent/loop.lua"
            debug_rel = "crates/mare-plugin/preset/plugins/lua/commands/debug.lua"
            for rel in (service_rel, loop_rel, debug_rel):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("local x = 1\nreturn x\n", encoding="utf-8")

            cov_dir = root / "luacov"
            cov_dir.mkdir()
            # Partial records: agent/service.lua is recorded, but core agent/loop.lua is omitted.
            (cov_dir / "1-0.luacov").write_text(f"{service_rel}\t1,2\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel, debug_rel])
            self.assertIn("missing Lua coverage records", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # When all core records exist, a lazy non-core file without records is allowed at 0.0%.
            (cov_dir / "1-1.luacov").write_text(f"{loop_rel}\t1\n", encoding="utf-8")
            parsed = parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel, debug_rel])
            self.assertAlmostEqual(parsed[service_rel], 100.0)
            self.assertAlmostEqual(parsed[loop_rel], 50.0)
            self.assertAlmostEqual(parsed[debug_rel], 0.0)

    def test_parse_lua_cov_dir_rejects_omitted_unconditional_core_submodules(self) -> None:
        # 参考测试：dsh scripts/coverage-partitions.spec.ts:691 (missing shard data)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            present_core = [
                "crates/mare-plugin/preset/plugins/agent.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/loop.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/service.lua",
            ]
            omitted_core = [
                "crates/mare-plugin/preset/plugins/lua/agent/activity.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/loop_preflight.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/loop_request.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/loop_tools.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/outcome.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/service_validate.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/admission.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/service_session.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/service_events.lua",
                "crates/mare-plugin/preset/plugins/lua/agent/model_snapshot.lua",
                "crates/mare-plugin/preset/plugins/lua/commands/availability.lua",
                "crates/mare-plugin/preset/plugins/lua/commands/registry.lua",
                "crates/mare-plugin/preset/plugins/lua/mare_lib/table_revision.lua",
                "crates/mare-plugin/preset/plugins/lua/session/store_switch.lua",
                "crates/mare-plugin/preset/plugins/lua/tools/bash_persistent.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/classify.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/images.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/input.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/presentations.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/queue_edit.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/tool_nodes.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/transcript.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/working.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/working_draw.lua",
                "crates/mare-plugin/preset/plugins/lua/ui/working_looks.lua",
                "crates/mare-plugin/preset/keymap.lua",
                "crates/mare-plugin/preset/test.lua",
                "crates/mare-plugin/preset/plugins/lua/llm/params_wire.lua",
                "crates/mare-plugin/preset/plugins/lua/session/commands.lua",
                "crates/mare-plugin/preset/plugins/lua/session/load_helpers.lua",
                "crates/mare-plugin/preset/plugins/lua/session/transition_initial.lua",
            ]
            for target in omitted_core:
                lua_files = [*present_core, target]
                for rel in lua_files:
                    p = root / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_text("local x = 1\nreturn x\n", encoding="utf-8")
                cov_dir = root / "luacov"
                cov_dir.mkdir(exist_ok=True)
                (cov_dir / "1-0.luacov").write_text(
                    "".join(f"{rel}\t1,2\n" for rel in present_core),
                    encoding="utf-8",
                )
                with self.assertRaises(RuntimeError, msg=f"expected missing record failure for {target}") as ctx:
                    parse_lua_cov_dir(cov_dir, root, lua_files)
                self.assertIn("missing Lua coverage records", str(ctx.exception))
                self.assertIn(target, str(ctx.exception))

    def test_parse_lua_cov_dir_rejects_empty_malformed_and_mismatched_core_records(self) -> None:
        # 参考测试：dsh scripts/coverage-partitions.spec.ts:464 (missing/malformed result)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            service_rel = "crates/mare-plugin/preset/plugins/lua/agent/service.lua"
            loop_rel = "crates/mare-plugin/preset/plugins/lua/agent/loop.lua"
            for rel in (service_rel, loop_rel):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("local x = 1\nreturn x\n", encoding="utf-8")

            cov_dir = root / "luacov"
            cov_dir.mkdir()
            cov_file = cov_dir / "1-0.luacov"

            # Empty hit lines (e.g. truncated write `path<TAB>`).
            cov_file.write_text(f"{service_rel}\t1,2\n{loop_rel}\t\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # Malformed hit lines (non-digits / non-positive line numbers).
            cov_file.write_text(f"{service_rel}\t1,2\n{loop_rel}\tabc,-1,0\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # Mismatched hit lines (none intersect executable lines).
            cov_file.write_text(f"{service_rel}\t1,2\n{loop_rel}\t999\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("no executable hit lines", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # Valid intersecting hit line succeeds.
            cov_file.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n", encoding="utf-8")
            parsed = parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertAlmostEqual(parsed[service_rel], 100.0)
            self.assertAlmostEqual(parsed[loop_rel], 50.0)

    def test_parse_lua_cov_dir_rejects_mixed_valid_and_corrupted_records(self) -> None:
        # 参考测试：dsh scripts/coverage-partitions.spec.ts:464 (mixed valid and malformed coverage records)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            service_rel = "crates/mare-plugin/preset/plugins/lua/agent/service.lua"
            loop_rel = "crates/mare-plugin/preset/plugins/lua/agent/loop.lua"
            optional_rel = "crates/mare-plugin/preset/demo.lua"
            for rel in (service_rel, loop_rel, optional_rel):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("local x = 1\nreturn x\n", encoding="utf-8")

            cov_dir = root / "luacov"
            cov_dir.mkdir()
            shard0 = cov_dir / "1-0.luacov"
            shard1 = cov_dir / "1-1.luacov"

            # 1. Mixed valid + non-numeric segment in a single record (`1,broken`).
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1,broken\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # 2. Valid record in shard 0 + empty record in shard 1 for the same required file.
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n", encoding="utf-8")
            shard1.write_text(f"{loop_rel}\t\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # 3. Mixed valid + corrupted segment on a non-required file must also fail.
            shard1.unlink()
            shard0.write_text(
                f"{service_rel}\t1,2\n{loop_rel}\t1,2\n{optional_rel}\t1,broken\n",
                encoding="utf-8",
            )
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel, optional_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn(optional_rel, str(ctx.exception))

            # 4. Malformed line missing tab separator.
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))

            # 5. Duplicate entries for the same file within a single shard (valid + empty/corrupted).
            for bad_line in (f"{loop_rel}\t", f"{loop_rel}\t2,broken", f"{loop_rel}\t1,0", f"{loop_rel}\t1,2,"):
                shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n{bad_line}\n", encoding="utf-8")
                with self.assertRaises(RuntimeError) as ctx:
                    parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
                self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
                self.assertIn(loop_rel, str(ctx.exception))

            # 6. Empty (0-byte) .luacov shard alongside a valid shard must fail.
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1,2\n", encoding="utf-8")
            shard1.write_text("", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("invalid or empty Lua coverage records", str(ctx.exception))
            self.assertIn("1-1.luacov:<empty file>", str(ctx.exception))

            # 7. Cross-shard valid record + unmatched (0 executable hits) record must fail.
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n", encoding="utf-8")
            shard1.write_text(f"{loop_rel}\t999\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("no executable hit lines", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # 8. Same-shard duplicate valid record + unmatched record must fail.
            shard1.unlink()
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n{loop_rel}\t999\n", encoding="utf-8")
            with self.assertRaises(RuntimeError) as ctx:
                parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel])
            self.assertIn("no executable hit lines", str(ctx.exception))
            self.assertIn(loop_rel, str(ctx.exception))

            # 9. Positive control: multiple valid shards merge cleanly.
            shard0.write_text(f"{service_rel}\t1,2\n{loop_rel}\t1\n", encoding="utf-8")
            shard1.write_text(f"{loop_rel}\t2\n{optional_rel}\t1,2\n", encoding="utf-8")
            parsed = parse_lua_cov_dir(cov_dir, root, [service_rel, loop_rel, optional_rel])
            self.assertAlmostEqual(parsed[service_rel], 100.0)
            self.assertAlmostEqual(parsed[loop_rel], 100.0)
            self.assertAlmostEqual(parsed[optional_rel], 100.0)

    def test_platform_exception_exempts_new_non_host_file_from_median(self) -> None:
        prev = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
        }
        new_win = "crates/d/src/job_win.rs"
        all_sources = sorted(list(prev) + [new_win])
        curr = dict(prev, **{new_win: 0.0})
        measured = {
            "crates/a/src/lib.rs": 40.0,
            "crates/b/src/lib.rs": 60.0,
            "crates/c/src/lib.rs": 80.0,
            new_win: 0.0,
        }
        exceptions = {new_win: "windows"}

        # On Linux, a Windows-only new file registered at 0% passes ratchet and coverage checks.
        self.assertEqual(
            check_ratchet(
                curr,
                prev,
                existing_sources=set(all_sources),
                platform_exceptions=exceptions,
                host_platform="linux",
            ),
            [],
        )
        failures_linux, _ = check_coverage(
            measured,
            curr,
            all_sources,
            prev_floors=prev,
            platform_exceptions=exceptions,
            host_platform="linux",
        )
        self.assertEqual(failures_linux, [])

        # On Windows, the same Windows-only new file is NOT exempt from the median floor.
        ratchet_win = check_ratchet(
            curr,
            prev,
            existing_sources=set(all_sources),
            platform_exceptions=exceptions,
            host_platform="windows",
        )
        self.assertEqual(len(ratchet_win), 1)
        failures_win, _ = check_coverage(
            measured,
            curr,
            all_sources,
            prev_floors=prev,
            platform_exceptions=exceptions,
            host_platform="windows",
        )
        self.assertEqual(len(failures_win), 1)


def main(argv: list[str] | None = None, repo_root: Path | None = None) -> int:
    effective_root = REPO_ROOT if repo_root is None else repo_root
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run unit self-tests")
    parser.add_argument("--floors", type=Path, default=effective_root / ".config" / "coverage-floors.toml")
    parser.add_argument("--prev-floors", type=Path, default=None)
    parser.add_argument("--git-ratchet-ref", default="main", help="Git ref for ratchet check")
    parser.add_argument("--coverage-json", type=Path, default=None)
    parser.add_argument("--lua-cov-dir", type=Path, default=None)
    parser.add_argument("--run", action="store_true", help="Run cargo llvm-cov + Lua coverage")
    parser.add_argument(
        "--ignore-run-fail",
        action="store_true",
        help="Pass --ignore-run-fail to cargo llvm-cov nextest (for diagnostic baseline measurement)",
    )
    parser.add_argument("--write-floors", action="store_true", help="Write/ratchet floors TOML")
    parser.add_argument(
        "--check-registered",
        action="store_true",
        help="Verify every tracked Rust/Lua source file is registered in floors",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CoverageFloorsSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if args.check_registered:
        if not args.floors.exists():
            print(f"coverage floors file missing: {args.floors}", file=sys.stderr)
            return 1
        all_sources = discover_all_sources(effective_root)
        floors = load_floors(args.floors)
        missing_errors = check_completeness(floors, all_sources)
        if missing_errors:
            print(
                f"coverage floors completeness FAILED ({len(missing_errors)} unregistered files):",
                file=sys.stderr,
            )
            for err in missing_errors:
                print(f"  - {err}", file=sys.stderr)
            return 1
        print(f"coverage floors completeness OK: {len(all_sources)} tracked source files registered")
        return 0

    try:
        if args.run:
            measured, all_sources = run_live_measurement(effective_root, ignore_run_fail=args.ignore_run_fail)
        elif args.coverage_json is not None:
            all_sources = discover_all_sources(effective_root)
            measured = parse_llvm_cov_json(args.coverage_json, effective_root)
            if args.lua_cov_dir is not None:
                measured.update(
                    parse_lua_cov_dir(args.lua_cov_dir, effective_root, discover_lua_sources(effective_root))
                )
        else:
            parser.error("specify --self-test, --run, or --coverage-json")
    except RuntimeError as exc:
        print(f"coverage floors FAILED: {exc}", file=sys.stderr)
        return 1

    if args.write_floors:
        if not args.run and discover_lua_sources(effective_root) and args.lua_cov_dir is None:
            print(
                "coverage floors FAILED: --write-floors requires --lua-cov-dir when Lua sources exist",
                file=sys.stderr,
            )
            return 1
        existing = load_floors(args.floors) if args.floors.exists() else {}
        platform_exceptions = load_platform_exceptions(args.floors) if args.floors.exists() else {}
        noise_margins = load_noise_margins(args.floors) if args.floors.exists() else {}
        median_waivers = load_median_waivers(args.floors) if args.floors.exists() else {}
        merged: dict[str, float] = {}
        for path in all_sources:
            pct = math.floor(measured.get(path, 0.0) * 100.0) / 100.0
            merged[path] = max(pct, existing.get(path, 0.0))
        # a waiver is written back only if it is valid; an invalid one fails, it is never "repaired"
        waiver_errors = check_median_waivers(median_waivers, merged)
        if waiver_errors:
            print("coverage floors FAILED: --write-floors refuses invalid median waivers:", file=sys.stderr)
            for err in waiver_errors:
                print(f"  - {err}", file=sys.stderr)
            return 1
        write_floors_toml(
            args.floors,
            merged,
            platform_exceptions=platform_exceptions,
            noise_margins=noise_margins,
            median_waivers=median_waivers,
        )
        print(f"wrote {len(merged)} file floors to {args.floors}")
        return 0

    if not args.floors.exists():
        print(f"coverage floors file missing: {args.floors}", file=sys.stderr)
        return 1

    floors = load_floors(args.floors)
    platform_exceptions = load_platform_exceptions(args.floors)
    noise_margins = load_noise_margins(args.floors)
    median_waivers = load_median_waivers(args.floors)
    try:
        prev_floors, mode, effective_ref = resolve_prev_floors(
            effective_root,
            args.floors,
            args.prev_floors,
            args.git_ratchet_ref,
        )
    except ValueError as exc:
        print(f"coverage floors FAILED: {exc}", file=sys.stderr)
        return 1

    prev_noise_margins: dict[str, float] | None = None
    if args.prev_floors is not None:
        prev_noise_margins = load_noise_margins(args.prev_floors)
    elif effective_ref is not None and prev_floors is not None:
        rel_floors = args.floors.resolve().relative_to(effective_root.resolve()).as_posix()
        prev_data = git_show_floors_data(effective_root, effective_ref, rel_path=rel_floors)
        if prev_data is not None:
            prev_noise_margins = {str(k): max(0.0, float(v)) for k, v in prev_data.get("noise_margins", {}).items()}

    effective_prev_floors = prev_floors
    prev_sources: set[str] | None = git_list_sources(effective_root, effective_ref) if effective_ref is not None else None
    if effective_prev_floors is None and effective_ref is not None:
        if prev_sources:
            effective_prev_floors = {path: val for path, val in floors.items() if path in prev_sources}

    ratchet_errors: list[str] = []
    if effective_prev_floors is not None:
        ratchet_errors = check_ratchet(
            floors,
            effective_prev_floors,
            set(all_sources),
            prev_sources=prev_sources,
            platform_exceptions=platform_exceptions,
            noise_margins=noise_margins,
            prev_noise_margins=prev_noise_margins,
            median_waivers=median_waivers,
        )
    else:
        ratchet_errors = check_completeness(floors, all_sources)
    ratchet_errors += check_median_waivers(median_waivers, floors)

    failures, median_floor = check_coverage(
        measured,
        floors,
        all_sources,
        prev_floors=effective_prev_floors,
        prev_sources=prev_sources,
        noise_margins=noise_margins,
        platform_exceptions=platform_exceptions,
        median_waivers=median_waivers,
    )
    all_errors = ratchet_errors + failures
    if all_errors:
        print(
            f"coverage floors FAILED [{mode}] ({len(all_errors)} violations, "
            f"median={median_floor:.2f}%, per-file-margins={len(noise_margins)}):",
            file=sys.stderr,
        )
        for err in all_errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"coverage floors OK [{mode}]: {len(all_sources)} files checked (median floor {median_floor:.2f}%)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
