"""Scripted in-memory JSON-RPC transport matching sdk/typescript/test/fake-server.ts."""

from __future__ import annotations

import asyncio
import inspect
import json
from collections.abc import Callable
from typing import Any

from mare_sdk import PROTOCOL_VERSION, TransportCloseInfo


class FakeServerError(Exception):
    """Error converted to a JSON-RPC error frame by `FakeServer`."""

    def __init__(
        self,
        message: str,
        *,
        rpc_code: int = -32000,
        data_code: str = "internal",
        data: Any = None,
    ) -> None:
        super().__init__(message)
        self.rpc_code = rpc_code
        self.data_code = data_code
        self.data = data


class FakeServer:
    """In-process scripted server implementing the SDK `Transport` protocol."""

    def __init__(
        self,
        handler: Callable[[dict[str, Any], FakeServer], Any] | None = None,
    ) -> None:
        self.received: list[dict[str, Any]] = []
        self.sent_after_close: list[str] = []
        self.close_calls = 0
        self.protocol_version = PROTOCOL_VERSION
        self.methods: list[str] = [
            "initialize",
            "shutdown",
            "events.subscribe",
            "connection.set_capabilities",
            "session.create",
            "session.load",
            "session.fork",
            "session.list",
            "session.archive",
            "session.unarchive",
            "session.delete",
            "session.close",
            "options.set",
            "permissions.set",
            "agent.prompt",
            "agent.steer",
            "agent.wait",
            "agent.cancel",
            "agent.delete_queued",
            "agent.list_messages",
            "agent.list_queue",
        ]
        self.startup_session: dict[str, Any] | None = None
        self.last_init_params: dict[str, Any] | None = None
        self.last_subscribe_params: dict[str, Any] | None = None

        self._handler = handler
        self._message_listeners: list[Callable[[str], None]] = []
        self._close_listeners: list[Callable[[TransportCloseInfo], None]] = []
        self._callback_waiters: dict[str | int, asyncio.Future[dict[str, Any]]] = {}
        self._bg_tasks: set[asyncio.Task[None]] = set()
        self._closed = False
        self._next_callback_id = 1000

    @property
    def is_closed(self) -> bool:
        return self._closed

    def set_handler(self, handler: Callable[[dict[str, Any], FakeServer], Any]) -> None:
        self._handler = handler

    def default_handle(self, req: dict[str, Any]) -> Any:
        method = req.get("method")
        params = req.get("params") or {}
        if method == "initialize":
            self.last_init_params = params
            caps = params.get("capabilities") or {
                "callbacks": False,
                "ui": False,
                "approvals": False,
                "elicitation": False,
            }
            out: dict[str, Any] = {
                "protocol_version": self.protocol_version,
                "server": {"name": "fake-mare", "version": "1.3.0"},
                "capabilities": {"methods": list(self.methods), "callbacks": caps},
            }
            if self.startup_session is not None:
                out["session"] = self.startup_session
            return out
        if method == "events.subscribe":
            self.last_subscribe_params = params
            return {"mode": "live", "session_epoch": "epoch-0", "seq": 1}
        if method == "connection.set_capabilities":
            return {"capabilities": params.get("capabilities")}
        if method == "shutdown":
            return {}
        if method == "session.create":
            return {
                "session_id": "sess-1",
                "session_epoch": "epoch-1",
                "cwd": "/tmp/fake",
                "loaded": True,
                "created_at_ms": 1,
                "updated_at_ms": 1,
            }
        if method == "session.load":
            return {
                "session_id": str(params.get("session_id") or "sess-1"),
                "session_epoch": "epoch-1",
                "cwd": "/tmp/fake",
                "loaded": True,
                "created_at_ms": 1,
                "updated_at_ms": 1,
            }
        if method in ("session.list", "agent.list_messages", "agent.list_queue"):
            return {"data": []}
        if method == "session.fork":
            return {
                "session_id": "sess-fork-1",
                "session_epoch": "epoch-fork-1",
                "cwd": "/tmp/fake",
                "loaded": True,
                "created_at_ms": 1,
                "updated_at_ms": 1,
            }
        if method in (
            "session.archive",
            "session.unarchive",
            "session.delete",
            "options.set",
            "agent.delete_queued",
        ):
            return {}
        if method == "session.close":
            return {"closed": True}
        if method == "permissions.set":
            name = str(params.get("name") or "read-only")
            return {
                "label": name,
                "partial": False,
                "policy_revision": 1,
                "preset": name,
                "capabilities": {
                    "read": True,
                    "write": False,
                    "exec": False,
                    "network": False,
                    "unconfined": False,
                },
            }
        if method == "agent.prompt":
            return {"status": "started", "turn_id": "turn-1"}
        if method == "agent.steer":
            return {"input_id": "steer-1"}
        if method == "agent.wait":
            return {
                "turn_id": str(params.get("turn_id") or "turn-1"),
                "status": "completed",
                "text": "hello from fake",
                "started_at_ms": 1,
                "completed_at_ms": 2,
                "termination_reason": "completed",
            }
        if method == "agent.cancel":
            return {"removed": [], "turn_id": params.get("turn_id")}
        raise FakeServerError(
            f"unknown method `{method}`",
            rpc_code=-32601,
            data_code="method_not_found",
        )

    def send(self, line: str) -> None:
        if self._closed:
            self.sent_after_close.append(line)
            return
        msg: dict[str, Any] = json.loads(line)
        self.received.append(msg)

        if "method" not in msg and "id" in msg:
            waiter = self._callback_waiters.pop(msg["id"], None)
            if waiter is not None and not waiter.done():
                waiter.set_result(msg)
            return

        if "method" in msg and "id" not in msg:
            return

        req_id = msg["id"]
        loop = asyncio.get_running_loop()
        task = loop.create_task(self._dispatch_request(req_id, msg))
        self._bg_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._bg_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    async def _dispatch_request(self, req_id: Any, msg: dict[str, Any]) -> None:
        try:
            handler = self._handler
            raw = self.default_handle(msg) if handler is None else handler(msg, self)
            if inspect.isawaitable(raw):
                result = await raw
            else:
                result = raw
        except asyncio.CancelledError:
            return
        except FakeServerError as exc:
            data: dict[str, Any] = {"code": exc.data_code}
            if exc.data is not None:
                data["data"] = exc.data
            self.emit_frame(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": exc.rpc_code, "message": str(exc), "data": data},
                }
            )
            return
        except Exception as exc:
            self.emit_frame(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": str(exc), "data": {"code": "internal"}},
                }
            )
            return
        self.emit_frame({"jsonrpc": "2.0", "id": req_id, "result": result})

    def on_message(self, listener: Callable[[str], None]) -> Callable[[], None]:
        self._message_listeners.append(listener)

        def off() -> None:
            try:
                self._message_listeners.remove(listener)
            except ValueError:
                pass

        return off

    def on_close(self, listener: Callable[[TransportCloseInfo], None]) -> Callable[[], None]:
        self._close_listeners.append(listener)

        def off() -> None:
            try:
                self._close_listeners.remove(listener)
            except ValueError:
                pass

        return off

    async def close(self) -> None:
        self.close_calls += 1
        self.disconnect("closed")
        tasks = list(self._bg_tasks)
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    def disconnect(self, reason: str = "disconnected") -> None:
        if self._closed:
            return
        self._closed = True
        waiters = list(self._callback_waiters.values())
        self._callback_waiters.clear()
        for waiter in waiters:
            if not waiter.done():
                waiter.set_exception(RuntimeError(reason))
        info = TransportCloseInfo(reason=reason)
        for listener in list(self._close_listeners):
            listener(info)

    def emit_frame(self, frame: dict[str, Any]) -> None:
        if self._closed:
            return
        line = json.dumps(frame, ensure_ascii=False)
        for listener in list(self._message_listeners):
            listener(line)

    def emit_raw_line(self, line: str) -> None:
        if self._closed:
            return
        for listener in list(self._message_listeners):
            listener(line)

    def emit_notification(self, method: str, params: dict[str, Any]) -> None:
        self.emit_frame({"jsonrpc": "2.0", "method": method, "params": params})

    def send_callback(
        self,
        method: str,
        params: dict[str, Any],
        req_id: str | int | None = None,
    ) -> tuple[str | int, asyncio.Future[dict[str, Any]]]:
        cid = self._next_callback_id if req_id is None else req_id
        if req_id is None:
            self._next_callback_id += 1
        fut: asyncio.Future[dict[str, Any]] = asyncio.get_running_loop().create_future()
        self._callback_waiters[cid] = fut
        self.emit_frame({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
        return cid, fut
