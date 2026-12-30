"""Host tool registration and runtime-mode hook subscriptions."""

from __future__ import annotations

import asyncio
import contextvars
import inspect
import json
import math
import threading
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any, Generic, Literal, Protocol, TypedDict, TypeGuard, TypeVar

from ._connection import CallbackContext, JsonRpcConnection, RequestId
from .errors import UnsupportedError, UsageError, bound_error_message

DEFAULT_MAX_PROGRESS_UPDATES = 1024
_DISPOSE_CANCEL_WAIT_S = 0.25

_T = TypeVar("_T")

ToolSideEffect = Literal["read", "write", "external"]
ToolExposure = Literal["direct", "deferred", "nested"]


class TextBlock(TypedDict):
    type: Literal["text"]
    text: str


class ImageBlock(TypedDict):
    type: Literal["image"]
    data: str
    mime: str


ToolResultBlock = TextBlock | ImageBlock


class ToolResult(TypedDict, total=False):
    content: str | list[ToolResultBlock]
    is_error: bool
    terminate: bool
    details: Any


class HookStop(Generic[_T]):
    """Marker returned from a `waterfall` hook to short-circuit remaining listeners."""

    __slots__ = ("value",)

    def __init__(self, value: _T) -> None:
        self.value = value

    def __repr__(self) -> str:
        return f"stop({self.value!r})"


def stop(value: _T) -> HookStop[_T]:
    """Mark a `waterfall` hook return value to short-circuit remaining listeners.

    Only allowed when the server dispatches the hook with runtime `mode == "waterfall"`.
    """
    return HookStop(value)


def is_hook_stop(value: Any) -> TypeGuard[HookStop[Any]]:
    return isinstance(value, HookStop)


class ToolExecutionContext:
    """Per-invocation context passed to a host tool's `execute` handler."""

    def __init__(
        self,
        *,
        cancelled: asyncio.Event,
        cancel_event: threading.Event,
        tool_call_id: str | None,
        session_id: str | None,
        idempotency_key: str | None,
        cwd: str | None,
        progress_fn: Callable[[Any], None],
        on_cancel_fn: Callable[[Callable[[], None]], None],
    ) -> None:
        self.cancelled = cancelled
        self.cancel_event = cancel_event
        self.tool_call_id = tool_call_id
        self.session_id = session_id
        self.idempotency_key = idempotency_key
        self.cwd = cwd
        self._progress_fn = progress_fn
        self._on_cancel_fn = on_cancel_fn

    @property
    def is_cancelled(self) -> bool:
        """Thread-safe cancellation check for both sync and async tool handlers."""
        return self.cancel_event.is_set()

    def on_cancel(self, fn: Callable[[], None]) -> None:
        """Register a callback invoked when this tool invocation is cancelled (thread-safe)."""
        self._on_cancel_fn(fn)

    def progress(self, partial: Any) -> None:
        """Stream a partial progress update (`callback.update`) for this invocation.

        Ignored after the call settles, is cancelled, or the connection closes.
        Capped at `max_progress_updates` (default 1024). Thread-safe.
        """
        self._progress_fn(partial)


@dataclass(slots=True)
class HookContext:
    """Per-invocation context passed to a hook handler."""

    cancelled: asyncio.Event
    event: str
    mode: str
    session_id: str | None = None
    turn_id: str | None = None
    tool_call_id: str | None = None
    caller_id: str | None = None
    _on_cancel_fn: Callable[[Callable[[], None]], None] = field(repr=False, default=lambda _fn: None)

    @property
    def is_cancelled(self) -> bool:
        return self.cancelled.is_set()

    def on_cancel(self, fn: Callable[[], None]) -> None:
        """Register a callback invoked when mare cancels this hook call."""
        self._on_cancel_fn(fn)


ToolHandler = Callable[[dict[str, Any], ToolExecutionContext], Any]
HookHandler = Callable[[list[Any], HookContext], Any]


class _HasSessionId(Protocol):
    id: str


