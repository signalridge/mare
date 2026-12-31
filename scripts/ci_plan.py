#!/usr/bin/env python3
"""Compute PR CI execution plan from workspace metadata and verify summary gate. Stdlib-only."""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass, field
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parent.parent
ZERO_SHA = "0" * 40

ALL_PLATFORMS = ("linux", "macos", "windows")
NON_CARGO_CONSUMERS = (
    "yaml",
    "workflows",
    "lint",
    "rust_lint",
    "lua",
    "deny",
    "scripts",
    "docs_site",
    "docs_gen",
    "sdk",
    "nix",
    "trivy",
    "release_dry_run",
)

# mare-cli --test all integration suites grouped by semantic consumer area.
TUI_CLI_PREDICATES = (
    "test(/^app::/)",
    "test(/^terminal::/)",
    "test(/^suite::tui::/)",
    "test(/^suite::tui_pty::/)",
    "test(/^suite::tui_followups::/)",
    "test(/^suite::terminal::/)",
    "test(/^suite::render::/)",
)

LUA_CONSUMER_PREDICATES = (
    "test(/^suite::lua_specs::/)",
    "test(/^suite::lua_regressions::/)",
    "test(/^suite::lua_runtime_transitions::/)",
    "test(/^suite::plugins::/)",
    "test(/^suite::api_parity::/)",
    "test(/^suite::service_exports::/)",
)

APPROVAL_CONSUMER_PREDICATES = (
    "test(/^acp::approvals::/)",
    "test(/^rpc::forward_approvals::/)",
    "test(/^suite::permissions::/)",
    "test(/^suite::subagents::/)",
    "test(/^suite::tui::dialogs::/)",
    "test(/^suite::frontends::acp::/)",
)

SANDBOX_SHARED_PREDICATES = (
    "test(/^sandbox_cmd::/)",
    "test(/^suite::sandbox::/)",
    "test(/^suite::deny_read::/)",
    "test(/^suite::permissions::/)",
)

PLATFORM_PROCESS_PREDICATES = (
    "test(/^signals::/)",
    "test(/^terminal::/)",
    "test(/^suite::process::/)",
    "test(/^suite::shutdown_trees::/)",
    "test(/^suite::frontends::signals/)",
    "test(/^suite::frontends::terminal::/)",
)

REMOTE_EXEC_PREDICATES = ("test(/^suite::exec_server::/)",)

BROAD_PLATFORM_SUITES = (
    "test(/^suite::tui::/)",
    "test(/^suite::tui_pty::/)",
    "test(/^suite::tui_followups::/)",
    "test(/^suite::lua_specs::/)",
    "test(/^suite::lua_regressions::/)",
    "test(/^suite::lua_runtime_transitions::/)",
    "test(/^suite::sandbox::/)",
    "test(/^suite::permissions::/)",
    "test(/^suite::terminal::/)",
)

# The edit/apply_patch commit path behaves differently per OS (hard links kept by in-place
# writes, atomic rename, file identity): a change to it or to its suites runs them on Windows too.
FILE_TOOL_PATHS = (
    "crates/mare-plugin/preset/plugins/tools-apply-patch.lua",
    "crates/mare-plugin/preset/plugins/lua/tools/file_guard.lua",
    "crates/mare-plugin/preset/plugins/lua/tools/file_tools.lua",
    "crates/mare-store/src/lock.rs",
    "crates/mare-binding/src/fs/",
    "crates/mare-binding/src/text/edit.rs",
    "crates/mare-edit/src/apply_patch.rs",
    "crates/mare-cli/tests/suite/tools/apply_patch.rs",
    "crates/mare-cli/tests/suite/tools/edit.rs",
)

FILE_TOOL_CLI_PREDICATES = (
    "test(/^suite::tools::apply_patch::/)",
    "test(/^suite::tools::edit::/)",
)

# Files in crates/mare-cli/tests/suite/ that map to a differently named module.
SUITE_FILE_ALIASES = {
    "kernel_contracts": "suite::kernel::",
    "onboarding_extras": "suite::tui::",
    "sandbox_churn": "suite::sandbox::",
    "sandbox_expect": "suite::sandbox::",
    "snapshots": "suite::render::",
}

WIN_ONLY_BINDING_PLATFORM_FILES = frozenset(
    {
        "crates/mare-binding/src/platform/job_win.rs",
        "crates/mare-binding/src/platform/pipe.rs",
        "crates/mare-binding/src/platform/term_win.rs",
        "crates/mare-binding/src/platform/windows_tests.rs",
    }
)

LINUX_ONLY_OSSANDBOX_PREFIXES = (
    "crates/mare-binding/src/ossandbox/bwrap",
    "crates/mare-binding/src/ossandbox/landlock.rs",
    "crates/mare-binding/src/ossandbox/mount_inspection.rs",
    "crates/mare-binding/src/ossandbox/netns",
)

DOCS_GEN_CLI_PREFIXES = (
    "crates/mare-cli/src/cli.rs",
    "crates/mare-cli/src/cli_prescan.rs",
    "crates/mare-cli/src/commands.rs",
    "crates/mare-cli/src/doctor.rs",
    "crates/mare-cli/src/editor_cmd.rs",
    "crates/mare-cli/src/login_cmd.rs",
    "crates/mare-cli/src/plugins_cmd.rs",
    "crates/mare-cli/src/sandbox_cmd.rs",
    "crates/mare-cli/src/session_cmd.rs",
    "crates/mare-cli/src/test_cmd.rs",
    "crates/mare-cli/src/update_cmd.rs",
    "crates/mare-cli/src/rpc/",
)

DOCS_GEN_SCRIPTS = frozenset(
    {
        "scripts/gen_docs.py",
        "scripts/docs_event_catalog.py",
        "scripts/docs_keymaps.py",
        "scripts/gen_options.py",
        "scripts/plugin_options.py",
    }
)

RELEASE_SCRIPTS = frozenset(
    {
        "scripts/check_notices.py",
        "scripts/check_release_gate.py",
        "scripts/check_release_policy.py",
        "scripts/check_seams.py",
        "scripts/release_manifests.py",
        "scripts/verify_release_archive.py",
    }
)

IGNORED_METADATA_FILES = frozenset(
    {
        ".dockerignore",
        ".gitattributes",
        ".gitignore",
        "CHANGELOG.md",
        "SECURITY.md",
        "justfile",
        "README.md",
    }
)


@dataclass(frozen=True)
class WorkspaceGraph:
    """Rust workspace packages and reverse dependency graph (normal, dev, build)."""

    packages: tuple[str, ...]
    package_dirs: dict[str, str]
    rev_deps: dict[str, frozenset[str]]

    def reverse_closure(self, seeds: set[str] | list[str] | tuple[str, ...]) -> list[str]:
        visited: set[str] = set()
        queue = [s for s in seeds if s in self.rev_deps or s in self.packages]
        while queue:
            cur = queue.pop()
            if cur in visited:
                continue
            visited.add(cur)
            for dep_by in self.rev_deps.get(cur, ()):
                if dep_by not in visited:
                    queue.append(dep_by)
        return sorted(visited)

    def package_for_path(self, path: str) -> str | None:
        norm = normalize_path(path)
        best_pkg = None
        best_len = -1
        for pkg, pdir in self.package_dirs.items():
            if norm == pdir or norm.startswith(pdir + "/"):
                if len(pdir) > best_len:
                    best_pkg = pkg
                    best_len = len(pdir)
        return best_pkg


def normalize_path(path: str) -> str:
    norm = path.strip().replace("\\", "/")
    while norm.startswith("./"):
        norm = norm[2:]
    return norm.rstrip("/")


def load_workspace_graph(root: pathlib.Path = ROOT) -> WorkspaceGraph:
    proc = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
        timeout=60,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise RuntimeError(f"cargo metadata failed (rc={proc.returncode}): {detail}")
    try:
        meta = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"cargo metadata returned invalid JSON: {exc}") from exc
    return graph_from_metadata(meta, root=root)


def graph_from_metadata(meta: dict[str, Any], root: pathlib.Path = ROOT) -> WorkspaceGraph:
    ws_ids = set(meta.get("workspace_members") or [])
    if not ws_ids:
        raise RuntimeError("cargo metadata has no workspace_members")
    root_resolved = root.resolve()
    ws_packages: dict[str, dict[str, Any]] = {}
    for pkg in meta.get("packages") or []:
        if pkg.get("id") in ws_ids:
            ws_packages[pkg["name"]] = pkg
    if not ws_packages:
        raise RuntimeError("cargo metadata workspace_members resolved to no packages")

    package_dirs: dict[str, str] = {}
    rev_map: dict[str, set[str]] = {name: set() for name in ws_packages}
    for name, pkg in ws_packages.items():
        manifest = pathlib.Path(pkg["manifest_path"]).resolve()
        try:
            rel_dir = manifest.parent.relative_to(root_resolved).as_posix()
        except ValueError:
            rel_dir = manifest.parent.as_posix()
        package_dirs[name] = rel_dir
        for dep in pkg.get("dependencies") or []:
            # Include all dependency kinds: normal (None), dev ("dev"), and build ("build").
            dep_name = dep.get("name")
            if dep_name in ws_packages:
                rev_map[dep_name].add(name)

    return WorkspaceGraph(
        packages=tuple(sorted(ws_packages)),
        package_dirs=package_dirs,
        rev_deps={k: frozenset(v) for k, v in rev_map.items()},
    )


def _git(root: pathlib.Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )


