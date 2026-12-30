"""Unit tests for Python host tools and runtime-mode hooks."""

from __future__ import annotations

import asyncio
import json
import threading
import time
import unittest
from typing import Any

import mare_sdk
from fake_server import FakeServer, FakeServerError
from mare_sdk import (
    DEFAULT_MAX_PROGRESS_UPDATES,
    MareRpcError,
    UsageError,
    shape_hook_answer,
    stop,
)


def _create_tool_hook_server() -> tuple[
    FakeServer,
    list[dict[str, bool]],
    list[str],
    list[dict[str, Any]],
]:
    next_reg = 1
    caps_history: list[dict[str, bool]] = []
    released_ids: list[str] = []
    updates: list[dict[str, Any]] = []

    def handler(req: dict[str, Any], srv: FakeServer) -> Any:
        nonlocal next_reg
        method = req.get("method")
        params = req.get("params") or {}
        if method == "initialize":
            srv.methods = [
                *srv.methods,
                "tools.register",
                "hooks.subscribe",
                "registrations.release",
            ]
            return srv.default_handle(req)
        if method == "connection.set_capabilities":
            caps_history.append(dict(params.get("capabilities") or {}))
            return srv.default_handle(req)
        if method in ("tools.register", "hooks.subscribe"):
            reg_id = f"reg-{next_reg}"
            next_reg += 1
            return {"registration_id": reg_id}
        if method == "registrations.release":
            released_ids.append(str(params.get("registration_id")))
            return {}
        return srv.default_handle(req)

    server = FakeServer(handler)
    orig_send = server.send

    def wrapped_send(line: str) -> None:
        parsed = json.loads(line)
        if parsed.get("method") == "callback.update" and isinstance(parsed.get("params"), dict):
            updates.append(parsed["params"])
        orig_send(line)

    server.send = wrapped_send  # type: ignore[method-assign]
    return server, caps_history, released_ids, updates


class ShapeHookAnswerTests(unittest.TestCase):
    def test_shapes_from_runtime_mode_and_restricts_stop_to_waterfall(self) -> None:
        self.assertIsNone(shape_hook_answer("x/emit", "emit", "ignored"))
        self.assertIsNone(shape_hook_answer("x/emit", "emit", None))
        with self.assertRaises(UsageError):
            shape_hook_answer("x/emit", "emit", stop("no"))

        self.assertEqual(shape_hook_answer("x/serial", "serial", None), {})
        self.assertEqual(
            shape_hook_answer("x/serial", "serial", {"ok": True}),
            {"value": {"ok": True}},
        )
        with self.assertRaises(UsageError):
            shape_hook_answer("x/serial", "serial", stop("no"))

        self.assertEqual(shape_hook_answer("x/par", "parallel", None), {})
        self.assertEqual(shape_hook_answer("x/par", "parallel", 42), {"value": 42})
        with self.assertRaises(UsageError):
            shape_hook_answer("x/par", "parallel", stop("no"))

        self.assertEqual(shape_hook_answer("tool/before", "policy", None), {})
        self.assertEqual(
            shape_hook_answer("tool/before", "policy", {"decision": "deny", "reason": "no"}),
            {"value": {"decision": "deny", "reason": "no"}},
        )
        with self.assertRaises(UsageError):
            shape_hook_answer("tool/before", "policy", stop({"decision": "allow"}))

        self.assertEqual(shape_hook_answer("x/wf", "waterfall", None), {"next": True})
        self.assertEqual(
            shape_hook_answer("x/wf", "waterfall", {"a": 1}),
            {"next": True, "value": {"a": 1}},
        )
        self.assertEqual(
            shape_hook_answer("x/wf", "waterfall", stop({"done": True})),
            {"value": {"done": True}},
        )
        with self.assertRaises(UsageError):
            shape_hook_answer("x/wf", "waterfall", stop(None))

        for bad_mode in ("mystery", "bail", "", None, 123):
            with self.assertRaises(UsageError) as cm:
                shape_hook_answer("x/weird", bad_mode, "v")
            self.assertIn(str(bad_mode), str(cm.exception))