class Registration:
    """Handle for a registered host tool or hook subscription."""

    def __init__(self, reg_id: str, release_fn: Callable[[], asyncio.Future[None] | Any]) -> None:
        self.id = reg_id
        self._release_fn = release_fn
        self._release_task: asyncio.Task[None] | None = None

    async def release(self) -> None:
        """Release this registration on the server; idempotent and safe to call concurrently."""
        if self._release_task is None:
            loop = asyncio.get_running_loop()
            self._release_task = loop.create_task(self._release_fn())
            self._release_task.add_done_callback(_consume_task_exception)
        await asyncio.shield(self._release_task)

    async def __aenter__(self) -> Registration:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        await self.release()


class RegistrationHost(Protocol):
    def supports(self, method: str) -> bool: ...

    async def flush_capabilities(self) -> None: ...

    def schedule_capability_sync(self) -> None: ...


def _consume_task_exception(task: asyncio.Task[Any]) -> None:
    if not task.cancelled():
        task.exception()


def _run_in_daemon_thread(
    loop: asyncio.AbstractEventLoop,
    fn: Callable[..., Any],
    *args: Any,
    thread_name: str = "mare-sdk-worker",
) -> asyncio.Future[Any]:
    """Run a sync callable on its own daemon thread with copied contextvars.

    Converts StopIteration to RuntimeError so Python 3.11 futures never hang the caller.
    """
    ctx = contextvars.copy_context()
    fut: asyncio.Future[Any] = loop.create_future()

    def target() -> None:
        try:
            result = ctx.run(fn, *args)
        except BaseException as exc:
            # Convert non-Exception BaseExceptions (SystemExit, KeyboardInterrupt) and
            # StopIteration (Python 3.11 Future bug) so they end only this call and never
            # kill the event-loop thread or hang callers.
            if isinstance(exc, Exception) and not isinstance(exc, StopIteration):
                err: BaseException = exc
            else:
                detail = str(exc)
                msg = f"{type(exc).__name__}: {detail}" if detail else type(exc).__name__
                err = RuntimeError(msg)

            def set_exc() -> None:
                if not fut.done():
                    fut.set_exception(err)

            try:
                loop.call_soon_threadsafe(set_exc)
            except RuntimeError:
                pass
        else:

            def set_res() -> None:
                if not fut.done():
                    fut.set_result(result)

            try:
                loop.call_soon_threadsafe(set_res)
            except RuntimeError:
                pass

    thread = threading.Thread(target=target, name=thread_name, daemon=True)
    thread.start()
    return fut


def _validate_positive_timeout_ms(timeout_ms: int | float | None) -> int | None:
    if timeout_ms is None:
        return None
    if (
        isinstance(timeout_ms, bool)
        or not isinstance(timeout_ms, (int, float))
        or not math.isfinite(timeout_ms)
        or timeout_ms < 1
    ):
        raise UsageError("timeout_ms must be a positive number")
    return int(timeout_ms)


def _validate_max_progress(max_progress_updates: int | None) -> int:
    if max_progress_updates is None:
        return DEFAULT_MAX_PROGRESS_UPDATES
    if (
        isinstance(max_progress_updates, bool)
        or not isinstance(max_progress_updates, int)
        or max_progress_updates < 0
    ):
        raise UsageError("max_progress_updates must be a non-negative integer")
    return max_progress_updates


def _check_json_utf8(value: Any) -> str:
    encoded = json.dumps(value, ensure_ascii=False, allow_nan=False)
    encoded.encode("utf-8")
    return encoded


def _is_tool_result_block(value: Any) -> bool:
    if not isinstance(value, dict):
        return False
    kind = value.get("type")
    if kind == "text":
        return isinstance(value.get("text"), str)
    if kind == "image":
        return isinstance(value.get("data"), str) and isinstance(value.get("mime"), str)
    return False


