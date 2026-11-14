#!/usr/bin/env python3
"""Audit each builtin against public Lua declarations, without implementation inference.

This is an audit, not a compatibility baseline: every reported diagnostic fails.
Each plugin sees only its own modules and the public type library. In particular,
the implementation of mare_lib and other services cannot make private fields appear
public. LuaLS supplies the parser, alias resolution and type checker.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import tempfile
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


def diagnose(workspace: Path) -> dict:
    config = {
        "runtime.version": "Lua 5.5",
        "runtime.path": ["lua/?.lua", "lua/?/init.lua"],
        "workspace.library": ["types"],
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
            f"--logpath={workspace / 'logs'}",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=300,
        check=False,
    )
    if result.returncode not in (0, 1) or not report.is_file():
        raise RuntimeError(f"LuaLS failed ({result.returncode}): {result.stdout}")
    return json.loads(report.read_text())


def workspace_at(path: Path) -> None:
    path.mkdir(parents=True)
    shutil.copytree(PRESET / "types", path / "types")


def module_violations(workspace: Path, owner: str) -> list[dict]:
    """Check imports with ast-grep's Lua parser, including bare/long-string calls."""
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
        if result.returncode not in (0, 1):
            raise RuntimeError(f"Lua import parser failed: {result.stderr}")
        return json.loads(result.stdout or "[]")

    calls = parsed("require $ARG")
    direct = {(match["file"], match["range"]["byteOffset"]["start"]) for match in calls}
    fields = set()
    for pattern, selector, at_end in [
        ("$TABLE.require", None, True),
        ("$TABLE:require()", "method_index_expression", True),
        ("{require = $VALUE}", "field", False),
    ]:
        for match in parsed(pattern, selector):
            table = match["metaVariables"]["single"].get("TABLE", {}).get("text")
            if table in {"_ENV", "_G"}:
                continue
            offset = match["range"]["byteOffset"]
            fields.add(
                (
                    match["file"],
                    offset["end"] - len("require") if at_end else offset["start"],
                )
            )
    errors = []
    for match in parsed("require"):
        identity = (match["file"], match["range"]["byteOffset"]["start"])
        if identity in direct or identity in fields:
            continue
        start = match["range"]["start"]
        errors.append(
            {
                "file": Path(match["file"]),
                "line": start["line"] + 1,
                "column": start["column"] + 1,
                "message": "require must be a direct checked call; storing/passing the loader cannot be resolved",
            }
        )
    for match in calls:
        argument = match["metaVariables"]["single"]["ARG"]["text"].strip()
        if argument.startswith("(") and argument.endswith(")"):
            argument = argument[1:-1].strip()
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
        start = match["range"]["start"]
        errors.append(
            {
                "file": Path(match["file"]),
                "line": start["line"] + 1,
                "column": start["column"] + 1,
                "message": f"undeclared import {module!r}"
                if module
                else "unresolved dynamic import",
            }
        )
    return errors


def self_test() -> None:
    """Prove that aliases cannot infer undocumented API from implementation files."""
    with tempfile.TemporaryDirectory(prefix="mare-public-api-test-") as directory:
        workspace = Path(directory) / "workspace"
        workspace_at(workspace)
        (workspace / "probe.lua").write_text(
            "local own = {_private = true}; print(own._private)\n"
            "mare.plugins.failures()\n"
            "local keys = mare.keymap; keys._remove({})\n"
            "---@param req mare.LlmRequest\n"
            "local function run(req) req._rebuild_tool_declarations() end\n"
            "mare._where(1)\n"
            "---@type mare.PluginDef\n"
            'local plugin = {name="probe",apply=function(ctx) ctx.agent:not_in_contract() end}\n'
            'local own_module = require("probe.private")\n'
            "local public_module = require [[mare_lib]]\n"
            'local forbidden = require "agent.queue_shape"\n'
            'local name = "agent.queue_shape"; require(name)\n'
            'local loader = require; loader("agent.queue_shape")\n'
            "local saved = {loader = require}\n"
            "local own = {require = true}; assert(own.require)\n"
            "local object = {}; function object:require() return true end; assert(object:require())\n"
        )
        owned = workspace / "lua/probe/private.lua"
        owned.parent.mkdir(parents=True)
        owned.write_text("return {}\n")
        imports = module_violations(workspace, "probe")
        if {error["line"] for error in imports} != {11, 12, 13, 14}:
            raise RuntimeError(f"import boundary regression: {imports}")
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
        if fields != {3, 5, 8}:
            raise RuntimeError(
                f"boundary checker regression: expected lines 3,5,8, got {fields}"
            )
    print("public Lua type isolation: positive and negative fixtures passed")


def audit(name: str) -> int:
    entry = PRESET / "plugins" / f"{name}.lua"
    if not entry.is_file():
        raise ValueError(f"unknown builtin: {name}")
    with tempfile.TemporaryDirectory(prefix="mare-public-api-") as directory:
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
        imports = module_violations(workspace, name)
        reports = diagnose(workspace)
        count = len(imports)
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
            if relative.parts[0] == "types":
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


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--plugin", action="append", help="audit only this builtin (repeatable)"
    )
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if not shutil.which("lua-language-server"):
        parser.error("lua-language-server is required")
    if not shutil.which("ast-grep"):
        parser.error("ast-grep with Lua support is required")
    if args.self_test:
        self_test()
        return 0
    names = args.plugin or sorted(
        path.stem for path in (PRESET / "plugins").glob("*.lua")
    )
    count = sum(audit(name) for name in names)
    print(f"public Lua API: {count} diagnostics across {len(names)} builtin(s)")
    return int(count != 0)


if __name__ == "__main__":
    raise SystemExit(main())
