#!/usr/bin/env python3
"""Regression tests for Lua plugin fixes (LZ120, LZ133, LZ57) using mare-main + MARE_DEV_PLUGINS."""
import json
import os
import subprocess
import sys
import tempfile

MARE_BIN = os.environ.get("MARE_BIN", os.path.expanduser("~/.cache/mare-dev/bin/mare-main"))
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEV_PLUGINS = os.environ.get("MARE_DEV_PLUGINS", os.path.join(REPO_ROOT, "crates/mare-plugin/preset/plugins"))


def run_mare_app_ready(plugin_code, faux_script=None):
    with tempfile.TemporaryDirectory() as tmp:
        home = os.path.join(tmp, "home")
        cwd = os.path.join(tmp, "proj")
        os.makedirs(os.path.join(cwd, ".mare", "plugins"), exist_ok=True)
        os.makedirs(home, exist_ok=True)
        out_path = os.path.join(tmp, "result.json")
        plugin_code = plugin_code.replace("__OUT_PATH__", out_path)
        with open(os.path.join(cwd, ".mare", "plugins", "repro.lua"), "w") as f:
            f.write(plugin_code)

        env = os.environ.copy()
        env["HOME"] = home
        env["MARE_HOME"] = home
        env["MARE_DEV_PLUGINS"] = DEV_PLUGINS
        if faux_script is not None:
            script_path = os.path.join(tmp, "faux.json")
            with open(script_path, "w") as f:
                json.dump(faux_script, f)
            env["MARE_FAUX_SCRIPT"] = script_path

        proc = subprocess.Popen(
            [MARE_BIN, "--rpc", "--approve", "-m", "faux/echo", "-C", cwd],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )

        def rpc_call(req_id, method, params=None):
            msg = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}}
            proc.stdin.write(json.dumps(msg) + "\n")
            proc.stdin.flush()
            while True:
                line = proc.stdout.readline()
                if not line:
                    raise RuntimeError(f"EOF waiting for {method}; stderr={proc.stderr.read()}")
                obj = json.loads(line)
                if obj.get("id") == req_id:
                    return obj

        init = rpc_call(1, "initialize", {})
        assert "result" in init, init
        rpc_call(2, "shutdown", {})
        proc.stdin.close()
        rc = proc.wait(timeout=15)
        stderr = proc.stderr.read()
        if not os.path.exists(out_path):
            raise RuntimeError(f"missing {out_path}; rc={rc}; stderr={stderr}")
        with open(out_path) as f:
            return json.load(f), rc, stderr


def test_lz120_subagent_utf8_cut():
    plugin = r"""
return {
	name = "repro",
	inject = { "agent", "tools" },
	apply = function(ctx)
		local tx, rx = mare.task.channel()
		ctx:on("agent/message", function(ev)
			local m = ev and ev.message
			local txt = m and m.content and m.content[1] and m.content[1].text
			if type(txt) == "string" and txt:find("[subagent ", 1, true) then
				tx:send(txt)
			end
		end)
		ctx:on("app/ready", function()
			local r = ctx.agent:prompt("run subagent", {})
			assert(not r.error, tostring(r.error))
			local msg = rx:recv()
			local ok = utf8.len(msg) ~= nil
			mare.fs.write("__OUT_PATH__", mare.json.encode({
				ok = ok,
				has_trunc = msg:find("[truncated]", 1, true) ~= nil,
			}))
		end)
	end,
}
"""
    faux = [
        {
            "tool_calls": [
                {
                    "id": "call_sub_1",
                    "name": "subagent",
                    "arguments": {"prompt": "go", "wait": False},
                }
            ]
        },
        {"text": ("a" * 4095) + "中z"},
        {"text": "parent-done"},
        {"text": "after-notify"},
    ]
    res, rc, _ = run_mare_app_ready(plugin, faux_script=faux)
    assert rc == 0 and res["ok"] is True and res["has_trunc"] is True, res
    print("PASS test_lz120_subagent_utf8_cut:", res)


