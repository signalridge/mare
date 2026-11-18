#!/usr/bin/env python3
"""Audit each builtin against public Lua declarations, without implementation inference.

This is an audit, not a compatibility baseline: every reported diagnostic fails.
Each plugin sees only its own modules and the public type library. In particular,
the implementation of mare_lib and other services cannot make private fields appear
public. LuaLS supplies the parser, alias resolution and type checker.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from collections import Counter
from collections.abc import Iterator
from pathlib import Path
from urllib.parse import unquote, urlparse

ROOT = Path(__file__).resolve().parents[1]
PRESET = ROOT / "crates/mare-plugin/preset"
BOUNDARY_DIAGNOSTICS = {
    "undefined-field",
    "undefined-doc-name",
    "param-type-mismatch",
    "assign-type-mismatch",
    "missing-parameter",
    "redundant-parameter",
    "luadoc-miss-symbol",
}
CTX_RECEIVER = re.compile(r"(?:ctx|caller|scope|owner|sub|self\.ctx|D\.ctx)")
BOUNDARY_IDENTS = (
    "require",
    "rawget",
    "rawset",
    "load",
    "loadstring",
    "_G",
    "_ENV",
    "package",
)


def _unwrap_parens(expr: str) -> str:
    expr = expr.strip()
    while expr.startswith("(") and expr.endswith(")"):
        depth = 0
        wrapped = True
        for index, ch in enumerate(expr):
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0 and index < len(expr) - 1:
                    wrapped = False
                    break
        if not wrapped or depth != 0:
            break
        expr = expr[1:-1].strip()
    return expr


def diagnose(workspace: Path) -> dict:
    config = {
        "runtime.version": "Lua 5.5",
        "runtime.path": ["lua/?.lua", "lua/?/init.lua"],
        "workspace.library": ["types", "types-internal"],
        "workspace.checkThirdParty": False,
        "diagnostics.globals": ["mare", "ui"],
    }
    (workspace / ".luarc.json").write_text(json.dumps(config))
    report = workspace / "diagnostics.json"
    result = subprocess.run(
        [
            "lua-language-server",
            f"--check={workspace}",
            "--check_format=json",
            f"--check_out_path={report}",
            f"--logpath={workspace.parent / 'logs'}",
            f"--metapath={workspace.parent / 'meta'}",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=300,
        check=False,
    )
    if result.returncode not in (0, 1) or not report.is_file():
        raise RuntimeError(f"LuaLS failed ({result.returncode}): {result.stdout}")
    report_text = report.read_text().strip()
    if not report_text:
        raise RuntimeError(
            f"LuaLS wrote empty report ({result.returncode}): {result.stdout}"
        )
    try:
        return json.loads(report_text)
    except json.JSONDecodeError as error:
        raise RuntimeError(
            f"LuaLS wrote invalid JSON report ({result.returncode}): {error}"
        ) from error


def workspace_at(path: Path) -> None:
    path.mkdir(parents=True)
    shutil.copytree(PRESET / "types", path / "types")
    # built-in providers' plumbing (spi): visible to built-ins, never shipped to plugins
    shutil.copytree(PRESET / "types-internal", path / "types-internal")


def ast_grep_matches(returncode: int, stdout: str, stderr: str, what: str) -> list[dict]:
    """ast-grep's --json=compact result, or an error: a scanner that failed must never read as
    zero violations. No match is `[]` with exit status 1; anything else is a failure: another
    status, an `ERROR:` line on stderr, empty output, or JSON that isn't an array of matches."""
    if returncode not in (0, 1):
        raise RuntimeError(f"{what} failed (exit {returncode}): {stderr.strip()}")
    if "ERROR:" in stderr:
        raise RuntimeError(f"{what} reported an error: {stderr.strip()}")
    if not stdout.strip():
        raise RuntimeError(f"{what} produced no output (expected a JSON array)")
    try:
        matches = json.loads(stdout)
    except json.JSONDecodeError as err:
        raise RuntimeError(f"{what} produced invalid JSON: {err}") from err
    if not isinstance(matches, list):
        raise RuntimeError(f"{what} produced {type(matches).__name__}, not an array of matches")
    for match in matches:
        # what the callers read: the file and the byte range of the match
        offset = match.get("range", {}).get("byteOffset") if isinstance(match, dict) else None
        if not (
            isinstance(match.get("file") if isinstance(match, dict) else None, str)
            and isinstance(offset, dict)
            and isinstance(offset.get("start"), int)
            and isinstance(offset.get("end"), int)
        ):
            raise RuntimeError(f"{what} produced an entry that is not a match: {match!r:.200}")
    return matches


def module_violations(workspace: Path, owner: str) -> list[dict]:
    """Check imports and dynamic/raw loader bypasses with ast-grep's Lua parser."""
    public = {
        match[1]
        for path in (workspace / "types").rglob("*.lua")
        for match in re.finditer(r"(?m)^---@meta\s+([\w.-]+)", path.read_text())
        if match[1] != "_"
    }
    sources = [str(path.relative_to(workspace)) for path in workspace.glob("*.lua")]
    sources += [
        str(path.relative_to(workspace)) for path in (workspace / "lua").rglob("*.lua")
    ]
    if not sources:
        return []

    def parsed(pattern: str, selector: str | None = None) -> list[dict]:
        command = [
            "ast-grep",
            "run",
            "--lang",
            "lua",
            "--pattern",
            pattern,
            "--json=compact",
        ]
        if selector:
            command += ["--selector", selector]
        result = subprocess.run(
            [*command, *sources],
            cwd=workspace,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "Lua import parser")

    def scanned(rules_yaml: str) -> list[dict]:
        result = subprocess.run(
            ["ast-grep", "scan", "--inline-rules", rules_yaml, "--json=compact", *sources],
            cwd=workspace,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "Lua AST scanner")

    blocks_by_file: dict[str, list[tuple[int, int]]] = {}
    for match in scanned("id: block\nlanguage: lua\nrule:\n  kind: block"):
        offset = match["range"]["byteOffset"]
        blocks_by_file.setdefault(match["file"], []).append(
            (offset["start"], offset["end"])
        )

    local_load_scopes: dict[str, list[tuple[int, int]]] = {}
    for pattern in (
        "local function load($$$ARGS) $$$BODY end",
        "local load = function($$$ARGS) $$$BODY end",
    ):
        for match in parsed(pattern):
            rel = match["file"]
            offset = match["range"]["byteOffset"]
            decl_start, decl_end = offset["start"], offset["end"]
            enclosing = [
                (b_start, b_end)
                for b_start, b_end in blocks_by_file.get(rel, ())
                if b_start <= decl_start and decl_end <= b_end
            ]
            if enclosing:
                _, scope_end = min(enclosing, key=lambda span: span[1] - span[0])
            else:
                scope_end = (workspace / rel).stat().st_size
            local_load_scopes.setdefault(rel, []).append((decl_start, scope_end))

    calls = parsed("require $ARG")
    direct = {(match["file"], match["range"]["byteOffset"]["start"]) for match in calls}
    errors: list[dict] = []
    reported_positions: set[tuple[str, int, int]] = set()

    def add_error(rel: str, start: dict, message: str) -> None:
        pos = (rel, start["line"] + 1, start["column"] + 1)
        if pos in reported_positions:
            return
        reported_positions.add(pos)
        errors.append(
            {
                "file": Path(rel),
                "line": pos[1],
                "column": pos[2],
                "message": message,
            }
        )

    for match in parsed("$TABLE[$KEY]", "bracket_index_expression"):
        table = _unwrap_parens(match["metaVariables"]["single"].get("TABLE", {}).get("text", ""))
        if table in {"_ENV", "_G"}:
            add_error(
                match["file"],
                match["range"]["start"],
                "dynamic global/loader access via _G/_ENV is forbidden",
            )
        elif table == "package":
            add_error(
                match["file"],
                match["range"]["start"],
                "dynamic loader access via package is forbidden",
            )

    # Plugin Lua never reads the root context (dsh's rule, docs/defensive-patterns/general.md):
    # a plugin that needs to see every scope registers with `{ global = true }`. Only ctx-like
    # receivers are checked; kernel Lua (crates/mare-kernel/lua) is outside this audit.
    for pattern, selector in [("$TABLE.root", "dot_index_expression"), ("$TABLE[$KEY]", "bracket_index_expression")]:
        for match in parsed(pattern, selector):
            variables = match["metaVariables"]["single"]
            table = _unwrap_parens(variables.get("TABLE", {}).get("text", ""))
            if selector == "bracket_index_expression" and variables.get("KEY", {}).get("text") not in {'"root"', "'root'"}:
                continue
            if CTX_RECEIVER.fullmatch(table):
                add_error(
                    match["file"],
                    match["range"]["start"],
                    "plugin code must not read the root context (ctx.root); observe every scope with { global = true }",
                )

    for name in BOUNDARY_IDENTS:
        fields: set[tuple[str, int]] = set()
        for pattern, selector, at_end in [
            (f"$TABLE.{name}", "dot_index_expression", True),
            (f"$TABLE:{name}()", "method_index_expression", True),
            (f"{{{name} = $VALUE}}", "field", False),
        ]:
            for match in parsed(pattern, selector):
                table = match["metaVariables"]["single"].get("TABLE", {}).get("text", "")
                if _unwrap_parens(table) in {"_ENV", "_G", "package"}:
                    continue
                offset = match["range"]["byteOffset"]
                fields.add(
                    (
                        match["file"],
                        offset["end"] - len(name) if at_end else offset["start"],
                    )
                )
        for match in parsed(name, "identifier"):
            rel = match["file"]
            byte_start = match["range"]["byteOffset"]["start"]
            if (rel, byte_start) in fields:
                continue
            if name == "require":
                if (rel, byte_start) in direct:
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "require must be a direct checked call; storing/passing the loader cannot be resolved",
                )
            elif name in {"rawget", "rawset"}:
                add_error(
                    rel,
                    match["range"]["start"],
                    "rawget/rawset bypasses public API type and metatable checks",
                )
            elif name in {"load", "loadstring"}:
                if name == "load" and (
                    owner == "lua-console"
                    or any(
                        s <= byte_start <= e for s, e in local_load_scopes.get(rel, ())
                    )
                ):
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic code loading via load/loadstring is forbidden",
                )
            elif name in {"_G", "_ENV"}:
                if owner == "lua-console" and name == "_ENV":
                    continue
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic global/loader access via _G/_ENV is forbidden",
                )
            elif name == "package":
                add_error(
                    rel,
                    match["range"]["start"],
                    "dynamic loader access via package is forbidden",
                )

    for match in calls:
        argument = _unwrap_parens(match["metaVariables"]["single"]["ARG"]["text"])
        literal = re.fullmatch(r"(['\"])([\w.-]+)\1", argument)
        long_literal = re.fullmatch(r"\[(=*)\[([\w.-]+)\]\1\]", argument)
        module = literal[2] if literal else long_literal[2] if long_literal else None
        owned = module is not None and (
            module == owner or module.startswith(owner + ".")
        )
        exists = False
        if owned:
            path = workspace / "lua" / module.replace(".", "/")
            exists = path.with_suffix(".lua").is_file() or (path / "init.lua").is_file()
        if module in public or (owned and exists):
            continue
        add_error(
            match["file"],
            match["range"]["start"],
            f"undeclared import {module!r}" if module else "unresolved dynamic import",
        )
    return errors


