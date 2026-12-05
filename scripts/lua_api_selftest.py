"""End-to-end LuaLS isolation and concurrency self-tests for check_lua_public_api."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from lua_api_require_state import _self_test as self_test_require_state
from lua_api_wrapper_lint import check_repo as check_lua_api_wrapper_lint, self_test as self_test_lua_api_wrapper_lint
from lua_api_rules import module_violations, self_test_cordis_underscore
from lua_api_runner import (
    BOUNDARY_DIAGNOSTICS,
    PRESET,
    ROOT,
    _is_pid_alive,
    _win_kernel32,
    diagnose,
    isolated_temp_dir,
    run_concurrent_workers,
    workspace_at,
)
from lua_api_selftest_rules import (
    self_test_ast_grep_failures,
    self_test_boot_prims,
    self_test_builtin_apply_no_yield,
    self_test_legacy_api,
    self_test_preset_private_api,
    self_test_public_events,
    self_test_scanner_entry_points,
    self_test_third_party_requires,
)


def builtins_typecheck_with_public_types_only(base_dir: Path | None = None) -> None:
    """Built-in plugins must typecheck with only `types/` (no `types-internal/`)."""
    with isolated_temp_dir("mare-public-only-", base_dir=base_dir) as directory:
        ws = Path(directory) / "workspace"
        ws.mkdir(parents=True)
        shutil.copytree(PRESET / "types", ws / "types")
        shutil.copy2(PRESET / "plugins/session.lua", ws / "session.lua")
        shutil.copytree(PRESET / "plugins/lua/session", ws / "lua/session")
        (ws / ".luarc.json").write_text('{"runtime.version":"Lua 5.5","runtime.path":["lua/?.lua","lua/?/init.lua"],"workspace.library":["types"],"workspace.checkThirdParty":false,"diagnostics.globals":["mare","ui"]}')
        rep = ws / "diagnostics.json"
        child_env = dict(os.environ, MARE_TMPDIR=str(directory), TMPDIR=str(directory), TEMP=str(directory), TMP=str(directory))
        res = subprocess.run(["lua-language-server", f"--check={ws}", "--check_format=json", f"--check_out_path={rep}", f"--logpath={directory / 'logs'}", f"--metapath={directory / 'meta'}"], env=child_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=300, check=False)
        data = __import__("json").loads(rep.read_text()) if rep.is_file() and rep.read_text().strip() else {}
        bad = [d for ds in data.values() for d in ds if d.get("code") in BOUNDARY_DIAGNOSTICS]
        if res.returncode not in (0, 1) or bad:
            raise RuntimeError(f"builtin typecheck with public types only failed ({len(bad)}): {bad[:3]}")


def self_test_entryless_modules(base_dir: Path | None = None) -> None:
    """Entryless `plugins/lua/<name>` modules are discovered and audited without a plugin entrypoint."""
    from check_lua_public_api import audit, entryless_modules

    with isolated_temp_dir("mare-entryless-test-", base_dir=base_dir) as directory:
        preset = Path(directory) / "preset"
        shutil.copytree(PRESET / "types", preset / "types")
        (preset / "plugins/lua/has_entry").mkdir(parents=True)
        (preset / "plugins/lua/solo_mod").mkdir(parents=True)
        (preset / "plugins/has_entry.lua").write_text('return { name = "has_entry", apply = function() end }\n')
        (preset / "plugins/lua/has_entry/init.lua").write_text("return {}\n")
        (preset / "plugins/lua/solo_mod/sub.lua").write_text("return { ok = function() return true end }\n")
        (preset / "plugins/lua/solo_mod.lua").write_text('local s = require("solo_mod.sub"); return { ok = s.ok }\n')
        (preset / "plugins/lua/bad_entryless.lua").write_text(
            'local x = require("has_entry.secret")\n'
            'local _ = rawget({}, "k")\n'
            'return { val = x, bad = mare.no_such_api() }\n'
        )
        found = entryless_modules(preset)
        assert found == ["bad_entryless", "solo_mod"], f"unexpected entryless_modules: {found}"
        assert audit("solo_mod", base_dir=base_dir, preset=preset) == 0, "clean entryless module must pass"
        bad_count = audit("bad_entryless", base_dir=base_dir, preset=preset)
        assert bad_count >= 3, f"expected >= 3 diagnostics on bad_entryless, got {bad_count}"


def self_test(base_dir: Path | None = None, entry_script: Path | None = None) -> None:
    """Prove that aliases cannot infer undocumented API from implementation files."""
    script_path = (entry_script or Path(__file__).resolve().with_name("check_lua_public_api.py")).resolve()
    builtins_typecheck_with_public_types_only(base_dir)
    self_test_entryless_modules(base_dir)
    self_test_preset_private_api(base_dir)
    self_test_ast_grep_failures()
    self_test_scanner_entry_points(base_dir)
    self_test_public_events(base_dir)
    self_test_legacy_api(base_dir)
    self_test_builtin_apply_no_yield(base_dir)
    self_test_boot_prims(base_dir)
    self_test_cordis_underscore(base_dir)
    self_test_third_party_requires(base_dir)
    self_test_require_state()
    self_test_lua_api_wrapper_lint()
    if check_lua_api_wrapper_lint(ROOT) != 0:
        raise RuntimeError("lua_api_wrapper_lint found disallowed direct Lua registrations")
    with isolated_temp_dir("mare-public-api-test-", base_dir=base_dir) as directory:
        workspace = Path(directory) / "workspace"
        workspace_at(workspace)
        probe_lines = [
            "local own = {_private = true}; print(own._private)",  # 1: ok
            "mare.plugins.failures()",  # 2: ok
            "local keys = mare.keymap; keys._remove({})",  # 3: undefined-field
            "---@param req mare.LlmRequest",  # 4: ok
            "local function run(req) req._rebuild_tool_declarations() end",  # 5: undefined-field
            "mare.caller_site(1)",  # 6: ok (declared in types/mare.lua)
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
            '  local b = ctx:get("bus"); if b then b:emit("turn/started", {}) end',  # 42: ok
            '  local k = ctx:get("kernel"); if k then k:plugins() end',  # 43: ok
            '  local p = ctx:get("policy"); if p then p:has_voters("request/ready") end',  # 44: ok
            '  local f = ctx:inject({"bus"}, function(sub) end); f:await(); f:dispose()',  # 45: ok
            '  local eff = ctx:effect(function() return function() end end); eff(); local rel = eff:await(); rel()',  # 46: ok
            '  eff:missing()',  # 47: undefined-field
            '  ctx:on("option/changed", function(ev) local _ = ev.name, ev.value, ev.redacted end)',  # 48: ok
            '  ctx:on("option/changed", function(ev) local _ = ev.missing_field end)',  # 49: undefined-field
            "end",  # 50
            "---@param kp mare.host.KernelPrims",  # 51
            "local function host_kernel_prims(kp)",  # 52
            '  kp.mark_active("demo", 1, {}); kp.mark_active("demo", nil)',  # 53: ok
            "end",  # 54
            "---@param svc cordis.Service",  # 55
            "local function caller_service_types(svc)",  # 56
            '  svc.ctx.kernel:plugins(); svc.ctx.policy:has_voters("request/ready")',  # 57: ok
            '  local k = svc.ctx:get("kernel"); if k then k:plugins() end',  # 58: ok
            '  local p = svc.ctx:get("policy"); if p then p:has_voters("request/ready") end',  # 59: ok
            '  local u = svc.ctx:get("undeclared"); if u then u:secret() end',  # 60: undefined-field
            "end",  # 61
            "mare._where(1)",  # 62: undefined-field (the old alias is no longer public)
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
        def import_lines(rel: str) -> set[int]:
            return {error["line"] for error in imports if error["file"] == Path(rel)}
        probe_import_lines = import_lines("probe.lua")
        expected_probe_imports = {18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 37, 38}
        if probe_import_lines != expected_probe_imports:
            raise RuntimeError(f"import boundary regression: expected {sorted(expected_probe_imports)}, got {sorted(probe_import_lines)} ({imports})")
        if import_lines("lua/probe/bad_helper.lua") != {1}:
            raise RuntimeError(f"submodule import boundary regression: {imports}")
        reports = diagnose(workspace)
        malformed_docs = [(uri, d) for uri, ds in reports.items() for d in ds if d["code"] == "luadoc-miss-symbol"]
        if malformed_docs:
            raise RuntimeError(f"public declarations contain malformed LuaDoc: {malformed_docs}")
        def undef_lines(suffix: str) -> set[int]:
            return {
                d["range"]["start"]["line"] + 1
                for uri, ds in reports.items()
                if uri.endswith(suffix)
                for d in ds
                if d["code"] == "undefined-field"
            }
        fields = undef_lines("/probe.lua")
        expected_fields = {3, 5, 9, 10, 11, 12, 13, 15, 16, 17, 47, 49, 60, 62}
        if fields != expected_fields:
            raise RuntimeError(f"boundary checker regression: expected lines {sorted(expected_fields)}, got {sorted(fields)}")
        boundary_lines = {
            (d["range"]["start"]["line"] + 1, d["code"])
            for uri, ds in reports.items()
            if uri.endswith("/probe.lua")
            for d in ds
            if d["code"] in BOUNDARY_DIAGNOSTICS
            and (d["range"]["start"]["line"] + 1) in {46, 48, 53}
        }
        if boundary_lines:
            raise RuntimeError(f"unexpected boundary diagnostics on new public API types: {sorted(boundary_lines)}")
        helper_fields = undef_lines("/lua/probe/bad_helper.lua")
        if helper_fields != {1}:
            raise RuntimeError(f"submodule boundary checker regression: expected {{1}}, got {sorted(helper_fields)}")
        console_ws = Path(directory) / "lua_console"
        workspace_at(console_ws)
        (console_ws / "lua-console.lua").write_text(
            "\n".join(
                [
                    "local env = { mare = mare, require = require }",  # 1: ok (explicit require binding inside env)
                    'local f = load("return 1", "=lua", "t", env)',  # 2: ok (explicit 4th env arg)
                    'local bad_req = require("agent.queue_shape")',  # 3: private import
                    'local bad_env = _ENV["require"]("mare_lib")',  # 4: _ENV bracket index
                    'local bad_ls = loadstring("return 1")',  # 5: loadstring still forbidden
                    "local bad_g = _G",  # 6: _G still forbidden
                    'local bad_load3 = load("return 1", "=lua", "t")',  # 7: load without explicit env
                    'local bad_loadnil = load("return 1", "=lua", "t", nil)',  # 8: load with nil env
                    "local env2 = {}; env2.require = require",  # 9: post-construction require mutation
                    "local bad_saved = { loader = require }",  # 10: non-require key alias
                    'local bad_mode = load("return 1", "=lua", "bt", { mare = mare })',  # 11: disallowed mode ("bt")
                    'local function bad_vararg(...) return load("return 1", "=lua", "t", ...) end',  # 12: vararg env
                    "local function zero_ret() end",  # 13: ok
                    'local bad_empty_ret = load("return 1", "=lua", "t", zero_ret())',  # 14: 0-return/unprovable env
                    "local function leak(t) return t end",  # 15: ok
                    "local nested_call = { req = leak({ require = require }) }",  # 16: nested inside call
                    "local nested_tbl = { inner = { require = require } }",  # 17: nested inside inner table
                    'local fn_nested = load("return 1", "=lua", "t", nested_tbl)',  # 18: ok (load itself has tbl, line 17 flagged)
                    "local c = { mare = mare, require = require }",  # 19: ok (short var name `c`)
                    'local fc = load("return 1", "=lua", "t", c)',  # 20: ok
                    "local function safe_require(n) return require(n) end",  # 21: ok (safe wrapper used only in env_wrap.require)
                    "local env_wrap = { mare = mare, require = safe_require }",  # 22: ok
                    'local fw = load("return 1", "=lua", "t", env_wrap)',  # 23: ok
                    "local function leak_wrap(n) return require(n) end",  # 24: require inside escaping wrapper flagged
                    'local leaked = leak_wrap("mare_lib")',  # 25: ok
                    "local env_leak = { mare = mare, require = leak_wrap }",  # 26: ok (leak_wrap itself is not `require`; line 24 flagged)
                    'local fleak = load("return 1", "=lua", "t", env_leak)',  # 27: ok
                    "local function dyn_req(x) return require(x) end",  # 28: unapproved dynamic require
                ]
            )
            + "\n"
        )
        console_imports = {
            error["line"] for error in module_violations(console_ws, "lua-console")
        }
        expected_console = {3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16, 17, 24, 28}
        if console_imports != expected_console:
            raise RuntimeError(
                f"lua-console boundary regression: expected {sorted(expected_console)}, got {sorted(console_imports)}"
            )

        # Explicit-env `load(..., "t", env)` works uniformly for all plugins (no plugin-name special cases),
        # while bare `load`, nil env, and `_ENV` mutation/access remain forbidden.
        other_load_ws = Path(directory) / "other_load"
        workspace_at(other_load_ws)
        (other_load_ws / "other.lua").write_text(
            "\n".join(
                [
                    "local env = { mare = mare }",  # 1: ok
                    'local f = load("return 1", "=other", "t", env)',  # 2: ok (explicit 4th env arg)
                    'local bad_bare = load("return 1", "=other", "t")',  # 3: forbidden (missing 4th env arg)
                    'local bad_nil = load("return 1", "=other", "t", nil)',  # 4: forbidden (nil env)
                    "_ENV.x = 1",  # 5: forbidden (_ENV mutation/access)
                ]
            )
            + "\n"
        )
        other_imports = {error["line"] for error in module_violations(other_load_ws, "other")}
        if other_imports != {3, 4, 5}:
            raise RuntimeError(f"uniform load(..., env) / _ENV regression: expected {{3, 4, 5}}, got {sorted(other_imports)}")

        # Verify closed boundary checks: inject-field, excess-key literal check, and provable-type check.
        from lua_api_boundary import boundary_violations

        closed_ws = Path(directory) / "closed_boundary"
        workspace_at(closed_ws)
        (closed_ws / "probe.lua").write_text(
            "\n".join(
                [
                    "---@type mare.PluginDef",
                    "local plugin = {",
                    '  name = "closed-probe",',
                    "  apply = function(ctx)",
                    "    ---@type mare.LlmRequest",
                    "    local ok_req = { messages = {} }",  # 6: ok
                    "    ctx.llm:complete(ok_req)",  # 7: ok
                    "    ctx.llm:complete({ messages = {} })",  # 8: ok
                    "    ctx.llm:complete({ messages = {}, _x = 1 })",  # 9: excess-field
                    "    ctx.llm:stream({ messages = {}, _x = 1 })",  # 10: excess-field
                    "    ---@type mare.LlmRequest",
                    "    local bad_init = { messages = {}, _bad = 2 }",  # 12: excess-field
                    "    bad_init._extra = 3",  # 13: inject-field
                    "    local unannotated = { messages = {} }",
                    "    unannotated._x = 1",
                    "    ctx.llm:complete(unannotated)",  # 16: untyped-boundary-arg
                    "    local dyn = unknown_builder()",
                    "    ctx.llm:complete(dyn)",  # 18: untyped-boundary-arg
                    "    ---@type mare.LlmRequest",  # 19
                    "    local untrusted_typed = unknown_builder()",  # 20: untrusted RHS ignored
                    "    ctx.llm:complete(untrusted_typed)",  # 21: untyped-boundary-arg
                    "    local untrusted_cast = unknown_builder()",  # 22
                    "    ---@cast untrusted_cast mare.LlmRequest",  # 23: untrusted cast ignored
                    "    ctx.llm:complete(untrusted_cast)",  # 24: untyped-boundary-arg
                    "    ---@type mare.LlmRequest",  # 25
                    "    local split_decl",  # 26
                    "    split_decl = { messages = {} }",  # 27: ok
                    "    ctx.llm:complete(split_decl)",  # 28: ok
                    "    split_decl = unknown_builder()",  # 29: invalidates earlier type
                    "    ctx.llm:complete(split_decl)",  # 30: untyped-boundary-arg
                    "    ---@type mare.LlmRequest|nil",  # 31
                    "    local cast_opt = unknown_flag and { messages = {} } or nil",  # 32: ok
                    "    ---@cast cast_opt -?",  # 33: ok
                    "    ctx.llm:complete(cast_opt)",  # 34: ok
                    "    local untyped_tok = unknown_tok()",  # 35
                    "    ctx.llm:complete({ messages = {}, cancel = untyped_tok })",  # 36: untyped-boundary-arg (nested)
                    '    ctx.llm:complete({ messages = { { role = "user", content = {}, _bad = 1 } } })',  # 37: excess-field (T[] element)
                    "    ui.set_layout({ regions = { main = { _bad = 1 } } })",  # 38: excess-field (table<K, V> value)
                    "    local fake_tok = {}",  # 39
                    "    ctx.llm:complete({ messages = {}, cancel = fake_tok })",  # 40: untyped-boundary-arg (zero-field exact handle mare.Token)
                    "    ctx.llm:complete({ messages = {}, cancel = mare.task.token() })",  # 41: ok
                    '    ui.select { title = "t", items = {}, _bad = 1 }',  # 42: excess-field (whitespace before `{`)
                    "    mare.keymap.list({ snapshot = true, _bad = 1 })",  # 43: excess-field (@overload)
                    '    mare.keymap.list({ context = "global" })',  # 44: ok (@overload)
                    '    local pol = ctx:get("policy")',  # 45
                    '    if pol then pol:voter("tool/before", function() end, { _bad = 1 }); pol:rewriter("tool/rewrite", function() end, { _bad = 1 }) end',  # 46: 2x excess-field
                    "    ---@type mare.event.permission__changed\n    local open_ev = { preset = 'auto', custom_extra = true }",  # 47-48: ok (additionalProperties=true event)
                    "    ---@type mare.event.agent__commit",  # 49: closed event
                    "    local closed_ev = { id = 'c1', messages = {}, _bad = 1 }",  # 50: excess-field (closed event)
                    "    ---@param svc mare.AgentService",  # 51: open *Service class
                    "    local function take_agent(svc) end",  # 52: ok (*Service remains open)
                    "    take_agent({ _custom = true })",  # 53: ok
                    '    local inj = ctx:get("undeclared_svc")',  # 54
                    "    if inj then inj._custom = true end",  # 55: inject-field (mare.InjectedService is exact)
                    "    ---@param svc mare.InjectedService",  # 56
                    "    local function take_inj(svc) end",  # 57
                    "    take_inj({})",  # 58: untyped-boundary-arg (zero-field exact handle mare.InjectedService)
                    "    local er = ui.get_entry_renderer('x')",  # 59: ok (EntryRenderer.render? optional)
                    "    if er then ui.entry_renderer('x', { compact = function() return ui.Text('') end }) end",  # 60: ok
                    "    ---@param r mare.LlmRequest",  # 61
                    "    ---@param opt? mare.LlmRequest",  # 62
                    "    local function inner(r, opt) end",  # 63
                    "    inner({ messages = {}, _bad = 1 }, nil)",  # 64: excess-field (local fn + optional param)
                    "    local M = {}",  # 65
                    "    ---@param r mare.LlmRequest",  # 66
                    "    function M.dot(r) end",  # 67
                    "    ---@param r mare.LlmRequest",  # 68
                    "    function M:meth(r) end",  # 69
                    "    M.dot({ messages = {}, _bad = 1 })",  # 70: excess-field (M.dot)
                    "    M:meth({ messages = {}, _bad = 1 })",  # 71: excess-field (M:meth)
                    "    ---@param rec { tok: mare.Token, b?: integer }",  # 72
                    "    local function check_rec(rec) end",  # 73
                    "    check_rec({ tok = {} })",  # 74: untyped-boundary-arg (closed nested field value mismatch)
                    "    ---@return mare.LlmRequest",  # 75
                    "    local function ret_bad() local u = unknown_builder(); return u end",  # 76: untyped-boundary-arg (non-literal return)
                    "    ---@param maybe? mare.LlmRequest",  # 77
                    "    local function check_narrow(maybe)",  # 78
                    "      if maybe then ctx.llm:complete(maybe) end",  # 79: ok (safe block narrowing)
                    "      ctx.llm:complete(maybe)",  # 80: untyped-boundary-arg (no leak past `end`)
                    "    end",  # 81
                    "    ---@param fn_or_tok (fun(): mare.Token)|mare.Token|nil",  # 82
                    "    ---@return mare.Token|nil",  # 83
                    "    local function resolve_tok(fn_or_tok)",  # 84
                    '      if type(fn_or_tok) == "function" then return fn_or_tok() end',  # 85: ok
                    "      return fn_or_tok",  # 86: ok (callable stripped after early return)
                    "    end",  # 87
                    "  end,",
                    "}",
                ]
            )
            + "\n"
        )
        closed_reports = diagnose(closed_ws)
        inject_lines = {
            d["range"]["start"]["line"] + 1
            for uri, ds in closed_reports.items()
            if uri.endswith("/probe.lua")
            for d in ds
            if d["code"] == "inject-field"
        }
        if inject_lines != {13, 55}:
            raise RuntimeError(f"closed boundary inject-field regression: expected {{13, 55}}, got {sorted(inject_lines)}")
        custom_vs = boundary_violations(closed_ws)
        excess_lines = {v["line"] for v in custom_vs if v["code"] == "excess-field"}
        untyped_lines = {v["line"] for v in custom_vs if v["code"] == "untyped-boundary-arg"}
        expected_excess = {9, 10, 12, 13, 37, 38, 42, 43, 46, 50, 55, 64, 70, 71}
        expected_untyped = {16, 18, 21, 24, 30, 36, 40, 58, 74, 76, 80}
        if excess_lines != expected_excess:
            raise RuntimeError(f"closed boundary excess-key regression: expected {sorted(expected_excess)}, got {sorted(excess_lines)}")
        if untyped_lines != expected_untyped:
            raise RuntimeError(f"closed boundary untyped-arg regression: expected {sorted(expected_untyped)}, got {sorted(untyped_lines)}")

        soundness_ws = Path(directory) / "soundness_boundary"
        workspace_at(soundness_ws)
        (soundness_ws / "soundness.lua").write_text(
            "\n".join(
                [
                    "---@alias mare.VanillaToken mare.Token",  # 1
                    "-- Plain plugin-shaped table with nested `run = function(ctx)`",  # 2
                    "local plugin = {",  # 3
                    '  name = "soundness-probe",',  # 4
                    "  helpers = {",  # 5
                    "    {",  # 6
                    "      run = function(ctx)",  # 7: nested `run(ctx)` must NOT be seeded as mare.Ctx
                    "        ---@param m mare.Message",  # 8
                    "        local function take_msg(m) end",  # 9
                    "        take_msg(ctx.llm:complete({ messages = {} }))",  # 10: untyped-boundary-arg (ctx not mare.Ctx)
                    "      end,",  # 11
                    "    },",  # 12
                    "  },",  # 13
                    "  apply = function(ctx)",  # 14
                    "    ---@param r mare.LlmRequest",  # 15
                    "    local function use_req(r) end",  # 16
                    "    ---@param r? mare.LlmRequest",  # 17
                    "    local function use_req_opt(r) end",  # 18
                    "    ---@param t mare.Token",  # 19
                    "    local function use_tok(t) end",  # 20
                    "    ---@param t? mare.Token",  # 21
                    "    local function use_tok_opt(t) end",  # 22
                    "    ---@param a mare.Message[]",  # 23
                    "    local function use_arr(a) end",  # 24
                    "    ---@param v { opt?: integer }",  # 25
                    "    local function use_opt_rec(v) end",  # 26
                    "    ---@param x { tok?: mare.VanillaToken }",  # 27: substring 'nil' in alias name
                    "    local function use_van(x) end",  # 28
                    "    use_van({ tok = nil })",  # 29: ok
                    "    -- [P1-1] `or {}` fallback validation",  # 30
                    "    local maybe_tok = unknown_flag and mare.task.token() or nil",  # 31
                    "    local bad_tok = maybe_tok or {}",  # 32
                    "    use_tok(bad_tok)",  # 33: untyped-boundary-arg (maybe_tok or {} != mare.Token)
                    "    ---@type mare.LlmRequest|nil",  # 34
                    "    local maybe_req = unknown_flag and { messages = {} } or nil",  # 35
                    "    local bad_req_or = maybe_req or {}",  # 36
                    "    use_req(bad_req_or)",  # 37: untyped-boundary-arg (messages is required)
                    "    ---@type mare.Message[]|nil",  # 38
                    "    local maybe_arr = unknown_flag and {} or nil",  # 39
                    "    use_arr(maybe_arr or {})",  # 40: ok
                    "    ---@type { opt?: integer }|nil",  # 41
                    "    local maybe_opt = unknown_flag and {} or nil",  # 42
                    "    use_opt_rec(maybe_opt or {})",  # 43: ok
                    "    -- [P1-2] condition narrowing soundness",  # 44
                    '    if maybe_req ~= "none" then use_req(maybe_req) end',  # 45: untyped-boundary-arg
                    "    local other = unknown_builder()",  # 46
                    "    if maybe_req == other then use_req(maybe_req) end",  # 47: untyped-boundary-arg
                    "    if (maybe_req and unknown_flag) == false then use_req(maybe_req) end",  # 48: untyped-boundary-arg
                    "    if maybe_req ~= nil and unknown_flag then use_req(maybe_req) end",  # 49: ok
                    '    if type(maybe_req) == "table" then use_req(maybe_req) end',  # 50: ok
                    "    local function early_and()",  # 51
                    "      ---@type mare.LlmRequest|nil",  # 52
                    "      local m = unknown_flag and { messages = {} } or nil",  # 53
                    "      if not m and unknown_flag then return end",  # 54
                    "      use_req(m)",  # 55: untyped-boundary-arg
                    "    end",  # 56
                    "    local function early_cmp()",  # 57
                    "      ---@type mare.LlmRequest|nil",  # 58
                    "      local m = unknown_flag and { messages = {} } or nil",  # 59
                    "      if not m == false then return end",  # 60
                    "      use_req(m)",  # 61: untyped-boundary-arg
                    "    end",  # 62
                    "    local function early_or_ok()",  # 63
                    "      ---@type mare.LlmRequest|nil",  # 64
                    "      local m = unknown_flag and { messages = {} } or nil",  # 65
                    "      if not m or not unknown_flag then return end",  # 66
                    "      use_req(m)",  # 67: ok
                    "    end",  # 68
                    "    -- [P1-3] block scoping & branch joins",  # 69
                    "    do",  # 70
                    "      ---@type mare.LlmRequest",  # 71
                    "      local scoped_r = { messages = {} }",  # 72
                    "    end",  # 73
                    "    use_req(scoped_r)",  # 74: untyped-boundary-arg
                    "    if unknown_flag then",  # 75
                    "      ---@type mare.LlmRequest",  # 76
                    "      local if_r = { messages = {} }",  # 77
                    "    end",  # 78
                    "    use_req(if_r)",  # 79: untyped-boundary-arg
                    "    ---@type mare.LlmRequest|nil",  # 80
                    "    local cond_cast = nil",  # 81
                    "    if unknown_flag then",  # 82
                    "      cond_cast = { messages = {} }",  # 83
                    "      ---@cast cond_cast -?",  # 84
                    "      use_req(cond_cast)",  # 85: ok
                    "    end",  # 86
                    "    use_req(cond_cast)",  # 87: untyped-boundary-arg
                    "    ---@type mare.LlmRequest",  # 88
                    "    local cond_clobber = { messages = {} }",  # 89
                    "    if unknown_flag then cond_clobber = unknown_builder() end",  # 90
                    "    use_req(cond_clobber)",  # 91: untyped-boundary-arg
                    "    -- [P2-4] standalone `cond and expr` falsy handling",  # 92
                    "    use_req(unknown_flag and { messages = {} })",  # 93: untyped-boundary-arg
                    "    use_req_opt(unknown_flag and { messages = {} })",  # 94: untyped-boundary-arg
                    "    use_req_opt(unknown_flag and { messages = {} } or nil)",  # 95: ok
                    "    use_req_opt(unknown_flag and { messages = {}, _bad = 1 } or nil)",  # 96: excess-field
                    "    ---@param opts? { cancel?: mare.Token }",  # 97
                    "    local function check_and_field(opts)",  # 98
                    "      use_tok_opt(opts and opts.cancel)",  # 99: ok
                    "      use_tok(opts and opts.cancel)",  # 100: untyped-boundary-arg
                    "    end",  # 101
                    "    -- [P2-5] post-declaration `.field` and `[k]` mutations",  # 102
                    "    ---@type mare.LlmRequest",  # 103
                    "    local mut = { messages = {} }",  # 104
                    "    mut.cancel = {}",  # 105: untyped-boundary-arg
                    "    mut.cancel = unknown_tok()",  # 106: untyped-boundary-arg
                    "    mut.system = 123",  # 107: untyped-boundary-arg (mismatch)
                    '    mut.messages[1] = { role = "user", content = {}, _bad = 1 }',  # 108: excess-field
                    '    local dyn_k = "model"',  # 109
                    '    mut[dyn_k] = "x"',  # 110: excess-field
                    "    local htok = mare.task.token()",  # 111
                    "    htok.extra = 1",  # 112: excess-field (opaque handle mutation)
                    '    mut.system = "ok"',  # 113: ok
                    "    mut.cancel = mare.task.token()",  # 114: ok
                    '    mut.messages[1] = { role = "user", content = {} }',  # 115: ok
                    "    for idx = 1, 2 do",  # 116
                    '      mut.messages[idx] = { role = "user", content = {} }',  # 117: ok
                    "    end",  # 118
                    "    -- Nested `else`/`elseif` must not mark outer `if` as having `else`/`elseif`",  # 119
                    "    ---@type mare.LlmRequest|nil",  # 120
                    "    local nested_else_req = nil",  # 121
                    "    if unknown_flag then",  # 122
                    "      if other then",  # 123
                    "        nested_else_req = { messages = {} }",  # 124
                    "        ---@cast nested_else_req -?",  # 125
                    "      else",  # 126
                    "        nested_else_req = { messages = {} }",  # 127
                    "        ---@cast nested_else_req -?",  # 128
                    "      end",  # 129
                    "    end",  # 130
                    "    use_req(nested_else_req)",  # 131: untyped-boundary-arg
                    "    ---@type mare.LlmRequest|nil",  # 132
                    "    local nested_elseif_req = nil",  # 133
                    "    if not nested_elseif_req then",  # 134
                    "      if unknown_flag then",  # 135
                    "        nested_elseif_req = { messages = {} }",  # 136
                    "      elseif other then",  # 137
                    "        nested_elseif_req = { messages = {} }",  # 138
                    "      end",  # 139
                    "    end",  # 140
                    "    use_req(nested_elseif_req)",  # 141: untyped-boundary-arg
                    "    -- Nested conditional/closure/comment/string `return` must not narrow outer `if`",  # 142
                    "    local function early_nested_ret()",  # 143
                    "      ---@type mare.LlmRequest|nil",  # 144
                    "      local m = unknown_flag and { messages = {} } or nil",  # 145
                    "      if not m then",  # 146
                    "        if unknown_flag then return end",  # 147
                    "      end",  # 148
                    "      use_req(m)",  # 149: untyped-boundary-arg
                    "    end",  # 150
                    "    local function early_closure_ret()",  # 151
                    "      ---@type mare.LlmRequest|nil",  # 152
                    "      local m = unknown_flag and { messages = {} } or nil",  # 153
                    "      if not m then",  # 154
                    "        local f = function() return end",  # 155
                    "      end",  # 156
                    "      use_req(m)",  # 157: untyped-boundary-arg
                    "    end",  # 158
                    "    local function early_comment_ret()",  # 159
                    "      ---@type mare.LlmRequest|nil",  # 160
                    "      local m = unknown_flag and { messages = {} } or nil",  # 161
                    "      if not m then",  # 162
                    "        -- return",  # 163
                    '        local s = "return error()"',  # 164
                    "      end",  # 165
                    "      use_req(m)",  # 166: untyped-boundary-arg
                    "    end",  # 167
                    "    ---@param fn_or_tok (fun(): mare.Token)|mare.Token|nil",  # 168
                    "    local function fn_guard_nested(fn_or_tok)",  # 169
                    '      if type(fn_or_tok) == "function" then',  # 170
                    "        local f = function() return end",  # 171
                    "        -- return",  # 172
                    "      end",  # 173
                    "      use_tok_opt(fn_or_tok)",  # 174: untyped-boundary-arg
                    "    end",  # 175
                    "    -- [P2-1] closed-record required fields (`{}` and `x or {}` passed directly)",  # 176
                    "    use_req({})",  # 177: missing-fields (`messages` required)
                    "    use_req(maybe_req or {})",  # 178: missing-fields (`{}` branch misses `messages`)
                    "    use_opt_rec({})",  # 179: ok (all fields optional)
                    "    use_opt_rec(maybe_opt or {})",  # 180: ok
                    "    ---@type mare.LlmRequest",  # 181
                    "    local bad_empty_req = {}",  # 182: missing-fields
                    "  end,",  # 183
                    "}",  # 184
                ]
            )
            + "\n"
        )
        sound_vs = boundary_violations(soundness_ws)
        s_excess = {v["line"] for v in sound_vs if v["code"] == "excess-field"}
        s_untyped = {v["line"] for v in sound_vs if v["code"] == "untyped-boundary-arg"}
        s_missing = {v["line"] for v in sound_vs if v["code"] == "missing-fields"}
        exp_s_excess = {96, 108, 110, 112}
        exp_s_untyped = {10, 33, 37, 45, 47, 48, 55, 61, 74, 79, 87, 91, 93, 94, 100, 105, 106, 107, 131, 141, 149, 157, 166, 174}
        exp_s_missing = {177, 178, 182}
        if s_excess != exp_s_excess:
            raise RuntimeError(f"soundness excess-field regression: expected {sorted(exp_s_excess)}, got {sorted(s_excess)}")
        if s_untyped != exp_s_untyped:
            raise RuntimeError(f"soundness untyped-arg regression: expected {sorted(exp_s_untyped)}, got {sorted(s_untyped)}")
        if s_missing != exp_s_missing:
            raise RuntimeError(f"soundness missing-fields regression: expected {sorted(exp_s_missing)}, got {sorted(s_missing)}")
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

    # Deterministic cross-process barrier + failure isolation test.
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
        cmd = [sys.executable, str(script_path), "--plugin", "status"]
        barrier_envs = [
            dict(
                os.environ,
                PATH=f"{shim_bin}{os.pathsep}{os.environ.get('PATH', '')}",
                MARE_TMPDIR=str(conc_tmp),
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
            MARE_TMPDIR=str(conc_tmp),
            TMPDIR=str(conc_tmp),
            TEMP=str(conc_tmp),
            TMP=str(conc_tmp),
        )
        cmd = [sys.executable, str(script_path), "--plugin", "status"]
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

    # Verify MARE_TMPDIR overrides default system temp dir even when TMPDIR/TEMP/TMP are unset,
    # propagates TMPDIR into lua-language-server, and cleans up on SIGTERM.
    with isolated_temp_dir("mare-public-api-env-", base_dir=base_dir) as env_root:
        shim_bin = env_root / "bin"
        shim_bin.mkdir()
        mare_tmp = env_root / "mare-tmp"
        mare_tmp.mkdir()
        record_file = env_root / "recorded.txt"
        luals_rec = shim_bin / "lua-language-server"
        luals_rec.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys, threading\n"
            "from pathlib import Path\n"
            "args = dict(a.split('=', 1) for a in sys.argv[1:] if '=' in a)\n"
            "rec = Path(os.environ['MARE_RECORD_FILE'])\n"
            "rec.write_text(f\"{args['--metapath']}|{os.environ.get('TMPDIR', '')}\\n\")\n"
            "if os.environ.get('MARE_BLOCK_FOR_SIGTERM') == '1':\n"
            "    threading.Event().wait()\n"
            "Path(args['--check_out_path']).write_text('{}')\n"
        )
        luals_rec.chmod(0o755)
        clean_env = {k: v for k, v in os.environ.items() if k not in ("TMPDIR", "TEMP", "TMP", "MARE_TMPDIR")}
        clean_env["PATH"] = f"{shim_bin}{os.pathsep}{os.environ.get('PATH', '')}"
        clean_env["MARE_TMPDIR"] = str(mare_tmp)
        clean_env["MARE_RECORD_FILE"] = str(record_file)
        res = subprocess.run(
            [sys.executable, str(script_path), "--plugin", "status"],
            cwd=ROOT,
            env=clean_env,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"MARE_TMPDIR check failed ({res.returncode}): {res.stdout}{res.stderr}")
        recorded_meta, recorded_tmpdir = record_file.read_text().strip().split("|", 1)
        if not Path(recorded_meta).resolve().is_relative_to(mare_tmp.resolve()):
            raise RuntimeError(f"metapath escaped MARE_TMPDIR: {recorded_meta} not under {mare_tmp}")
        if not recorded_tmpdir or not Path(recorded_tmpdir).resolve().is_relative_to(mare_tmp.resolve()):
            raise RuntimeError(f"child lua-language-server TMPDIR escaped MARE_TMPDIR: {recorded_tmpdir!r}")
        if list(mare_tmp.iterdir()):
            raise RuntimeError(f"MARE_TMPDIR run left residue: {list(mare_tmp.iterdir())}")

        if os.name != "nt":
            term_tmp = env_root / "term-tmp"
            term_tmp.mkdir()
            term_record = env_root / "term-ready.txt"
            term_env = dict(clean_env, MARE_TMPDIR=str(term_tmp), MARE_RECORD_FILE=str(term_record), MARE_BLOCK_FOR_SIGTERM="1")
            proc = subprocess.Popen(
                [sys.executable, str(script_path), "--plugin", "status"],
                cwd=ROOT,
                env=term_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 15.0
                while time.monotonic() < deadline and not term_record.is_file():
                    if proc.poll() is not None:
                        break
                    os.sched_yield()
                if not term_record.is_file():
                    raise RuntimeError("SIGTERM test shim never became ready")
                proc.terminate()
                proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate(timeout=5)
            if list(term_tmp.iterdir()):
                raise RuntimeError(f"SIGTERM left temp residue in MARE_TMPDIR: {list(term_tmp.iterdir())}")

        tp_dir = env_root / "third-party"
        (tp_dir / "ext").mkdir(parents=True)
        (tp_dir / "ext/init.lua").write_text('require("mare_kernel.boot")\n')
        tp_res = subprocess.run(
            [sys.executable, str(script_path), "--third-party-dir", str(tp_dir)],
            cwd=ROOT,
            env=dict(os.environ, MARE_TMPDIR=str(mare_tmp)),
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if tp_res.returncode != 0 or "warning:" not in tp_res.stdout or "mare_kernel.boot" not in tp_res.stdout:
            raise RuntimeError(f"--third-party-dir expected warning and exit 0, got rc={tp_res.returncode}: {tp_res.stdout}{tp_res.stderr}")
    print("public Lua type isolation: positive and negative fixtures passed")