def _normalize_tool_result(value: Any) -> str | dict[str, Any]:
    if isinstance(value, str):
        try:
            value.encode("utf-8")
            return value
        except UnicodeEncodeError as exc:
            return {
                "content": f"tool returned non-serializable value: {bound_error_message(exc)}",
                "is_error": True,
            }
    if value is None:
        return {"content": ""}
    if isinstance(value, list) and all(_is_tool_result_block(item) for item in value):
        out_blocks: dict[str, Any] = {"content": value}
        try:
            _check_json_utf8(out_blocks)
            return out_blocks
        except (TypeError, ValueError, UnicodeEncodeError) as exc:
            return {
                "content": f"tool returned non-serializable value: {bound_error_message(exc)}",
                "is_error": True,
            }
    if isinstance(value, dict) and "content" in value:
        content = value["content"]
        if isinstance(content, str) or (
            isinstance(content, list) and all(_is_tool_result_block(item) for item in content)
        ):
            out: dict[str, Any] = {"content": content}
            if isinstance(value.get("is_error"), bool):
                out["is_error"] = value["is_error"]
            if isinstance(value.get("terminate"), bool):
                out["terminate"] = value["terminate"]
            if "details" in value:
                out["details"] = value["details"]
            try:
                _check_json_utf8(out)
                return out
            except (TypeError, ValueError, UnicodeEncodeError) as exc:
                return {
                    "content": f"tool returned non-serializable value: {bound_error_message(exc)}",
                    "is_error": True,
                }
    try:
        return {"content": _check_json_utf8(value)}
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        return {
            "content": f"tool returned non-serializable value: {bound_error_message(exc)}",
            "is_error": True,
        }


def shape_hook_answer(event: str, mode: Any, value: Any) -> Any:
    """Shape a hook handler's return value strictly from the runtime `mode`."""
    if not isinstance(mode, str) or not mode:
        raise UsageError(f'unknown hook mode "{mode}" for event "{event}"')
    if mode == "emit":
        if is_hook_stop(value):
            raise UsageError('stop() is only allowed in "waterfall" hooks, not "emit"')
        return None
    if mode in ("serial", "parallel", "policy"):
        if is_hook_stop(value):
            raise UsageError(f'stop() is only allowed in "waterfall" hooks, not "{mode}"')
        if value is None:
            return {}
        return {"value": value}
    if mode == "waterfall":
        if is_hook_stop(value):
            if value.value is None:
                raise UsageError("stop() in a waterfall hook requires a non-null value")
            return {"value": value.value}
        if value is None:
            return {"next": True}
        return {"next": True, "value": value}
    raise UsageError(f'unknown hook mode "{mode}" for event "{event}"')


class _CancelSignal:
    """Thread-safe cancellation trigger bridged to an asyncio.Event on the loop thread."""

    def __init__(self, loop: asyncio.AbstractEventLoop, loop_thread: threading.Thread) -> None:
        self._loop = loop
        self._loop_thread = loop_thread
        self.async_event = asyncio.Event()
        self.thread_event = threading.Event()
        self._lock = threading.Lock()
        self._callbacks: list[Callable[[], None]] = []

    def on_cancel(self, fn: Callable[[], None]) -> None:
        call_now = False
        with self._lock:
            if self.thread_event.is_set():
                call_now = True
            else:
                self._callbacks.append(fn)
        if call_now:
            try:
                fn()
            except Exception:
                pass

    def trigger(self) -> None:
        with self._lock:
            if self.thread_event.is_set():
                return
            self.thread_event.set()
            callbacks = self._callbacks[:]
            self._callbacks.clear()
        if threading.current_thread() is self._loop_thread:
            self.async_event.set()
        else:
            try:
                self._loop.call_soon_threadsafe(self.async_event.set)
            except RuntimeError:
                pass
        for fn in callbacks:
            try:
                fn()
            except Exception:
                pass


@dataclass(slots=True)
class _RegistrationEntry:
    id: str
    kind: Literal["tool", "hook"]
    session_id: str | None
    invoke: Callable[[dict[str, Any], RequestId, _CancelSignal], Any]
    in_flight: set[_CancelSignal] = field(default_factory=set)
    released: bool = False


@dataclass(slots=True, eq=False)
class _PendingHookEntry:
    event: str
    session_id: str | None
    handler: HookHandler
    in_flight: set[_CancelSignal] = field(default_factory=set)


@dataclass(slots=True)
class _ToolSpec:
    name: str
    execute: ToolHandler
    max_progress_updates: int
    timeout_ms: int | None