def test_lz133_archive_rollback_on_write_failure():
    plugin = r"""
return {
	name = "repro",
	inject = { "session", "agent" },
	apply = function(ctx)
		ctx:on("app/ready", function()
			local p = ctx.agent:prompt("hello before archive", {})
			assert(not p.error, tostring(p.error))
			local before = ctx.session:info()
			local orig_open = mare.store.open
			mare.store.open = function(path, opts)
				if type(opts) == "table" and opts.auxiliary then
					error("injected archive write failure", 0)
				end
				return orig_open(path, opts)
			end
			local res, err = ctx.session:archive()
			mare.store.open = orig_open
			local after = ctx.session:info()
			mare.fs.write("__OUT_PATH__", mare.json.encode({
				res_nil = res == nil,
				err = tostring(err),
				same_id = after.id == before.id,
				same_path = after.path == before.path,
			}))
		end)
	end,
}
"""
    res, rc, _ = run_mare_app_ready(plugin)
    assert rc == 0 and res["res_nil"] and res["same_id"] and res["same_path"], res
    print("PASS test_lz133_archive_rollback_on_write_failure:", res)


def test_lz161_archive_rollback_bypasses_before_switch_policy():
    plugin = r"""
return {
	name = "repro",
	inject = { "session", "agent" },
	apply = function(ctx)
		ctx:on("app/ready", function()
			local p = ctx.agent:prompt("hello before archive", {})
			assert(not p.error, tostring(p.error))
			local before = ctx.session:info()
			ctx:on("session/before-switch", function(ev)
				if ev and ev.reason == "resume" then
					return { decision = "deny", reason = "policy blocks resume" }
				end
				return { decision = "allow" }
			end)
			local orig_open = mare.store.open
			mare.store.open = function(path, opts)
				if type(opts) == "table" and opts.auxiliary then
					error("injected archive write failure", 0)
				end
				return orig_open(path, opts)
			end
			local res, err = ctx.session:archive()
			mare.store.open = orig_open
			local after = ctx.session:info()
			mare.fs.write("__OUT_PATH__", mare.json.encode({
				res_nil = res == nil,
				err = tostring(err),
				no_rollback_err = not tostring(err):find("rollback failed", 1, true),
				same_id = after.id == before.id,
				same_path = after.path == before.path,
			}))
		end)
	end,
}
"""
    res, rc, _ = run_mare_app_ready(plugin)
    assert rc == 0 and res["res_nil"] and res["no_rollback_err"] and res["same_id"] and res["same_path"], res
    print("PASS test_lz161_archive_rollback_bypasses_before_switch_policy:", res)


def test_lz57_handoff_recovery_tool_call_persisted_before_execution():
    plugin = r"""
return {
	name = "repro",
	inject = { "session", "agent" },
	apply = function(ctx)
		ctx:on("app/ready", function()
			ctx.session:new()
			local info = ctx.session:info()
			local tid = "tr-lz57"
			local turn_id = "transition:" .. tid
			assert(ctx.session:record("session/transition-initial", {
				transition_id = tid,
				turn_id = turn_id,
				mode = "new",
				status = "pending",
				baseline_messages = 0,
				target = { session_id = info.id, generation = info.generation },
				initial = { kind = "input", content = "run handoff", source = "handoff" },
			}, { sync = true }))
			local path = ctx.session:info().path
			ctx.session:new()
			local f = mare.store.open(path, { existing = true, auxiliary = true })
			f:append({
				type = "message",
				id = "m_u1",
				transition_id = tid,
				message = { role = "user", content = { { type = "text", text = "run handoff" } }, timestamp = mare.task.now() },
			}, { sync = true })
			f:append({
				type = "message",
				id = "m_a1",
				parent = "m_u1",
				message = {
					role = "assistant",
					content = { { type = "tool_call", id = "call_lz57", name = "echo_tool", arguments = {} } },
					timestamp = mare.task.now(),
				},
			}, { sync = true })
			f:append({ type = "state", state = "closed", timestamp = mare.task.now() }, { sync = true })
			f:close()

			local tx, rx = mare.task.channel()
			local ev_got
			ctx:on("session/transition-finished", function(ev)
				ev_got = { kind = "finished", ev = ev }
				tx:send(true)
			end)
			ctx:on("session/transition-failed", function(ev)
				ev_got = { kind = "failed", ev = ev }
				tx:send(true)
			end)
			assert(ctx.session:load(path))
			rx:recv()
			local recs = ctx.session:records("session/transition-initial")
			local msgs = ctx.agent:messages()
			mare.fs.write("__OUT_PATH__", mare.json.encode({
				ev_kind = ev_got.kind,
				initial_status = ev_got.ev and ev_got.ev.initial_status,
				last_status = recs[#recs] and recs[#recs].status,
				msg_count = #msgs,
				last_role = msgs[#msgs] and msgs[#msgs].role,
				last_text = msgs[#msgs] and msgs[#msgs].content and msgs[#msgs].content[1] and msgs[#msgs].content[1].text,
			}))
		end)
	end,
}
"""
    faux = [{"text": "resumed-after-tool-call"}]
    res, rc, _ = run_mare_app_ready(plugin, faux_script=faux)
    assert (
        rc == 0
        and res["ev_kind"] == "finished"
        and res["last_status"] == "settled"
        and res["msg_count"] == 4
        and res["last_text"] == "resumed-after-tool-call"
    ), res
    print("PASS test_lz57_handoff_recovery_tool_call_persisted_before_execution:", res)