@contextlib.contextmanager
def isolated_temp_dir(prefix: str, base_dir: Path | None = None) -> Iterator[Path]:
    parent = (
        base_dir
        if base_dir is not None
        else Path(os.environ.get("TMPDIR") or tempfile.gettempdir())
    )
    parent.mkdir(parents=True, exist_ok=True)
    path = Path(tempfile.mkdtemp(prefix=prefix, dir=str(parent)))
    try:
        yield path
    finally:
        if path.exists():
            shutil.rmtree(path)


def _win_kernel32():
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p]
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
    ]
    kernel32.SetInformationJobObject.restype = wintypes.BOOL
    kernel32.AssignProcessToJobObject.argtypes = [
        wintypes.HANDLE,
        wintypes.HANDLE,
    ]
    kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
    kernel32.TerminateJobObject.argtypes = [
        wintypes.HANDLE,
        wintypes.UINT,
    ]
    kernel32.TerminateJobObject.restype = wintypes.BOOL
    kernel32.OpenProcess.argtypes = [
        wintypes.DWORD,
        wintypes.BOOL,
        wintypes.DWORD,
    ]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.WaitForSingleObject.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
    ]
    kernel32.WaitForSingleObject.restype = wintypes.DWORD
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    kernel32.SwitchToThread.argtypes = []
    kernel32.SwitchToThread.restype = wintypes.BOOL
    return kernel32


