"""Bidirectional JSON-RPC 2.0 peer with strict arrival-order dispatch."""

from __future__ import annotations

import asyncio
import inspect
import json
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from typing import Any

from ._transport import Transport, TransportCloseInfo
from .errors import (
    AuthError,
    BusyError,
    MareRpcError,
    TransportClosedError,
    UsageError,
    bound_error_message,
)

RequestId = str | int
NotificationHandler = Callable[[Any], None]
CallbackHandler = Callable[[Any, "CallbackContext"], Any]


@dataclass(slots=True)
class CallbackContext:
    """Per-invocation context passed to server-to-client callback handlers."""

    id: RequestId
    cancelled: asyncio.Event = field(default_factory=asyncio.Event)
    _on_cancel: list[Callable[[], None]] = field(default_factory=list, repr=False)

    def on_cancel(self, fn: Callable[[], None]) -> None:
        """Register a synchronous callback invoked when mare cancels this request."""
        if self.cancelled.is_set():
            fn()
            return
        self._on_cancel.append(fn)

    def _trigger_cancel(self) -> None:
        if self.cancelled.is_set():
            return
        self.cancelled.set()
        callbacks = self._on_cancel[:]
        self._on_cancel.clear()
        for fn in callbacks:
            try:
                fn()
            except Exception:
                pass


@dataclass(slots=True)
class _PendingRequest:
    future: asyncio.Future[Any]
    on_result: Callable[[Any], None] | None


@dataclass(slots=True)
class _InFlightCallback:
    ctx: CallbackContext
    task: asyncio.Task[None] | None = None
    finished: bool = False


def _sanitize_utf8(text: str) -> str:
    return text.encode("utf-8", errors="replace").decode("utf-8")


def _encode_frame(frame: dict[str, Any]) -> str:
    """Serialize a JSON-RPC frame strictly (reject NaN/Infinity, unencodable values, lone surrogates)."""
    try:
        payload = json.dumps(frame, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError) as exc:
        raise UsageError(f"cannot encode JSON-RPC message: {bound_error_message(exc)}") from exc
    try:
        payload.encode("utf-8")
    except UnicodeEncodeError as exc:
        raise UsageError(
            f"cannot encode JSON-RPC message as UTF-8: {bound_error_message(exc)}"
        ) from exc
    return payload


def _is_request_id(value: Any) -> bool:
    return (isinstance(value, str)) or (isinstance(value, int) and not isinstance(value, bool))


def _to_rpc_error(error: dict[str, Any]) -> MareRpcError:
    raw_code = error.get("code")
    code = raw_code if isinstance(raw_code, int) and not isinstance(raw_code, bool) else -32603
    raw_message = error.get("message")
    message = raw_message if isinstance(raw_message, str) else "RPC error"
    raw_data = error.get("data")
    envelope = raw_data if isinstance(raw_data, dict) else None
    raw_data_code = envelope.get("code") if envelope is not None else None
    data_code = raw_data_code if isinstance(raw_data_code, str) else "internal"
    inner_data = envelope["data"] if (envelope is not None and "data" in envelope) else raw_data
    if data_code == "busy":
        return BusyError(code, message, inner_data)
    return MareRpcError(code, data_code, message, inner_data)


