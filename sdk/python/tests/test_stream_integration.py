"""Integration tests for Python SDK P5b streaming, controls, session ops, and examples."""

from __future__ import annotations

import asyncio
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Any

import mare_sdk
from helpers import faux_env
from mare_sdk import MareRpcError

EXAMPLES_DIR = Path(__file__).resolve().parents[1] / "examples"


class IntegrationP5bTests(unittest.IsolatedAsyncioTestCase):
    async def test_streams_two_sessions_and_creates_third_mid_stream(self) -> None:
        turns = [
            {"text": "one-" * 80, "delay_ms": 80},
            {"text": "two-" * 80, "delay_ms": 80},
            {"text": "three", "delay_ms": 10},
        ]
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
                s1 = await mare.start_session(name="s1")
                s2 = await mare.start_session(name="s2")
                t1 = await s1.stream("first")
                t2 = await s2.stream("second")
                s3 = await mare.start_session(name="s3")
                t3 = await s3.stream("third")

                async def collect(handle: Any) -> list[dict[str, Any]]:
                    return [item async for item in handle]

                e1, e2, e3 = await asyncio.gather(collect(t1), collect(t2), collect(t3))
                r1, r2, r3 = await asyncio.gather(t1.wait(), t2.wait(), t3.wait())
                self.assertEqual([r1["status"], r2["status"], r3["status"]], ["completed"] * 3)
                self.assertTrue(all(e["type"] == "lagged" or e.get("session_id") == s1.id for e in e1))
                self.assertTrue(all(e["type"] == "lagged" or e.get("session_id") == s2.id for e in e2))
                self.assertTrue(all(e["type"] == "lagged" or e.get("session_id") == s3.id for e in e3))
                self.assertEqual(e1[-1]["type"], "turn/completed")
                self.assertEqual(e2[-1]["type"], "turn/completed")
                self.assertEqual(e3[-1]["type"], "turn/completed")

    async def test_steer_cancel_queued_and_late_join(self) -> None:
        turns = [
            {"text": "a" * 200, "delay_ms": 120},
            {"text": "after-steer", "delay_ms": 10},
            {"text": "b" * 200, "delay_ms": 120},
            {"text": "queued-reply", "delay_ms": 10},
        ]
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
                s = await mare.start_session(name="controls")
                t1 = await s.stream("start")
                steer_res = await t1.steer("adjust course")
                self.assertIsInstance(steer_res["input_id"], str)
                self.assertEqual((await t1.wait())["status"], "completed")

                t2 = await s.stream("long-turn")
                tq = await s.stream("follow-up", when_busy="queue")
                self.assertEqual(tq.status, "queued")

                async def collect(handle: Any) -> list[dict[str, Any]]:
                    return [item async for item in handle]

                q_iter = asyncio.create_task(collect(tq))
                r2, rq = await asyncio.gather(t2.wait(), tq.wait())
                q_events = await q_iter
                self.assertEqual(r2["status"], "completed")
                self.assertEqual(rq["status"], "completed")
                self.assertEqual(rq["turn_id"], tq.turn_id)
                self.assertEqual(q_events[-1]["type"], "turn/completed")

                assert t2.turn_id is not None
                ended = s.turn(t2.turn_id)
                self.assertEqual([item async for item in ended], [])
                self.assertEqual((await ended.wait())["turn_id"], t2.turn_id)

                missing = s.turn("no-such-turn-id")
                with self.assertRaises(MareRpcError):
                    async for _ in missing:
                        pass

                tc = await s.stream("cancel-me")
                await tc.cancel()
                self.assertEqual((await tc.wait())["status"], "cancelled")

    async def test_fork_idempotency_and_session_lifecycle(self) -> None:
        with faux_env([{"text": "hello"}, {"text": "in-fork"}]) as (mare_bin, home, cwd, env):
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=True,
                args=["--clean"],
            ) as mare:
                s = await mare.start_session(name="origin")
                await s.run("first")
                f1 = await mare.fork_session(s.id, request_id="same-fork-id")
                f2 = await mare.fork_session(s.id, request_id="same-fork-id")
                self.assertEqual(f1.id, f2.id)
                await f1.run("persist fork")

                with self.assertRaises(MareRpcError) as ctx:
                    await mare.archive_session(f1.id)
                self.assertEqual(ctx.exception.data_code, "session.active_session")

                await f1.close()
                await mare.archive_session(f1.id)
                await mare.unarchive_session(f1.id)
                await mare.delete_session(f1.id)

    async def test_filtered_stream_ends_cleanly_and_example_runs(self) -> None:
        with faux_env([{"text": "filtered-output", "delay_ms": 20}]) as (mare_bin, home, cwd, env):
            async with await mare_sdk.spawn(
                mare_bin=mare_bin,
                home=home,
                cwd=cwd,
                env=env,
                model="faux/echo",
                persist=False,
                args=["--clean"],
                events=mare_sdk.EventsFilter(include=["item/delta"]),
            ) as mare:
                s = await mare.start_session(name="filtered")
                turn = await s.stream("hello")
                seen = [item async for item in turn]
                self.assertFalse(any(e["type"] == "turn/completed" for e in seen))
                self.assertTrue(all(e["type"] in ("item/delta", "lagged") for e in seen))
                self.assertEqual((await turn.wait())["text"], "filtered-output")

        with faux_env([{"text": "example streamed output"}]) as (mare_bin, _home, cwd, env):
            run_env = {**env, "MARE_BIN": mare_bin, "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src")}
            proc = await asyncio.to_thread(
                subprocess.run,
                [sys.executable, "-X", "dev", "-W", "error", str(EXAMPLES_DIR / "stream_steer.py"), "hello"],
                cwd=cwd,
                env=run_env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("example streamed output", proc.stdout)

    async def test_exception_in_async_with_reaps_child(self) -> None:
        with faux_env([{"text": "unused"}]) as (mare_bin, home, cwd, env):
            pid: int | None = None
            with self.assertRaisesRegex(RuntimeError, "boom inside body"):
                async with await mare_sdk.spawn(
                    mare_bin=mare_bin,
                    home=home,
                    cwd=cwd,
                    env=env,
                    model="faux/echo",
                    persist=False,
                    args=["--clean"],
                ) as mare:
                    pid = mare._transport.pid  # type: ignore[attr-defined]
                    raise RuntimeError("boom inside body")
            self.assertIsNotNone(pid)
            assert pid is not None
            import os

            if sys.platform != "win32":
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)


if __name__ == "__main__":
    unittest.main()
