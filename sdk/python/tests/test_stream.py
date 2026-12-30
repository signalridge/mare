"""Unit tests for TurnHandle streaming, buffering, lag recovery, and routing."""

from __future__ import annotations

import asyncio
import contextlib
import unittest
from typing import Any

from fake_server import FakeServer, FakeServerError

from mare_sdk import (
    AbortError,
    EventsFilter,
    Mare,
    MareError,
    MareRpcError,
    TransportClosedError,
    UsageError,
    is_lagged_event,
)


def ev(
    session_id: str,
    seq: int,
    event_type: str,
    data: dict[str, Any],
    turn_id: str | None = None,
) -> dict[str, Any]:
    out: dict[str, Any] = {
        "type": event_type,
        "session_id": session_id,
        "session_epoch": "epoch-1",
        "seq": seq,
        "data": data,
    }
    if turn_id is not None:
        out["turn_id"] = turn_id
    return out


class StreamRoutingTests(unittest.IsolatedAsyncioTestCase):
    async def test_buffers_pre_reply_events_and_drops_other_turns(self) -> None:
        # Ported intent from dsh sdk-client.spec.ts:134 and Codex test_turn_subscriptions.py:235.
        prompt_fut: list[asyncio.Future[Any]] = []
        prompt_seen = asyncio.Event()

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                prompt_fut.append(fut)
                prompt_seen.set()
                return fut
            if req.get("method") == "agent.wait":
                return {"turn_id": "t-new", "status": "completed", "text": "done", "started_at_ms": 1}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            stream_task = asyncio.create_task(s.stream("hello"))
            await asyncio.wait_for(prompt_seen.wait(), timeout=2.0)

            server.emit_notification("event", ev(s.id, 1, "item/delta", {"delta": "old"}, "t-old"))
            server.emit_notification("event", ev(s.id, 2, "turn/started", {"turn_id": "t-new", "trigger": "prompt"}, "t-new"))
            server.emit_notification("event", ev(s.id, 3, "item/delta", {"delta": "early"}, "t-new"))
            server.emit_notification("event", ev(s.id, 4, "turn/completed", {"turn_id": "t-new", "status": "completed"}, "t-new"))

            prompt_fut[0].set_result({"status": "started", "turn_id": "t-new"})
            handle = await stream_task
            self.assertEqual(handle.turn_id, "t-new")
            self.assertTrue(handle.complete)
            self.assertTrue(handle.ended)

            seen = [item async for item in handle]
            self.assertEqual([e["type"] for e in seen], ["turn/started", "item/delta", "turn/completed"])
            result = await handle.wait()
            self.assertEqual(result["text"], "done")

    async def test_clears_pre_reply_buffer_when_prompt_refused(self) -> None:
        calls = 0
        second_fut: list[asyncio.Future[Any]] = []
        second_seen = asyncio.Event()

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            nonlocal calls
            if req.get("method") == "agent.prompt":
                calls += 1
                if calls == 1:
                    server.emit_notification("event", ev("sess-1", 1, "turn/started", {"turn_id": "t-1"}, "t-1"))
                    raise FakeServerError("rejected", data_code="agent.rejected")
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                second_fut.append(fut)
                second_seen.set()
                return fut
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            with self.assertRaises(MareRpcError):
                await s.stream("bad")

            task = asyncio.create_task(s.stream("good"))
            await asyncio.wait_for(second_seen.wait(), timeout=2.0)
            server.emit_notification("event", ev(s.id, 2, "turn/completed", {"turn_id": "t-1", "status": "completed"}, "t-1"))
            second_fut[0].set_result({"status": "started", "turn_id": "t-1"})
            handle = await task
            seen = [item async for item in handle]
            self.assertEqual([e["type"] for e in seen], ["turn/completed"])

    async def test_delivers_unknown_event_unchanged(self) -> None:
        server = FakeServer()
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            handle = await s.stream("go")
            all_events: list[dict[str, Any]] = []

            async def watch_all() -> None:
                async for item in s.events():
                    all_events.append(item)
                    if item.get("type") == "turn/completed":
                        break

            watcher = asyncio.create_task(watch_all())
            await asyncio.sleep(0)
            server.emit_notification("event", ev(s.id, 1, "future/plugin-event", {"ok": 1}, "turn-1"))
            server.emit_notification("event", ev(s.id, 2, "turn/completed", {"turn_id": "turn-1", "status": "completed"}, "turn-1"))

            turn_events = [item async for item in handle]
            await watcher
            self.assertEqual(turn_events[0]["type"], "future/plugin-event")
            self.assertEqual(turn_events[0]["data"], {"ok": 1})
            self.assertEqual(all_events[0]["type"], "future/plugin-event")

    async def test_bounds_slow_readers_merges_lagged_and_keeps_terminal(self) -> None:
        # Ported intent from Codex sdk/python/tests/test_turn_subscriptions.py:145,166.
        server = FakeServer()
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            handle = await s.stream("flood", max_buffer=3)
            for i in range(1, 11):
                server.emit_notification("event", ev(s.id, i, "item/delta", {"delta": str(i)}, "turn-1"))
            server.emit_notification("event", ev(s.id, 11, "turn/completed", {"turn_id": "turn-1", "status": "completed"}, "turn-1"))

            self.assertFalse(handle.complete)
            seen = [item async for item in handle]
            self.assertTrue(is_lagged_event(seen[0]))
            self.assertEqual(seen[0]["from_seq"], 1)
            self.assertEqual(seen[0]["to_seq"], 7)
            self.assertEqual([e["seq"] for e in seen[1:-1]], [8, 9, 10])
            self.assertEqual(seen[-1]["type"], "turn/completed")

    async def test_routes_lagged_to_handles_and_snapshot_only_to_session_events(self) -> None:
        server = FakeServer()
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            handle = await s.stream("watch")
            sess_seen: list[dict[str, Any]] = []

            async def watch() -> None:
                async for item in s.events():
                    sess_seen.append(item)
                    if item.get("type") == "turn/completed":
                        break

            watcher = asyncio.create_task(watch())
            await asyncio.sleep(0)
            server.emit_notification("snapshot", {"session_id": s.id, "session_epoch": "epoch-1", "seq": 5, "baseline_id": "b-1"})
            server.emit_notification("lagged", {"session_id": s.id, "session_epoch": "epoch-1", "from_seq": 6, "to_seq": 20})
            server.emit_notification("event", ev(s.id, 21, "turn/completed", {"turn_id": "turn-1", "status": "completed"}, "turn-1"))

            turn_seen = [item async for item in handle]
            await watcher
            self.assertFalse(handle.complete)
            self.assertEqual([e["type"] for e in turn_seen], ["lagged", "turn/completed"])
            self.assertEqual([e["type"] for e in sess_seen], ["snapshot", "lagged", "turn/completed"])

    async def test_late_join_running_ended_and_missing(self) -> None:
        # Ported intent from Codex sdk/python/tests/test_turn_subscriptions.py:74.
        mode = "running"

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.wait":
                params = req.get("params") or {}
                if mode == "running":
                    return {"turn_id": params.get("turn_id"), "status": "running", "timed_out": True, "started_at_ms": 1}
                if mode == "ended":
                    return {"turn_id": params.get("turn_id"), "status": "completed", "text": "finished", "started_at_ms": 1}
                raise FakeServerError("unknown turn_id", rpc_code=-32602, data_code="invalid_arguments")
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()

            server.emit_notification("event", ev(s.id, 1, "item/delta", {"delta": "before"}, "t-run"))
            running = s.turn("t-run")
            self.assertFalse(running.complete)

            async def collect(h: Any) -> list[dict[str, Any]]:
                return [item async for item in h]

            iter_task = asyncio.create_task(collect(running))
            await asyncio.sleep(0)
            server.emit_notification("event", ev(s.id, 2, "item/delta", {"delta": "after"}, "t-run"))
            server.emit_notification("event", ev(s.id, 3, "turn/completed", {"turn_id": "t-run", "status": "completed"}, "t-run"))
            self.assertEqual([e["seq"] for e in await iter_task], [2, 3])

            mode = "ended"
            ended = s.turn("t-done")
            self.assertEqual([item async for item in ended], [])
            self.assertEqual((await ended.wait())["text"], "finished")

            mode = "missing"
            missing = s.turn("t-missing")
            with self.assertRaises(MareRpcError):
                async for _ in missing:
                    pass
            with self.assertRaises(MareRpcError):
                await missing.wait()

    async def test_queued_prompt_pre_reply_turn_started_and_controls(self) -> None:
        prompt_fut: list[asyncio.Future[Any]] = []
        prompt_seen = asyncio.Event()

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                prompt_fut.append(fut)
                prompt_seen.set()
                return fut
            if req.get("method") == "agent.wait":
                return {"turn_id": (req.get("params") or {}).get("turn_id"), "status": "completed", "text": "from-queued", "started_at_ms": 1}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            task = asyncio.create_task(s.stream("queued", when_busy="queue"))
            await asyncio.wait_for(prompt_seen.wait(), timeout=2.0)
            server.emit_notification("event", ev(s.id, 1, "turn/started", {"turn_id": "t-q"}, "t-q"))
            prompt_fut[0].set_result({"status": "queued", "input_id": "in-q1"})

            handle = await task
            self.assertEqual(handle.status, "queued")
            self.assertIsNone(handle.turn_id)
            self.assertEqual(handle.input_id, "in-q1")
            with self.assertRaises(UsageError):
                await handle.steer("too early")

            wait_task = asyncio.create_task(handle.wait())

            async def collect() -> list[dict[str, Any]]:
                return [item async for item in handle]

            iter_task = asyncio.create_task(collect())
            await asyncio.sleep(0)
            server.emit_notification("event", ev(s.id, 2, "queue/changed", {"items": [], "action": "consumed"}))
            server.emit_notification("event", ev(s.id, 3, "item/started", {"item": {"message": {"input_id": "in-q1"}}}, "t-q"))
            server.emit_notification("event", ev(s.id, 4, "item/delta", {"delta": "hi"}, "t-q"))
            server.emit_notification("event", ev(s.id, 5, "turn/completed", {"turn_id": "t-q", "status": "completed"}, "t-q"))

            seen, waited = await asyncio.gather(iter_task, wait_task)
            self.assertEqual(handle.turn_id, "t-q")
            self.assertEqual([e["type"] for e in seen], ["turn/started", "item/started", "item/delta", "turn/completed"])
            self.assertEqual(waited["text"], "from-queued")

    async def test_queued_removal_and_cancel(self) -> None:
        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                return {"status": "queued", "input_id": "in-rm"}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            h1 = await s.stream("removed")
            w1 = asyncio.create_task(h1.wait())

            async def consume(h: Any) -> None:
                async for _ in h:
                    pass

            i1 = asyncio.create_task(consume(h1))
            await asyncio.sleep(0)
            server.emit_notification("event", ev(s.id, 1, "queue/changed", {"items": [], "action": "cleared"}))
            with self.assertRaises(AbortError):
                await w1
            with self.assertRaises(AbortError):
                await i1

            h2 = await s.stream("cancelled")
            w2 = asyncio.create_task(h2.wait())
            await h2.cancel()
            self.assertTrue(any(m.get("method") == "agent.delete_queued" for m in server.received))
            with self.assertRaises(AbortError):
                await w2

    async def test_early_break_and_cancelled_iteration_do_not_cancel_turn(self) -> None:
        server = FakeServer()
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            h_early = await s.stream("early")
            server.emit_notification("event", ev(s.id, 1, "item/delta", {"delta": "one"}, "turn-1"))
            async with contextlib.aclosing(h_early.__aiter__()) as agen:
                first = await agen.__anext__()
                self.assertEqual(first["type"], "item/delta")
            self.assertEqual([m for m in server.received if m.get("method") == "agent.cancel"], [])

            h_cancel = await s.stream("cancel-iter")

            async def spin() -> None:
                async for _ in h_cancel:
                    pass

            t = asyncio.create_task(spin())
            await asyncio.sleep(0)
            t.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await t
            self.assertEqual([m for m in server.received if m.get("method") == "agent.cancel"], [])

    async def test_lagged_recovers_turn_and_queued_prompts(self) -> None:
        messages: list[dict[str, Any]] = []
        queue: list[dict[str, Any]] = []
        next_input = "q-found"

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            method = req.get("method")
            if method == "agent.prompt":
                return {"status": "queued", "input_id": next_input}
            if method == "agent.list_messages":
                return {"data": messages}
            if method == "agent.list_queue":
                return {"data": queue}
            if method == "agent.wait":
                return {"turn_id": (req.get("params") or {}).get("turn_id"), "status": "completed", "text": "recovered", "started_at_ms": 1}
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()

            messages = [{"role": "user", "input_id": "q-found", "turn_id": "t-rec"}]
            h_found = await s.stream("first")
            server.emit_notification("lagged", {"session_id": s.id, "session_epoch": "epoch-1", "from_seq": 1, "to_seq": 10})
            seen = [item async for item in h_found]
            self.assertEqual([e["type"] for e in seen], ["lagged"])
            self.assertEqual(h_found.turn_id, "t-rec")
            self.assertEqual((await h_found.wait())["text"], "recovered")

            next_input = "q-still"
            messages = []
            queue = [{"input_id": "q-still"}]
            h_still = await s.stream("second")
            server.emit_notification("lagged", {"session_id": s.id, "session_epoch": "epoch-1", "from_seq": 11, "to_seq": 12})

            async def collect() -> list[dict[str, Any]]:
                return [item async for item in h_still]

            t = asyncio.create_task(collect())
            await asyncio.sleep(0.02)
            server.emit_notification("event", ev(s.id, 13, "item/started", {"item": {"message": {"input_id": "q-still"}}}, "t-still"))
            server.emit_notification("event", ev(s.id, 14, "turn/completed", {"turn_id": "t-still", "status": "completed"}, "t-still"))
            still_events = await t
            self.assertEqual(h_still.turn_id, "t-still")
            self.assertEqual(still_events[0]["type"], "lagged")
            self.assertEqual(still_events[-1]["type"], "turn/completed")

            next_input = "q-lost"
            messages = []
            queue = []
            h_lost = await s.stream("third")
            w_lost = asyncio.create_task(h_lost.wait())
            server.emit_notification("lagged", {"session_id": s.id, "session_epoch": "epoch-1", "from_seq": 15, "to_seq": 30})
            with self.assertRaises(MareError):
                async for _ in h_lost:
                    pass
            with self.assertRaises(MareError):
                await w_lost

    async def test_events_filter_and_pending_b_c_and_drain_and_single_reader(self) -> None:
        prompt_reply: dict[str, Any] = {"status": "started", "turn_id": "t-filt"}

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                return prompt_reply
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(
            server, events=EventsFilter(include=["item/delta"])
        ) as mare:
            s = await mare.start_session()
            h = await s.stream("filtered")
            server.emit_notification("event", ev(s.id, 1, "item/delta", {"delta": "chunk"}, "t-filt"))
            seen = [item async for item in h]
            self.assertEqual([e["type"] for e in seen], ["item/delta"])

            prompt_reply = {"status": "queued", "input_id": "q-unobservable"}
            with self.assertRaises(UsageError):
                await s.stream("queued-under-filter")

        # Drain unread events before TransportClosedError and reject second reader.
        server2 = FakeServer()
        mare2 = await Mare.from_transport(server2)
        s2 = await mare2.start_session()
        h2 = await s2.stream("single-reader")
        server2.emit_notification("event", ev(s2.id, 1, "item/delta", {"delta": "one"}, "turn-1"))
        server2.emit_notification("event", ev(s2.id, 2, "item/delta", {"delta": "two"}, "turn-1"))
        it1 = h2.__aiter__()
        with self.assertRaises(UsageError):
            h2.__aiter__()
        server2.disconnect("closed")
        drained: list[str] = []
        with self.assertRaises(TransportClosedError):
            async for item in it1:
                drained.append(item["type"])
        self.assertEqual(drained, ["item/delta", "item/delta"])
        await mare2.close()

    async def test_does_not_duplicate_turn_started_when_b_and_c_pending_together(self) -> None:
        prompt_futs: list[asyncio.Future[Any]] = []
        both_seen = asyncio.Event()

        def handler(req: dict[str, Any], srv: FakeServer) -> Any:
            if req.get("method") == "agent.prompt":
                fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
                prompt_futs.append(fut)
                if len(prompt_futs) == 2:
                    both_seen.set()
                return fut
            return srv.default_handle(req)

        server = FakeServer(handler)
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            pb = asyncio.create_task(s.stream("B"))
            pc = asyncio.create_task(s.stream("C"))
            await asyncio.wait_for(both_seen.wait(), timeout=2.0)

            server.emit_notification("event", ev(s.id, 1, "turn/started", {"turn_id": "tB"}, "tB"))
            prompt_futs.pop(0).set_result({"status": "queued", "input_id": "B"})
            hb = await pb
            prompt_futs.pop(0).set_result({"status": "queued", "input_id": "C"})
            await pc

            server.emit_notification("event", ev(s.id, 2, "item/started", {"item": {"message": {"input_id": "B"}}}, "tB"))
            server.emit_notification("event", ev(s.id, 3, "turn/completed", {"turn_id": "tB", "status": "completed"}, "tB"))

            seen = [item async for item in hb]
            self.assertEqual(
                [f"{e['type']}#{e['seq']}" for e in seen],
                ["turn/started#1", "item/started#2", "turn/completed#3"],
            )

    async def test_events_and_turn_after_close_finish_immediately(self) -> None:
        server = FakeServer()
        async with await Mare.from_transport(server) as mare:
            s = await mare.start_session()
            await s.close()
            # session.events() after session.close() finishes cleanly instead of hanging.
            seen = [item async for item in s.events()]
            self.assertEqual(seen, [])
            # session.turn(id) after session.close() raises TransportClosedError immediately.
            closed_turn = s.turn("turn-after-session-close")
            with self.assertRaises(TransportClosedError):
                async for _ in closed_turn:
                    pass
            with self.assertRaises(TransportClosedError):
                await closed_turn.wait()

        server2 = FakeServer()
        mare2 = await Mare.from_transport(server2)
        s2 = await mare2.start_session()
        await mare2.close()
        with self.assertRaises(TransportClosedError):
            async for _ in s2.events():
                pass
        closed_turn2 = s2.turn("turn-after-client-close")
        with self.assertRaises(TransportClosedError):
            async for _ in closed_turn2:
                pass
        with self.assertRaises(TransportClosedError):
            await closed_turn2.wait()


if __name__ == "__main__":
    unittest.main()