class JsonRpcConnection:
    """JSON-RPC 2.0 connection over any `Transport`."""

    def __init__(
        self,
        transport: Transport,
        *,
        callback_timeout_ms: int | None = None,
        approval_timeout_ms: int | None = None,
    ) -> None:
        self._transport = transport
        self._callback_timeout_s = (
            max(0.0, callback_timeout_ms / 1000.0) if callback_timeout_ms is not None else None
        )
        self._approval_timeout_s = (
            max(0.0, approval_timeout_ms / 1000.0) if approval_timeout_ms is not None else None
        )
        self._loop = asyncio.get_running_loop()
        self._pending: dict[int, _PendingRequest] = {}
        self._notification_handlers: dict[str, list[NotificationHandler]] = {}
        self._callback_handlers: dict[str, CallbackHandler] = {}
        self._close_handlers: list[Callable[[TransportClosedError | AuthError], None]] = []
        self._in_flight_callbacks: dict[RequestId, _InFlightCallback] = {}
        self._background_tasks: set[asyncio.Task[None]] = set()
        self._queue: list[str] = []
        self._draining = False
        self._next_id = 1
        self._closed = False
        self._close_error: TransportClosedError | AuthError | None = None

        self._off_message = transport.on_message(self._on_message)
        self._off_close = transport.on_close(self._on_close)

    @property
    def is_closed(self) -> bool:
        return self._closed

    async def request(
        self,
        method: str,
        params: Any = None,
        *,
        on_result: Callable[[Any], None] | None = None,
    ) -> Any:
        """Send a JSON-RPC request and await its result.

        If cancelled, sends `$/cancel_request {id}` and re-raises `asyncio.CancelledError`.
        """
        if self._closed:
            raise self._close_error or TransportClosedError("transport is closed")

        req_id = self._next_id
        # Encode strictly before mutating pending state or writing to the transport.
        payload = _encode_frame(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": {} if params is None else params,
            }
        )
        self._next_id += 1
        fut: asyncio.Future[Any] = self._loop.create_future()
        self._pending[req_id] = _PendingRequest(future=fut, on_result=on_result)

        try:
            res = self._transport.send(payload)
            if inspect.isawaitable(res):
                await res
        except asyncio.CancelledError:
            self._pending.pop(req_id, None)
            self.notify("$/cancel_request", {"id": req_id})
            raise
        except Exception as exc:
            self._pending.pop(req_id, None)
            if isinstance(exc, TransportClosedError):
                raise
            raise TransportClosedError(
                f'failed to send "{method}": {bound_error_message(exc)}',
                cause=exc,
            ) from exc

        try:
            return await fut
        except asyncio.CancelledError:
            entry = self._pending.pop(req_id, None)
            if entry is not None:
                self.notify("$/cancel_request", {"id": req_id})
            raise

    def notify(self, method: str, params: Any = None) -> None:
        """Send a best-effort JSON-RPC notification."""
        if self._closed:
            return
        payload = _encode_frame(
            {
                "jsonrpc": "2.0",
                "method": method,
                "params": {} if params is None else params,
            }
        )
        self._send_raw_line(payload)

    def notify_raw(self, payload: str) -> None:
        """Send an already-encoded best-effort JSON-RPC notification frame."""
        if self._closed:
            return
        self._send_raw_line(payload)

    def on(self, method: str, handler: NotificationHandler) -> Callable[[], None]:
        """Subscribe to incoming notifications for `method`; returns an unsubscribe function."""
        handlers = self._notification_handlers.setdefault(method, [])
        handlers.append(handler)

        def off() -> None:
            current = self._notification_handlers.get(method)
            if current is None:
                return
            try:
                current.remove(handler)
            except ValueError:
                pass
            if not current:
                self._notification_handlers.pop(method, None)

        return off

    def set_callback_handler(self, method: str, handler: CallbackHandler | None) -> None:
        """Install or clear the handler for a server-to-client request method."""
        if handler is None:
            self._callback_handlers.pop(method, None)
        else:
            self._callback_handlers[method] = handler

    def on_close(
        self, handler: Callable[[TransportClosedError | AuthError], None]
    ) -> Callable[[], None]:
        """Register a listener invoked once when the connection closes."""
        self._close_handlers.append(handler)

        def off() -> None:
            try:
                self._close_handlers.remove(handler)
            except ValueError:
                pass

        return off

    def mark_closed(self, reason: str = "connection closed") -> None:
        self._fail_closed(TransportClosedError(reason))

    async def dispose(self) -> None:
        """Fail pending requests, cancel in-flight callbacks, and wait for callback tasks."""
        self.mark_closed("connection closed")
        self._off_message()
        self._off_close()
        self._notification_handlers.clear()
        self._callback_handlers.clear()
        self._close_handlers.clear()
        tasks = list(self._background_tasks)
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.wait(tasks, timeout=0.5)

    def _on_message(self, line: str) -> None:
        self._queue.append(line)
        self._drain()

    def _on_close(self, info: TransportCloseInfo) -> None:
        self._fail_closed(self._build_close_error(info))

    def _build_close_error(self, info: TransportCloseInfo) -> TransportClosedError | AuthError:
        if isinstance(info.error, AuthError):
            return info.error
        if info.error is not None:
            message = f"transport closed: {bound_error_message(info.error)}"
        elif info.reason:
            message = f"transport closed: {info.reason}"
        else:
            message = "transport closed"
        return TransportClosedError(
            message,
            stderr_tail=info.stderr_tail,
            exit_code=info.exit_code,
            signal=info.signal,
            cause=info.error,
        )

    def _fail_closed(self, err: TransportClosedError | AuthError) -> None:
        if self._closed:
            return
        self._closed = True
        self._close_error = err
        self._queue.clear()
        pending = list(self._pending.values())
        self._pending.clear()
        for entry in pending:
            if not entry.future.done():
                entry.future.set_exception(err)
        callbacks = list(self._in_flight_callbacks.values())
        self._in_flight_callbacks.clear()
        for cb in callbacks:
            cb.finished = True
            cb.ctx._trigger_cancel()
            if cb.task is not None and not cb.task.done():
                cb.task.cancel()
        handlers = list(self._close_handlers)
        self._close_handlers.clear()
        for handler in handlers:
            try:
                handler(err)
            except Exception as exc:
                self._loop.call_exception_handler(
                    {"message": "unhandled exception in connection close handler", "exception": exc}
                )

    def _drain(self) -> None:
        if self._draining:
            return
        self._draining = True
        try:
            while self._queue and not self._closed:
                line = self._queue.pop(0)
                self._handle_line(line)
        finally:
            self._draining = False

    def _handle_line(self, line: str) -> None:
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError:
            self._fail_closed(TransportClosedError("received malformed JSON-RPC message"))
            self._spawn_close_transport()
            return
        if not isinstance(parsed, dict):
            self._fail_closed(TransportClosedError("received invalid JSON-RPC frame"))
            self._spawn_close_transport()
            return

        method = parsed.get("method")
        msg_id = parsed.get("id")
        has_method = isinstance(method, str)
        has_id = _is_request_id(msg_id)

        if has_method and has_id:
            self._handle_callback(msg_id, method, parsed.get("params"))
            return
        if has_method:
            self._handle_notification(method, parsed.get("params"))
            return
        if has_id and isinstance(msg_id, int) and not isinstance(msg_id, bool):
            self._handle_response(msg_id, parsed)

    def _handle_response(self, req_id: int, msg: dict[str, Any]) -> None:
        entry = self._pending.pop(req_id, None)
        if entry is None or entry.future.done():
            return
        if "error" in msg and msg["error"] is not None:
            raw_error = msg["error"]
            err = _to_rpc_error(raw_error) if isinstance(raw_error, dict) else MareRpcError(-32603, "internal", "RPC error")
            entry.future.set_exception(err)
            return
        result = msg.get("result")
        if entry.on_result is not None:
            try:
                entry.on_result(result)
            except Exception as exc:
                entry.future.set_exception(exc)
                return
        entry.future.set_result(result)

    def _handle_notification(self, method: str, params: Any) -> None:
        if method == "$/cancel_request" and isinstance(params, dict):
            cancel_id = params.get("id")
            if _is_request_id(cancel_id):
                cb = self._in_flight_callbacks.pop(cancel_id, None)
                if cb is not None and not cb.finished:
                    cb.finished = True
                    cb.ctx._trigger_cancel()
                    if cb.task is not None and not cb.task.done():
                        cb.task.cancel()

        handlers = self._notification_handlers.get(method)
        if not handlers:
            return
        for handler in list(handlers):
            try:
                handler(params)
            except Exception as exc:
                self._loop.call_exception_handler(
                    {"message": f'unhandled exception in notification handler "{method}"', "exception": exc}
                )

    def _handle_callback(self, req_id: RequestId, method: str, params: Any) -> None:
        handler = self._callback_handlers.get(method)
        if handler is None:
            self._send_raw(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": f"method not found: {method}"},
                }
            )
            return

        ctx = CallbackContext(id=req_id)
        cb = _InFlightCallback(ctx=ctx)
        self._in_flight_callbacks[req_id] = cb
        timeout_s = (
            self._approval_timeout_s if method == "approval.request" else self._callback_timeout_s
        )

        task = self._loop.create_task(self._run_callback(req_id, method, params, handler, cb, timeout_s))
        cb.task = task
        self._track_task(task)

    async def _run_callback(
        self,
        req_id: RequestId,
        method: str,
        params: Any,
        handler: CallbackHandler,
        cb: _InFlightCallback,
        timeout_s: float | None,
    ) -> None:
        async def invoke() -> Any:
            outcome = handler(params, cb.ctx)
            if inspect.isawaitable(outcome):
                return await outcome
            return outcome

        cm: asyncio.Timeout | None = None
        try:
            if timeout_s is not None:
                async with asyncio.timeout(timeout_s) as cm:
                    result = await invoke()
            else:
                result = await invoke()
        except asyncio.CancelledError:
            self._finish_callback_cancelled(req_id, cb)
            return
        except TimeoutError as exc:
            if cm is not None and cm.expired():
                self._finish_callback_error(
                    req_id, cb, f'callback "{method}" timed out'
                )
                cb.ctx._trigger_cancel()
                return
            msg = bound_error_message(exc) or type(exc).__name__
            self._finish_callback_error(req_id, cb, msg)
            return
        except Exception as exc:
            msg = bound_error_message(exc) or type(exc).__name__
            self._finish_callback_error(req_id, cb, msg)
            return
        except BaseException as exc:
            detail = str(exc)
            msg = f"{type(exc).__name__}: {detail}" if detail else type(exc).__name__
            self._finish_callback_error(req_id, cb, bound_error_message(msg))
            return

        # Encode before claiming so an unencodable result answers with an error instead of hanging.
        try:
            payload = _encode_frame({"jsonrpc": "2.0", "id": req_id, "result": result})
        except UsageError as exc:
            self._finish_callback_error(
                req_id, cb, f'callback "{method}" result invalid: {bound_error_message(exc)}'
            )
            return

        if not self._claim_callback(req_id, cb):
            return
        self._send_raw_line(payload)

    def _claim_callback(self, req_id: RequestId, cb: _InFlightCallback) -> bool:
        if cb.finished or cb.ctx.cancelled.is_set() or self._closed:
            return False
        if self._in_flight_callbacks.get(req_id) is not cb:
            return False
        cb.finished = True
        self._in_flight_callbacks.pop(req_id, None)
        return True

    def _finish_callback_cancelled(self, req_id: RequestId, cb: _InFlightCallback) -> None:
        cb.finished = True
        if self._in_flight_callbacks.get(req_id) is cb:
            self._in_flight_callbacks.pop(req_id, None)

    def _finish_callback_error(self, req_id: RequestId, cb: _InFlightCallback, message: str) -> None:
        if not self._claim_callback(req_id, cb):
            return
        safe_message = _sanitize_utf8(message)
        self._send_raw(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32603, "message": safe_message},
            }
        )

    def _send_raw(self, frame: dict[str, Any]) -> None:
        if self._closed:
            return
        self._send_raw_line(_encode_frame(frame))

    def _send_raw_line(self, payload: str) -> None:
        if self._closed:
            return
        try:
            res = self._transport.send(payload)
            if inspect.isawaitable(res):
                self._track_task(self._loop.create_task(self._await_best_effort(res)))
        except Exception:
            # Best-effort frame once transport closes.
            return

    @staticmethod
    async def _await_best_effort(awaitable: Awaitable[Any]) -> None:
        try:
            await awaitable
        except Exception:
            return

    def _spawn_close_transport(self) -> None:
        self._track_task(self._loop.create_task(self._await_best_effort(self._transport.close())))

    def _track_task(self, task: asyncio.Task[None]) -> None:
        self._background_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._background_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)