class RegistrationRegistry:
    """Tracks host tool and hook registrations and routes `callback.call` invocations."""

    def __init__(self, connection: JsonRpcConnection, host: RegistrationHost) -> None:
        self._connection = connection
        self._host = host
        self._loop = asyncio.get_running_loop()
        self._loop_thread = threading.current_thread()
        self._entries: dict[str, _RegistrationEntry] = {}
        self._pending_hooks: set[_PendingHookEntry] = set()
        self._pending_count = 0
        self._stray_tasks: set[asyncio.Task[Any]] = set()
        self._connection.set_callback_handler("callback.call", self._dispatch_callback_call)

    @property
    def wants_callbacks(self) -> bool:
        return bool(self._entries) or self._pending_count > 0

    async def register_tool(
        self,
        *,
        name: str,
        description: str,
        parameters: Mapping[str, Any],
        execute: ToolHandler,
        side_effect: ToolSideEffect | None = None,
        replace: bool | None = None,
        idempotent: bool | None = None,
        concurrency_safe: bool | None = None,
        exposure: ToolExposure | None = None,
        guidelines: Sequence[str] | None = None,
        snippet: str | None = None,
        timeout_ms: int | float | None = None,
        session: _HasSessionId | None = None,
        max_progress_updates: int | None = None,
    ) -> Registration:
        """Register a host tool with `tools.register` (`scope="session"` or `"all"`).

        WARNING: Host tools execute in this Python process outside mare's sandbox.
        """
        if not self._host.supports("tools.register"):
            raise UnsupportedError("tools.register")
        if not isinstance(parameters, Mapping):
            raise UsageError("parameters must be a dict/mapping representing a JSON schema")
        timeout_int = _validate_positive_timeout_ms(timeout_ms)
        max_progress = _validate_max_progress(max_progress_updates)

        params: dict[str, Any] = {
            "name": name,
            "description": description,
            "parameters": dict(parameters),
            "callbacks": ["execute"],
            "scope": "session" if session is not None else "all",
        }
        if session is not None:
            params["session_id"] = session.id
        if side_effect is not None:
            params["side_effect"] = side_effect
        if replace is not None:
            params["replace"] = replace
        if idempotent is not None:
            params["idempotent"] = idempotent
        if concurrency_safe is not None:
            params["concurrency_safe"] = concurrency_safe
        if exposure is not None:
            params["exposure"] = exposure
        if guidelines is not None:
            params["guidelines"] = list(guidelines)
        if snippet is not None:
            params["snippet"] = snippet
        if timeout_int is not None:
            params["timeout_ms"] = timeout_int

        spec = _ToolSpec(
            name=name,
            execute=execute,
            max_progress_updates=max_progress,
            timeout_ms=timeout_int,
        )

        def invoke(call: dict[str, Any], req_id: RequestId, sig: _CancelSignal) -> Any:
            return self._run_tool_call(spec, call, req_id, sig)

        self._pending_count += 1
        entry: _RegistrationEntry | None = None
        try:
            await self._host.flush_capabilities()

            def on_result(raw: Any) -> None:
                nonlocal entry
                reg_id = raw["registration_id"]
                entry = self._add_entry(
                    reg_id,
                    "tool",
                    session.id if session is not None else None,
                    invoke,
                )

            await self._connection.request("tools.register", params, on_result=on_result)
            assert entry is not None
            return self._make_handle(entry)
        finally:
            self._pending_count -= 1
            if entry is None:
                self._host.schedule_capability_sync()

    async def register_hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
        session: _HasSessionId | None = None,
    ) -> Registration:
        """Subscribe a hook handler with `hooks.subscribe`, shaping answers from runtime `mode`."""
        if not self._host.supports("hooks.subscribe"):
            raise UnsupportedError("hooks.subscribe")
        timeout_int = _validate_positive_timeout_ms(timeout_ms)

        params: dict[str, Any] = {
            "event": event,
            "callbacks": ["handle"],
            "scope": "session" if session is not None else "all",
        }
        session_id = session.id if session is not None else None
        if session_id is not None:
            params["session_id"] = session_id
        if prepend is not None:
            params["prepend"] = prepend
        if timeout_int is not None:
            params["timeout_ms"] = timeout_int

        pending = _PendingHookEntry(event=event, session_id=session_id, handler=handler)

        def invoke(call: dict[str, Any], req_id: RequestId, sig: _CancelSignal) -> Any:
            return self._run_hook_call(handler, call, sig)

        self._pending_count += 1
        self._pending_hooks.add(pending)
        entry: _RegistrationEntry | None = None
        try:
            await self._host.flush_capabilities()

            def on_result(raw: Any) -> None:
                nonlocal entry
                self._pending_hooks.discard(pending)
                reg_id = raw["registration_id"]
                entry = self._add_entry(
                    reg_id,
                    "hook",
                    session_id,
                    invoke,
                    in_flight=pending.in_flight,
                )

            await self._connection.request("hooks.subscribe", params, on_result=on_result)
            assert entry is not None
            return self._make_handle(entry)
        finally:
            self._pending_hooks.discard(pending)
            self._pending_count -= 1
            if entry is None:
                for sig in list(pending.in_flight):
                    sig.trigger()
                pending.in_flight.clear()
                self._host.schedule_capability_sync()

    def on_session_closed(self, session_id: str) -> None:
        removed = False
        for reg_id, entry in list(self._entries.items()):
            if entry.session_id == session_id:
                entry.released = True
                self._entries.pop(reg_id, None)
                self._abort_in_flight(entry)
                removed = True
        if removed:
            self._host.schedule_capability_sync()

    async def dispose(self) -> None:
        for entry in list(self._entries.values()):
            entry.released = True
            self._abort_in_flight(entry)
        self._entries.clear()
        for pending in list(self._pending_hooks):
            for sig in list(pending.in_flight):
                sig.trigger()
            pending.in_flight.clear()
        self._pending_hooks.clear()

        stray = [t for t in self._stray_tasks if not t.done()]
        for task in stray:
            task.cancel()
        if stray:
            await asyncio.wait(stray, timeout=_DISPOSE_CANCEL_WAIT_S)

    def _add_entry(
        self,
        reg_id: str,
        kind: Literal["tool", "hook"],
        session_id: str | None,
        invoke: Callable[[dict[str, Any], RequestId, _CancelSignal], Any],
        in_flight: set[_CancelSignal] | None = None,
    ) -> _RegistrationEntry:
        entry = _RegistrationEntry(
            id=reg_id,
            kind=kind,
            session_id=session_id,
            invoke=invoke,
            in_flight=in_flight if in_flight is not None else set(),
        )
        self._entries[reg_id] = entry
        return entry

    def _make_handle(self, entry: _RegistrationEntry) -> Registration:
        async def release() -> None:
            await self._release_entry(entry)

        return Registration(entry.id, release)

    async def _release_entry(self, entry: _RegistrationEntry) -> None:
        if entry.released and entry.id not in self._entries:
            return
        entry.released = True
        self._entries.pop(entry.id, None)
        self._abort_in_flight(entry)
        if not self._connection.is_closed and self._host.supports("registrations.release"):
            try:
                await self._connection.request(
                    "registrations.release",
                    {"registration_id": entry.id},
                )
            finally:
                self._host.schedule_capability_sync()
        else:
            self._host.schedule_capability_sync()

    @staticmethod
    def _abort_in_flight(entry: _RegistrationEntry) -> None:
        for sig in list(entry.in_flight):
            sig.trigger()
        entry.in_flight.clear()

    def _track_stray(self, task: asyncio.Task[Any]) -> None:
        self._stray_tasks.add(task)

        def done(finished: asyncio.Task[Any]) -> None:
            self._stray_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    async def _dispatch_callback_call(self, params: Any, ctx: CallbackContext) -> Any:
        if not isinstance(params, dict):
            raise UsageError("callback.call params must be an object")
        reg_id = params.get("registration_id")
        entry = self._entries.get(reg_id) if isinstance(reg_id, str) else None
        if entry is not None:
            if entry.released:
                raise UsageError(f'registration "{reg_id}" has been released')
            sig = _CancelSignal(self._loop, self._loop_thread)
            ctx.on_cancel(sig.trigger)
            entry.in_flight.add(sig)
            try:
                return await entry.invoke(params, ctx.id, sig)
            finally:
                entry.in_flight.discard(sig)

        # mare can invoke a newly attached hook before `hooks.subscribe` sends its RPC reply.
        # Match only when there is a single unambiguous pending subscription for that event/session.
        raw_args = params.get("arguments")
        if params.get("callback") == "handle" and isinstance(raw_args, dict):
            event = raw_args.get("event")
            call_session_id = params.get("session_id")
            matches = [
                p
                for p in self._pending_hooks
                if p.event == event
                and (p.session_id is None or p.session_id == call_session_id)
            ]
            if len(matches) == 1:
                pending = matches[0]
                sig = _CancelSignal(self._loop, self._loop_thread)
                ctx.on_cancel(sig.trigger)
                pending.in_flight.add(sig)
                try:
                    return await self._run_hook_call(pending.handler, params, sig)
                finally:
                    pending.in_flight.discard(sig)

        raise UsageError(f'unknown registration "{reg_id}"')

    async def _run_tool_call(
        self,
        spec: _ToolSpec,
        call: dict[str, Any],
        req_id: RequestId,
        sig: _CancelSignal,
    ) -> str | dict[str, Any]:
        raw_args = call.get("arguments") if isinstance(call.get("arguments"), dict) else {}
        tool_args = raw_args.get("args") if isinstance(raw_args.get("args"), dict) else {}
        call_ctx = raw_args.get("ctx") if isinstance(raw_args.get("ctx"), dict) else {}

        if sig.thread_event.is_set():
            return {"content": "tool call cancelled", "is_error": True}

        lock = threading.Lock()
        ended = False
        progress_sent = 0
        result_fut: asyncio.Future[str | dict[str, Any]] = self._loop.create_future()
        timer_handle: list[asyncio.TimerHandle | None] = [None]
        exec_task_ref: list[asyncio.Future[Any] | None] = [None]

        def finish(result: str | dict[str, Any], *, cancel_exec: bool = False) -> None:
            nonlocal ended
            with lock:
                if ended:
                    return
                ended = True
            handle = timer_handle[0]
            if handle is not None:
                handle.cancel()
                timer_handle[0] = None

            def resolve_on_loop() -> None:
                if not result_fut.done():
                    result_fut.set_result(result)
                if cancel_exec:
                    task = exec_task_ref[0]
                    if task is not None and not task.done():
                        task.cancel()

            if threading.current_thread() is self._loop_thread:
                resolve_on_loop()
            else:
                try:
                    self._loop.call_soon_threadsafe(resolve_on_loop)
                except RuntimeError:
                    pass

        def on_parent_cancel() -> None:
            finish({"content": "tool call cancelled", "is_error": True}, cancel_exec=True)

        sig.on_cancel(on_parent_cancel)

        def progress(partial: Any) -> None:
            nonlocal progress_sent
            with lock:
                if ended or sig.thread_event.is_set() or self._connection.is_closed:
                    return
                if progress_sent >= spec.max_progress_updates:
                    return
                progress_sent += 1
            # Encode/snapshot immediately on the caller thread so subsequent mutations
            # to `partial` do not alter the update sent on the event loop.
            try:
                payload = _check_json_utf8(
                    {
                        "jsonrpc": "2.0",
                        "method": "callback.update",
                        "params": {"id": req_id, "partial": partial},
                    }
                )
            except (TypeError, ValueError, UnicodeEncodeError):
                return

            def send_update() -> None:
                with lock:
                    if ended or sig.thread_event.is_set() or self._connection.is_closed:
                        return
                self._connection.notify_raw(payload)

            if threading.current_thread() is self._loop_thread:
                send_update()
            else:
                try:
                    self._loop.call_soon_threadsafe(send_update)
                except RuntimeError:
                    pass

        tool_call_id = call_ctx.get("tool_call_id")
        if not isinstance(tool_call_id, str):
            raw_tc = call.get("tool_call_id")
            tool_call_id = raw_tc if isinstance(raw_tc, str) else None
        raw_session_id = call.get("session_id")
        session_id = raw_session_id if isinstance(raw_session_id, str) else None
        raw_idem = call_ctx.get("idempotency_key")
        idempotency_key = raw_idem if isinstance(raw_idem, str) else None
        raw_cwd = call_ctx.get("cwd")
        cwd = raw_cwd if isinstance(raw_cwd, str) else None

        exec_ctx = ToolExecutionContext(
            cancelled=sig.async_event,
            cancel_event=sig.thread_event,
            tool_call_id=tool_call_id,
            session_id=session_id,
            idempotency_key=idempotency_key,
            cwd=cwd,
            progress_fn=progress,
            on_cancel_fn=sig.on_cancel,
        )

        if spec.timeout_ms is not None:
            timeout_s = spec.timeout_ms / 1000.0

            def on_timeout() -> None:
                finish(
                    {
                        "content": f'tool "{spec.name}" timed out after {spec.timeout_ms}ms',
                        "is_error": True,
                    },
                    cancel_exec=True,
                )
                sig.trigger()

            timer_handle[0] = self._loop.call_later(timeout_s, on_timeout)

        async def run_execute() -> Any:
            try:
                if inspect.iscoroutinefunction(spec.execute):
                    return await spec.execute(tool_args, exec_ctx)
                outcome = await _run_in_daemon_thread(
                    self._loop, spec.execute, tool_args, exec_ctx, thread_name="mare-sdk-tool"
                )
                if inspect.isawaitable(outcome):
                    return await outcome
                return outcome
            except asyncio.CancelledError:
                raise
            except BaseException as exc:
                if isinstance(exc, Exception):
                    raise
                detail = str(exc)
                msg = f"{type(exc).__name__}: {detail}" if detail else type(exc).__name__
                raise RuntimeError(msg) from None

        exec_task = self._loop.create_task(run_execute())
        exec_task_ref[0] = exec_task
        self._track_stray(exec_task)

        def on_exec_done(task: asyncio.Task[Any]) -> None:
            if task.cancelled():
                finish({"content": "tool call cancelled", "is_error": True})
                return
            exc = task.exception()
            if exc is not None:
                if isinstance(exc, asyncio.CancelledError):
                    finish({"content": "tool call cancelled", "is_error": True})
                else:
                    finish({"content": bound_error_message(exc), "is_error": True})
                return
            finish(_normalize_tool_result(task.result()))

        exec_task.add_done_callback(on_exec_done)

        try:
            return await result_fut
        except asyncio.CancelledError:
            finish({"content": "tool call cancelled", "is_error": True}, cancel_exec=True)
            sig.trigger()
            raise

    async def _run_hook_call(
        self,
        handler: HookHandler,
        call: dict[str, Any],
        sig: _CancelSignal,
    ) -> Any:
        raw_args = call.get("arguments")
        if not isinstance(raw_args, dict):
            raise UsageError("hook callback.call arguments must be an object")
        raw_event = raw_args.get("event")
        event = raw_event if isinstance(raw_event, str) else ""
        mode = raw_args.get("mode")
        args = raw_args.get("args") if isinstance(raw_args.get("args"), list) else []
        raw_session_id = call.get("session_id")
        raw_turn_id = call.get("turn_id")
        raw_tc_id = call.get("tool_call_id")
        raw_caller_id = call.get("caller_id")

        hook_ctx = HookContext(
            cancelled=sig.async_event,
            event=event,
            mode=mode if isinstance(mode, str) else str(mode),
            session_id=raw_session_id if isinstance(raw_session_id, str) else None,
            turn_id=raw_turn_id if isinstance(raw_turn_id, str) else None,
            tool_call_id=raw_tc_id if isinstance(raw_tc_id, str) else None,
            caller_id=raw_caller_id if isinstance(raw_caller_id, str) else None,
            _on_cancel_fn=sig.on_cancel,
        )
        outcome = handler(args, hook_ctx)
        if inspect.isawaitable(outcome):
            result = await outcome
        else:
            result = outcome
        return shape_hook_answer(event, mode, result)