def _strip_rust_comments_and_strings(text: str) -> str:
    """Replace Rust comments and string/char literal bodies with whitespace or empty quotes."""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            nl = text.find("\n", i)
            i = n if nl == -1 else nl
            continue
        if c == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if text[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
            continue
        if c == "r" or (c == "b" and nxt == "r"):
            j = i + (2 if c == "b" else 1)
            prev = text[i - 1] if i > 0 else ""
            if not (prev.isalnum() or prev == "_"):
                hashes = 0
                while j < n and text[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and text[j] == '"':
                    end_pat = '"' + ("#" * hashes)
                    end = text.find(end_pat, j + 1)
                    if end == -1:
                        i = n
                    else:
                        out.extend("\n" * text[j + 1 : end].count("\n"))
                        i = end + len(end_pat)
                    out.append('""')
                    continue
        if c == '"':
            j = i + 1
            while j < n:
                ch = text[j]
                if ch == "\\":
                    j += 2
                    continue
                if ch == '"':
                    j += 1
                    break
                if ch == "\n":
                    out.append("\n")
                j += 1
            out.append('""')
            i = j
            continue
        if c == "'":
            if nxt == "\\" and i + 3 < n and text[i + 3] == "'":
                out.append("''")
                i += 4
                continue
            if i + 2 < n and nxt != "'" and text[i + 2] == "'":
                out.append("''")
                i += 3
                continue
        out.append(c)
        i += 1
    return "".join(out)


_PLATFORM_STD_OS_RE = re.compile(r"\bstd::os::(?:unix|windows)\b")
_PLATFORM_CFG_CALL_RE = re.compile(r"\b(cfg_attr|cfg\s*!?)\s*\(")
_PLATFORM_CFG_TOKEN_RE = re.compile(r"\b(?:unix|windows|target_os)\b")


def rust_has_platform_cfg(text: str) -> bool:
    """Return True when Rust source has cfg/cfg_attr/cfg! platform conditions or std::os::unix/windows."""
    code = _strip_rust_comments_and_strings(text)
    if _PLATFORM_STD_OS_RE.search(code):
        return True
    n = len(code)
    for m in _PLATFORM_CFG_CALL_RE.finditer(code):
        is_cfg_attr = m.group(1) == "cfg_attr"
        start = m.end()
        depth = 1
        i = start
        cond_end = None
        while i < n and depth > 0:
            ch = code[i]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif ch == "," and depth == 1 and is_cfg_attr and cond_end is None:
                cond_end = i
            i += 1
        if depth != 0:
            end = n
        elif is_cfg_attr and cond_end is not None:
            end = cond_end
        else:
            end = i - 1
        if _PLATFORM_CFG_TOKEN_RE.search(code[start:end]):
            return True
    return False


def _read_git_file(root: pathlib.Path, rev: str, path: str) -> str | None:
    res = subprocess.run(
        ["git", "show", f"{rev}:{path}"],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    return res.stdout.decode("utf-8", errors="replace")


def _file_has_platform_cfg(
    root: pathlib.Path,
    path: str,
    *,
    base: str | None = None,
    head: str | None = None,
) -> bool:
    if not path.endswith(".rs"):
        return False
    if base and head and base != ZERO_SHA:
        # Check both sides of the diff so removing the last cfg still triggers a Windows build.
        for rev in (base, head):
            content = _read_git_file(root, rev, path)
            if content is not None and rust_has_platform_cfg(content):
                return True
        return False
    # When the planner receives only file names (no diff refs), reading the file as it is now is enough.
    disk_path = root / path
    if not disk_path.is_file():
        return False
    return rust_has_platform_cfg(disk_path.read_text(encoding="utf-8", errors="replace"))


def _resolve_diff_base(root: pathlib.Path, base: str | None) -> str | None:
    if base:
        return base
    if _git(root, "rev-parse", "--verify", "HEAD^2").returncode == 0:
        return "HEAD^1"
    pr_base = os.environ.get("PR_BASE_SHA", "").strip()
    return pr_base or None


def resolve_changed_files(
    root: pathlib.Path,
    *,
    base: str | None = None,
    head: str = "HEAD",
) -> tuple[list[str] | None, str]:
    base = _resolve_diff_base(root, base)
    if not base or base == ZERO_SHA:
        return None, "missing diff base commit"

    if _git(root, "cat-file", "-e", f"{base}^{{commit}}").returncode != 0:
        fetch = _git(root, "fetch", "--no-tags", "--depth=1", "origin", base)
        if fetch.returncode != 0:
            return None, f"unable to resolve diff base {base!r}"

    if _git(root, "cat-file", "-e", f"{head}^{{commit}}").returncode != 0:
        return None, f"unable to resolve diff head {head!r}"

    res = _git(root, "diff", "--name-only", "--no-renames", "-z", base, head, "--")
    if res.returncode != 0:
        return None, f"git diff failed: {res.stderr.strip()}"
    files = [normalize_path(p) for p in res.stdout.split("\0") if p]
    if not files:
        return None, "empty diff file list"
    return files, f"diff {base}..{head} ({len(files)} files)"


@dataclass
class _PlanState:
    fail_wide: bool = False
    reasons: list[str] = field(default_factory=list)
    platforms: set[str] = field(default_factory=set)
    seed_crates: set[str] = field(default_factory=set)
    explicit_packages: set[str] = field(default_factory=set)
    all_workspace_crates: bool = False
    broad_linux: bool = False
    broad_platforms: bool = False
    run_doctests: bool = False
    run_windows_sandbox: bool = False
    windows_sandbox_only: bool = True
    windows_compile_only: bool = False
    scopes: set[str] = field(default_factory=set)
    cli_common_preds: set[str] = field(default_factory=set)
    cli_linux_preds: set[str] = field(default_factory=set)
    cli_windows_preds: set[str] = field(default_factory=set)
    cli_full_linux: bool = False
    consumers: dict[str, bool] = field(
        default_factory=lambda: {k: False for k in NON_CARGO_CONSUMERS}
    )

    def mark_fail_wide(self, reason: str) -> None:
        self.fail_wide = True
        self.reasons.append(reason)
        self.platforms.update(ALL_PLATFORMS)
        self.all_workspace_crates = True
        self.broad_linux = True
        self.broad_platforms = True
        self.run_doctests = True
        self.run_windows_sandbox = True
        self.windows_sandbox_only = False
        self.cli_full_linux = True
        self.scopes.add("fail_wide")
        for key in NON_CARGO_CONSUMERS:
            self.consumers[key] = True


def _add_tui_scopes(state: _PlanState) -> None:
    state.platforms.update(ALL_PLATFORMS)
    state.scopes.add("tui")
    state.cli_common_preds.update(TUI_CLI_PREDICATES)
    state.windows_sandbox_only = False


def _add_lua_api_scopes(state: _PlanState) -> None:
    state.consumers["lua"] = True
    state.scopes.add("lua_public_api")
    state.cli_common_preds.update(LUA_CONSUMER_PREDICATES)
    state.windows_sandbox_only = False


def _add_approval_scopes(state: _PlanState) -> None:
    state.scopes.add("approvals")
    state.cli_common_preds.update(APPROVAL_CONSUMER_PREDICATES)
    state.windows_sandbox_only = False


def _add_shared_sandbox_scopes(state: _PlanState) -> None:
    state.platforms.update(ALL_PLATFORMS)
    state.run_windows_sandbox = True
    state.windows_sandbox_only = False
    state.scopes.add("sandbox_shared")
    state.cli_common_preds.update(SANDBOX_SHARED_PREDICATES)
    state.cli_linux_preds.add("test(/^suite::net_proxy_linux::/)")


def _add_file_tool_scopes(state: _PlanState) -> None:
    state.platforms.update(("linux", "windows"))
    state.scopes.add("file_tools")
    state.cli_common_preds.update(FILE_TOOL_CLI_PREDICATES)
    state.windows_sandbox_only = False


def _classify_mare_binding(path: str, state: _PlanState) -> bool:
    state.seed_crates.add("mare-binding")
    state.consumers["rust_lint"] = True
    state.consumers["lua"] = True
    state.scopes.add("lua_public_api")
    state.cli_common_preds.update(LUA_CONSUMER_PREDICATES)

    if path.startswith("crates/mare-binding/src/platform/"):
        if path in WIN_ONLY_BINDING_PLATFORM_FILES:
            state.platforms.add("windows")
            if path.endswith("job_win.rs"):
                state.run_windows_sandbox = True
            state.cli_windows_preds.update(PLATFORM_PROCESS_PREDICATES)
            state.cli_windows_preds.add("test(/long_one_shot_scripts/)")
            state.scopes.add("windows_platform")
        else:
            state.platforms.update(ALL_PLATFORMS)
            state.cli_common_preds.update(TUI_CLI_PREDICATES)
            state.cli_common_preds.update(PLATFORM_PROCESS_PREDICATES)
            state.cli_windows_preds.add("test(/long_one_shot_scripts/)")
            state.windows_sandbox_only = False
            state.scopes.add("platform_pty")
        return True

    if path.startswith("crates/mare-binding/src/winsandbox/"):
        state.platforms.add("windows")
        state.run_windows_sandbox = True
        state.scopes.add("windows_sandbox")
        # Portable Rust files in winsandbox/ also compile and unit-test on Linux.
        if not path.endswith("_win.rs") and not path.endswith("station_tests.rs"):
            state.platforms.add("linux")
            state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-binding/src/ossandbox/"):
        if path.startswith(LINUX_ONLY_OSSANDBOX_PREFIXES):
            state.platforms.add("linux")
            state.scopes.add("linux_sandbox")
            state.cli_linux_preds.update(SANDBOX_SHARED_PREDICATES)
            state.cli_linux_preds.add("test(/^suite::net_proxy_linux::/)")
        elif path.endswith("/seatbelt.rs"):
            state.platforms.update(("linux", "macos"))
            state.scopes.add("macos_sandbox")
            state.cli_common_preds.update(SANDBOX_SHARED_PREDICATES)
            state.windows_sandbox_only = False
        else:
            _add_shared_sandbox_scopes(state)
        return True

    if path.startswith(("crates/mare-binding/src/netproxy", "crates/mare-binding/src/netauth")):
        _add_shared_sandbox_scopes(state)
        state.cli_common_preds.add("test(/^suite::net::/)")
        return True

    if path.startswith("crates/mare-binding/src/net_unix.rs"):
        state.platforms.update(("linux", "macos"))
        state.cli_common_preds.add("test(/^suite::net::/)")
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-binding/src/ui") or path == "crates/mare-binding/src/ui_wire.rs":
        _add_tui_scopes(state)
        return True

    if path == "crates/mare-binding/src/approval.rs":
        state.platforms.add("linux")
        _add_approval_scopes(state)
        return True

    if path.startswith(
        (
            "crates/mare-binding/src/clipboard.rs",
            "crates/mare-binding/src/pty",
        )
    ):
        _add_tui_scopes(state)
        state.cli_common_preds.update(PLATFORM_PROCESS_PREDICATES)
        return True

    if path.startswith("crates/mare-binding/src/exec_server/"):
        state.platforms.update(ALL_PLATFORMS)
        state.cli_common_preds.update(REMOTE_EXEC_PREDICATES)
        state.windows_sandbox_only = False
        return True

    if path.startswith(("crates/mare-binding/src/proc/", "crates/mare-binding/src/shell")):
        state.platforms.update(ALL_PLATFORMS)
        state.cli_windows_preds.add("test(/long_one_shot_scripts/)")
        state.cli_common_preds.update(PLATFORM_PROCESS_PREDICATES)
        state.cli_common_preds.add("test(/^suite::tools::/)")
        state.windows_sandbox_only = False
        return True

    state.platforms.add("linux")
    state.windows_sandbox_only = False
    return True


def _classify_mare_plugin(path: str, state: _PlanState) -> bool:
    state.consumers["lua"] = True
    state.scopes.add("lua_public_api")

    if path.startswith("crates/mare-plugin/preset/tests/"):
        state.platforms.add("linux")
        state.explicit_packages.add("mare-cli")
        state.cli_linux_preds.add("test(/^suite::lua_specs::/)")
        state.windows_sandbox_only = False
        return True

    state.seed_crates.add("mare-plugin")
    state.cli_common_preds.update(LUA_CONSUMER_PREDICATES)
    if not path.startswith("crates/mare-plugin/preset/"):
        state.consumers["rust_lint"] = True

    if (
        path.startswith(
            (
                "crates/mare-plugin/preset/plugins/",
                "crates/mare-plugin/preset/types/",
                "crates/mare-plugin/src/engines/",
            )
        )
        or path == "crates/mare-plugin/src/contracts/service_contracts_lua.rs"
    ):
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True

    if (
        path == "crates/mare-plugin/preset/plugins/permissions.lua"
        or path.startswith("crates/mare-plugin/preset/plugins/lua/permissions/")
    ):
        _add_shared_sandbox_scopes(state)
        _add_approval_scopes(state)
        # Linux runs all rpc::/acp:: unit tests that drive permissions/approvals; macOS/Windows stay narrow.
        state.cli_linux_preds.update(("test(/^rpc::/)", "test(/^acp::/)"))
        return True

    if (
        path in (
            "crates/mare-plugin/preset/plugins/ui.lua",
            "crates/mare-plugin/preset/plugins/keymap.lua",
            "crates/mare-plugin/preset/plugins/subagent.lua",
        )
        or path.startswith(
            (
                "crates/mare-plugin/preset/plugins/lua/ui/",
                "crates/mare-plugin/preset/plugins/lua/agent-approvals/",
                "crates/mare-plugin/preset/plugins/lua/agents/",
                "crates/mare-plugin/preset/plugins/lua/statusline/",
                "crates/mare-plugin/preset/plugins/lua/subagent/",
                "crates/mare-plugin/src/engines/ui.rs",
                "crates/mare-plugin/src/engines/keymap.rs",
            )
        )
    ):
        _add_tui_scopes(state)
        _add_approval_scopes(state)
        # Linux runs all rpc::/acp:: unit tests (ui_bridge, forward_ui, approvals, turns); macOS/Windows stay narrow.
        state.cli_linux_preds.update(("test(/^rpc::/)", "test(/^acp::/)"))
        return True

    state.platforms.add("linux")
    state.windows_sandbox_only = False
    if path == "crates/mare-plugin/preset/NEWS.md" or path.startswith("crates/mare-plugin/preset/types/"):
        # NEWS.md (read only by mare-plugin unit tests and plugins.news()) and generated LuaLS
        # declarations under preset/types/ carry no runtime behaviour; keep main's narrow plan.
        return True
    # Everything else under crates/mare-plugin/ outside the early branches (including preset/skills/,
    # which is listed in the system prompt, and preset/resources/models_dev.json.gz) runs full
    # mare-cli (unit tests included) on Linux so no plugin's own suites or callers are skipped.
    state.cli_full_linux = True
    return True


def _classify_mare_cli(path: str, state: _PlanState) -> bool:
    state.seed_crates.add("mare-cli")
    state.consumers["rust_lint"] = True

    if path.startswith(("crates/mare-cli/src/app/", "crates/mare-cli/src/terminal.rs")):
        _add_tui_scopes(state)
        return True

    if path.startswith(DOCS_GEN_CLI_PREFIXES):
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True
    if path.startswith("crates/mare-cli/src/rpc/"):
        state.consumers["sdk"] = True

    if path == "crates/mare-cli/src/sandbox_cmd.rs":
        _add_shared_sandbox_scopes(state)
        return True

    if path == "crates/mare-cli/src/cli.rs":
        state.platforms.add("linux")
        state.cli_linux_preds.update(("test(/^cli::/)", "test(/^suite::cli::/)", "test(/^suite::commands::/)"))
        state.windows_sandbox_only = False
        return True

    if path == "crates/mare-cli/src/commands.rs":
        state.platforms.add("linux")
        state.cli_linux_preds.update(("test(/^suite::commands::/)", "test(/^suite::cli::/)"))
        state.windows_sandbox_only = False
        return True

    if path == "crates/mare-cli/src/acp/approvals.rs" or path == "crates/mare-cli/src/rpc/forward_approvals.rs":
        state.platforms.add("linux")
        _add_approval_scopes(state)
        return True

    if path.startswith("crates/mare-cli/src/"):
        state.platforms.add("linux")
        state.cli_full_linux = True
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-cli/tests/suite/"):
        rel = path[len("crates/mare-cli/tests/suite/") :]
        head = rel.split("/", 1)[0]
        stem = head[:-3] if head.endswith(".rs") else head

        if stem in ("win_sandbox", "win_process"):
            state.platforms.add("windows")
            if stem == "win_sandbox":
                state.run_windows_sandbox = True
                state.scopes.add("windows_sandbox")
            else:
                state.cli_windows_preds.add("test(/^suite::win_process::/)")
                state.windows_sandbox_only = False
            return True

        if stem in ("net_proxy_linux", "sandbox_churn"):
            state.platforms.add("linux")
            state.scopes.add("linux_sandbox")
            target = SUITE_FILE_ALIASES.get(stem, f"suite::{stem}::")
            state.cli_linux_preds.add(f"test(/^{re.escape(target)}/)")
            state.windows_sandbox_only = False
            return True

        if stem in ("tui", "tui_pty", "tui_followups", "terminal", "render", "onboarding_extras", "snapshots"):
            state.platforms.update(ALL_PLATFORMS)
            state.scopes.add("tui")
            target = SUITE_FILE_ALIASES.get(stem, f"suite::{stem}::")
            state.cli_common_preds.add(f"test(/^{re.escape(target)}/)")
            state.windows_sandbox_only = False
            return True

        if stem in ("sandbox", "sandbox_expect", "deny_read", "permissions"):
            state.platforms.update(ALL_PLATFORMS)
            if stem == "permissions" or stem.startswith("sandbox"):
                state.run_windows_sandbox = True
            target = SUITE_FILE_ALIASES.get(stem, f"suite::{stem}::")
            state.cli_common_preds.add(f"test(/^{re.escape(target)}/)")
            state.windows_sandbox_only = False
            return True

        if stem in ("lua_specs", "lua_regressions", "lua_runtime_transitions"):
            state.platforms.add("linux")
            state.scopes.add("lua_public_api")
            state.cli_linux_preds.add(f"test(/^suite::{re.escape(stem)}::/)")
            state.windows_sandbox_only = False
            return True

        if stem == "tools":
            state.platforms.add("linux")
            state.cli_linux_preds.add("test(/^suite::tools::/)")
            if "bash_shell" in rel:
                state.platforms.add("windows")
                state.cli_windows_preds.add("test(/long_one_shot_scripts/)")
            state.windows_sandbox_only = False
            return True

        if stem == "mod":
            state.platforms.add("linux")
            state.cli_full_linux = True
            state.windows_sandbox_only = False
            return True

        state.platforms.add("linux")
        target = SUITE_FILE_ALIASES.get(stem, f"suite::{stem}::")
        state.cli_linux_preds.add(f"test(/^{re.escape(target)}/)")
        state.windows_sandbox_only = False
        return True

    if path.startswith(
        (
            "crates/mare-cli/tests/all.rs",
            "crates/mare-cli/tests/common/",
            "crates/mare-cli/tests/fake_mcp/",
            "crates/mare-cli/tests/fixtures/",
        )
    ):
        state.platforms.update(ALL_PLATFORMS)
        state.cli_full_linux = True
        state.broad_platforms = True
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-cli/"):
        state.platforms.add("linux")
        state.cli_full_linux = True
        state.windows_sandbox_only = False
        return True

    return False


def _classify_crate_file(path: str, state: _PlanState, graph: WorkspaceGraph) -> bool:
    if path.startswith(FILE_TOOL_PATHS):
        # in addition to the owning crate's own classification below
        _add_file_tool_scopes(state)

    if path.endswith("/Cargo.toml") or path.endswith("/build.rs"):
        pkg = graph.package_for_path(path)
        if pkg:
            state.seed_crates.add(pkg)
        else:
            state.all_workspace_crates = True
        state.platforms.update(ALL_PLATFORMS)
        state.consumers["rust_lint"] = True
        state.consumers["deny"] = True
        state.consumers["trivy"] = True
        state.consumers["nix"] = True
        state.broad_linux = True
        state.broad_platforms = True
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-tui/"):
        state.seed_crates.add("mare-tui")
        state.consumers["rust_lint"] = True
        _add_tui_scopes(state)
        return True

    if path.startswith("crates/mare-protocol/"):
        state.seed_crates.add("mare-protocol")
        state.platforms.update(ALL_PLATFORMS)
        state.consumers["rust_lint"] = True
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True
        state.consumers["sdk"] = True
        state.broad_linux = True
        state.broad_platforms = True
        state.run_doctests = True
        state.windows_sandbox_only = False
        state.scopes.add("broad_protocol")
        return True

    if path.startswith("crates/mare-shared/"):
        state.seed_crates.add("mare-shared")
        state.platforms.update(ALL_PLATFORMS)
        state.consumers["rust_lint"] = True
        state.broad_linux = True
        state.broad_platforms = True
        state.run_doctests = True
        state.windows_sandbox_only = False
        state.scopes.add("broad_shared")
        if path.startswith("crates/mare-shared/src/lua/"):
            _add_lua_api_scopes(state)
        if path.startswith("crates/mare-shared/src/style/"):
            _add_tui_scopes(state)
        if path.startswith(
            (
                "crates/mare-shared/src/keymap_contexts.rs",
                "crates/mare-shared/src/config_schema.rs",
                "crates/mare-shared/src/schema",
                "crates/mare-shared/src/ui.rs",
                "crates/mare-shared/src/wire_projection.rs",
            )
        ):
            state.consumers["docs_site"] = True
            state.consumers["docs_gen"] = True
        return True

    if path.startswith("crates/mare-kernel/"):
        if path.startswith("crates/mare-kernel/lua-specs/"):
            state.platforms.add("linux")
            state.explicit_packages.add("mare-cli")
            state.consumers["lua"] = True
            state.cli_linux_preds.add("test(/^suite::lua_specs::/)")
            state.windows_sandbox_only = False
            state.scopes.add("lua_public_api")
            return True
        if path == "crates/mare-kernel/lua/cordis/LICENSE":
            state.consumers["deny"] = True
            state.consumers["nix"] = True
            state.consumers["release_dry_run"] = True
            return True
        state.seed_crates.add("mare-kernel")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        _add_lua_api_scopes(state)
        state.cli_linux_preds.update(("test(/^suite::kernel::/)", "test(/^suite::kernel_contracts::/)"))
        return True

    if path.startswith("crates/mare-binding/"):
        return _classify_mare_binding(path, state)

    if path.startswith("crates/mare-plugin/"):
        return _classify_mare_plugin(path, state)

    if path.startswith("crates/mare-host/"):
        state.seed_crates.add("mare-host")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        if path.startswith("crates/mare-host/src/approvals/"):
            _add_approval_scopes(state)
            if path.endswith(("net.rs", "permission_grants.rs")):
                _add_shared_sandbox_scopes(state)
        elif path.startswith(("crates/mare-host/src/ui_", "crates/mare-host/src/frontend.rs")):
            _add_tui_scopes(state)
        else:
            state.cli_full_linux = True
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-config/"):
        state.seed_crates.add("mare-config")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True
        if path.endswith(".lua"):
            state.consumers["lua"] = True
        state.cli_linux_preds.update(("test(/^suite::config::/)", "test(/^suite::options/)"))
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-store/"):
        state.seed_crates.add("mare-store")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        state.cli_linux_preds.update(("test(/^suite::session/)", "test(/^suite::compaction/)", "test(/^suite::spill::/)"))
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-edit/"):
        state.seed_crates.add("mare-edit")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        state.cli_linux_preds.update(("test(/^app::editor_bridge::/)", "test(/^suite::tui::editor_api::/)"))
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-exec/"):
        state.seed_crates.add("mare-exec")
        state.platforms.update(ALL_PLATFORMS)
        state.consumers["rust_lint"] = True
        state.cli_common_preds.update(REMOTE_EXEC_PREDICATES)
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-plugin-manager/"):
        state.seed_crates.add("mare-plugin-manager")
        state.platforms.add("linux")
        state.consumers["rust_lint"] = True
        state.cli_linux_preds.update(("test(/^suite::packages::/)", "test(/^suite::plugins::/)"))
        state.windows_sandbox_only = False
        return True

    if path.startswith("crates/mare-cli/"):
        return _classify_mare_cli(path, state)

    return False


def _classify_non_crate_file(path: str, state: _PlanState) -> bool:
    if path in (".release-please-manifest.json", "scripts/ci_plan.py"):
        state.mark_fail_wide(f"critical CI/release metadata file changed: {path}")
        return True

    if path.startswith(("docs/", "docs-site/", "examples/")):
        state.consumers["docs_site"] = True
        if path in ("docs-site/package.json", "docs-site/package-lock.json"):
            state.consumers["trivy"] = True
        return True

    if path == "scripts/windows_sandbox_ci.ps1":
        state.consumers["scripts"] = True
        state.platforms.add("windows")
        state.run_windows_sandbox = True
        state.explicit_packages.add("mare-cli")
        state.scopes.add("windows_sandbox")
        return True

    if path in ("scripts/check_lua_public_api.py",) or fnmatch.fnmatch(path, "scripts/lua_api_*.py"):
        state.consumers["scripts"] = True
        state.consumers["lua"] = True
        state.scopes.add("lua_public_api")
        return True

    if path.startswith("sdk/"):
        state.consumers["sdk"] = True
        state.consumers["scripts"] = True
        return True

    if path in ("scripts/gen_sdk.py", "scripts/test_gen_sdk.py"):
        state.consumers["scripts"] = True
        state.consumers["sdk"] = True
        return True

    if path in DOCS_GEN_SCRIPTS:
        state.consumers["scripts"] = True
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True
        return True

    if path in RELEASE_SCRIPTS:
        state.consumers["scripts"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path in ("scripts/nextest_test_home.py", "scripts/test_nextest_test_home.py"):
        state.consumers["scripts"] = True
        state.platforms.update(ALL_PLATFORMS)
        state.explicit_packages.add("mare-tui")
        state.run_doctests = True
        state.windows_sandbox_only = False
        return True

    if path.startswith(("scripts/", "evals/")):
        state.consumers["scripts"] = True
        return True

    if path.startswith(".github/workflows/"):
        state.consumers["yaml"] = True
        state.consumers["workflows"] = True
        state.consumers["scripts"] = True
        state.consumers["trivy"] = True
        if path in (".github/workflows/docs.yml", ".github/workflows/docs-deploy.yml"):
            state.consumers["docs_site"] = True
            state.consumers["docs_gen"] = True
        if path == ".github/workflows/nix.yaml":
            state.consumers["nix"] = True
        if path in (
            ".github/workflows/release-dry-run.yaml",
            ".github/workflows/release.yaml",
            ".github/workflows/release-please.yaml",
            ".github/workflows/release-candidate.yml",
        ):
            state.consumers["release_dry_run"] = True
        return True

    if path.startswith(".github/actions/"):
        state.consumers["yaml"] = True
        state.consumers["workflows"] = True
        state.consumers["scripts"] = True
        state.consumers["trivy"] = True
        if path.startswith(".github/actions/setup-rust/"):
            state.platforms.update(ALL_PLATFORMS)
            state.all_workspace_crates = True
            state.broad_linux = True
            state.broad_platforms = True
            state.consumers["rust_lint"] = True
            state.consumers["docs_site"] = True
            state.consumers["docs_gen"] = True
            state.consumers["release_dry_run"] = True
            state.windows_sandbox_only = False
        elif path.startswith((".github/actions/setup-nfpm/", ".github/actions/setup-cargo-about/")):
            state.consumers["release_dry_run"] = True
        return True

    if path == ".github/dependabot.yml":
        state.consumers["yaml"] = True
        state.consumers["scripts"] = True
        return True

    if path == ".github/ci-tools.json":
        state.consumers["lua"] = True
        state.consumers["scripts"] = True
        state.consumers["docs_site"] = True
        state.consumers["docs_gen"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path.startswith(".github/ISSUE_TEMPLATE/") or path in (
        ".github/PULL_REQUEST_TEMPLATE.md",
        ".github/pull_request_template.md",
    ):
        if path.endswith((".yml", ".yaml")):
            state.consumers["yaml"] = True
        return True

    if path == ".yamllint.yaml":
        state.consumers["yaml"] = True
        return True

    if path in (".stylua.toml", ".luarc.json") or path.endswith(".lua"):
        state.consumers["lua"] = True
        return True

    if path in (".python-version", "release-please-config.json", "CONTRIBUTING.md"):
        state.consumers["scripts"] = True
        if path in (".python-version", "release-please-config.json"):
            state.consumers["release_dry_run"] = True
        return True

    if path == ".nvmrc":
        state.consumers["docs_site"] = True
        state.consumers["scripts"] = True
        return True

    if path in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
        state.platforms.update(ALL_PLATFORMS)
        state.all_workspace_crates = True
        state.broad_linux = True
        state.broad_platforms = True
        state.run_doctests = True
        state.consumers["rust_lint"] = True
        state.consumers["deny"] = True
        state.consumers["trivy"] = True
        state.consumers["nix"] = True
        state.consumers["release_dry_run"] = True
        state.windows_sandbox_only = False
        if path in ("Cargo.toml", "rust-toolchain.toml"):
            state.consumers["docs_site"] = True
            state.consumers["docs_gen"] = True
        return True

    if path in ("deny.toml", "about.toml"):
        state.consumers["deny"] = True
        state.consumers["trivy"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path in ("LICENSE", "THIRD_PARTY_NOTICES.md") or path.startswith("licenses/"):
        state.consumers["deny"] = True
        state.consumers["nix"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path == "Dockerfile":
        state.consumers["trivy"] = True
        return True

    if path == "Dockerfile.release":
        state.consumers["trivy"] = True
        state.consumers["scripts"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path in ("flake.nix", "flake.lock"):
        state.consumers["nix"] = True
        if path == "flake.lock":
            state.consumers["trivy"] = True
        if path == "flake.nix":
            state.consumers["scripts"] = True
        return True

    if path in ("install.sh", "install.ps1"):
        state.consumers["scripts"] = True
        state.consumers["release_dry_run"] = True
        return True

    if path in ("rustfmt.toml", "clippy.toml"):
        state.consumers["rust_lint"] = True
        return True

    if path == ".config/nextest.toml" or path.startswith(".cargo/"):
        state.platforms.update(ALL_PLATFORMS)
        state.all_workspace_crates = True
        state.broad_linux = True
        state.broad_platforms = True
        state.consumers["rust_lint"] = True
        if path.startswith(".cargo/"):
            state.consumers["trivy"] = True
        state.windows_sandbox_only = False
        return True

    if fnmatch.fnmatch(path, "README*.md"):
        state.consumers["docs_site"] = True
        return True

    if path in IGNORED_METADATA_FILES:
        return True

    return False


def _format_packages_args(packages: list[str]) -> str:
    return " ".join(f"-p {pkg}" for pkg in packages)


def _join_or(exprs: list[str], *, wrap: bool = False) -> str:
    unique = list(dict.fromkeys(e for e in exprs if e))
    if not unique:
        return ""
    if len(unique) == 1:
        return unique[0]
    joined = " | ".join(unique)
    return f"({joined})" if wrap else joined


def _build_platform_filter(
    *,
    platform: str,
    packages: list[str],
    state: _PlanState,
) -> str:
    if platform == "linux" and state.broad_linux:
        return ""

    if platform in ("macos", "windows") and state.broad_platforms:
        cli_preds = set(BROAD_PLATFORM_SUITES)
        cli_preds.update(state.cli_common_preds)
        if platform == "windows":
            cli_preds.update(state.cli_windows_preds)
            cli_preds.add("test(/long_one_shot_scripts/)")
        cli_expr = _join_or(sorted(cli_preds))
        if not packages:
            if not state.all_workspace_crates:
                return ""
            cli_wrapped = _join_or(sorted(cli_preds), wrap=True)
            return f"kind(lib) | (package(mare-cli) & {cli_wrapped})"
        non_cli = [p for p in packages if p != "mare-cli"]
        terms: list[str] = []
        if non_cli:
            terms.append(" | ".join(f"(package({p}) & kind(lib))" for p in non_cli))
        if "mare-cli" in packages:
            terms.append(f"(package(mare-cli) & (kind(lib) | {cli_expr}))")
        return _join_or(terms)

    if not packages:
        return ""

    non_cli = [p for p in packages if p != "mare-cli"]
    terms = []

    for pkg in non_cli:
        terms.append(f"package({pkg})")

    if "mare-cli" in packages:
        if platform == "linux" and state.cli_full_linux:
            terms.append("package(mare-cli)")
        else:
            preds = set(state.cli_common_preds)
            if platform == "linux":
                preds.update(state.cli_linux_preds)
            elif platform == "windows":
                preds.update(state.cli_windows_preds)
                if state.run_windows_sandbox and not state.windows_sandbox_only and not preds:
                    preds.add("test(/^suite::win_sandbox::/)")
            if preds:
                if platform == "windows" and state.run_windows_sandbox:
                    # suite::win_sandbox:: runs in the dedicated --no-capture Windows sandbox step.
                    inner = _join_or(sorted(p for p in preds if "win_sandbox" not in p), wrap=True)
                    if inner:
                        terms.append(f"(package(mare-cli) & {inner})")
                else:
                    inner = _join_or(sorted(preds), wrap=True)
                    terms.append(f"(package(mare-cli) & {inner})")
            elif not (platform == "windows" and state.run_windows_sandbox):
                terms.append("package(mare-cli)")

    return _join_or(terms)


def compute_plan(
    *,
    files: list[str] | None,
    graph: WorkspaceGraph | None = None,
    root: pathlib.Path = ROOT,
    diff_reason: str = "",
    base: str | None = None,
    head: str | None = None,
) -> dict[str, Any]:
    state = _PlanState()

    if graph is None:
        try:
            graph = load_workspace_graph(root)
        except Exception as exc:
            state.mark_fail_wide(f"workspace metadata error: {exc}")
            return _finalize_plan(state, files or [], graph=None)

    if files is None:
        state.mark_fail_wide(diff_reason or "unable to resolve changed files")
        return _finalize_plan(state, [], graph=graph)

    norm_files = [normalize_path(f) for f in files if normalize_path(f)]
    if not norm_files:
        state.mark_fail_wide("empty changed file list")
        return _finalize_plan(state, [], graph=graph)

    for path in norm_files:
        if path.startswith("crates/"):
            matched = _classify_crate_file(path, state, graph)
        else:
            matched = _classify_non_crate_file(path, state)
        if not matched:
            state.mark_fail_wide(f"unmatched path {path!r}")
            break

    if (
        not state.fail_wide
        and "windows" not in state.platforms
        and (state.seed_crates or state.explicit_packages or state.all_workspace_crates)
        and any(_file_has_platform_cfg(root, path, base=base, head=head) for path in norm_files)
    ):
        # Compile-only on Windows so platform-gated code still builds under -D warnings without
        # adding macOS (scarce runner) or running tests the planner did not ask for.
        state.platforms.add("windows")
        state.windows_compile_only = True
        state.windows_sandbox_only = False
        state.scopes.add("windows_compile")

    if not state.reasons:
        state.reasons.append(diff_reason or f"classified {len(norm_files)} file(s)")
    return _finalize_plan(state, norm_files, graph=graph)


def _finalize_plan(
    state: _PlanState,
    norm_files: list[str],
    *,
    graph: WorkspaceGraph | None,
) -> dict[str, Any]:
    if state.consumers["rust_lint"] or state.consumers["scripts"] or state.consumers["workflows"]:
        state.consumers["lint"] = True

    if graph is None:
        selected_packages: list[str] = []
    elif state.all_workspace_crates:
        selected_packages = list(graph.packages)
    else:
        closure = set(graph.reverse_closure(state.seed_crates))
        closure.update(p for p in state.explicit_packages if p in graph.packages)
        selected_packages = sorted(closure)

    if state.fail_wide:
        platforms = list(ALL_PLATFORMS)
    else:
        platforms = [p for p in ALL_PLATFORMS if p in state.platforms]

    if not platforms:
        selected_packages = []

    platform_plans: dict[str, dict[str, Any]] = {}
    for plat in ALL_PLATFORMS:
        enabled = plat in platforms
        pkgs = list(selected_packages) if enabled else []
        if plat == "windows" and enabled and state.run_windows_sandbox and state.windows_sandbox_only and not state.cli_common_preds:
            # Pure Windows sandbox change only needs mare-cli for win_sandbox + windows_sandbox_ci.ps1.
            if not pkgs:
                pkgs = ["mare-cli"]
        flt = "" if (plat == "windows" and state.windows_compile_only) else (_build_platform_filter(platform=plat, packages=pkgs, state=state) if enabled else "")
        # If Windows only needs the dedicated win_sandbox + enhanced steps, keep nextest_filter empty for the generic step.
        if (
            plat == "windows"
            and enabled
            and state.run_windows_sandbox
            and state.windows_sandbox_only
            and not state.cli_common_preds
            and not state.cli_windows_preds
            and not any(p != "mare-cli" for p in pkgs)
        ):
            flt = ""
        use_workspace_flag = state.all_workspace_crates or state.fail_wide or graph is None
        pkg_args = "--workspace" if (enabled and use_workspace_flag) else _format_packages_args(pkgs)
        platform_plans[plat] = {
            "enabled": enabled,
            "packages": pkgs,
            "packages_args": pkg_args,
            "filter": flt,
            "run_doctests": bool(enabled and plat == "linux" and state.run_doctests),
            **(
                {
                    "run_sandbox": bool(enabled and state.run_windows_sandbox),
                    "compile_only": bool(enabled and state.windows_compile_only),
                }
                if plat == "windows"
                else {}
            ),
        }

    # Canonical top-level nextest_filter prefers narrowed common/platform view (macos/linux).
    canonical_filter = (
        platform_plans["macos"]["filter"]
        or platform_plans["linux"]["filter"]
        or platform_plans["windows"]["filter"]
    )

    expected_jobs = ["start", "plan", "title"]
    if state.consumers["yaml"]:
        expected_jobs.append("yamllint")
    if state.consumers["workflows"]:
        expected_jobs.append("actionlint")
    if state.consumers["lint"]:
        expected_jobs.append("lint")
    if state.consumers["deny"]:
        expected_jobs.append("deny")
    if state.consumers["lua"]:
        expected_jobs.append("lua")
    if platform_plans["linux"]["enabled"]:
        expected_jobs.append("test-linux")
    if platform_plans["macos"]["enabled"]:
        expected_jobs.append("test-macos")
    if platform_plans["windows"]["enabled"]:
        expected_jobs.append("test-windows")
    if state.consumers["nix"]:
        expected_jobs.append("nix")
    if state.consumers["docs_site"]:
        expected_jobs.append("docs")
    if state.consumers["sdk"]:
        expected_jobs.append("sdk")
    if state.consumers["trivy"]:
        expected_jobs.append("security")
    if state.consumers["release_dry_run"]:
        expected_jobs.append("release-dry-run")

    top_use_workspace = bool(platforms) and (state.all_workspace_crates or state.fail_wide or graph is None)
    cargo_packages_args = "--workspace" if top_use_workspace else _format_packages_args(selected_packages)

    return {
        "fail_wide": state.fail_wide,
        "reason": "; ".join(state.reasons),
        "changed_files": norm_files,
        "scopes": sorted(state.scopes),
        "platforms": platforms,
        "run_linux": platform_plans["linux"]["enabled"],
        "run_macos": platform_plans["macos"]["enabled"],
        "run_windows": platform_plans["windows"]["enabled"],
        "run_windows_sandbox": bool(platform_plans["windows"]["enabled"] and state.run_windows_sandbox),
        "windows_compile_only": bool(platform_plans["windows"]["enabled"] and state.windows_compile_only),
        "cargo_packages": selected_packages,
        "cargo_packages_args": cargo_packages_args,
        "nextest_filter": canonical_filter,
        "linux": platform_plans["linux"],
        "macos": platform_plans["macos"],
        "windows": platform_plans["windows"],
        "consumers": dict(state.consumers),
        "expected_jobs": expected_jobs,
    }


def write_github_outputs(plan: dict[str, Any], out_path: pathlib.Path) -> None:
    consumers = plan["consumers"]
    pairs = {
        "fail_wide": "true" if plan["fail_wide"] else "false",
        "run_linux": "true" if plan["run_linux"] else "false",
        "run_macos": "true" if plan["run_macos"] else "false",
        "run_windows": "true" if plan["run_windows"] else "false",
        "run_windows_sandbox": "true" if plan["run_windows_sandbox"] else "false",
        "windows_compile_only": "true" if plan["windows_compile_only"] else "false",
        "cargo_packages_args": plan["cargo_packages_args"],
        "nextest_filter": plan["nextest_filter"],
        "linux_packages_args": plan["linux"]["packages_args"],
        "linux_filter": plan["linux"]["filter"],
        "linux_doctests": "true" if plan["linux"]["run_doctests"] else "false",
        "macos_packages_args": plan["macos"]["packages_args"],
        "macos_filter": plan["macos"]["filter"],
        "windows_packages_args": plan["windows"]["packages_args"],
        "windows_filter": plan["windows"]["filter"],
        "expected_jobs": json.dumps(plan["expected_jobs"], separators=(",", ":")),
    }
    for key in NON_CARGO_CONSUMERS:
        pairs[key] = "true" if consumers[key] else "false"

    with out_path.open("a", encoding="utf-8") as fh:
        for k, v in pairs.items():
            if "\n" in v:
                raise ValueError(f"github output {k!r} must be single-line")
            fh.write(f"{k}={v}\n")


def _load_json_arg(raw: str) -> Any:
    text = raw.strip()
    if text.startswith("@"):
        text = pathlib.Path(text[1:]).read_text(encoding="utf-8").strip()
    if not text:
        raise ValueError("empty JSON input")
    return json.loads(text)


def check_summary(
    *,
    planner_outcome: str,
    expected_jobs_raw: str,
    actual_results_raw: str,
) -> tuple[bool, list[str]]:
    messages: list[str] = []
    if planner_outcome != "success":
        return False, [f"planner outcome is {planner_outcome!r} (expected 'success')"]

    try:
        expected_data = _load_json_arg(expected_jobs_raw)
    except Exception as exc:
        return False, [f"invalid expected_jobs JSON: {exc}"]

    if isinstance(expected_data, list):
        expected = [str(x) for x in expected_data]
    elif isinstance(expected_data, dict):
        expected = [str(k) for k, v in expected_data.items() if v]
    else:
        return False, [f"expected_jobs must be a JSON list or object, got {type(expected_data).__name__}"]

    if not expected:
        return False, ["expected_jobs is empty"]

    try:
        actual_data = _load_json_arg(actual_results_raw)
    except Exception as exc:
        return False, [f"invalid actual_results JSON: {exc}"]

    if not isinstance(actual_data, dict):
        return False, [f"actual_results must be a JSON object, got {type(actual_data).__name__}"]

    actual: dict[str, str] = {}
    for k, v in actual_data.items():
        if isinstance(v, dict):
            actual[str(k)] = str(v.get("result", ""))
        else:
            actual[str(k)] = str(v)

    errors: list[str] = []
    expected_set = set(expected)
    for job in expected:
        if job not in actual:
            errors.append(f"expected job {job!r} is missing from actual results")
            continue
        res = actual[job]
        if res != "success":
            errors.append(f"expected job {job!r} has result {res!r} (expected 'success')")
        else:
            messages.append(f"expected job {job!r}: {res}")

    for job, res in sorted(actual.items()):
        if job in expected_set:
            continue
        if res in ("failure", "cancelled"):
            errors.append(f"unexpected job {job!r} has result {res!r}")
        else:
            messages.append(f"unselected job {job!r}: {res}")

    if errors:
        return False, [*messages, *errors]
    return True, messages


class CiPlanSelfTests(unittest.TestCase):
    PR58_FILES = [
        "crates/mare-tui/src/live_input.rs",
        "crates/mare-tui/src/tty.rs",
    ]
    PR66_FILES = [
        "crates/mare-binding/src/approval.rs",
        "crates/mare-binding/src/ui/modals.rs",
        "crates/mare-cli/src/app/view/modal.rs",
        "crates/mare-cli/src/app/view/render.rs",
        "crates/mare-cli/src/app/view/transcript.rs",
        "crates/mare-cli/tests/suite/tui.rs",
        "crates/mare-cli/tests/suite/tui/agents.rs",
        "crates/mare-cli/tests/suite/tui/dialogs/approvals_and_select.rs",
        "crates/mare-cli/tests/suite/tui/dialogs/questions_and_child.rs",
        "crates/mare-cli/tests/suite/tui/dialogs/snapshots/all__suite__tui__dialogs__questions_and_child__subagent_approval_dialog.snap",
        "crates/mare-cli/tests/suite/tui/dialogs/snapshots/all__suite__tui__dialogs__questions_and_child__subagent_request_permissions_80col.snap",
        "crates/mare-cli/tests/suite/tui/snapshots/all__suite__tui__dialogs__approval_dialog.snap",
        "crates/mare-host/src/approvals/child.rs",
        "crates/mare-plugin/preset/plugins/lua/agent-approvals/dialog.lua",
        "crates/mare-plugin/preset/plugins/lua/agents/list.lua",
        "crates/mare-plugin/preset/plugins/lua/ui/transcript.lua",
        "crates/mare-plugin/preset/plugins/subagent.lua",
        "crates/mare-plugin/preset/plugins/ui.lua",
        "crates/mare-shared/src/style/mod.rs",
        "crates/mare-shared/src/style/wrap.rs",
    ]
    PR80_FILES = [
        "crates/mare-binding/src/netproxy.rs",
        "crates/mare-binding/src/netproxy_http.rs",
        "crates/mare-binding/src/ossandbox/deny_read.rs",
        "crates/mare-binding/src/winsandbox/enhanced.rs",
        "crates/mare-cli/src/cli.rs",
        "crates/mare-cli/src/commands.rs",
        "crates/mare-cli/src/sandbox_cmd.rs",
        "crates/mare-cli/tests/suite/permissions/presets.rs",
        "crates/mare-cli/tests/suite/tui/statusline.rs",
        "crates/mare-plugin/preset/plugins/lua/permissions/presets.lua",
        "crates/mare-plugin/preset/plugins/lua/review/git.lua",
        "crates/mare-plugin/preset/plugins/lua/statusline/git.lua",
        "crates/mare-plugin/preset/plugins/permissions.lua",
        "docs/en/reference/cli.md",
        "docs/en/use/permissions.md",
        "docs/ja/reference/cli.md",
        "docs/ja/use/permissions.md",
        "docs/zh/reference/cli.md",
        "docs/zh/use/permissions.md",
    ]

    @classmethod
    def setUpClass(cls) -> None:
        cls.graph = load_workspace_graph(ROOT)

    def test_reverse_closure_covers_normal_dev_build_edges(self):
        self.assertEqual(self.graph.reverse_closure({"mare-tui"}), ["mare-cli", "mare-tui"])
        proto_closure = set(self.graph.reverse_closure({"mare-protocol"}))
        self.assertTrue(
            {"mare-protocol", "mare-kernel", "mare-plugin", "mare-binding", "mare-store", "mare-host", "mare-cli"}.issubset(
                proto_closure
            ),
            proto_closure,
        )
        # Verify synthetic dev and build dependency edges are traversed.
        synthetic = graph_from_metadata(
            {
                "workspace_members": ["a", "b", "c"],
                "packages": [
                    {"id": "a", "name": "crate-a", "manifest_path": str(ROOT / "crates/a/Cargo.toml"), "dependencies": []},
                    {
                        "id": "b",
                        "name": "crate-b",
                        "manifest_path": str(ROOT / "crates/b/Cargo.toml"),
                        "dependencies": [{"name": "crate-a", "kind": "dev"}],
                    },
                    {
                        "id": "c",
                        "name": "crate-c",
                        "manifest_path": str(ROOT / "crates/c/Cargo.toml"),
                        "dependencies": [{"name": "crate-b", "kind": "build"}],
                    },
                ],
            }
        )
        self.assertEqual(synthetic.reverse_closure({"crate-a"}), ["crate-a", "crate-b", "crate-c"])

    def test_pr58_replay_tui_3_platforms_no_windows_sandbox(self):
        plan = compute_plan(files=self.PR58_FILES, graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], ["linux", "macos", "windows"])
        self.assertFalse(plan["run_windows_sandbox"])
        self.assertEqual(plan["cargo_packages"], ["mare-cli", "mare-tui"])
        self.assertIn("package(mare-tui)", plan["nextest_filter"])
        self.assertIn("suite::tui_pty::", plan["nextest_filter"])

    def test_single_file_live_input_only_tui_on_3_platforms(self):
        plan = compute_plan(files=["crates/mare-tui/src/live_input.rs"], graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], ["linux", "macos", "windows"])
        self.assertEqual(plan["cargo_packages"], ["mare-cli", "mare-tui"])
        self.assertFalse(plan["run_windows_sandbox"])
        for off in ("docs_site", "docs_gen", "nix", "trivy", "deny", "lua", "yaml", "workflows", "scripts", "release_dry_run"):
            self.assertFalse(plan["consumers"][off], f"{off} should be false for live_input.rs")
        self.assertTrue(plan["consumers"]["rust_lint"])

    def test_pr66_replay_lua_public_api_tui_and_approvals(self):
        plan = compute_plan(files=self.PR66_FILES, graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], ["linux", "macos", "windows"])
        self.assertFalse(plan["run_windows_sandbox"])
        self.assertTrue(plan["consumers"]["lua"])
        self.assertTrue(plan["consumers"]["docs_site"])
        self.assertTrue(plan["consumers"]["docs_gen"])
        self.assertIn("lua_public_api", plan["scopes"])
        self.assertIn("tui", plan["scopes"])
        self.assertIn("approvals", plan["scopes"])
        for needle in ("suite::lua_specs::", "suite::plugins::", "suite::tui::", "suite::permissions::", "suite::subagents::"):
            self.assertIn(needle, plan["macos"]["filter"])
            self.assertIn(needle, plan["windows"]["filter"])

    def test_pr80_replay_windows_sandbox_and_3_platform_tests_and_docs(self):
        plan = compute_plan(files=self.PR80_FILES, graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], ["linux", "macos", "windows"])
        self.assertTrue(plan["run_windows_sandbox"])
        self.assertTrue(plan["consumers"]["lua"])
        self.assertTrue(plan["consumers"]["docs_site"])
        self.assertTrue(plan["consumers"]["docs_gen"])
        self.assertFalse(plan["consumers"]["nix"])
        self.assertFalse(plan["consumers"]["trivy"])
        self.assertIn("suite::sandbox::", plan["macos"]["filter"])
        self.assertIn("suite::permissions::", plan["windows"]["filter"])

    def test_docs_only_pr(self):
        plan = compute_plan(files=["docs/en/use/tui.md"], graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], [])
        self.assertEqual(plan["cargo_packages"], [])
        self.assertTrue(plan["consumers"]["docs_site"])
        self.assertFalse(plan["consumers"]["docs_gen"])
        for off in ("yaml", "workflows", "lint", "rust_lint", "lua", "deny", "scripts", "nix", "trivy", "release_dry_run"):
            self.assertFalse(plan["consumers"][off])
        self.assertEqual(plan["expected_jobs"], ["start", "plan", "title", "docs"])

    def test_mare_protocol_broad(self):
        plan = compute_plan(files=["crates/mare-protocol/src/lib.rs"], graph=self.graph)
        self.assertFalse(plan["fail_wide"])
        self.assertEqual(plan["platforms"], ["linux", "macos", "windows"])
        self.assertTrue(plan["consumers"]["docs_gen"])
        self.assertGreaterEqual(len(plan["cargo_packages"]), 7)
        self.assertIn("mare-cli", plan["cargo_packages"])
        self.assertIn("mare-kernel", plan["cargo_packages"])

    def test_linux_sandbox_and_neutral_leaves_stay_linux_only(self):
        bwrap_plan = compute_plan(files=["crates/mare-binding/src/ossandbox/bwrap.rs"], graph=self.graph)
        # bwrap.rs is unconditionally declared in ossandbox/mod.rs and contains cfg(unix)/cfg(target_os),
        # so Windows compiles tests without running them or Windows sandbox steps.
        self.assertEqual(bwrap_plan["platforms"], ["linux", "windows"])
        self.assertTrue(bwrap_plan["windows_compile_only"])
        self.assertEqual(bwrap_plan["windows"]["filter"], "")
        self.assertFalse(bwrap_plan["run_windows_sandbox"])

        spec_plan = compute_plan(files=["crates/mare-plugin/preset/tests/lib/foo_spec.lua"], graph=self.graph)
        self.assertEqual(spec_plan["platforms"], ["linux"])
        self.assertTrue(spec_plan["consumers"]["lua"])
        self.assertEqual(spec_plan["cargo_packages"], ["mare-cli"])
        self.assertIn("suite::lua_specs::", spec_plan["linux"]["filter"])

        store_plan = compute_plan(files=["crates/mare-store/src/files.rs"], graph=self.graph)
        self.assertEqual(store_plan["platforms"], ["linux", "windows"])
        self.assertTrue(store_plan["windows_compile_only"])
        self.assertEqual(store_plan["windows"]["filter"], "")

        for path in ("crates/mare-exec/src/codec.rs", "crates/mare-binding/src/exec_server/fs.rs"):
            exec_plan = compute_plan(files=[path], graph=self.graph)
            self.assertFalse(exec_plan["fail_wide"], path)
            self.assertIn("suite::exec_server::", exec_plan["linux"]["filter"], path)

    def test_mare_plugin_routing_classes_and_rpc_acp_unit_tests(self):
        # 1) Everything under crates/mare-plugin/ outside the early branches (core plugins including
        #    real case agent.lua / lua/agent/*, former leaves such as review.lua / web-fetch-http.lua,
        #    Rust engine files, and any new unknown file) runs full mare-cli on Linux without adding macOS/Windows.
        for path in (
            "crates/mare-plugin/preset/plugins/agent.lua",
            "crates/mare-plugin/preset/plugins/lua/agent/loop_request.lua",
            "crates/mare-plugin/preset/plugins/lua/llm/stream.lua",
            "crates/mare-plugin/preset/plugins/lua/session/store.lua",
            "crates/mare-plugin/preset/plugins/lua/tools/registry.lua",
            "crates/mare-plugin/preset/plugins/lua/mare_lib/init.lua",
            "crates/mare-plugin/preset/plugins/review.lua",
            "crates/mare-plugin/preset/plugins/lua/review/git.lua",
            "crates/mare-plugin/preset/plugins/web-fetch-http.lua",
            "crates/mare-plugin/preset/plugins/locale-default.lua",
            "crates/mare-plugin/preset/plugins/update-check.lua",
            "crates/mare-plugin/preset/plugins/file-ref.lua",
            "crates/mare-plugin/preset/plugins/lua-console.lua",
            "crates/mare-plugin/preset/plugins/profile.lua",
            "crates/mare-plugin/preset/plugins/query-disk.lua",
            "crates/mare-plugin/preset/plugins/brand-new.lua",
            "crates/mare-plugin/preset/skills/plugin-authoring/SKILL.md",
            "crates/mare-plugin/preset/resources/models_dev.json.gz",
            "crates/mare-plugin/src/lib.rs",
        ):
            plan = compute_plan(files=[path], graph=self.graph)
            self.assertFalse(plan["fail_wide"], path)
            self.assertEqual(plan["platforms"], ["linux"], path)
            self.assertIn("package(mare-cli)", plan["linux"]["filter"].split(" | "), path)
            self.assertNotIn("package(mare-cli) &", plan["linux"]["filter"], path)

        # 2) NEWS.md and preset/types/ alone stay narrow (main's LUA_CONSUMER_PREDICATES plan),
        #    while NEWS.md paired with a plugin change stays wide.
        for path, expect_docs in (
            ("crates/mare-plugin/preset/NEWS.md", False),
            ("crates/mare-plugin/preset/types/mare.lua", True),
            ("crates/mare-plugin/preset/types/mare/config.lua", True),
        ):
            plan = compute_plan(files=[path], graph=self.graph)
            self.assertFalse(plan["fail_wide"], path)
            self.assertEqual(plan["platforms"], ["linux"], path)
            self.assertIn("package(mare-cli) &", plan["linux"]["filter"], path)
            self.assertIn("suite::lua_specs::", plan["linux"]["filter"], path)
            self.assertNotIn("package(mare-cli)", plan["linux"]["filter"].split(" | "), path)
            self.assertNotIn("rpc::", plan["linux"]["filter"], path)
            self.assertEqual(plan["consumers"]["docs_site"], expect_docs, path)
            self.assertEqual(plan["consumers"]["docs_gen"], expect_docs, path)

        combo = compute_plan(
            files=["crates/mare-plugin/preset/NEWS.md", "crates/mare-plugin/preset/plugins/agent.lua"],
            graph=self.graph,
        )
        self.assertFalse(combo["fail_wide"])
        self.assertEqual(combo["platforms"], ["linux"])
        self.assertIn("package(mare-cli)", combo["linux"]["filter"].split(" | "))
        self.assertNotIn("package(mare-cli) &", combo["linux"]["filter"])

        # 3) Permissions and UI branches include rpc:: and acp:: unit tests on Linux,
        #    while macOS and Windows stay as they were.
        for path, extra_linux_needles in (
            ("crates/mare-plugin/preset/plugins/permissions.lua", ("test(/^rpc::/)", "test(/^acp::/)")),
            ("crates/mare-plugin/preset/plugins/lua/permissions/vote.lua", ("test(/^rpc::/)", "test(/^acp::/)")),
            ("crates/mare-plugin/preset/plugins/ui.lua", ("test(/^app::/)", "test(/^rpc::/)", "test(/^acp::/)")),
            ("crates/mare-plugin/preset/plugins/lua/ui/transcript.lua", ("test(/^app::/)", "test(/^rpc::/)", "test(/^acp::/)")),
        ):
            plan = compute_plan(files=[path], graph=self.graph)
            self.assertFalse(plan["fail_wide"], path)
            self.assertEqual(plan["platforms"], ["linux", "macos", "windows"], path)
            for needle in extra_linux_needles:
                self.assertIn(needle, plan["linux"]["filter"], f"{path} linux missing {needle}")
            for plat in ("macos", "windows"):
                self.assertNotIn("test(/^rpc::/)", plan[plat]["filter"], f"{path} {plat} should stay narrow")
                self.assertNotIn("test(/^acp::/)", plan[plat]["filter"], f"{path} {plat} should stay narrow")

    def test_file_tool_commit_path_runs_edit_suites_on_windows(self):
        for path in (
            "crates/mare-plugin/preset/plugins/tools-apply-patch.lua",
            "crates/mare-plugin/preset/plugins/lua/tools/file_guard.lua",
            "crates/mare-plugin/preset/plugins/lua/tools/file_tools.lua",
            "crates/mare-store/src/lock.rs",
            "crates/mare-binding/src/fs/write.rs",
            "crates/mare-binding/src/text/edit.rs",
            "crates/mare-edit/src/apply_patch.rs",
            "crates/mare-cli/tests/suite/tools/apply_patch.rs",
            "crates/mare-cli/tests/suite/tools/edit.rs",
        ):
            plan = compute_plan(files=[path], graph=self.graph)
            self.assertFalse(plan["fail_wide"], path)
            self.assertTrue(plan["run_windows"], path)
            self.assertIn("mare-cli", plan["windows"]["packages"], path)
            self.assertIn("file_tools", plan["scopes"], path)
            for plat in ("linux", "windows"):
                if plat == "linux" and "package(mare-cli)" in plan[plat]["filter"].split(" | "):
                    continue
                for needle in ("suite::tools::apply_patch::", "suite::tools::edit::"):
                    self.assertIn(needle, plan[plat]["filter"], f"{path} {plat}")
        # a neighbouring tools suite or plugin file keeps its own plan
        read_write_plan = compute_plan(files=["crates/mare-cli/tests/suite/tools/read_write_ls.rs"], graph=self.graph)
        self.assertNotIn("file_tools", read_write_plan["scopes"])
        # read_write_ls.rs has cfg(unix), so it gets compile-only on Windows (no test filter).
        self.assertTrue(read_write_plan["windows_compile_only"])
        self.assertEqual(read_write_plan["windows"]["filter"], "")

        search_plan = compute_plan(files=["crates/mare-plugin/preset/plugins/lua/tools/search.lua"], graph=self.graph)
        self.assertFalse(search_plan["run_windows"])
        self.assertNotIn("file_tools", search_plan["scopes"])

    def test_platform_cfg_triggers_windows_compile_only(self):
        # Matcher contract: positive and negative forms.
        for src in (
            "#[cfg(unix)]\nfn f() {}",
            "#[cfg(windows)]\nfn f() {}",
            '#[cfg(target_os = "linux")]\nfn f() {}',
            '#[cfg(all(not(test), any(unix, target_os = "freebsd")))] fn f() {}',
            "#[cfg_attr(unix, allow(dead_code))]\nfn f() {}",
            '#[cfg_attr(target_os = "windows", allow(unused))]\nfn f() {}',
            "fn f() { if cfg!(unix) {} }",
            'fn f() { if cfg!(target_os = "macos") {} }',
            "use std::os::unix::fs::PermissionsExt;",
            "use std::os::windows::ffi::OsStrExt;",
            'let s = "http://example.com";\n#[cfg(unix)]\nfn f() {}',
        ):
            self.assertTrue(rust_has_platform_cfg(src), src)

        for src in (
            "#[cfg(test)]\nmod tests {}",
            "#[cfg(not(debug_assertions))]\nfn f() {}",
            "// #[cfg(unix)]\nfn f() {}",
            "/* cfg(windows) */\nfn f() {}",
            'fn f() { let s = "cfg(unix) std::os::windows"; }',
            '#[cfg_attr(feature = "x", allow(unix_only_name))]\nfn f() {}',
        ):
            self.assertFalse(rust_has_platform_cfg(src), src)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            suite_dir = tmp_path / "crates/mare-cli/tests/suite"
            suite_dir.mkdir(parents=True)

            # 1) Test file with cfg(unix) only -> Windows compile-only, no macOS, required once in summary.
            (suite_dir / "unix_only.rs").write_text("#[cfg(unix)]\n#[test]\nfn t() {}\n", encoding="utf-8")
            unix_plan = compute_plan(
                files=["crates/mare-cli/tests/suite/unix_only.rs"],
                graph=self.graph,
                root=tmp_path,
            )
            self.assertFalse(unix_plan["fail_wide"])
            self.assertEqual(unix_plan["platforms"], ["linux", "windows"])
            self.assertTrue(unix_plan["run_windows"])
            self.assertTrue(unix_plan["windows_compile_only"])
            self.assertTrue(unix_plan["windows"]["compile_only"])
            self.assertEqual(unix_plan["windows"]["packages"], ["mare-cli"])
            self.assertEqual(unix_plan["windows"]["packages_args"], "-p mare-cli")
            self.assertEqual(unix_plan["windows"]["filter"], "")
            self.assertFalse(unix_plan["run_windows_sandbox"])
            self.assertFalse(unix_plan["run_macos"])
            self.assertEqual(unix_plan["expected_jobs"].count("test-windows"), 1)
            out_file = tmp_path / "github_output"
            write_github_outputs(unix_plan, out_file)
            outputs = dict(
                line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines() if "=" in line
            )
            self.assertEqual(outputs["run_windows"], "true")
            self.assertEqual(outputs["windows_compile_only"], "true")
            self.assertEqual(outputs["windows_filter"], "")

            # 2) Test file without any platform condition -> Linux only.
            (suite_dir / "plain.rs").write_text("#[test]\nfn t() {}\n", encoding="utf-8")
            plain_plan = compute_plan(
                files=["crates/mare-cli/tests/suite/plain.rs"],
                graph=self.graph,
                root=tmp_path,
            )
            self.assertEqual(plain_plan["platforms"], ["linux"])
            self.assertFalse(plain_plan["run_windows"])
            self.assertFalse(plain_plan["windows_compile_only"])
            self.assertNotIn("test-windows", plain_plan["expected_jobs"])

            # 3) Diff mode: removing the last cfg(unix) still triggers Windows compile-only.
            git_env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }
            def _git_run(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=tmp_path, env=git_env, text=True).strip()

            _git_run("init", "-q")
            rel = "crates/mare-cli/tests/suite/removed_cfg.rs"
            target = tmp_path / rel
            target.write_text("#[cfg(unix)]\n#[test]\nfn t() {}\n", encoding="utf-8")
            _git_run("add", rel)
            _git_run("commit", "-q", "-m", "add cfg")
            c1 = _git_run("rev-parse", "HEAD")
            target.write_text("#[test]\nfn t() {}\n", encoding="utf-8")
            _git_run("add", rel)
            _git_run("commit", "-q", "-m", "remove cfg")
            c2 = _git_run("rev-parse", "HEAD")

            diff_plan = compute_plan(files=[rel], graph=self.graph, root=tmp_path, base=c1, head=c2)
            self.assertTrue(diff_plan["run_windows"])
            self.assertTrue(diff_plan["windows_compile_only"])
            self.assertEqual(diff_plan["expected_jobs"].count("test-windows"), 1)
            no_diff_plan = compute_plan(files=[rel], graph=self.graph, root=tmp_path)
            self.assertFalse(no_diff_plan["run_windows"])

        # 4) Lua-only change -> Linux only, no Windows compile.
        lua_plan = compute_plan(files=["crates/mare-plugin/preset/plugins/agent.lua"], graph=self.graph)
        self.assertEqual(lua_plan["platforms"], ["linux"])
        self.assertFalse(lua_plan["run_windows"])
        self.assertFalse(lua_plan["windows_compile_only"])
        self.assertNotIn("test-windows", lua_plan["expected_jobs"])

        # 5) Source file already planned for all platforms -> normal Windows test run, single job.
        all_plat_plan = compute_plan(files=["crates/mare-tui/src/live_input.rs"], graph=self.graph)
        self.assertEqual(all_plat_plan["platforms"], ["linux", "macos", "windows"])
        self.assertTrue(all_plat_plan["run_windows"])
        self.assertFalse(all_plat_plan["windows_compile_only"])
        self.assertFalse(all_plat_plan["windows"]["compile_only"])
        self.assertTrue(all_plat_plan["windows"]["filter"])
        self.assertEqual(all_plat_plan["expected_jobs"].count("test-windows"), 1)

    def test_dependabot_cargo_lock_and_workflow_pins_trigger_trivy(self):
        lock_plan = compute_plan(files=["Cargo.lock"], graph=self.graph)
        self.assertTrue(lock_plan["consumers"]["trivy"])
        self.assertTrue(lock_plan["consumers"]["deny"])
        self.assertTrue(lock_plan["consumers"]["nix"])
        self.assertEqual(lock_plan["platforms"], ["linux", "macos", "windows"])

        wf_plan = compute_plan(files=[".github/workflows/ci.yml"], graph=self.graph)
        self.assertTrue(wf_plan["consumers"]["trivy"])
        self.assertTrue(wf_plan["consumers"]["yaml"])
        self.assertTrue(wf_plan["consumers"]["workflows"])
        self.assertTrue(wf_plan["consumers"]["scripts"])

    def test_fail_wide_on_unmatched_empty_or_metadata_error(self):
        unk = compute_plan(files=["UNKNOWN_FILE.txt"], graph=self.graph)
        self.assertTrue(unk["fail_wide"])
        self.assertEqual(unk["platforms"], ["linux", "macos", "windows"])
        self.assertTrue(unk["run_windows_sandbox"])
        self.assertTrue(all(unk["consumers"].values()))

        empty = compute_plan(files=[], graph=self.graph)
        self.assertTrue(empty["fail_wide"])

        unresolved = compute_plan(files=None, graph=self.graph, diff_reason="git diff failed")
        self.assertTrue(unresolved["fail_wide"])

        with tempfile.TemporaryDirectory() as tmp:
            bad_meta = compute_plan(files=["docs/en/use/tui.md"], graph=None, root=pathlib.Path(tmp))
            self.assertTrue(bad_meta["fail_wide"])
            self.assertEqual(bad_meta["platforms"], ["linux", "macos", "windows"])
            self._assert_fail_wide_workspace_outputs(bad_meta)

    def _assert_fail_wide_workspace_outputs(self, plan: dict[str, Any]) -> None:
        self.assertTrue(plan["fail_wide"])
        self.assertEqual(plan["cargo_packages_args"], "--workspace")
        for plat in ALL_PLATFORMS:
            self.assertTrue(plan[plat]["enabled"], plat)
            self.assertEqual(plan[plat]["packages_args"], "--workspace", plat)
        self.assertEqual(plan["linux"]["filter"], "")
        self.assertTrue(plan["linux"]["run_doctests"])
        self.assertTrue(plan["macos"]["filter"], "macos_filter must be non-empty on fail-wide")
        self.assertTrue(plan["windows"]["filter"], "windows_filter must be non-empty on fail-wide")
        self.assertIn("kind(lib)", plan["macos"]["filter"])
        self.assertIn("package(mare-cli)", plan["macos"]["filter"])
        self.assertIn("kind(lib)", plan["windows"]["filter"])
        self.assertIn("package(mare-cli)", plan["windows"]["filter"])
        self.assertIn("long_one_shot_scripts", plan["windows"]["filter"])
        self.assertIn("suite::tui::", plan["windows"]["filter"])
        self.assertTrue(plan["run_windows_sandbox"])

    def test_fail_wide_outputs_workspace_and_nonempty_windows_filter(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            meta_err = compute_plan(files=["docs/en/use/tui.md"], graph=None, root=tmp_path)
            self._assert_fail_wide_workspace_outputs(meta_err)

            out_file = tmp_path / "github_output"
            write_github_outputs(meta_err, out_file)
            outputs = dict(
                line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines() if "=" in line
            )
            self.assertEqual(outputs["fail_wide"], "true")
            self.assertEqual(outputs["cargo_packages_args"], "--workspace")
            self.assertEqual(outputs["linux_packages_args"], "--workspace")
            self.assertEqual(outputs["macos_packages_args"], "--workspace")
            self.assertEqual(outputs["windows_packages_args"], "--workspace")
            self.assertEqual(outputs["linux_filter"], "")
            self.assertEqual(outputs["linux_doctests"], "true")
            self.assertTrue(outputs["macos_filter"])
            self.assertTrue(outputs["windows_filter"])

        for case in (
            compute_plan(files=["UNKNOWN_FILE.txt"], graph=self.graph),
            compute_plan(files=[], graph=self.graph),
            compute_plan(files=None, graph=self.graph, diff_reason="git diff failed"),
            compute_plan(files=["scripts/ci_plan.py"], graph=self.graph),
        ):
            self._assert_fail_wide_workspace_outputs(case)

    def test_sdk_job_selection(self):
        for path in (
            "sdk/python/src/mare_sdk/sync.py",
            "sdk/typescript/src/client.ts",
            "scripts/gen_sdk.py",
            "crates/mare-protocol/src/lib.rs",
            "crates/mare-cli/src/rpc/dispatch.rs",
        ):
            plan = compute_plan(files=[path], graph=self.graph)
            self.assertTrue(plan["consumers"]["sdk"], path)
            self.assertIn("sdk", plan["expected_jobs"], path)

    def test_check_summary_blocking_and_mergeable_cases(self):
        expected = json.dumps(["start", "plan", "title", "lint", "test-linux", "test-windows"])

        # 1) Selected Windows job fails -> blocked
        ok, msgs = check_summary(
            planner_outcome="success",
            expected_jobs_raw=expected,
            actual_results_raw=json.dumps(
                {
                    "start": "success",
                    "plan": "success",
                    "title": "success",
                    "lint": "success",
                    "test-linux": "success",
                    "test-windows": "failure",
                    "nix": "skipped",
                }
            ),
        )
        self.assertFalse(ok, msgs)
        self.assertTrue(any("test-windows" in m and "failure" in m for m in msgs), msgs)

        # 2) Selected job skipped -> blocked
        ok, msgs = check_summary(
            planner_outcome="success",
            expected_jobs_raw=expected,
            actual_results_raw=json.dumps(
                {
                    "start": "success",
                    "plan": "success",
                    "title": "success",
                    "lint": "success",
                    "test-linux": "success",
                    "test-windows": "skipped",
                    "nix": "skipped",
                }
            ),
        )
        self.assertFalse(ok, msgs)
        self.assertTrue(any("test-windows" in m and "skipped" in m for m in msgs), msgs)

        # 3) Planner fails -> blocked
        ok, msgs = check_summary(
            planner_outcome="failure",
            expected_jobs_raw="",
            actual_results_raw=json.dumps({"start": "success", "plan": "failure"}),
        )
        self.assertFalse(ok, msgs)
        self.assertTrue(any("planner outcome" in m for m in msgs), msgs)

        # 4) Unrelated job skipped (all expected succeeded) -> mergeable
        ok, msgs = check_summary(
            planner_outcome="success",
            expected_jobs_raw=expected,
            actual_results_raw=json.dumps(
                {
                    "start": "success",
                    "plan": "success",
                    "title": "success",
                    "lint": "success",
                    "test-linux": "success",
                    "test-windows": "success",
                    "test-macos": "skipped",
                    "nix": "skipped",
                    "docs": "skipped",
                    "security": "skipped",
                    "release-dry-run": "skipped",
                }
            ),
        )
        self.assertTrue(ok, msgs)

    def test_shared_rust_cache_keys_have_matching_env(self):
        groups: dict[tuple[str, str], dict[str, dict[str, str]]] = {}
        norm = lambda v: re.sub(r"\s+#.*$", "", v).strip().strip("'\"")
        for p in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
            text = p.read_text(encoding="utf-8") + "\n"
            m = re.search(r"(?m)^env:\n((?:  [^\n]*\n)*)", text)
            wf_env = {k: norm(v) for k, v in re.findall(r"(?m)^  ((?:CARGO|RUST)\w*):\s*(.+)$", m.group(1))} if m else {}
            jobs = text.split("\njobs:\n", 1)[1] if "\njobs:\n" in text else ""
            for job, body in re.findall(r"(?m)^  ([\w-]+):\n((?:(?:    [^\n]*|)\n)*)", jobs):
                sk = re.search(r"(?m)^          shared-key:\s*(.+)$", body)
                if not sk or "Swatinem/rust-cache@" not in body:
                    continue
                ro = re.search(r"(?m)^    runs-on:\s*(.+)$", body)
                os_src = ro.group(1) if ro else ""
                if "matrix.os" in os_src and (mo := re.search(r"(?m)^        os:\s*\[([^\]]+)\]", body)):
                    os_src = mo.group(1)
                plat = "macos" if "macos" in os_src else "windows" if "windows" in os_src else "linux"
                je = re.search(r"(?m)^    env:\n((?:      [^\n]*\n)*)", body)
                job_env = {k: norm(v) for k, v in re.findall(r"(?m)^      ((?:CARGO|RUST)\w*):\s*(.+)$", je.group(1))} if je else {}
                groups.setdefault((norm(sk.group(1)), plat), {})[f"{p.name}/{job}"] = {**wf_env, **job_env}
        self.assertTrue(any(len(v) > 1 for v in groups.values()), groups)
        for (key, plat), entries in sorted(groups.items()):
            first = next(iter(entries.values()))
            self.assertTrue(all(v == first for v in entries.values()), f"{key} ({plat}): {entries}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests")
    sub = parser.add_subparsers(dest="command")

    p_plan = sub.add_parser("plan", help="Compute CI plan for changed files")
    p_plan.add_argument("--base", help="Git base commit SHA/ref")
    p_plan.add_argument("--head", default="HEAD", help="Git head commit SHA/ref (default: HEAD)")
    p_plan.add_argument("--files", nargs="*", help="Explicit changed file list (bypasses git diff)")
    p_plan.add_argument("--github-output", help="Path to GITHUB_OUTPUT file to append")
    p_plan.add_argument("--json", action="store_true", help="Print JSON plan to stdout")

    p_sum = sub.add_parser("check-summary", help="Verify PR checks summary against expected jobs")
    p_sum.add_argument("--planner-outcome", required=True, help="Planner job result (e.g. success, failure)")
    p_sum.add_argument("--expected-jobs", required=True, help="JSON list/map of expected jobs (or @path)")
    p_sum.add_argument("--actual-results", required=True, help="JSON map of job -> result (or @path)")

    args = parser.parse_args()
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CiPlanSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if args.command == "plan":
        if args.files is not None:
            files: list[str] | None = list(args.files)
            reason = f"explicit files ({len(files)})"
            base = args.base
            head = args.head if args.base else None
        else:
            base = _resolve_diff_base(ROOT, args.base)
            head = args.head
            files, reason = resolve_changed_files(ROOT, base=base, head=head)
        plan = compute_plan(files=files, root=ROOT, diff_reason=reason, base=base, head=head)
        if args.github_output:
            write_github_outputs(plan, pathlib.Path(args.github_output))
        if args.json or not args.github_output:
            print(json.dumps(plan, indent=2))
        return 0

    if args.command == "check-summary":
        ok, msgs = check_summary(
            planner_outcome=args.planner_outcome,
            expected_jobs_raw=args.expected_jobs,
            actual_results_raw=args.actual_results,
        )
        for m in msgs:
            print(m, file=sys.stdout if ok else sys.stderr)
        return 0 if ok else 1

    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