class HostToolsTests(unittest.IsolatedAsyncioTestCase):
    async def test_normalizes_returns_and_tracks_callbacks_capability(self) -> None:
        server, caps_history, released_ids, _ = _create_tool_hook_server()
        async with await mare_sdk.from_transport(server) as mare:
            modes = iter(["text", "blocks", "value", "none", "unencodable", "nan"])

            async def execute(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> Any:
                mode = next(modes)
                if mode == "text":
                    return "hello"
                if mode == "blocks":
                    return [{"type": "text", "text": "block-1"}]
                if mode == "value":
                    return {"answer": 7}
                if mode == "none":
                    return None
                if mode == "unencodable":
                    return object()
                return {"content": "ok", "details": float("nan")}

            reg = await mare.tool(
                name="demo_tool",
                description="Demo",
                side_effect="read",
                parameters={"type": "object"},
                execute=execute,
            )
            self.assertTrue(caps_history[0]["callbacks"])

            async def invoke() -> dict[str, Any]:
                _, fut = server.send_callback(
                    "callback.call",
                    {
                        "registration_id": reg.id,
                        "callback": "execute",
                        "arguments": {"args": {}, "ctx": {"tool_call_id": "tc-1"}},
                    },
                )
                return await fut

            self.assertEqual((await invoke())["result"], "hello")
            self.assertEqual(
                (await invoke())["result"],
                {"content": [{"type": "text", "text": "block-1"}]},
            )
            self.assertEqual(
                (await invoke())["result"],
                {"content": json.dumps({"answer": 7})},
            )
            self.assertEqual((await invoke())["result"], {"content": ""})
            bad1 = (await invoke())["result"]
            self.assertTrue(bad1["is_error"])
            self.assertIn("non-serializable", bad1["content"])
            bad2 = (await invoke())["result"]
            self.assertTrue(bad2["is_error"])
            self.assertIn("non-serializable", bad2["content"])

            await asyncio.gather(reg.release(), reg.release())
            self.assertEqual(released_ids, [reg.id])
            self.assertFalse(caps_history[-1]["callbacks"])

    async def test_sync_blocking_tool_does_not_block_event_loop_and_bounds_progress_and_errors(self) -> None:
        server, _, _, updates = _create_tool_hook_server()
        async with await mare_sdk.from_transport(server) as mare:
            captured_progress: list[Any] = []
            ticks = 0
            stop_ticking = asyncio.Event()

            async def ticker() -> None:
                nonlocal ticks
                while not stop_ticking.is_set():
                    ticks += 1
                    await asyncio.sleep(0.01)

            def blocking_sync(_args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                captured_progress.append(ctx.progress)
                for i in range(10):
                    ctx.progress({"output": f"step-{i}"})
                time.sleep(0.12)
                return "sync-done"

            reg = await mare.tool(
                name="sync_tool",
                description="Sync blocking tool",
                parameters={"type": "object"},
                max_progress_updates=3,
                execute=blocking_sync,
            )
            tick_task = asyncio.create_task(ticker())
            _, fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            res = await fut
            stop_ticking.set()
            await tick_task

            self.assertEqual(res["result"], "sync-done")
            self.assertGreaterEqual(ticks, 3)
            self.assertEqual(len(updates), 3)
            self.assertEqual(DEFAULT_MAX_PROGRESS_UPDATES, 1024)

            # Progress after settlement must be ignored.
            captured_progress[0]({"output": "late"})
            await asyncio.sleep(0.02)
            self.assertEqual(len(updates), 3)

            # Progress must snapshot mutable dicts/lists when called.
            snapshot_payload = {"step": "initial"}

            def mutating_progress(_args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                ctx.progress(snapshot_payload)
                snapshot_payload["step"] = "mutated-after-call"
                return "snap-ok"

            snap_reg = await mare.tool(
                name="snap_tool",
                description="Mutates progress dict after call",
                parameters={"type": "object"},
                execute=mutating_progress,
            )
            before_count = len(updates)
            _, snap_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": snap_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            self.assertEqual((await snap_fut)["result"], "snap-ok")
            self.assertEqual(updates[before_count]["partial"], {"step": "initial"})

            # Error bounding and user TimeoutError treated as normal tool error.
            async def boom(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                raise RuntimeError("boom-" + "x" * 900)

            err_reg = await mare.tool(
                name="boom_tool",
                description="Boom",
                parameters={"type": "object"},
                execute=boom,
            )
            _, err_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": err_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            payload = (await err_fut)["result"]
            self.assertTrue(payload["is_error"])
            self.assertLessEqual(len(payload["content"]), 512)
            self.assertNotIn("Traceback", payload["content"])

            async def bad_stop(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                raise RuntimeError("unused")

            def sync_stop_iter(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                return str(next(iter([])))

            stop_reg = await mare.tool(
                name="stop_iter_tool",
                description="Raises StopIteration",
                parameters={"type": "object"},
                execute=sync_stop_iter,
            )
            _, stop_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": stop_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            stop_payload = (await asyncio.wait_for(stop_fut, timeout=2.0))["result"]
            self.assertTrue(stop_payload["is_error"])
            self.assertIn("StopIteration", stop_payload["content"])
            del bad_stop

            async def user_timeout(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                raise TimeoutError("upstream HTTP timed out")

            ut_reg = await mare.tool(
                name="user_timeout_tool",
                description="User timeout",
                timeout_ms=5000,
                parameters={"type": "object"},
                execute=user_timeout,
            )
            _, ut_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": ut_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            ut_payload = (await ut_fut)["result"]
            self.assertTrue(ut_payload["is_error"])
            self.assertEqual(ut_payload["content"], "upstream HTTP timed out")

    async def test_abort_on_release_timeout_cancel_and_swallowed_cancelled_error(self) -> None:
        server, _, _, _ = _create_tool_hook_server()
        async with await mare_sdk.from_transport(server) as mare:
            # 1. release() during an in-flight call.
            aborted_release = False
            late_progress: list[Any] = []
            started_release = asyncio.Event()

            async def hung_release(_args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                nonlocal aborted_release
                late_progress.append(ctx.progress)
                ctx.on_cancel(lambda: None)
                started_release.set()
                try:
                    await ctx.cancelled.wait()
                finally:
                    aborted_release = ctx.is_cancelled
                return "too late"

            rel_reg = await mare.tool(
                name="hung_release",
                description="Hung",
                parameters={"type": "object"},
                execute=hung_release,
            )
            _, call1_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": rel_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            await started_release.wait()
            _, call1_res = await asyncio.gather(rel_reg.release(), call1_fut)
            self.assertTrue(aborted_release)
            self.assertEqual(
                call1_res["result"],
                {"content": "tool call cancelled", "is_error": True},
            )
            late_progress[0]({"output": "after-release"})

            # 2. timeout_ms fires even when execute never returns.
            async def hung_timeout(_args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
                await asyncio.sleep(5)
                return "late"

            to_reg = await mare.tool(
                name="hung_timeout",
                description="Timeout",
                timeout_ms=30,
                parameters={"type": "object"},
                execute=hung_timeout,
            )
            _, to_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": to_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
            )
            to_res = await to_fut
            self.assertTrue(to_res["result"]["is_error"])
            self.assertIn("timed out after 30ms", to_res["result"]["content"])

            # 3. Async tool that swallows CancelledError still ends once promptly on $/cancel_request
            # and does not hang mare.close().
            swallow_started = asyncio.Event()
            release_swallow = threading.Event()
            responses_for_swallow: list[dict[str, Any]] = []
            orig_send = server.send

            def record_send(line: str) -> None:
                parsed = json.loads(line)
                if parsed.get("id") == "cid-swallow":
                    responses_for_swallow.append(parsed)
                orig_send(line)

            server.send = record_send  # type: ignore[method-assign]

            async def swallows_cancel(_args: dict[str, Any], _ctx: mare_sdk.ToolExecutionContext) -> str:
                swallow_started.set()
                try:
                    await asyncio.sleep(10)
                except asyncio.CancelledError:
                    await asyncio.to_thread(release_swallow.wait, 2.0)
                    return "swallowed"
                return "ok"

            sw_reg = await mare.tool(
                name="swallow_tool",
                description="Swallows cancel",
                parameters={"type": "object"},
                execute=swallows_cancel,
            )
            cid, sw_fut = server.send_callback(
                "callback.call",
                {
                    "registration_id": sw_reg.id,
                    "callback": "execute",
                    "arguments": {"args": {}},
                },
                req_id="cid-swallow",
            )
            sw_fut.add_done_callback(lambda f: None if f.cancelled() else f.exception())
            await swallow_started.wait()
            server.emit_notification("$/cancel_request", {"id": cid})
            await asyncio.sleep(0.05)
            # Even though the coroutine swallowed CancelledError, close() finishes quickly and
            # answers at most once (none after $/cancel_request).
            self.assertFalse(sw_fut.done())
            self.assertEqual(len(responses_for_swallow), 0)
            release_swallow.set()

    async def test_reverts_callbacks_capability_when_tools_register_fails(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "initialize":
                srv.methods = [*srv.methods, "tools.register", "registrations.release"]
                return srv.default_handle(req)
            if req.get("method") == "tools.register":
                raise FakeServerError("invalid name", rpc_code=-32602, data_code="invalid_arguments")
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await mare_sdk.from_transport(server) as mare:
            with self.assertRaises(MareRpcError):
                await mare.tool(
                    name="bad name",
                    description="Bad",
                    parameters={"type": "object"},
                    execute=lambda _a, _c: "ok",
                )
            with self.assertRaises(UsageError):
                await mare.tool(
                    name="bad_schema",
                    description="Bad schema",
                    parameters="not-a-dict",  # type: ignore[arg-type]
                    execute=lambda _a, _c: "ok",
                )
            await asyncio.sleep(0.02)
            cap_calls = [m for m in server.received if m.get("method") == "connection.set_capabilities"]
            self.assertFalse(cap_calls[-1]["params"]["capabilities"]["callbacks"])


class HooksTests(unittest.IsolatedAsyncioTestCase):
    async def test_dispatches_by_runtime_mode_and_rejects_unknown_modes(self) -> None:
        server, _, _, _ = _create_tool_hook_server()
        async with await mare_sdk.from_transport(server) as mare:
            def hook_handler(_args: list[Any], ctx: mare_sdk.HookContext) -> Any:
                if ctx.mode == "emit":
                    return "ignored"
                if ctx.mode == "waterfall":
                    return stop({"final": True})
                if ctx.mode == "serial":
                    return "serial-val"
                if ctx.mode == "policy":
                    return {"decision": "deny", "reason": "blocked"}
                return None

            reg = await mare.hook("custom/dynamic", hook_handler)

            async def send(mode: str) -> dict[str, Any]:
                _, fut = server.send_callback(
                    "callback.call",
                    {
                        "registration_id": reg.id,
                        "callback": "handle",
                        "arguments": {"event": "custom/dynamic", "mode": mode, "args": [{"x": 1}]},
                    },
                )
                return await fut

            self.assertIsNone((await send("emit"))["result"])
            self.assertEqual((await send("waterfall"))["result"], {"value": {"final": True}})
            self.assertEqual((await send("serial"))["result"], {"value": "serial-val"})
            self.assertEqual(
                (await send("policy"))["result"],
                {"value": {"decision": "deny", "reason": "blocked"}},
            )
            unknown = await send("future_mode")
            self.assertIn("error", unknown)
            self.assertIn("future_mode", unknown["error"]["message"])

    async def test_handles_hook_callback_before_hooks_subscribe_replies(self) -> None:
        sub_seen: list[Any] = []

        async def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "initialize":
                srv.methods = [*srv.methods, "hooks.subscribe", "registrations.release"]
                return srv.default_handle(req)
            if req.get("method") == "hooks.subscribe":
                sub_seen.append(req.get("id"))
                _, cb_fut = srv.send_callback(
                    "callback.call",
                    {
                        "registration_id": "reg-early",
                        "callback": "handle",
                        "arguments": {
                            "event": "custom/early",
                            "mode": "waterfall",
                            "args": [{"step": 1}],
                        },
                    },
                )
                cb_res = await cb_fut
                self.assertEqual(cb_res["result"], {"next": True, "value": {"step": 2}})
                return {"registration_id": "reg-early"}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await mare_sdk.from_transport(server) as mare:
            reg = await mare.hook(
                "custom/early",
                lambda args, _ctx: {"step": args[0]["step"] + 1},
            )
            self.assertTrue(sub_seen)
            self.assertEqual(reg.id, "reg-early")


if __name__ == "__main__":
    unittest.main()
