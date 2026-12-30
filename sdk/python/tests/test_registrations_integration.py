"""Integration tests for Python host tools and hooks against a real mare binary."""

from __future__ import annotations

import asyncio
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

import mare_sdk
from helpers import resolve_test_mare_bin, temp_base
from mare_sdk import MareRpcError, stop

REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURE_PLUGIN = REPO_ROOT / "sdk" / "typescript" / "test" / "fixtures" / "plugins" / "sdk-hook-probe.lua"
EXAMPLES_DIR = Path(__file__).resolve().parents[1] / "examples"


def _setup_faux_env(
    root: Path, turns: list[dict[str, Any]], *, plugin_fixture: bool = False
) -> tuple[str, str, str, dict[str, str]]:
    import os

    home = root / "home"
    cwd = root / "work"
    script_path = root / "faux.json"
    home.mkdir(parents=True)
    cwd.mkdir(parents=True)
    script_path.write_text(json.dumps(turns), encoding="utf-8")
    if plugin_fixture:
        plugins_dir = home / "config" / "plugins"
        plugins_dir.mkdir(parents=True)
        shutil.copyfile(FIXTURE_PLUGIN, plugins_dir / "sdk-hook-probe.lua")
    env = dict(os.environ)
    env["MARE_HOME"] = str(home)
    env["MARE_TEST_OFFLINE"] = "1"
    env["MARE_FAUX_SCRIPT"] = str(script_path)
    return resolve_test_mare_bin(), str(home), str(cwd), env


