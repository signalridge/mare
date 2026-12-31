"""Unit tests for session ops, UI/elicitation handlers, and dynamic capabilities."""

from __future__ import annotations

import asyncio
import unittest
from typing import Any

from fake_server import FakeServer, FakeServerError

from mare_sdk import Mare, MareRpcError, TransportClosedError


class CallbacksAndOpsTests(unittest.IsolatedAsyncioTestCase):
    async def test_session_ops_wrappers_and_close(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "session.fork":
                return {
                    "session_id": "sess-fork",
                    "session_epoch": "epoch-fork",
                    "cwd": "/tmp/fake",
                    "loaded": True,
                    "created_at_ms": 2,
                    "updated_at_ms": 2,
                }
            if req.get("method") == "agent.wait":
                return asyncio.get_running_loop().create_future()
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            forked = await mare.fork_session(s.id, before_item_id="item-5", request_id="fork-req-1")
            self.assertEqual(forked.id, "sess-fork")
            fork_req = next(m for m in server.received if m.get("method") == "session.fork")
            self.assertEqual(
                fork_req["params"],
                {"session_id": s.id, "before_item_id": "item-5", "request_id": "fork-req-1"},
            )

            await mare.list_sessions({"archived": False})
            await mare.archive_session(forked.id)
            await mare.unarchive_session(forked.id)
            await mare.delete_session(forked.id)
            await s.set_options({"model": "faux/echo", "effort": "low"})
            perm = await s.set_permission("read-only", confirm=True)
            self.assertEqual(perm["preset"], "read-only")

            handle = await s.stream("in-flight")

            async def drain_handle() -> None:
                async for _ in handle:
                    pass

            async def drain_events() -> None:
                async for _ in s.events():
                    pass

            h_task = asyncio.create_task(drain_handle())
            e_task = asyncio.create_task(drain_events())
            await asyncio.sleep(0)
            res = await s.close()
            self.assertTrue(res["closed"])
            self.assertTrue(s.is_closed)
            with self.assertRaises(TransportClosedError):
                await h_task
            await e_task

    async def test_propagates_server_errors_on_delete_and_archive(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") in ("session.delete", "session.archive"):
                raise FakeServerError("session is open", data_code="busy")
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            with self.assertRaises(MareRpcError):
                await mare.delete_session("sess-1")
            with self.assertRaises(MareRpcError):
                await mare.archive_session("sess-1")

    async def test_dynamic_ui_and_elicitation_capabilities_and_concurrent_approvals(self) -> None:
        cap_history: list[dict[str, bool]] = []

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "connection.set_capabilities":
                caps = dict((req.get("params") or {})["capabilities"])
                cap_history.append(caps)
                return {"capabilities": caps}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            _, fut = server.send_callback("ui.confirm", {"prompt": "ok?"})
            self.assertEqual((await asyncio.wait_for(fut, timeout=2.0))["error"]["code"], -32601)

            # Mix sync and async UI handlers.
            mare.ui(
                select=lambda _req, _ctx: {"index": 0},
                confirm=self._async_confirm,
            )
            mare.on_elicitation(lambda _req, _ctx: {"action": "accept", "content": {"name": "ok"}})
            s = await mare.start_session()
            await s.run("sync")
            self.assertTrue(any(c["ui"] for c in cap_history))
            self.assertTrue(any(c["elicitation"] for c in cap_history))

            _, f1 = server.send_callback("ui.select", {"title": "Pick", "items": [{"label": "a"}]})
            _, f2 = server.send_callback("ui.confirm", {"prompt": "sure?"})
            _, f3 = server.send_callback(
                "mcp.elicitation", {"session_id": s.id, "server": "demo", "message": "enter"}
            )
            self.assertEqual((await asyncio.wait_for(f1, timeout=2.0))["result"], {"index": 0})
            self.assertEqual((await asyncio.wait_for(f2, timeout=2.0))["result"], {"confirmed": True})
            self.assertEqual(
                (await asyncio.wait_for(f3, timeout=2.0))["result"],
                {"action": "accept", "content": {"name": "ok"}},
            )

            def boom(_req: Any, _ctx: Any) -> Any:
                raise RuntimeError("boom input")

            mare.ui(input=boom)
            _, f_bad = server.send_callback("ui.input", {"title": "name"})
            self.assertEqual((await asyncio.wait_for(f_bad, timeout=2.0))["error"]["message"], "boom input")

            mare.ui(select=None, confirm=None)
            await s.run("sync-2")
            self.assertTrue(cap_history[-1]["ui"])

            mare.ui(input=None)
            mare.on_elicitation(None)
            await s.run("sync-3")
            self.assertEqual(
                cap_history[-1],
                {"callbacks": False, "ui": False, "approvals": False, "elicitation": False},
            )

            # Concurrent approvals answered independently by id.
            gate_first = asyncio.Event()

            async def approval(req: Any, _ctx: Any) -> dict[str, str]:
                if req.get("tool") == "first":
                    await gate_first.wait()
                    return {"decision": "allow"}
                return {"decision": "deny"}

            s.on_approval(approval)
            c1, a1 = server.send_callback("approval.request", {"session_id": s.id, "kind": "tool", "tool": "first"})
            c2, a2 = server.send_callback("approval.request", {"session_id": s.id, "kind": "tool", "tool": "second"})
            res2 = await asyncio.wait_for(a2, timeout=2.0)
            self.assertEqual(res2["id"], c2)
            self.assertEqual(res2["result"], {"decision": "deny"})
            gate_first.set()
            res1 = await asyncio.wait_for(a1, timeout=2.0)
            self.assertEqual(res1["id"], c1)
            self.assertEqual(res1["result"], {"decision": "allow"})

    @staticmethod
    async def _async_confirm(_req: Any, _ctx: Any) -> dict[str, bool]:
        return {"confirmed": True}


if __name__ == "__main__":
    unittest.main()
