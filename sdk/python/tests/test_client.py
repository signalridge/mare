"""Unit tests for Mare client core, handshake, callbacks, cancellation, and routing."""

from __future__ import annotations

import asyncio
import json
import unittest
from typing import Any

from fake_server import FakeServer, FakeServerError

from mare_sdk import (
    PROTOCOL_VERSION,
    BusyError,
    IncompatibleServerError,
    Mare,
    MareRpcError,
    TransportClosedError,
    UnsupportedError,
    UsageError,
)


class ClientCoreTests(unittest.IsolatedAsyncioTestCase):
    async def test_rejects_incompatible_major_version_and_closes_transport(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "initialize":
                raise FakeServerError(
                    f"protocol {PROTOCOL_VERSION} is not supported (server speaks 2.9)",
                    data_code="unsupported_version",
                )
            return srv.default_handle(req)

        server = FakeServer(handler)
        with self.assertRaises(IncompatibleServerError) as ctx:
            await Mare.from_transport(server)
        self.assertEqual(ctx.exception.sdk_protocol, PROTOCOL_VERSION)
        self.assertEqual(ctx.exception.server_protocol, "2.9")
        self.assertTrue(server.is_closed)
        self.assertEqual(server.close_calls, 1)

    async def test_supports_gates_typed_wrappers_but_allows_untyped_call(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "myplugin.lookup":
                return {"found": True, "id": (req.get("params") or {}).get("id")}
            return srv.default_handle(req)

        server = FakeServer(handler)
        server.methods = ["initialize", "shutdown", "events.subscribe"]
        async with await Mare.from_transport(server) as mare:
            self.assertFalse(mare.supports("session.create"))
            before = len(server.received)
            with self.assertRaises(UnsupportedError):
                await mare.start_session()
            self.assertEqual(len(server.received), before)

            result = await mare.call("myplugin.lookup", {"id": 42})
            self.assertEqual(result, {"found": True, "id": 42})

            with self.assertRaises(MareRpcError) as ctx:
                await mare.call("missing.method", {})
            self.assertEqual(ctx.exception.code, -32601)
            self.assertEqual(ctx.exception.data_code, "method_not_found")

    async def test_declares_only_installed_capabilities(self) -> None:
        s1 = FakeServer()
        async with await Mare.from_transport(s1):
            self.assertEqual(
                (s1.last_init_params or {}).get("capabilities"),
                {"callbacks": False, "ui": False, "approvals": False, "elicitation": False},
            )

        s2 = FakeServer()
        async with await Mare.from_transport(
            s2, on_approval=lambda _req, _ctx: {"decision": "deny"}
        ):
            self.assertEqual(
                (s2.last_init_params or {}).get("capabilities"),
                {"callbacks": False, "ui": False, "approvals": True, "elicitation": False},
            )

    async def test_single_events_subscribe_and_reserved_call(self) -> None:
        from mare_sdk import EventsFilter

        server = FakeServer()
        async with await Mare.from_transport(
            server,
            events=EventsFilter(include=["turn/*"], exclude=["item/delta"]),
        ) as mare:
            await mare.start_session(name="s1")
            await mare.resume_session("sess-2")

            subscribes = [m for m in server.received if m.get("method") == "events.subscribe"]
            self.assertEqual(len(subscribes), 1)
            self.assertEqual(
                subscribes[0]["params"],
                {"scope": "all", "include": ["turn/*"], "exclude": ["item/delta"]},
            )
            creates = [m for m in server.received if m.get("method") == "session.create"]
            self.assertEqual(len(creates), 1)
            self.assertNotIn("subscribe", creates[0]["params"])
            self.assertIsInstance(creates[0]["params"].get("request_id"), str)

            with self.assertRaises(UsageError):
                await mare.call("events.subscribe", {"session_id": "sess-1"})
            self.assertEqual(
                len([m for m in server.received if m.get("method") == "events.subscribe"]), 1
            )

    async def test_disconnect_and_malformed_json_fail_without_leaking_payload(self) -> None:
        # Ported from Codex sdk/python/tests/test_client_transport.py:26
        # and test_custom_transport.py:171,212.
        def slow_handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "slow.op":
                return asyncio.get_running_loop().create_future()
            return srv.default_handle(req)

        s1 = FakeServer(slow_handler)
        mare1 = await Mare.from_transport(s1)
        pending = asyncio.create_task(mare1.call("slow.op"))
        await asyncio.sleep(0)
        s1.disconnect("boom")
        with self.assertRaises(TransportClosedError):
            await pending
        with self.assertRaises(TransportClosedError):
            await mare1.call("session.list")
        self.assertEqual(s1.sent_after_close, [])
        await mare1.close()

        s2 = FakeServer(slow_handler)
        mare2 = await Mare.from_transport(s2)
        pending2 = asyncio.create_task(mare2.call("slow.op"))
        await asyncio.sleep(0)
        s2.emit_raw_line("{not-json secret-token-value")
        with self.assertRaises(TransportClosedError) as ctx:
            await pending2
        self.assertNotIn("secret-token-value", str(ctx.exception))
        self.assertTrue(s2.is_closed)
        await mare2.close()

    async def test_cancelled_call_sends_cancel_notification_and_propagates(self) -> None:
        never_done: list[asyncio.Future[Any]] = []

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "slow.op":
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                never_done.append(fut)
                return fut
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            task = asyncio.create_task(mare.call("slow.op"))
            await asyncio.sleep(0)
            req = next(m for m in server.received if m.get("method") == "slow.op")
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            cancels = [m for m in server.received if m.get("method") == "$/cancel_request"]
            self.assertEqual(len(cancels), 1)
            self.assertEqual(cancels[0]["params"], {"id": req["id"]})

    async def test_callback_cancel_error_timeout_reentrancy_and_single_answer(self) -> None:
        aborted = asyncio.Event()
        late_gate = asyncio.Event()

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "inner.ping":
                return {"pong": True}
            return srv.default_handle(req)

        server = FakeServer(handler)
        mare_holder: list[Mare] = []

        async def on_approval(req: Any, ctx: Any) -> Any:
            tool = req.get("tool")
            if tool == "throw-tool":
                raise RuntimeError("handler failed")
            if tool == "reentrant-tool":
                # Calling back into the client from a callback handler must not deadlock.
                res = await mare_holder[0].call("inner.ping", {})
                return {"decision": "allow", "reason": str(res["pong"])}
            if tool == "hang-tool":
                await asyncio.sleep(5)
                return {"decision": "allow"}
            if tool == "cancel-tool":
                ctx.on_cancel(aborted.set)
                await late_gate.wait()
                return {"decision": "allow"}
            return {"decision": "deny"}

        async with await Mare.from_transport(
            server,
            approval_timeout_ms=80,
            on_approval=on_approval,
        ) as mare:
            mare_holder.append(mare)

            # 1. Thrown error -> bounded -32603, no traceback.
            _, fut = server.send_callback(
                "approval.request",
                {"session_id": "sess-1", "kind": "tool", "tool": "throw-tool", "cwd": "/tmp"},
            )
            res = await asyncio.wait_for(fut, timeout=2.0)
            self.assertEqual(res["error"]["code"], -32603)
            self.assertEqual(res["error"]["message"], "handler failed")
            self.assertNotIn("Traceback", json.dumps(res))

            # 2. Re-entrant client call inside callback does not deadlock.
            _, fut = server.send_callback(
                "approval.request",
                {"session_id": "sess-1", "kind": "tool", "tool": "reentrant-tool", "cwd": "/tmp"},
            )
            res = await asyncio.wait_for(fut, timeout=2.0)
            self.assertEqual(res["result"], {"decision": "allow", "reason": "True"})

            # 3. Handler that never returns within approval_timeout_ms -> error response once.
            cid_hang, fut_hang = server.send_callback(
                "approval.request",
                {"session_id": "sess-1", "kind": "tool", "tool": "hang-tool", "cwd": "/tmp"},
            )
            res_hang = await asyncio.wait_for(fut_hang, timeout=2.0)
            self.assertEqual(res_hang["error"]["code"], -32603)
            self.assertIn("timed out", res_hang["error"]["message"])
            self.assertEqual(
                len([m for m in server.received if "method" not in m and m.get("id") == cid_hang]),
                1,
            )

            # 4. Withdrawn callback via $/cancel_request -> aborted, late answer dropped.
            cid_cancel, fut_cancel = server.send_callback(
                "approval.request",
                {"session_id": "sess-1", "kind": "tool", "tool": "cancel-tool", "cwd": "/tmp"},
            )
            await asyncio.sleep(0)
            server.emit_notification("$/cancel_request", {"id": cid_cancel})
            await asyncio.wait_for(aborted.wait(), timeout=2.0)
            late_gate.set()
            await asyncio.sleep(0.02)
            self.assertEqual(
                len([m for m in server.received if "method" not in m and m.get("id") == cid_cancel]),
                0,
            )
            fut_cancel.cancel()

    async def test_run_busy_error_and_cancelled_run_sends_agent_cancel(self) -> None:
        wait_fut: list[asyncio.Future[Any]] = []
        mode = "busy"

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                if mode == "busy":
                    raise FakeServerError("session is busy", data_code="busy")
                return {"status": "started", "turn_id": "turn-cancel"}
            if req.get("method") == "agent.wait":
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                wait_fut.append(fut)
                return fut
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            session = await mare.start_session()
            with self.assertRaises(BusyError):
                await session.run("hi")

            mode = "cancel"
            run_task = asyncio.create_task(session.run("slow", request_id="req-c"))
            await asyncio.sleep(0.02)
            self.assertEqual(len(wait_fut), 1)
            run_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await run_task
            cancels = [m for m in server.received if m.get("method") == "agent.cancel"]
            self.assertEqual(len(cancels), 1)
            self.assertEqual(cancels[0]["params"]["turn_id"], "turn-cancel")

    async def test_concurrent_close_sends_shutdown_once(self) -> None:
        # Ported from Codex sdk/python/tests/test_client_shutdown.py:43,217.
        server = FakeServer()
        mare = await Mare.from_transport(server)
        await asyncio.gather(mare.close(), mare.close(), mare.close())
        self.assertEqual(len([m for m in server.received if m.get("method") == "shutdown"]), 1)
        self.assertEqual(server.close_calls, 1)


if __name__ == "__main__":
    unittest.main()