class RegistrationsIntegrationTests(unittest.IsolatedAsyncioTestCase):
    async def test_host_tool_progress_unconfined_approval_error_and_session_scope(self) -> None:
        turns = [
            {"tool_calls": [{"name": "host_echo", "arguments": {"text": "alpha"}}]},
            {"text": "echo-done"},
            {"tool_calls": [{"name": "host_fail", "arguments": {}}]},
            {"text": "after-fail"},
            {"tool_calls": [{"name": "session_only", "arguments": {}}]},
            {"text": "other-session-saw-missing"},
        ]
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-p6a-", dir=temp_base()) as tmp:
            mare_bin, home, cwd, env = _setup_faux_env(Path(tmp), turns)
            approvals: list[dict[str, Any]] = []

            async def on_approval(req: Any, _ctx: Any) -> dict[str, str]:
                approvals.append({"tool": req.get("tool"), "unconfined": req.get("unconfined")})
                return {"decision": "allow"}

            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                permission="auto",
                approval_policy="ask",
                persist=False,
                args=["--clean"],
                on_approval=on_approval,
            ) as mare:
                s1 = await mare.start_session(name="s1")
                s2 = await mare.start_session(name="s2")
                progress_seen: list[Any] = []

                async def host_echo(args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                    ctx.progress({"output": "working"})
                    progress_seen.append(args.get("text"))
                    return f"echo:{args.get('text')}"

                async def host_fail(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                    raise RuntimeError("intentional failure")

                echo_reg = await mare.tool(
                    name="host_echo",
                    description="Echo text from host process",
                    side_effect="read",
                    parameters={
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                        "additionalProperties": False,
                    },
                    execute=host_echo,
                )
                fail_reg = await mare.tool(
                    name="host_fail",
                    description="Raise a bounded error",
                    side_effect="read",
                    parameters={"type": "object", "additionalProperties": False},
                    execute=host_fail,
                )
                sess_reg = await s1.tool(
                    name="session_only",
                    description="Only visible in s1",
                    side_effect="read",
                    parameters={"type": "object", "additionalProperties": False},
                    execute=lambda _a, _c: "only-in-s1",
                )

                r1 = await s1.run("call echo")
                self.assertEqual(r1["status"], "completed")
                self.assertEqual(r1["text"], "echo-done")
                self.assertEqual(progress_seen, ["alpha"])
                self.assertEqual(approvals[0]["tool"], "host_echo")
                self.assertIs(approvals[0]["unconfined"], True)

                r2 = await s1.run("call fail")
                self.assertEqual(r2["status"], "completed")
                self.assertEqual(r2["text"], "after-fail")
                msgs1 = await mare.call("agent.list_messages", {"session_id": s1.id})
                serialized1 = json.dumps(msgs1)
                self.assertIn("intentional failure", serialized1)
                self.assertNotIn("Traceback", serialized1)

                with self.assertRaises(MareRpcError):
                    await mare.tool(
                        name="host_echo",
                        description="dup",
                        parameters={"type": "object"},
                        execute=lambda _a, _c: "x",
                    )
                with self.assertRaises(MareRpcError):
                    await mare.tool(
                        name="bad name!",
                        description="invalid",
                        parameters={"type": "object"},
                        execute=lambda _a, _c: "x",
                    )
                with self.assertRaises(MareRpcError):
                    await mare.tool(
                        name="bash",
                        description="conflicts with builtin",
                        parameters={"type": "object"},
                        execute=lambda _a, _c: "x",
                    )

                r3 = await s2.run("call session_only")
                self.assertEqual(r3["status"], "completed")
                msgs2 = await mare.call("agent.list_messages", {"session_id": s2.id})
                self.assertNotIn("only-in-s1", json.dumps(msgs2))

                await sess_reg.release()
                await fail_reg.release()
                await echo_reg.release()

    async def test_aborts_running_host_tool_on_turn_cancel(self) -> None:
        turns = [
            {"tool_calls": [{"name": "slow_host", "arguments": {}}]},
            {"text": "unreachable"},
        ]
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-p6a-cancel-", dir=temp_base()) as tmp:
            mare_bin, home, cwd, env = _setup_faux_env(Path(tmp), turns)
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                permission="auto",
                approval_policy="ask",
                persist=False,
                args=["--clean"],
                on_approval=lambda _req, _ctx: {"decision": "allow"},
            ) as mare:
                started = asyncio.Event()
                aborted = False

                async def slow_host(_args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                    nonlocal aborted
                    def mark_aborted() -> None:
                        nonlocal aborted
                        aborted = True

                    ctx.on_cancel(mark_aborted)
                    started.set()
                    await ctx.cancelled.wait()
                    aborted = True
                    raise RuntimeError("aborted")

                reg = await mare.tool(
                    name="slow_host",
                    description="Blocks until cancelled",
                    side_effect="read",
                    parameters={"type": "object", "additionalProperties": False},
                    execute=slow_host,
                )
                session = await mare.start_session(name="py-it-cancel-tool")
                turn = await session.stream("go")
                await started.wait()
                await turn.cancel()
                result = await turn.wait()
                self.assertEqual(result["status"], "cancelled")
                self.assertTrue(aborted)
                await reg.release()

    async def test_hooks_plugin_defined_events_with_runtime_mode_and_stop(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-p6a-hook-", dir=temp_base()) as tmp:
            mare_bin, home, cwd, env = _setup_faux_env(Path(tmp), [], plugin_fixture=True)
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=False,
            ) as mare:
                observed_modes: list[str] = []
                emitted: list[Any] = []

                def on_notify(args: list[Any], ctx: mare_sdk.HookContext) -> None:
                    observed_modes.append(f"{ctx.event}:{ctx.mode}")
                    emitted.append(args[0])

                def on_wf1(args: list[Any], ctx: mare_sdk.HookContext) -> Any:
                    observed_modes.append(f"{ctx.event}:{ctx.mode}")
                    return stop({"text": f"{args[0]['text']}-stopped"})

                def on_wf2(_args: list[Any], _ctx: mare_sdk.HookContext) -> Any:
                    observed_modes.append("should-not-run")
                    return {"text": "wrong"}

                h_emit = await mare.hook("sdkprobe/notify", on_notify)
                h_wf1 = await mare.hook("sdkprobe/transform", on_wf1)
                h_wf2 = await mare.hook("sdkprobe/transform", on_wf2)

                self.assertEqual(await mare.call("sdkprobe.emit_notify", {"text": "hello"}), {"ok": True})
                self.assertEqual(emitted, [{"text": "hello"}])
                self.assertEqual(
                    await mare.call("sdkprobe.run_transform", {"text": "start"}),
                    {"text": "start-stopped"},
                )
                self.assertIn("sdkprobe/notify:emit", observed_modes)
                self.assertIn("sdkprobe/transform:waterfall", observed_modes)
                self.assertNotIn("should-not-run", observed_modes)

                with self.assertRaises(MareRpcError):
                    await mare.hook("agent/queue", lambda _a, _c: None)

                await h_wf2.release()
                await h_wf1.release()
                await h_emit.release()

    async def test_readonly_approval_and_all_vs_session_tool_across_reopen(self) -> None:
        turns = [
            {"tool_calls": [{"name": "all_tool", "arguments": {}}, {"name": "sess_tool", "arguments": {}}]},
            {"text": "before-close"},
            {"tool_calls": [{"name": "all_tool", "arguments": {}}, {"name": "sess_tool", "arguments": {}}]},
            {"text": "after-reopen"},
        ]
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-p6a-reopen-", dir=temp_base()) as tmp:
            mare_bin, home, cwd, env = _setup_faux_env(Path(tmp), turns)
            approvals: list[dict[str, Any]] = []
            calls: list[str] = []

            def on_approval(req: Any, _ctx: Any) -> dict[str, str]:
                approvals.append({"tool": req.get("tool"), "unconfined": req.get("unconfined")})
                return {"decision": "allow"}

            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                permission="read-only",
                approval_policy="ask",
                persist=True,
                args=["--clean"],
                on_approval=on_approval,
            ) as mare:
                await mare.tool(
                    name="all_tool",
                    description="Client-wide tool",
                    side_effect="read",
                    parameters={"type": "object"},
                    execute=lambda _a, _c: (calls.append("all") or "all-ok"),
                )
                s1 = await mare.start_session(name="reopen")
                sid = s1.id
                await s1.tool(
                    name="sess_tool",
                    description="Session-only tool",
                    side_effect="read",
                    parameters={"type": "object"},
                    execute=lambda _a, _c: (calls.append("sess") or "sess-ok"),
                )
                await s1.run("first")
                self.assertEqual(calls, ["all", "sess"])
                self.assertTrue(all(a["unconfined"] is True for a in approvals))

                await s1.close()
                calls.clear()
                s2 = await mare.resume_session(sid)
                await s2.run("second")
                self.assertEqual(calls, ["all"])

    async def test_tools_and_hooks_example_runs_end_to_end(self) -> None:
        turns = [
            {"tool_calls": [{"name": "echo_note", "arguments": {"note": "hello"}}]},
            {"text": "example-finished"},
        ]
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-p6a-ex-", dir=temp_base()) as tmp:
            mare_bin, home, cwd, env = _setup_faux_env(Path(tmp), turns)
            run_env = {
                **env,
                "MARE_BIN": mare_bin,
                "MARE_HOME": home,
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            proc = await asyncio.to_thread(
                subprocess.run,
                [sys.executable, "-X", "dev", "-W", "error", str(EXAMPLES_DIR / "tools_and_hooks.py")],
                cwd=cwd,
                env=run_env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("example-finished", proc.stdout)


if __name__ == "__main__":
    unittest.main()