def test_lz57_handoff_recovery_interrupted_assistant_not_settled():
    plugin = r"""
return {
	name = "repro",
	inject = { "session", "agent" },
	apply = function(ctx)
		ctx:on("app/ready", function()
			ctx.session:new()
			local info = ctx.session:info()
			local tid = "tr-lz57-int"
			local turn_id = "transition:" .. tid
			assert(ctx.session:record("session/transition-initial", {
				transition_id = tid,
				turn_id = turn_id,
				mode = "new",
				status = "pending",
				baseline_messages = 0,
				target = { session_id = info.id, generation = info.generation },
				initial = { kind = "input", content = "run handoff", source = "handoff" },
			}, { sync = true }))
			local path = ctx.session:info().path
			ctx.session:new()
			local f = mare.store.open(path, { existing = true, auxiliary = true })
			f:append({
				type = "message",
				id = "m_u1",
				transition_id = tid,
				message = { role = "user", content = { { type = "text", text = "run handoff" } }, timestamp = mare.task.now() },
			}, { sync = true })
			f:append({
				type = "message",
				id = "m_a1",
				parent = "m_u1",
				message = {
					role = "assistant",
					interrupted = true,
					content = { { type = "text", text = "partial" } },
					timestamp = mare.task.now(),
				},
			}, { sync = true })
			f:append({ type = "state", state = "closed", timestamp = mare.task.now() }, { sync = true })
			f:close()

			local tx, rx = mare.task.channel()
			local ev_got
			ctx:on("session/transition-finished", function(ev)
				ev_got = { kind = "finished", ev = ev }
				tx:send(true)
			end)
			ctx:on("session/transition-failed", function(ev)
				ev_got = { kind = "failed", ev = ev }
				tx:send(true)
			end)
			assert(ctx.session:load(path))
			rx:recv()
			local recs = ctx.session:records("session/transition-initial")
			mare.fs.write("__OUT_PATH__", mare.json.encode({
				ev_kind = ev_got.kind,
				last_status = recs[#recs] and recs[#recs].status,
			}))
		end)
	end,
}
"""
    res, rc, _ = run_mare_app_ready(plugin)
    assert rc == 0 and res["ev_kind"] == "failed" and res["last_status"] == "failed", res
    print("PASS test_lz57_handoff_recovery_interrupted_assistant_not_settled:", res)


if __name__ == "__main__":
    test_lz120_subagent_utf8_cut()
    test_lz133_archive_rollback_on_write_failure()
    test_lz161_archive_rollback_bypasses_before_switch_policy()
    test_lz57_handoff_recovery_tool_call_persisted_before_execution()
    test_lz57_handoff_recovery_interrupted_assistant_not_settled()
    print("ALL 5 REGRESSION TESTS PASSED")
