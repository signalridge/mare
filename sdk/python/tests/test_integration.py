"""Integration tests for Python SDK P5a against the real mare binary and faux model."""

from __future__ import annotations

import asyncio
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Any

import mare_sdk
from helpers import faux_env
from mare_sdk import UsageError

EXAMPLES_DIR = Path(__file__).resolve().parents[1] / "examples"


class IntegrationP5aTests(unittest.IsolatedAsyncioTestCase):
    async def test_spawn_text_run_and_reserved_events_subscribe(self) -> None:
        with faux_env([{"text": "pong from faux"}]) as (mare_bin, home, cwd, env):
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=False,
                args=["--clean"],
            ) as mare:
                self.assertTrue(mare.supports("agent.prompt"))
                with self.assertRaises(UsageError):
                    await mare.call("events.subscribe", {})
                sessions = await mare.call("session.list", {})
                self.assertIsInstance(sessions["data"], list)

                session = await mare.start_session(name="py-it-text")
                result = await session.run("ping")
                self.assertEqual(result["status"], "completed")
                self.assertEqual(result["text"], "pong from faux")

    async def test_structured_output_and_no_repair_on_invalid_output(self) -> None:
        schema = {
            "type": "object",
            "required": ["answer"],
            "properties": {"answer": {"type": "number"}},
            "additionalProperties": False,
        }
        turns = [{"text": '{"answer": 42}'}, {"text": '{"answer": "wrong-type"}'}]
        with faux_env(turns) as (mare_bin, home, cwd, env):
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=False,
                args=["--clean"],
            ) as mare:
                session = await mare.start_session(name="py-it-structured")
                parse_calls = 0

                def parse_ok(v: Any) -> int:
                    nonlocal parse_calls
                    parse_calls += 1
                    return int(v["answer"])

                ok = await session.run("give 42", output_schema=schema, parse=parse_ok)
                self.assertEqual(ok["status"], "completed")
                self.assertEqual(ok["structured"], {"answer": 42})
                self.assertEqual(ok["parsed"], 42)
                self.assertEqual(parse_calls, 1)

                bad = await session.run("give wrong", output_schema=schema, parse=parse_ok)
                self.assertEqual(bad["status"], "failed")
                self.assertEqual(bad.get("error_kind"), "invalid_output")
                self.assertNotIn("parsed", bad)
                self.assertEqual(parse_calls, 1)

    async def test_approval_allow_and_deny_round_trips(self) -> None:
        turns = [
            {
                "tool_calls": [
                    {
                        "name": "bash",
                        "arguments": {
                            "command": "touch allowed.txt",
                            "sandbox_permissions": "all",
                            "justification": "test allow approval",
                        },
                    }
                ]
            },
            {"text": "after allow"},
            {
                "tool_calls": [
                    {
                        "name": "bash",
                        "arguments": {
                            "command": "touch denied.txt",
                            "sandbox_permissions": "all",
                            "justification": "test deny approval",
                        },
                    }
                ]
            },
            {"text": "after deny"},
        ]
        with faux_env(turns) as (mare_bin, home, cwd, env):
            seen: list[dict[str, Any]] = []
            decision = "allow"

            async def handle_approval(req: Any, _ctx: Any) -> dict[str, str]:
                seen.append(req)
                return {"decision": decision}

            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                permission="read-only",
                approval_policy="ask",
                persist=False,
                args=["--clean"],
                on_approval=handle_approval,
            ) as mare:
                session = await mare.start_session(name="py-it-approval")
                allowed = await session.run("allow")
                self.assertEqual(allowed["status"], "completed")
                self.assertEqual(allowed["text"], "after allow")
                self.assertTrue((Path(cwd) / "allowed.txt").exists())

                decision = "deny"
                denied = await session.run("deny")
                self.assertEqual(denied["status"], "completed")
                self.assertEqual(denied["text"], "after deny")
                self.assertFalse((Path(cwd) / "denied.txt").exists())

                self.assertEqual(len(seen), 2)
                self.assertEqual(seen[0]["session_id"], session.id)
                self.assertEqual(seen[1]["session_id"], session.id)

    async def test_basic_example_runs_end_to_end(self) -> None:
        with faux_env([{"text": "hello from basic example"}]) as (mare_bin, _home, cwd, env):
            run_env = {**env, "MARE_BIN": mare_bin, "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src")}
            proc = await asyncio.to_thread(
                subprocess.run,
                [sys.executable, "-X", "dev", "-W", "error", str(EXAMPLES_DIR / "basic.py"), "hello"],
                cwd=cwd,
                env=run_env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("hello from basic example", proc.stdout)

    async def test_cancelled_run_settles_so_next_run_does_not_raise_busy(self) -> None:
        turns = [{"text": "x" * 400, "delay_ms": 150} for _ in range(5)]
        with faux_env(turns) as (mare_bin, home, cwd, env):
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=False,
                args=["--clean"],
            ) as mare:
                session = await mare.start_session(name="py-it-cancel-rerun")
                with self.assertRaises(TimeoutError):
                    async with asyncio.timeout(0.08):
                        await session.run("slow-first")
                # Immediately submit the next run without polling; must not hit BusyError.
                second = await session.run("fast-second")
                self.assertEqual(second["status"], "completed")


if __name__ == "__main__":
    unittest.main()