def _assign_win_job(proc: subprocess.Popen[str]) -> int | None:
    import ctypes
    from ctypes import wintypes

    class _IoCounters(ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", ctypes.c_uint64),
            ("WriteOperationCount", ctypes.c_uint64),
            ("OtherOperationCount", ctypes.c_uint64),
            ("ReadTransferCount", ctypes.c_uint64),
            ("WriteTransferCount", ctypes.c_uint64),
            ("OtherTransferCount", ctypes.c_uint64),
        ]

    class _JobBasicLimit(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _JobExtendedLimit(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _JobBasicLimit),
            ("IoInfo", _IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    kernel32 = _win_kernel32()
    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        return None
    info = _JobExtendedLimit()
    info.BasicLimitInformation.LimitFlags = 0x00002000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    if not kernel32.SetInformationJobObject(
        job, 9, ctypes.byref(info), ctypes.sizeof(info)
    ):
        kernel32.CloseHandle(job)
        return None
    if not kernel32.AssignProcessToJobObject(job, int(proc._handle)):
        kernel32.CloseHandle(job)
        return None
    return int(job)


def _kill_proc_tree(
    proc: subprocess.Popen[str], job_handle: int | None = None
) -> None:
    if os.name != "nt":
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        return

    terminated = False
    if job_handle is not None:
        terminated = bool(_win_kernel32().TerminateJobObject(job_handle, 1))
    if not terminated:
        try:
            subprocess.run(
                ["taskkill", "/T", "/F", "/PID", str(proc.pid)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
                timeout=5,
            )
        except (OSError, subprocess.TimeoutExpired):
            pass
    if proc.poll() is None:
        proc.kill()


def _is_pid_alive(pid: int) -> bool:
    if os.name != "nt":
        try:
            os.kill(pid, 0)
            return True
        except ProcessLookupError:
            return False
        except PermissionError:
            return True

    import ctypes

    kernel32 = _win_kernel32()
    handle = kernel32.OpenProcess(0x00101000, False, pid)
    if not handle:
        return ctypes.get_last_error() == 5
    try:
        return kernel32.WaitForSingleObject(handle, 0) == 0x00000102
    finally:
        kernel32.CloseHandle(handle)


def run_concurrent_workers(
    cmds: list[list[str]],
    cwd: Path,
    envs: list[dict[str, str]],
    timeout: float = 60.0,
) -> list[tuple[int, str, str]]:
    """Run worker subprocesses concurrently in isolated process groups with bounded cleanup."""
    procs: list[subprocess.Popen[str]] = []
    jobs: list[int | None] = []
    had_error = True
    popen_kwargs: dict[str, object] = {}
    if os.name == "nt":
        popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
    else:
        popen_kwargs["start_new_session"] = True
    try:
        for cmd, env in zip(cmds, envs):
            proc = subprocess.Popen(
                cmd,
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                **popen_kwargs,
            )
            procs.append(proc)
            jobs.append(_assign_win_job(proc) if os.name == "nt" else None)
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(procs)) as pool:
            futures = [pool.submit(proc.communicate, timeout=timeout) for proc in procs]
            outputs = [future.result() for future in futures]
        had_error = False
        return [
            (proc.returncode, stdout, stderr)
            for proc, (stdout, stderr) in zip(procs, outputs)
        ]
    finally:
        for proc, job_handle in zip(procs, jobs):
            try:
                if had_error or proc.poll() is None:
                    _kill_proc_tree(proc, job_handle)
                    try:
                        proc.communicate(timeout=5)
                    except subprocess.TimeoutExpired:
                        _kill_proc_tree(proc, job_handle)
                        for stream in (proc.stdout, proc.stderr):
                            if stream is not None:
                                stream.close()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            pass
            finally:
                if job_handle is not None:
                    _win_kernel32().CloseHandle(job_handle)


def self_test_ast_grep_failures() -> None:
    """A failing scanner is an error, never "no violations" (LZ164-b)."""
    assert ast_grep_matches(1, "[]\n", "", "probe") == []
    good = '[{"file": "a.lua", "range": {"byteOffset": {"start": 0, "end": 3}}}]'
    assert ast_grep_matches(0, good, "", "probe") == json.loads(good)
    for args, expected in [
        ((8, "", "Error: Cannot parse rule"), "probe failed (exit 8): Error: Cannot parse rule"),
        ((0, "[]", "ERROR: a.lua: invalid utf-8"), "probe reported an error: ERROR: a.lua: invalid utf-8"),
        ((1, "", ""), "probe produced no output (expected a JSON array)"),
        ((0, "  \n", ""), "probe produced no output (expected a JSON array)"),
        ((0, '{"file": "a.lua"}', ""), "probe produced dict, not an array of matches"),
        ((0, "[1, 2]", ""), "probe produced an entry that is not a match: 1"),
        ((0, "[{}]", ""), "probe produced an entry that is not a match: {}"),
        ((0, '[{"file": "a.lua"}]', ""), "probe produced an entry that is not a match"),
        ((0, "[{", ""), "probe produced invalid JSON"),
    ]:
        try:
            ast_grep_matches(*args, "probe")
        except RuntimeError as err:
            assert str(err).startswith(expected), f"{args}: {err}"
        else:
            raise AssertionError(f"{args} was accepted as matches")


def self_test_scanner_entry_points() -> None:
    """Both scanners inside `module_violations` (the import parser and the AST scanner) refuse a
    broken ast-grep: driven through the real entry point with a fake `ast-grep` first on PATH."""
    with tempfile.TemporaryDirectory(prefix="mare-public-api-fake-sg-") as directory:
        root = Path(directory)
        workspace = root / "workspace"
        workspace_at(workspace)
        (workspace / "probe.lua").write_text("local x = 1\n")
        bin_dir = root / "bin"
        bin_dir.mkdir()
        fake = bin_dir / "ast-grep"
        # mode per subcommand: `scan` is the AST scanner, `run` the import parser
        fake.write_text(
            "#!/bin/sh\n"
            'mode="$FAKE_SG_SCAN"; [ "$1" = run ] && mode="$FAKE_SG_RUN"\n'
            'case "$mode" in\n'
            "  ok) echo '[]'; exit 1 ;;\n"
            "  error) echo '[]'; echo 'ERROR: probe.lua: cannot parse' >&2; exit 0 ;;\n"
            "  empty) exit 0 ;;\n"
            "  object) echo '{}'; exit 0 ;;\n"
            "  junk) echo '[{}]'; exit 0 ;;\n"
            "esac\n"
        )
        fake.chmod(0o755)
        saved = {k: os.environ.get(k) for k in ("PATH", "FAKE_SG_SCAN", "FAKE_SG_RUN")}
        try:
            os.environ["PATH"] = f"{bin_dir}{os.pathsep}{saved['PATH'] or ''}"
            for scan, run, expected in [
                ("error", "ok", "Lua AST scanner reported an error"),
                ("empty", "ok", "Lua AST scanner produced no output"),
                ("object", "ok", "Lua AST scanner produced dict"),
                ("junk", "ok", "Lua AST scanner produced an entry that is not a match"),
                ("ok", "error", "Lua import parser reported an error"),
                ("ok", "empty", "Lua import parser produced no output"),
                ("ok", "junk", "Lua import parser produced an entry that is not a match"),
            ]:
                os.environ["FAKE_SG_SCAN"], os.environ["FAKE_SG_RUN"] = scan, run
                try:
                    module_violations(workspace, "probe")
                except RuntimeError as err:
                    assert str(err).startswith(expected), f"scan={scan} run={run}: {err}"
                else:
                    raise AssertionError(f"scan={scan} run={run}: a broken ast-grep read as no violations")
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v


def self_test_public_events(base_dir: Path | None = None) -> None:
    """A bare dispatch of a public event is flagged; through ctx.bus, a comment, or an own
    in-process event, it is not (§14.12 ①)."""
    public = public_events()
    assert "agent/start" in public, "PUBLIC_EVENTS not read"
    with isolated_temp_dir("mare-public-events-test-", base_dir=base_dir) as directory:
        probe = Path(directory) / "probe.lua"
        probe.write_text(
            'ctx:emit("agent/start", {})\n'
            'ctx.bus:emit("agent/start", {})\n'
            'ctx:emit("probe/own", 1)\n'
            '-- ctx:emit("agent/end")\n'
            'self.ctx:waterfall("agent/end", v)\n'
            "ctx:emit('agent/start')\n"  # 6: single quotes
            'ctx:bail(\n  "agent/end",\n  {}\n)\n'  # 7: across lines
            'local n = 1 -- ctx:emit("agent/start", {})\n'  # 11: a trailing comment
            "ctx:emit([[agent/end]])\n"  # 12: a long string (the call above takes lines 7-10)
            'ctx:get("bus"):emit("agent/start", {})\n'  # 13: the same public bus by name
            "self.ctx:get('bus'):emit('agent/end', {})\n"  # 14: single quotes
            'ctx:get("other"):emit("agent/start", {})\n'  # 15: still a bare dispatch
        )
        global ROOT
        saved, ROOT = ROOT, Path(directory)
        try:
            lines = [error.split(":")[1] for error in public_event_violations([probe], public)]
        finally:
            ROOT = saved
        assert lines == ["1", "5", "6", "7", "12", "15"], lines


def preset_private_api_counts(root: Path) -> Counter[str]:
    files = sorted(
        path.relative_to(root)
        for directory in ("crates/mare-plugin/preset", "crates/mare-config/preset")
        for path in (root / directory).glob("*.lua")
    )
    if not files:
        return Counter()
    counts: Counter[str] = Counter()
    for pattern, selector in (
        ("$TABLE.$FIELD", "dot_index_expression"),
        ("$TABLE:$FIELD()", "method_index_expression"),
        ("$TABLE[$KEY]", "bracket_index_expression"),
        ("rawget($TABLE, $KEY)", None),
        ("rawset($TABLE, $KEY, $VALUE)", None),
    ):
        command = ["ast-grep", "run", "--lang", "lua", "--pattern", pattern, "--json=compact"]
        if selector:
            command += ["--selector", selector]
        result = subprocess.run(
            [*command, *map(str, files)],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        matches = ast_grep_matches(result.returncode, result.stdout, result.stderr, "preset private API scanner")
        for match in matches:
            variables = match["metaVariables"]["single"]
            table = _unwrap_parens(variables.get("TABLE", {}).get("text", ""))
            if table not in {"ui", "mare"}:
                continue
            if "KEY" in variables:
                key = preset_lua_string(variables["KEY"]["text"])
            else:
                key = variables.get("FIELD", {}).get("text", "")
            if key and key.startswith("_"):
                counts[f"{Path(match['file']).as_posix()}:{table}.{key}"] += 1
    return counts


def preset_lua_string(text: str) -> str | None:
    value = string_literal(text)
    if value is None or text.startswith("["):
        return value

    def unescape(match: re.Match[str]) -> str:
        escape = match[1]
        if escape.isdecimal():
            return chr(int(escape))
        if escape.startswith("x"):
            return chr(int(escape[1:], 16))
        if escape.startswith("u{"):
            return chr(int(escape[2:-1], 16))
        if escape.startswith("z"):
            return ""
        return {"a": "\a", "b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t", "v": "\v"}.get(escape, escape)

    return re.sub(r"\\(\d{1,3}|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|z\s*|\r?\n|.)", unescape, value)


def read_git_baseline_text(root: Path, rel_path: Path, base_ref: str) -> str:
    """Resolve `base_ref` in `root` and return `rel_path`'s content at that commit."""
    rev = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--verify", f"{base_ref}^{{commit}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if rev.returncode != 0 or not rev.stdout.strip():
        detail = rev.stderr.strip() or "not a valid commit"
        raise ValueError(f"invalid --base git ref {base_ref!r}: {detail}")
    base_sha = rev.stdout.strip()
    posix_rel = rel_path.as_posix()
    show = subprocess.run(
        ["git", "-C", str(root), "show", f"{base_sha}:{posix_rel}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if show.returncode != 0:
        detail = show.stderr.strip() or f"missing `{posix_rel}`"
        raise ValueError(f"cannot read {posix_rel} at --base {base_ref} ({base_sha[:8]}): {detail}")
    return show.stdout


def baseline_growth_errors(
    current: dict[str, int] | Counter[str],
    base: dict[str, int] | Counter[str],
    base_ref: str,
    label: str,
) -> list[str]:
    """Fail when total baseline entries or any individual entry grew relative to `base_ref`."""
    errors: list[str] = []
    cur_total = sum(current.values())
    base_total = sum(base.values())
    if cur_total > base_total:
        errors.append(
            f"{label} baseline grew vs --base {base_ref}: total {cur_total} > base {base_total}"
        )
    for key in sorted(current.keys()):
        cur_n = current[key]
        base_n = base.get(key, 0)
        if cur_n > base_n:
            errors.append(
                f"{label} baseline entry grew vs --base {base_ref} for {key}: current {cur_n}, base {base_n}"
            )
    return errors


def parse_preset_private_api_baseline(text: str, label: object) -> dict[str, int]:
    lines = text.splitlines()
    if lines != sorted(lines):
        raise ValueError(f"{label} must contain sorted file:name:count entries")
    baseline: dict[str, int] = {}
    for line in lines:
        key, sep, count = line.rpartition(":")
        if not sep or ":" not in key or not count.isdecimal() or int(count) < 1 or key in baseline:
            raise ValueError(f"invalid preset private API baseline entry in {label}: {line!r}")
        baseline[key] = int(count)
    return baseline


def preset_private_api_violations(root: Path, base: str | None = None) -> list[str]:
    actual = preset_private_api_counts(root)
    rel = Path("scripts/baselines/preset-private-api.txt")
    path = root / rel
    baseline = parse_preset_private_api_baseline(path.read_text(encoding="utf-8"), path)
    errors = []
    if base is not None:
        base_text = read_git_baseline_text(root, rel, base)
        base_counts = parse_preset_private_api_baseline(base_text, f"{base}:{rel.as_posix()}")
        errors.extend(baseline_growth_errors(baseline, base_counts, base, "preset private API"))
    for key in sorted(actual.keys() | baseline.keys()):
        expected = baseline.get(key, 0)
        if actual[key] > expected:
            errors.append(f"new preset private API {key}: found {actual[key]}, baseline {expected}")
        elif actual[key] < expected:
            errors.append(f"stale preset private API baseline {key}: found {actual[key]}, baseline {expected}")
    return errors


def _init_temp_git(root: Path, message: str = "base") -> None:
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "config", "user.email", "test@example.com"], check=True)
    subprocess.run(["git", "-C", str(root), "config", "user.name", "Test"], check=True)
    subprocess.run(["git", "-C", str(root), "add", "."], check=True)
    subprocess.run(["git", "-C", str(root), "commit", "-q", "-m", message], check=True)


def self_test_preset_private_api(base_dir: Path | None = None) -> None:
    with isolated_temp_dir("mare-preset-private-api-test-", base_dir=base_dir) as root:
        plugin = root / "crates/mare-plugin/preset/probe.lua"
        config = root / "crates/mare-config/preset/probe.lua"
        plugin.parent.mkdir(parents=True)
        config.parent.mkdir(parents=True)
        config.write_text('local x = 1\n')
        baseline = root / "scripts/baselines/preset-private-api.txt"
        baseline.parent.mkdir(parents=True)
        baseline.write_text('crates/mare-plugin/preset/probe.lua:ui._existing:1\n')
        plugin.write_text(
            'ui._existing()\n'
            'ui._new()\n'
            '-- ui._comment()\n'
            'local s = "ui._string"\n'
        )
        errors = preset_private_api_violations(root)
        assert any("probe.lua:ui._new" in error for error in errors), errors
        assert not any("_comment" in error or "_string" in error for error in errors), errors
        plugin.write_text('local s = "ui._existing"\n')
        errors = preset_private_api_violations(root)
        assert any("stale" in error and "probe.lua:ui._existing" in error for error in errors), errors
        plugin.write_text('ui._existing(); ui["_existing"]()\n')
        errors = preset_private_api_violations(root)
        assert any("probe.lua:ui._existing" in error for error in errors), errors
        plugin.write_text('ui._existing()\n')
        config.write_text('mare._fresh()\n')
        errors = preset_private_api_violations(root)
        assert any("crates/mare-config/preset/probe.lua:mare._fresh" in error for error in errors), errors
        config.write_text('rawget(ui, "_wait_hook"); rawset(mare, "_new", 1)\n')
        errors = preset_private_api_violations(root)
        assert any("probe.lua:ui._wait_hook" in error for error in errors), errors
        assert any("probe.lua:mare._new" in error for error in errors), errors
        config.write_text('ui["\\095fresh"]()\n')
        errors = preset_private_api_violations(root)
        assert any("probe.lua:ui._fresh" in error for error in errors), errors
        # Git --base monotonicity checks: simultaneous code + baseline growth fails; shrink passes.
        plugin.write_text('ui._existing()\n')
        config.write_text('local x = 1\n')
        baseline.write_text('crates/mare-plugin/preset/probe.lua:ui._existing:1\n')
        _init_temp_git(root, "base")
        assert preset_private_api_violations(root, base="HEAD") == []
        plugin.write_text('ui._existing(); ui._existing()\n')
        baseline.write_text('crates/mare-plugin/preset/probe.lua:ui._existing:2\n')
        growth = preset_private_api_violations(root, base="HEAD")
        assert any("grew" in error and "ui._existing" in error for error in growth), growth
        config.write_text('mare._added()\n')
        plugin.write_text('local x = 1\n')
        baseline.write_text('crates/mare-config/preset/probe.lua:mare._added:1\n')
        added_key = preset_private_api_violations(root, base="HEAD")
        assert any("grew" in error and "mare._added" in error for error in added_key), added_key
        config.write_text('local x = 1\n')
        baseline.write_text('')
        assert preset_private_api_violations(root, base="HEAD") == []
        try:
            preset_private_api_violations(root, base="nonexistent-ref")
            raise AssertionError("expected ValueError for invalid --base ref")
        except ValueError:
            pass


def self_test(base_dir: Path | None = None) -> None:
    """Prove that aliases cannot infer undocumented API from implementation files."""
    self_test_preset_private_api(base_dir)
    self_test_ast_grep_failures()
    self_test_scanner_entry_points()
    self_test_public_events(base_dir)
    self_test_legacy_api(base_dir)
    with isolated_temp_dir("mare-public-api-test-", base_dir=base_dir) as directory:
        workspace = Path(directory) / "workspace"
        workspace_at(workspace)
        probe_lines = [
            "local own = {_private = true}; print(own._private)",  # 1: ok
            "mare.plugins.failures()",  # 2: ok
            "local keys = mare.keymap; keys._remove({})",  # 3: undefined-field
            "---@param req mare.LlmRequest",  # 4: ok
            "local function run(req) req._rebuild_tool_declarations() end",  # 5: undefined-field
            "mare._where(1)",  # 6: ok (declared in types/mare.lua)
            "---@type mare.PluginDef",  # 7: ok
            'local plugin = {name="probe",apply=function(ctx)',  # 8: ok
            "  ctx.agent:not_in_contract()",  # 9: undefined-field
            '  local a = ctx:get("agent"); if a then a:queued(); a:not_in_contract() end',  # 10: undefined-field
            '  local s = ctx:get("session"); if s then s:append_prune({}); s:not_in_contract() end',  # 11: undefined-field
            '  local u = ctx:get("undeclared"); if u then u:secret() end',  # 12: undefined-field
            '  local dyn = tostring(1); local d = ctx:get(dyn); if d then d:secret() end',  # 13: undefined-field
            "end}",  # 14: ok
            'local own_module = require("probe.private"); own_module.ok(); own_module.missing()',  # 15: undefined-field
            "local public_module = require [[mare_lib]]; local _, _ = public_module.parse_args('{}'); public_module.undeclared()",  # 16: undefined-field
            'local rev = require("mare_lib.table_revision"); rev.snapshot({}); rev.undeclared()',  # 17: undefined-field
            'local forbidden = require "agent.queue_shape"',  # 18: import
            'local name = "agent.queue_shape"; require(name)',  # 19: import
            'local concat_req = require("mare_" .. "lib")',  # 20: import
            'local loader = require; loader("agent.queue_shape")',  # 21: import
            "local saved = {loader = require}",  # 22: import
            'local g_idx = _G["require"]("agent.queue_shape")',  # 23: import (_G)
            'local e_idx = _ENV["require"]("mare_lib")',  # 24: import (_ENV)
            'local g_dot = (_G).require("mare_lib")',  # 25: import (_G + require)
            'local r_req = rawget(_G, "require")("agent.queue_shape")',  # 26: import (rawget + _G)
            'local r_priv = rawget(mare, "_stream_buffer")()',  # 27: import (rawget)
            'rawset(mare, "_injected", true)',  # 28: import (rawset)
            'local ls = loadstring("return 1")',  # 29: import (loadstring)
            'local gl = load("return 1")',  # 30: import (global load before local shadow)
            "local p_load = package.loaders",  # 31: import (package.loaders)
            "local p_search = package.searchers",  # 32: import (package.searchers)
            'local p_idx = package["searchers"]',  # 33: import (package bracket index)
            "local function load() return {} end; assert(load())",  # 34: ok (local load)
            "local own = {require = true, rawget = true, rawset = true, load = true, loadstring = true, package = true}; assert(own.require and own.rawget and own.load and own.package)",  # 35: ok
            "local object = {}; function object:require() return true end; assert(object:require())",  # 36: ok
            "local function rooted(ctx) return ctx.root end",  # 37: import (ctx.root)
            'local function rooted2(ctx) return ctx["root"] end',  # 38: import (ctx["root"])
            "local opts = {root = '/tmp'}; assert(opts.root)",  # 39: ok (not a ctx)
            "---@param ctx mare.Ctx",  # 40
            "local function public_service_types(ctx)",  # 41
            '  local b = ctx:get("bus"); if b then b:emit("agent/start", {}) end',  # 42: ok
            '  local k = ctx:get("kernel"); if k then k:plugins() end',  # 43: ok
            '  local p = ctx:get("policy"); if p then p:has_voters("request/ready") end',  # 44: ok
            '  local f = ctx:inject({"bus"}, function(sub) end); f:await(); f:dispose()',  # 45: ok
            "end",  # 46
            "---@param svc cordis.Service",  # 47
            "local function caller_service_types(svc)",  # 48
            '  svc.ctx.kernel:plugins(); svc.ctx.policy:has_voters("request/ready")',  # 49: ok
            '  local k = svc.ctx:get("kernel"); if k then k:plugins() end',  # 50: ok
            '  local p = svc.ctx:get("policy"); if p then p:has_voters("request/ready") end',  # 51: ok
            '  local u = svc.ctx:get("undeclared"); if u then u:secret() end',  # 52: undefined-field
            "end",  # 53
        ]
        (workspace / "probe.lua").write_text("\n".join(probe_lines) + "\n")
        owned = workspace / "lua/probe/private.lua"
        owned.parent.mkdir(parents=True)
        owned.write_text(
            "---@class probe.Private\nlocal M = {}\nfunction M.ok() return true end\nreturn M\n"
        )
        bad_helper = workspace / "lua/probe/bad_helper.lua"
        bad_helper.write_text(
            'local function bad() return rawget(mare, "_secret"), mare._undeclared end\nreturn bad\n'
        )
        imports = module_violations(workspace, "probe")
        probe_import_lines = {
            error["line"] for error in imports if error["file"] == Path("probe.lua")
        }
        expected_probe_imports = {18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 37, 38}
        if probe_import_lines != expected_probe_imports:
            raise RuntimeError(
                f"import boundary regression: expected {sorted(expected_probe_imports)}, got {sorted(probe_import_lines)} ({imports})"
            )
        helper_import_lines = {
            error["line"]
            for error in imports
            if error["file"] == Path("lua/probe/bad_helper.lua")
        }
        if helper_import_lines != {1}:
            raise RuntimeError(
                f"submodule import boundary regression: {imports}"
            )
        reports = diagnose(workspace)
        malformed_docs = [
            (uri, diagnostic)
            for uri, diagnostics in reports.items()
            for diagnostic in diagnostics
            if diagnostic["code"] == "luadoc-miss-symbol"
        ]
        if malformed_docs:
            raise RuntimeError(
                f"public declarations contain malformed LuaDoc: {malformed_docs}"
            )
        fields = {
            diagnostic["range"]["start"]["line"] + 1
            for uri, diagnostics in reports.items()
            if uri.endswith("/probe.lua")
            for diagnostic in diagnostics
            if diagnostic["code"] == "undefined-field"
        }
        expected_fields = {3, 5, 9, 10, 11, 12, 13, 15, 16, 17, 52}
        if fields != expected_fields:
            raise RuntimeError(
                f"boundary checker regression: expected lines {sorted(expected_fields)}, got {sorted(fields)}"
            )
        helper_fields = {
            diagnostic["range"]["start"]["line"] + 1
            for uri, diagnostics in reports.items()
            if uri.endswith("/lua/probe/bad_helper.lua")
            for diagnostic in diagnostics
            if diagnostic["code"] == "undefined-field"
        }
        if helper_fields != {1}:
            raise RuntimeError(
                f"submodule boundary checker regression: expected {{1}}, got {sorted(helper_fields)}"
            )
        console_ws = Path(directory) / "lua_console"
        workspace_at(console_ws)
        (console_ws / "lua-console.lua").write_text(
            "\n".join(
                [
                    'local env = setmetatable({}, { __index = _ENV })',  # 1: ok for lua-console
                    'local f = load("return 1", "=lua", "t", env)',  # 2: ok for lua-console
                    'local bad_req = require("agent.queue_shape")',  # 3: private import
                    'local bad_env = _ENV["require"]("mare_lib")',  # 4: _ENV bracket index
                    'local bad_ls = loadstring("return 1")',  # 5: loadstring still forbidden
                    'local bad_g = _G',  # 6: _G still forbidden
                ]
            )
            + "\n"
        )
        console_imports = {
            error["line"] for error in module_violations(console_ws, "lua-console")
        }
        if console_imports != {3, 4, 5, 6}:
            raise RuntimeError(
                f"lua-console boundary regression: expected {{3, 4, 5, 6}}, got {sorted(console_imports)}"
            )
    with isolated_temp_dir("mare-public-api-err-", base_dir=base_dir) as err_root:
        leaked_path: Path | None = None
        try:
            with isolated_temp_dir("mare-public-api-fail-", base_dir=err_root) as d:
                leaked_path = d
                (d / "marker").write_text("x")
                raise RuntimeError("simulated failure")
        except RuntimeError as error:
            if str(error) != "simulated failure":
                raise
        if leaked_path is None or leaked_path.exists() or list(err_root.iterdir()):
            raise RuntimeError(
                f"isolated_temp_dir leaked on failure: {list(err_root.iterdir())}"
            )
    with isolated_temp_dir("mare-public-api-rmtree-", base_dir=base_dir) as rmtree_root:
        orig_rmtree = shutil.rmtree
        created_dir: Path | None = None

        def failing_rmtree(target: str | os.PathLike[str], *args: object, **kwargs: object) -> None:
            raise PermissionError(f"simulated rmtree failure for {target}")

        try:
            shutil.rmtree = failing_rmtree  # type: ignore[assignment]
            try:
                with isolated_temp_dir("mare-public-api-perm-", base_dir=rmtree_root) as d:
                    created_dir = d
                    (d / "marker").write_text("x")
            except PermissionError:
                pass
            else:
                raise RuntimeError("isolated_temp_dir silently ignored cleanup failure")
        finally:
            shutil.rmtree = orig_rmtree
        if created_dir is not None and created_dir.exists():
            shutil.rmtree(created_dir)

    with isolated_temp_dir("mare-public-api-empty-", base_dir=base_dir) as empty_root:
        shim_bin = empty_root / "bin"
        shim_bin.mkdir()
        luals_empty = shim_bin / "lua-language-server"
        luals_empty.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "from pathlib import Path\n"
            "for arg in sys.argv[1:]:\n"
            "    if arg.startswith('--check_out_path='):\n"
            "        Path(arg.split('=', 1)[1]).write_text('')\n"
            "sys.exit(0)\n"
        )
        luals_empty.chmod(0o755)
        ws_empty = empty_root / "ws"
        workspace_at(ws_empty)
        orig_path = os.environ.get("PATH", "")
        try:
            os.environ["PATH"] = f"{shim_bin}{os.pathsep}{orig_path}"
            try:
                diagnose(ws_empty)
            except RuntimeError as error:
                if "empty report" not in str(error):
                    raise
            else:
                raise RuntimeError("diagnose accepted empty report with exit 0")
        finally:
            os.environ["PATH"] = orig_path

    # Deterministic cross-process barrier + failure isolation test (adapted from Kimi Code
    # oauth-manager-multi-process.test.ts:60 & native-stage.test.ts:894).
    with isolated_temp_dir("mare-public-api-barrier-", base_dir=base_dir) as bar_root:
        shim_bin = bar_root / "bin"
        shim_bin.mkdir()
        barrier_file = bar_root / "barrier.txt"
        conc_tmp = bar_root / "tmp"
        conc_tmp.mkdir()
        luals_shim = shim_bin / "lua-language-server"
        luals_shim.write_text(
            "#!/usr/bin/env python3\n"
            "import fcntl, os, sys, time\n"
            "from pathlib import Path\n"
            "args = dict(a.split('=', 1) for a in sys.argv[1:] if '=' in a)\n"
            "meta = Path(args['--metapath'])\n"
            "ws = Path(args['--check'])\n"
            "report = Path(args['--check_out_path'])\n"
            "meta.mkdir(parents=True, exist_ok=True)\n"
            "(meta / 'marker.txt').write_text(os.environ['MARE_WORKER_ID'])\n"
            "barrier = Path(os.environ['MARE_BARRIER_FILE'])\n"
            "with barrier.open('a+') as fh:\n"
            "    fcntl.flock(fh, fcntl.LOCK_EX)\n"
            "    fh.write(f\"{os.environ['MARE_WORKER_ID']}|{meta}|{ws}\\n\")\n"
            "    fh.flush()\n"
            "deadline = time.monotonic() + 15\n"
            "lines = []\n"
            "while time.monotonic() < deadline:\n"
            "    lines = [l for l in barrier.read_text().splitlines() if l]\n"
            "    if len(lines) >= 2:\n"
            "        break\n"
            "    time.sleep(0.02)\n"
            "if len(lines) < 2:\n"
            "    raise SystemExit('barrier timed out')\n"
            "metas = {l.split('|')[1] for l in lines}\n"
            "if len(metas) != 2:\n"
            "    raise SystemExit(f'expected 2 distinct metapaths, got {metas}')\n"
            "if os.environ.get('MARE_LUALS_FAIL') == '1':\n"
            "    raise SystemExit(2)\n"
            "peer_meta = Path([l.split('|')[1] for l in lines if not l.startswith(os.environ['MARE_WORKER_ID'] + '|')][0])\n"
            "while time.monotonic() < deadline and peer_meta.exists():\n"
            "    time.sleep(0.02)\n"
            "if peer_meta.exists():\n"
            "    raise SystemExit('failing peer metapath was not cleaned up')\n"
            "if not (meta / 'marker.txt').is_file() or not ws.is_dir():\n"
            "    raise SystemExit('sibling cleanup deleted active worker files')\n"
            "report.write_text('{}')\n"
        )
        luals_shim.chmod(0o755)
        cmd = [sys.executable, str(Path(__file__).resolve()), "--plugin", "status"]
        barrier_envs = [
            dict(
                os.environ,
                PATH=f"{shim_bin}{os.pathsep}{os.environ.get('PATH', '')}",
                TMPDIR=str(conc_tmp),
                TEMP=str(conc_tmp),
                TMP=str(conc_tmp),
                MARE_BARRIER_FILE=str(barrier_file),
                MARE_WORKER_ID=f"w{idx}",
                MARE_LUALS_FAIL="1" if idx == 0 else "0",
            )
            for idx in range(2)
        ]
        results = run_concurrent_workers([cmd, cmd], ROOT, barrier_envs, timeout=60.0)
        if results[0][0] == 0:
            raise RuntimeError("expected failing barrier worker 0 to exit non-zero")
        if results[1][0] != 0:
            raise RuntimeError(
                f"surviving barrier worker 1 failed ({results[1][0]}): {results[1][1]}{results[1][2]}"
            )
        if list(conc_tmp.iterdir()):
            raise RuntimeError(
                f"barrier test left TMPDIR residue: {list(conc_tmp.iterdir())}"
            )

    # Verify descendant holding stdout/stderr pipes is killed with its process tree in bounded time.
    with isolated_temp_dir("mare-public-api-desc-", base_dir=base_dir) as desc_dir:
        pid_file = desc_dir / "descendant.pid"
        # Parent spawns a descendant that inherits stdout/stderr pipes and blocks,
        # then parent exits so only the descendant keeps the pipes open.
        parent_script = (
            "import subprocess, sys; "
            "subprocess.Popen([sys.executable, '-c', "
            "'import os, pathlib, threading; "
            "pathlib.Path(os.environ[\"MARE_DESC_PID_FILE\"]).write_text(str(os.getpid())); "
            "threading.Event().wait()']); "
            "sys.stdout.write('parent-done\\n'); sys.stdout.flush()"
        )
        desc_env = dict(os.environ, MARE_DESC_PID_FILE=str(pid_file))
        start = time.monotonic()
        try:
            run_concurrent_workers(
                [[sys.executable, "-c", parent_script]],
                ROOT,
                [desc_env],
                timeout=0.8,
            )
        except subprocess.TimeoutExpired:
            pass
        else:
            raise RuntimeError("run_concurrent_workers did not time out on pipe-holding descendant")
        elapsed = time.monotonic() - start
        if elapsed >= 5.0:
            raise RuntimeError(f"run_concurrent_workers took too long ({elapsed:.2f}s) to clean up descendant")
        if not pid_file.is_file():
            raise RuntimeError("descendant did not record its PID")
        descendant_pid = int(pid_file.read_text(encoding="utf-8").strip())
        reap_deadline = time.monotonic() + 2.0
        alive = True
        while time.monotonic() < reap_deadline:
            if not _is_pid_alive(descendant_pid):
                alive = False
                break
            if os.name == "nt":
                _win_kernel32().SwitchToThread()
            else:
                os.sched_yield()
        if alive:
            raise RuntimeError(f"descendant process {descendant_pid} survived timeout cleanup")

    # Verify second-Popen failure terminates and reaps the first started process.
    spawned: list[subprocess.Popen[str]] = []
    try:
        spawned.append(
            subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
        )
        try:
            spawned.append(
                subprocess.Popen(
                    ["/nonexistent-mare-binary-for-cleanup-test"],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
            )
        except OSError:
            pass
    finally:
        for proc in spawned:
            if proc.poll() is None:
                proc.kill()
            proc.communicate(timeout=5)
    if spawned[0].returncode is None:
        raise RuntimeError("first process was not terminated after second Popen failure")

    with isolated_temp_dir("mare-public-api-conc-", base_dir=base_dir) as conc_tmp:
        env = dict(
            os.environ,
            TMPDIR=str(conc_tmp),
            TEMP=str(conc_tmp),
            TMP=str(conc_tmp),
        )
        cmd = [sys.executable, str(Path(__file__).resolve()), "--plugin", "status"]
        results = run_concurrent_workers([cmd, cmd], ROOT, [env, env], timeout=120.0)
        for idx, (rc, stdout, stderr) in enumerate(results):
            if rc != 0:
                raise RuntimeError(
                    f"concurrent check_lua_public_api worker {idx} failed ({rc}): {stdout}{stderr}"
                )
        if list(conc_tmp.iterdir()):
            raise RuntimeError(
                f"concurrent check_lua_public_api left TMPDIR residue: {list(conc_tmp.iterdir())}"
            )
    print("public Lua type isolation: positive and negative fixtures passed")


PROTOCOL_EVENT_REGISTRY = ROOT / "crates/mare-protocol/src/event_registry.rs"
# a bare cordis dispatch (a call through `ctx.bus` is the entry, §14.12 ①)
BARE_DISPATCH_MODES = {"emit", "emit_checked", "serial", "parallel", "bail", "waterfall", "waterfall_checked"}


def public_events() -> set[str]:
    """The public event list (mare-protocol protocol_events!): the one source of publicity."""
    text = PROTOCOL_EVENT_REGISTRY.read_text()
    start = text.find("protocol_events! {")
    if start == -1:
        raise ValueError(f"cannot find protocol_events! in {PROTOCOL_EVENT_REGISTRY}")
    return set(re.findall(r'^\s*"([^"]+)"\s*=>\s*[A-Za-z0-9_]+\(', text[start:], re.M))


def string_literal(text: str) -> str | None:
    """The value of a Lua short or long string literal, else None (an expression)."""
    if len(text) >= 2 and text[0] == text[-1] and text[0] in "'\"":
        return text[1:-1]
    long = re.fullmatch(r"\[(=*)\[(.*)\]\1\]", text, re.DOTALL)
    return long[2] if long else None


def public_event_violations(files: list[Path], public: set[str]) -> list[str]:
    """ck2-interface §14.12 ①: a plugin emits a public mare event through `ctx.bus` (the Rust entry:
    taps, blocked turns, the record), never with a bare cordis dispatch.
    Method calls are read with ast-grep (comments, quote styles and line breaks are the parser's)."""
    if not files:
        return []
    errors: list[tuple[tuple[str, int, int], str]] = []
    seen: set[tuple[str, int, int]] = set()
    for pattern in ("$R:$M($E, $$$A)", "$R:$M($E)"):
        result = subprocess.run(
            [
                "ast-grep",
                "run",
                "--lang",
                "lua",
                "--pattern",
                pattern,
                "--json=compact",
                *map(str, files),
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        for match in ast_grep_matches(
            result.returncode, result.stdout, result.stderr, "public-event scanner"
        ):
            single = match["metaVariables"]["single"]
            receiver, mode = single["R"]["text"], single["M"]["text"]
            event = string_literal(single["E"]["text"])
            start = match["range"]["start"]
            key = (match["file"], start["line"], start["column"])
            if key in seen or mode not in BARE_DISPATCH_MODES or event is None:
                continue
            seen.add(key)
            is_bus = receiver.split(".")[-1] == "bus" or re.search(
                r''':get\s*\(\s*(["'])bus\1\s*\)\s*$''', receiver
            )
            if not is_bus and event in public:
                path = Path(match["file"])
                path = path if path.is_absolute() else ROOT / path
                position = (str(path.relative_to(ROOT)), start["line"], start["column"])
                errors.append(
                    (
                        position,
                        (
                            f"{position[0]}:{start['line'] + 1}:{start['column'] + 1}: public-event: "
                            f"`{event}` is a public event: emit it through ctx.bus:{mode}, "
                            f"not a bare cordis dispatch (it would miss the taps)"
                        ),
                    )
                )
    return [message for _, message in sorted(errors)]


# CK-3 legacy removal: the transition layer and the old Ctx are gone; plugins (and the plugins the
# tests write) use the cordis ctx. Names only the old Ctx had, called on a ctx-like receiver; the
# old single-name `inject("x")`; the `cordis = true` switch; a numeric `priority` on `:on`.
LEGACY_CTX_NAMES = [
    "on_dispose", "with_service", "emit_local", "emit_checked", "emit_checked_local", "bail_local",
    "waterfall_local", "waterfall_checked", "waterfall_checked_local", "policy", "policy_with",
    "rewrite", "on_local", "declare_local", "has_listeners", "has_local_listeners", "policy_epoch",
    "service", "provides", "permitted", "validate", "log", "reload", "reload_barrier", "plugins",
    "problems", "is_builtin", "profile", "profile_mark", "slow_callbacks", "callback_timings",
    "call_service",
]
LEGACY_RECEIVER = r"(?:\bctx|\bcaller|\bscope|\bowner|\bc|\bsub|self\.ctx|D\.ctx)"
LEGACY_PATTERNS = [
    (
        re.compile(
            LEGACY_RECEIVER
            + r"\s*:\s*("
            + "|".join(sorted(LEGACY_CTX_NAMES, key=len, reverse=True))
            + r")\s*\("
        ),
        "the old Ctx's `{0}` (the cordis ctx has none)",
    ),
    (re.compile(LEGACY_RECEIVER + r"\s*:\s*inject\s*\(\s*[\"']"), "the old single-name `inject(\"x\")`"),
    (re.compile(r"\bcordis\s*=\s*true\b"), "the removed `cordis = true` switch"),
]
LEGACY_DOC_MEMBER = re.compile(
    r"`(" + LEGACY_RECEIVER + r"\s*:\s*(?:" + "|".join(sorted(LEGACY_CTX_NAMES, key=len, reverse=True)) + r"))`"
)
LEGACY_SCAN = [
    ("crates/mare-cli/tests", ".rs"),
    # the docs show plugin code too (a Lua block, or a name in the prose): the same names are gone
    ("docs", ".md"),
]

ON_PRIORITY_FIELD_RULE = {
    "any": [
        {"pattern": {"context": "{ priority = $VALUE }", "selector": "field"}},
        {"pattern": {"context": '{ ["priority"] = $VALUE }', "selector": "field"}},
        {"pattern": {"context": "{ ['priority'] = $VALUE }", "selector": "field"}},
    ]
}
ON_PRIORITY_RULE = {
    "id": "legacy-on-priority",
    "language": "Lua",
    "rule": {
        "any": [
            {"pattern": "$CTX:on($EVENT, $HANDLER, $OPTS)"},
            {"pattern": "$CTX:on($EVENT, $HANDLER, $OPTS, $$$EXTRA)"},
        ]
    },
    "constraints": {
        "OPTS": {
            "any": [
                {"kind": "table_constructor", "has": ON_PRIORITY_FIELD_RULE},
                {
                    "kind": "parenthesized_expression",
                    "has": {
                        "kind": "table_constructor",
                        "has": ON_PRIORITY_FIELD_RULE,
                        "stopBy": {"not": {"kind": "parenthesized_expression"}},
                    },
                },
            ]
        }
    },
}
RUST_LUA_STRING_RULE = {
    "id": "legacy-lua-string",
    "language": "Rust",
    "rule": {
        "all": [
            {"any": [{"kind": "raw_string_literal"}, {"kind": "string_literal"}]},
            {"regex": r"(?s):\s*on\s*\("},
            {"regex": r"\bpriority\b"},
        ]
    },
}


def legacy_ast_scan(source: str, rule: dict, what: str) -> list[dict]:
    result = subprocess.run(
        ["ast-grep", "scan", "--inline-rules", json.dumps(rule), "--stdin", "--json=compact"],
        input=source,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    return ast_grep_matches(result.returncode, result.stdout, result.stderr, what)


def rust_lua_string(literal: str) -> tuple[str, list[int]]:
    """Decode a Rust string literal and map each decoded byte to its original byte offset."""
    data = literal.encode("utf-8")
    raw = re.match(rb'(?:b|c)?r(#{0,255})"', data)
    if raw:
        start = raw.end()
        end = len(data) - len(raw[1]) - 1
        return data[start:end].decode("utf-8"), list(range(start, end + 1))

    start = 2 if data.startswith((b'b"', b'c"')) else 1
    if data[start - 1 : start] != b'"' or not data.endswith(b'"'):
        raise RuntimeError("unexpected Rust string literal in legacy API scan")
    end = len(data) - 1
    decoded = bytearray()
    offsets = []
    escapes = {
        ord("n"): b"\n",
        ord("r"): b"\r",
        ord("t"): b"\t",
        ord("0"): b"\0",
        ord("\\"): b"\\",
        ord('"'): b'"',
        ord("'"): b"'",
    }
    i = start
    while i < end:
        origin = i
        if data[i] != ord("\\"):
            value = data[i : i + 1]
            i += 1
        else:
            i += 1
            if i >= end:
                raise RuntimeError("incomplete Rust string escape in legacy API scan")
            code = data[i]
            i += 1
            if code in escapes:
                value = escapes[code]
            elif code == ord("x"):
                value = bytes([int(data[i : i + 2], 16)])
                i += 2
            elif code == ord("u") and data[i : i + 1] == b"{":
                close = data.index(b"}", i + 1, end)
                value = chr(int(data[i + 1 : close].replace(b"_", b""), 16)).encode("utf-8")
                i = close + 1
            elif code in (ord("\n"), ord("\r")):
                while i < end and data[i] in b" \t\r\n":
                    i += 1
                continue
            else:
                raise RuntimeError("unsupported Rust string escape in legacy API scan")
        decoded.extend(value)
        offsets.extend([origin] * len(value))
    offsets.append(end)
    return decoded.decode("utf-8"), offsets


def legacy_on_priority_positions(path: Path, source: str) -> list[tuple[int, int]]:
    if not re.search(r":\s*on\s*\(", source) or not re.search(r"\bpriority\b", source):
        return []
    if path.suffix != ".rs":
        return [
            (match["range"]["start"]["line"] + 1, match["range"]["start"]["column"] + 1)
            for match in legacy_ast_scan(source, ON_PRIORITY_RULE, "Lua :on priority parser")
        ]

    positions = []
    original = source.encode("utf-8")
    for literal in legacy_ast_scan(source, RUST_LUA_STRING_RULE, "Rust Lua fixture parser"):
        lua, offsets = rust_lua_string(literal["text"])
        for match in legacy_ast_scan(lua, ON_PRIORITY_RULE, "Lua :on priority parser"):
            start = literal["range"]["byteOffset"]["start"] + offsets[match["range"]["byteOffset"]["start"]]
            before = original[:start]
            positions.append((before.count(b"\n") + 1, len(before.rsplit(b"\n", 1)[-1]) + 1))
    return positions


def legacy_api_violations(files: list[Path]) -> list[str]:
    """Every use of an API the CK-3 legacy removal took away (it replaces legacy-usage.py's count:
    the count is 0 and must stay 0)."""
    errors = []
    for path in files:
        source = path.read_text()
        found = []
        for number, line in enumerate(source.splitlines(), 1):
            stripped = line.lstrip()
            if stripped.startswith("--") or stripped.startswith("//"):
                continue
            for pattern, what in LEGACY_PATTERNS:
                for match in pattern.finditer(line):
                    found.append((number, match.start() + 1, what.format(*match.groups())))
            if path.suffix == ".md":
                for match in LEGACY_DOC_MEMBER.finditer(line):
                    found.append((number, match.start() + 1, f"the old Ctx member `{match.group(1)}`"))
        found += [
            (line, column, "a numeric `priority` (listeners run in registration order)")
            for line, column in legacy_on_priority_positions(path, source)
        ]
        for line, column, message in sorted(found):
            errors.append(f"{path.relative_to(ROOT)}:{line}:{column}: legacy-api: {message}")
    return errors


def legacy_api_files() -> list[Path]:
    files = []
    # All in-repository Lua, including evals, examples, fixtures and extracted docs. Build output
    # and Git's own files are not repository sources; os.walk does not follow directory symlinks.
    for directory, subdirs, names in os.walk(ROOT):
        subdirs[:] = [
            name for name in subdirs if name != ".git" and not (Path(directory) == ROOT and name == "target")
        ]
        files += [Path(directory) / name for name in names if name.endswith(".lua")]
    for directory, suffix in LEGACY_SCAN:
        files += sorted((ROOT / directory).rglob(f"*{suffix}"))
    return sorted(files)


def self_test_legacy_api(base_dir: Path | None = None) -> None:
    with isolated_temp_dir("mare-legacy-api-test-", base_dir=base_dir) as directory:
        probe = Path(directory) / "probe.lua"
        probe.write_text(
            "ctx:on_local('x', f)\n"  # 1: legacy
            "ctx:on('x', f)\n"  # 2: ok
            "local a = ctx:inject('agent')\n"  # 3: legacy
            "ctx:inject({ 'agent' }, function(sub) end)\n"  # 4: ok
            "return { name = 'p', cordis = true }\n"  # 5: legacy
            "ctx:on('x', f, { priority = 5 })\n"  # 6: legacy
            "-- ctx:with_service('x', f)\n"  # 7: ok (comment)
            "ctx.bus:emit_checked('x')\n"  # 8: ok (the bus)
            "sub:service('agent')\n"  # 9: legacy
            "query:register('p', { priority = 5 })\n"  # 10: ok (not :on)
        )
        global ROOT
        saved, ROOT = ROOT, Path(directory)
        try:
            lines = [error.split(":")[1] for error in legacy_api_violations([probe])]
        finally:
            ROOT = saved
        assert lines == ["1", "3", "5", "6", "9"], lines

        doc_probe = Path(directory) / "probe.md"
        doc_probe.write_text("Use `ctx:service` here.\nUse `ctx:get` instead.\n")
        saved, ROOT = ROOT, Path(directory)
        try:
            lines = [error.split(":")[1] for error in legacy_api_violations([doc_probe])]
        finally:
            ROOT = saved
        assert lines == ["1"], lines

        priority_probe = Path(directory) / "priority.lua"
        priority_probe.write_text(
            'ctx:on("frontend/follow-up", function() return { error = "refused by test" } end, { priority = 1000 })\n'
            'ctx:on("frontend/follow-up", function()\n'
            '  local a, b = 1, 2\n'
            '  if a then commands:register("x", { priority = b }) end\n'
            '  return { error = "refused by test" }\n'
            'end, {\n'
            '  prepend = true,\n'
            '  priority = 1000,\n'
            '})\n'
            'ctx:on("legal", function()\n'
            '  commands:register("go", { priority = 9 })\n'
            '  keymap:bind("K", { priority = 10 })\n'
            '  return { priority = 3 }\n'
            'end, { prepend = true })\n'
            'ctx.commands:register("go", { priority = 9 })\n'
            'ctx.keymap:bind("K", { priority = 10 })\n'
            '-- ctx:on("comment", f, { priority = 1000 })\n'
            'ctx:on("middle", f, { prepend = true, priority = rank, global = true })\n'
            'ctx:on("nested", f, { config = { priority = 10 } })\n'
            'local text = [=[ctx:on("text", f, { priority = 10 })]=]\n'
            'ctx:on("bracket", f, { ["priority"] = 5 })\n'
            "ctx:on('bracket', f, { ['priority'] = 5 })\n"
            'ctx:on("extra", f, { priority = 5 }, extra)\n'
            'ctx:on("value", f, { other = priority })\n'
            'ctx:on("paren", f, (({ priority = 5 })))\n'
            'ctx:on("safe-paren", f, ({ config = { priority = 5 } }))\n'
            'ctx:on("safe-expression", f, (wrap({ priority = 5 })))\n'
        )
        rust_probe = Path(directory) / "priority.rs"
        rust_probe.write_text(
            'fn fixture() {\n'
            '    let plugin = r#"return { apply = function(ctx)\n'
            '        ctx:on("frontend/follow-up", function() return { error = "refused by test" } end, { priority = 1000 })\n'
            '        ctx:on("multi", function()\n'
            '            return { error = "refused by test" }\n'
            '        end, { priority = 1000 })\n'
            '        ctx.commands:register("ok", { priority = 10 })\n'
            '    end }"#;\n'
            '    let other = r#"ctx:on(\'inline\', function() end, { priority = 10 })"#;\n'
            '    // ctx:on("comment", f, { priority = 1000 })\n'
            '    let normal = "ctx:on(\'normal\', f, { priority = 10 })";\n'
            '    let escaped = "ctx:on(\\"escaped\\", f, { priority = 10 })";\n'
            '}\n'
        )
        saved, ROOT = ROOT, Path(directory)
        try:
            lua_lines = [error.split(":")[1] for error in legacy_api_violations([priority_probe])]
            rust_lines = [error.split(":")[1] for error in legacy_api_violations([rust_probe])]
        finally:
            ROOT = saved
        assert lua_lines == ["1", "2", "18", "21", "22", "23", "25"], lua_lines
        assert rust_lines == ["3", "4", "9", "11", "12"], rust_lines

        # Discovery must include plugins outside the preset, including eval and example plugins.
        probes = [
            Path(directory) / "evals/tasks/probe/environment/plugins/probe/init.lua",
            Path(directory) / "examples/plugins/probe.lua",
            Path(directory) / "examples/target/plugins/probe.lua",
            Path(directory) / "docs/extracted/probe.lua",
            Path(directory) / "crates/mare-cli/tests/fixtures/probe.lua",
        ]
        for path in probes:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("ctx:on_local('x', f)\n")
        saved, ROOT = ROOT, Path(directory)
        try:
            discovered = set(legacy_api_files())
            assert set(probes) <= discovered, set(probes) - discovered
            assert len(legacy_api_violations(probes)) == len(probes)
        finally:
            ROOT = saved


def audit(name: str, base_dir: Path | None = None) -> int:
    entry = PRESET / "plugins" / f"{name}.lua"
    if not entry.is_file():
        raise ValueError(f"unknown builtin: {name}")
    with isolated_temp_dir("mare-public-api-", base_dir=base_dir) as directory:
        workspace = Path(directory) / "workspace"
        workspace_at(workspace)
        # Contextual typing is essential: the runtime loader is deliberately absent from
        # this workspace, so an unannotated returned definition otherwise leaves apply(ctx)
        # untyped and silently permits every cross-service method.
        source = entry.read_text()
        definition = re.search(r"(?m)^return \{", source)
        if definition is None:
            raise ValueError(f"cannot establish the public PluginDef type for {entry}")
        annotation_line = source[: definition.start()].count("\n") + 1
        source = (
            source[: definition.start()]
            + "---@type mare.PluginDef\n"
            + source[definition.start() :]
        )
        (workspace / entry.name).write_text(source)
        modules = PRESET / "plugins/lua" / name
        if modules.is_dir():
            shutil.copytree(modules, workspace / "lua" / name)
        single_module = PRESET / "plugins/lua" / f"{name}.lua"
        if single_module.is_file():
            (workspace / "lua").mkdir(exist_ok=True)
            shutil.copy2(single_module, workspace / "lua" / f"{name}.lua")
        imports = module_violations(workspace, name)
        reports = diagnose(workspace)
        count = len(imports)
        files = [entry]
        if modules.is_dir():
            files += sorted(modules.rglob("*.lua"))
        if single_module.is_file():
            files.append(single_module)
        for error in public_event_violations(files, public_events()):
            print(error)
            count += 1
        for error in imports:
            relative = error["file"]
            line = error["line"] - int(
                relative == Path(entry.name) and error["line"] > annotation_line
            )
            source = PRESET / "plugins" / relative
            print(
                f"{source.relative_to(ROOT)}:{line}:{error['column']}: public-module: {error['message']}"
            )
        for uri, diagnostics in sorted(reports.items()):
            relative = Path(unquote(urlparse(uri).path)).relative_to(workspace)
            if relative.parts[0] in ("types", "types-internal"):
                # Types are also checked; report against their actual owning source.
                source = PRESET / relative
            else:
                source = PRESET / "plugins" / relative
            for diagnostic in diagnostics:
                if diagnostic["code"] not in BOUNDARY_DIAGNOSTICS:
                    continue
                start = diagnostic["range"]["start"]
                line = start["line"] + 1
                if relative == Path(entry.name) and line > annotation_line:
                    line -= 1
                message = diagnostic["message"].replace("\n", " ")
                print(
                    f"{source.relative_to(ROOT)}:{line}:{start['character'] + 1}: "
                    f"{diagnostic['code']}: {message}"
                )
                count += 1
        return count


def audit_specs(base_dir: Path | None = None) -> int:
    tests_dir = PRESET / "tests"
    if not tests_dir.is_dir():
        return 0
    specs = sorted(tests_dir.rglob("*_spec.lua"))
    if not specs:
        return 0
    with isolated_temp_dir("mare-public-api-specs-", base_dir=base_dir) as directory:
        workspace = Path(directory) / "workspace"
        workspace.mkdir(parents=True)
        shutil.copytree(PRESET / "types", workspace / "types")
        name_map: dict[str, Path] = {}
        for spec in specs:
            rel = spec.relative_to(tests_dir)
            flat = "__".join(rel.parts)
            (workspace / flat).write_text(spec.read_text())
            name_map[flat] = spec
        imports = module_violations(workspace, "__specs__")
        reports = diagnose(workspace)
        count = len(imports)
        for error in imports:
            source = name_map.get(str(error["file"]), PRESET / "tests" / error["file"])
            print(
                f"{source.relative_to(ROOT)}:{error['line']}:{error['column']}: "
                f"public-module: {error['message']}"
            )
        for uri, diagnostics in sorted(reports.items()):
            relative = Path(unquote(urlparse(uri).path)).relative_to(workspace)
            if relative.parts[0] == "types":
                source = PRESET / relative
            else:
                source = name_map.get(relative.as_posix(), PRESET / "tests" / relative)
            for diagnostic in diagnostics:
                if diagnostic["code"] not in BOUNDARY_DIAGNOSTICS:
                    continue
                start = diagnostic["range"]["start"]
                line = start["line"] + 1
                message = diagnostic["message"].replace("\n", " ")
                print(
                    f"{source.relative_to(ROOT)}:{line}:{start['character'] + 1}: "
                    f"{diagnostic['code']}: {message}"
                )
                count += 1
        return count


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--plugin", action="append", help="audit only this builtin (repeatable)"
    )
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--base", help="git ref whose preset private API baseline must not grow")
    args = parser.parse_args()
    if not shutil.which("lua-language-server"):
        parser.error("lua-language-server is required")
    if not shutil.which("ast-grep"):
        parser.error("ast-grep with Lua support is required")
    with isolated_temp_dir("mare-public-api-") as run_dir:
        if args.self_test:
            self_test(base_dir=run_dir)
            return 0
        names = args.plugin or sorted(
            path.stem for path in (PRESET / "plugins").glob("*.lua")
        )
        count = sum(audit(name, base_dir=run_dir) for name in names)
        spec_count = 0
        if not args.plugin:
            spec_count = audit_specs(base_dir=run_dir)
            count += spec_count
            for error in legacy_api_violations(legacy_api_files()):
                print(error)
                count += 1
            for error in preset_private_api_violations(ROOT, base=args.base):
                print(error)
                count += 1
        elif args.base is not None:
            for error in preset_private_api_violations(ROOT, base=args.base):
                print(error)
                count += 1
        print(f"public Lua API: {count} diagnostics across {len(names)} builtin(s) and preset/tests")
        return int(count != 0)


if __name__ == "__main__":
    raise SystemExit(main())
