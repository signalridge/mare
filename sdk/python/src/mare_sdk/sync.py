"""Synchronous facade driving the asyncio `mare_sdk` client on a private event-loop thread.

WARNING: A `mare_sdk.sync.Mare` client owns a background thread, pipes or a WebSocket,
and (for `spawn`) a child process handle. Do not share a live client across `os.fork()`
or `multiprocessing` with the `"fork"` start method; create a client inside each worker
process or use `"spawn"`.
"""

from __future__ import annotations

import asyncio
import atexit
import concurrent.futures
import ssl as ssl_mod
import threading
import time
import weakref
from collections.abc import AsyncIterator, Callable, Iterator, Mapping, Sequence
from typing import Any, Literal, TypeVar

from ._connection import NotificationHandler
from ._events import EventsFilter
from ._protocol_gen import (
    AgentCancelResult,
    AgentSteerResult,
    AgentWaitResult,
    EmptyResult,
    PermissionsSetResult,
    ServerInfo,
    SessionArchiveResult,
    SessionCloseResult,
    SessionDeleteResult,
    SessionListParams,
    SessionListResult,
    SessionUnarchiveResult,
)
from ._transport import DEFAULT_KILL_TIMEOUT_MS, DEFAULT_SHUTDOWN_TIMEOUT_MS, Transport
from ._websocket import (
    DEFAULT_MAX_WS_BUFFERED_BYTES,
    DEFAULT_MAX_WS_MESSAGE_BYTES,
    DEFAULT_WS_CONNECT_TIMEOUT_MS,
    WebSocketAuthTransport,
    WebSocketFactory,
)
from .client import (
    ClientInfo,
    ElicitationHandler,
    UiHandler,
    UiHandlers,
)
from .client import (
    Mare as AsyncMare,
)
from .errors import UsageError
from .registrations import (
    HookHandler,
    ToolExposure,
    ToolHandler,
    ToolSideEffect,
)
from .registrations import (
    Registration as AsyncRegistration,
)
from .session import ApprovalHandler, TurnResult
from .session import Session as AsyncSession
from .turn import SessionEvent, TurnEvent
from .turn import TurnHandle as AsyncTurnHandle

_T = TypeVar("_T")
_INTERRUPT_POLL_S = 0.05
_INTERRUPT_SETTLE_TIMEOUT_S = 2.5
_CLOSE_JOIN_TIMEOUT_S = 5.0
_UNSET: Any = object()

_LIVE_CLIENTS: weakref.WeakSet[Mare] = weakref.WeakSet()
_LIVE_LOCK = threading.Lock()


def _close_live_clients_at_exit() -> None:
    with _LIVE_LOCK:
        clients = list(_LIVE_CLIENTS)
    for client in clients:
        try:
            client.close()
        except Exception:
            pass


atexit.register(_close_live_clients_at_exit)


class _LoopThread:
    """Private daemon thread running a dedicated asyncio event loop."""

    def __init__(self) -> None:
        self._loop: asyncio.AbstractEventLoop | None = None
        self._ready = threading.Event()
        self._stopped = threading.Event()
        self._lock = threading.Lock()
        self._closed = False
        self._thread = threading.Thread(
            target=self._main,
            name="mare-sdk-loop",
            daemon=True,
        )
        self._thread.start()
        self._ready.wait(timeout=5.0)
        if self._loop is None:
            raise RuntimeError("failed to start mare_sdk.sync event-loop thread")

    def _main(self) -> None:
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        self._loop = loop
        self._ready.set()
        try:
            loop.run_forever()
        finally:
            try:
                pending = [t for t in asyncio.all_tasks(loop) if not t.done()]
                for task in pending:
                    task.cancel()
                if pending:
                    loop.run_until_complete(asyncio.wait(pending, timeout=0.5))
                loop.run_until_complete(loop.shutdown_asyncgens())
                loop.run_until_complete(loop.shutdown_default_executor())
            except Exception:
                pass
            finally:
                asyncio.set_event_loop(None)
                loop.close()
                self._stopped.set()

    def _check_caller_thread(self) -> None:
        if threading.current_thread() is self._thread:
            raise UsageError(
                "cannot call mare_sdk.sync from inside a callback running on the SDK "
                "event-loop thread; use the async Mare client or run the call in another thread"
            )
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return
        raise UsageError(
            "mare_sdk.sync cannot be called from inside a running asyncio event loop; "
            "use the async mare_sdk API instead"
        )

    def run(self, coro: Any, *, timeout: float | None = None) -> Any:
        try:
            self._check_caller_thread()
        except BaseException:
            coro.close()
            raise
        with self._lock:
            loop = self._loop
            if self._closed or loop is None or loop.is_closed():
                coro.close()
                raise UsageError("mare_sdk.sync client is closed")
            task_holder: list[asyncio.Task[Any] | None] = [None]
            done_fut: concurrent.futures.Future[Any] = concurrent.futures.Future()

            def start() -> None:
                if done_fut.cancelled():
                    coro.close()
                    return
                task = loop.create_task(coro)
                task_holder[0] = task

                def on_done(finished: asyncio.Task[Any]) -> None:
                    if done_fut.done():
                        return
                    if finished.cancelled():
                        done_fut.cancel()
                        return
                    exc = finished.exception()
                    if exc is not None:
                        done_fut.set_exception(exc)
                    else:
                        done_fut.set_result(finished.result())

                task.add_done_callback(on_done)

            loop.call_soon_threadsafe(start)

        deadline = None if timeout is None else (time.monotonic() + timeout)
        try:
            while True:
                wait_slice = _INTERRUPT_POLL_S
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        self._cancel_and_settle(loop, task_holder, done_fut)
                        raise TimeoutError("mare_sdk.sync operation timed out")
                    wait_slice = min(wait_slice, remaining)
                try:
                    return done_fut.result(timeout=wait_slice)
                except concurrent.futures.TimeoutError:
                    continue
        except KeyboardInterrupt:
            self._cancel_and_settle(loop, task_holder, done_fut)
            raise

    @staticmethod
    def _cancel_and_settle(
        loop: asyncio.AbstractEventLoop,
        task_holder: list[asyncio.Task[Any] | None],
        done_fut: concurrent.futures.Future[Any],
    ) -> None:
        def cancel_task() -> None:
            task = task_holder[0]
            if task is not None and not task.done():
                task.cancel()
            elif not done_fut.done():
                done_fut.cancel()

        try:
            if not loop.is_closed():
                loop.call_soon_threadsafe(cancel_task)
        except RuntimeError:
            return
        try:
            done_fut.result(timeout=_INTERRUPT_SETTLE_TIMEOUT_S)
        except (
            concurrent.futures.TimeoutError,
            concurrent.futures.CancelledError,
            asyncio.CancelledError,
            Exception,
        ):
            pass

    def stop(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            loop = self._loop
        if loop is None:
            return
        if threading.current_thread() is self._thread:
            loop.call_soon(loop.stop)
            return
        try:
            if not loop.is_closed():
                loop.call_soon_threadsafe(loop.stop)
        except RuntimeError:
            pass
        self._thread.join(timeout=_CLOSE_JOIN_TIMEOUT_S)


class _SyncAsyncIterator(Iterator[_T]):
    """Synchronous iterator wrapper over an async iterator with early-close cleanup."""

    def __init__(self, loop_thread: _LoopThread, aiter: AsyncIterator[_T]) -> None:
        self._loop = loop_thread
        self._aiter = aiter
        self._closed = False

    def __iter__(self) -> _SyncAsyncIterator[_T]:
        return self

    def __next__(self) -> _T:
        if self._closed:
            raise StopIteration
        try:
            return self._loop.run(self._aiter.__anext__())  # type: ignore[no-any-return]
        except StopAsyncIteration:
            self._closed = True
            raise StopIteration from None
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        aclose = getattr(self._aiter, "aclose", None)
        if aclose is None:
            return
        try:
            self._loop.run(aclose(), timeout=1.0)
        except (UsageError, TimeoutError, Exception):
            pass

    def __enter__(self) -> _SyncAsyncIterator[_T]:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        self.close()

    def __del__(self) -> None:
        # Best-effort detach if caller stopped iterating early without calling close().
        if self._closed:
            return
        try:
            loop = self._loop._loop
            if loop is not None and not loop.is_closed():
                aclose = getattr(self._aiter, "aclose", None)
                if aclose is not None:

                    def schedule() -> None:
                        task = loop.create_task(aclose())
                        task.add_done_callback(lambda t: None if t.cancelled() else t.exception())

                    loop.call_soon_threadsafe(schedule)
        except Exception:
            pass


class Registration:
    """Synchronous handle for a host tool or hook registration."""

    def __init__(self, loop_thread: _LoopThread, inner: AsyncRegistration) -> None:
        self._loop = loop_thread
        self._inner = inner

    @property
    def id(self) -> str:
        return self._inner.id

    def release(self) -> None:
        self._loop.run(self._inner.release())

    def __enter__(self) -> Registration:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        self.release()


class TurnHandle:
    """Synchronous single-reader iterable and control handle for one turn."""

    def __init__(self, loop_thread: _LoopThread, inner: AsyncTurnHandle) -> None:
        self._loop = loop_thread
        self._inner = inner

    @property
    def turn_id(self) -> str | None:
        return self._inner.turn_id

    @property
    def input_id(self) -> str | None:
        return self._inner.input_id

    @property
    def complete(self) -> bool:
        return self._inner.complete

    @property
    def ended(self) -> bool:
        return self._inner.ended

    @property
    def status(self) -> Literal["queued", "running", "ended"]:
        return self._inner.status

    def steer(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        request_id: str | None = None,
        client_id: str | None = None,
        source: str | None = None,
    ) -> AgentSteerResult:
        return self._loop.run(  # type: ignore[no-any-return]
            self._inner.steer(
                prompt,
                request_id=request_id,
                client_id=client_id,
                source=source,
            )
        )

    def cancel(
        self,
        *,
        halt: bool = False,
        clear_queue: bool | None = None,
        reason: str | None = None,
        request_id: str | None = None,
    ) -> AgentCancelResult:
        return self._loop.run(  # type: ignore[no-any-return]
            self._inner.cancel(
                halt=halt,
                clear_queue=clear_queue,
                reason=reason,
                request_id=request_id,
            )
        )

    def wait(self, *, timeout_ms: int | None = None) -> AgentWaitResult:
        return self._loop.run(self._inner.wait(timeout_ms=timeout_ms))  # type: ignore[no-any-return]

    def __iter__(self) -> _SyncAsyncIterator[TurnEvent]:
        aiter = self._loop.run(_call_sync(self._inner.__aiter__))
        return _SyncAsyncIterator(self._loop, aiter)


class Session:
    """Synchronous wrapper for a live mare session."""

    def __init__(self, loop_thread: _LoopThread, inner: AsyncSession) -> None:
        self._loop = loop_thread
        self._inner = inner

    @property
    def id(self) -> str:
        return self._inner.id

    @property
    def epoch(self) -> str:
        return self._inner.epoch

    @property
    def snapshot(self) -> Any:
        return self._inner.snapshot

    @property
    def is_closed(self) -> bool:
        return self._inner.is_closed

    def on_approval(self, handler: ApprovalHandler | None) -> None:
        self._loop.run(_call_sync(lambda: self._inner.on_approval(handler)))

    def turn(self, turn_id: str, *, max_buffer: int | None = None) -> TurnHandle:
        return TurnHandle(self._loop, self._inner.turn(turn_id, max_buffer=max_buffer))

    def events(self, *, max_buffer: int | None = None) -> _SyncAsyncIterator[SessionEvent]:
        aiter = self._loop.run(_call_sync(lambda: self._inner.events(max_buffer=max_buffer)))
        return _SyncAsyncIterator(self._loop, aiter)

    def run(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        output_schema: dict[str, Any] | None = None,
        parse: Callable[[Any], Any] | None = None,
        request_id: str | None = None,
        effort: str | None = None,
    ) -> TurnResult:
        return self._loop.run(  # type: ignore[no-any-return]
            self._inner.run(
                prompt,
                output_schema=output_schema,
                parse=parse,
                request_id=request_id,
                effort=effort,
            )
        )

    def stream(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        when_busy: Literal["queue", "reject"] = "queue",
        output_schema: dict[str, Any] | None = None,
        effort: str | None = None,
        request_id: str | None = None,
        max_buffer: int | None = None,
    ) -> TurnHandle:
        handle = self._loop.run(
            self._inner.stream(
                prompt,
                when_busy=when_busy,
                output_schema=output_schema,
                effort=effort,
                request_id=request_id,
                max_buffer=max_buffer,
            )
        )
        return TurnHandle(self._loop, handle)

    def steer(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        expected_turn_id: str | None = None,
        request_id: str | None = None,
        client_id: str | None = None,
        source: str | None = None,
    ) -> AgentSteerResult:
        return self._loop.run(  # type: ignore[no-any-return]
            self._inner.steer(
                prompt,
                expected_turn_id=expected_turn_id,
                request_id=request_id,
                client_id=client_id,
                source=source,
            )
        )

    def cancel(
        self,
        *,
        turn_id: str | None = None,
        halt: bool = False,
        clear_queue: bool | None = None,
        reason: str | None = None,
        request_id: str | None = None,
    ) -> AgentCancelResult:
        return self._loop.run(  # type: ignore[no-any-return]
            self._inner.cancel(
                turn_id=turn_id,
                halt=halt,
                clear_queue=clear_queue,
                reason=reason,
                request_id=request_id,
            )
        )

    def set_options(self, values: Mapping[str, Any]) -> EmptyResult:
        return self._loop.run(self._inner.set_options(values))  # type: ignore[no-any-return]

    def set_permission(self, name: str, *, confirm: bool | None = None) -> PermissionsSetResult:
        return self._loop.run(self._inner.set_permission(name, confirm=confirm))  # type: ignore[no-any-return]

    def tool(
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
        max_progress_updates: int | None = None,
    ) -> Registration:
        reg = self._loop.run(
            self._inner.tool(
                name=name,
                description=description,
                parameters=parameters,
                execute=execute,
                side_effect=side_effect,
                replace=replace,
                idempotent=idempotent,
                concurrency_safe=concurrency_safe,
                exposure=exposure,
                guidelines=guidelines,
                snippet=snippet,
                timeout_ms=timeout_ms,
                max_progress_updates=max_progress_updates,
            )
        )
        return Registration(self._loop, reg)

    def hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
    ) -> Registration:
        reg = self._loop.run(
            self._inner.hook(
                event,
                handler,
                prepend=prepend,
                timeout_ms=timeout_ms,
            )
        )
        return Registration(self._loop, reg)

    def close(self, *, if_unused: bool | None = None) -> SessionCloseResult:
        return self._loop.run(self._inner.close(if_unused=if_unused))  # type: ignore[no-any-return]


class Mare:
    """Synchronous client facade driving the async `mare_sdk.Mare` on a private loop thread."""

    def __init__(self, loop_thread: _LoopThread, inner: AsyncMare) -> None:
        self._loop = loop_thread
        self._inner = inner
        self._close_lock = threading.Lock()
        self._closed = False
        with _LIVE_LOCK:
            _LIVE_CLIENTS.add(self)

    @classmethod
    def spawn(
        cls,
        *,
        mare_bin: str | None = None,
        cwd: str | None = None,
        home: str | None = None,
        env: Mapping[str, str] | None = None,
        args: Sequence[str] | None = None,
        model: str | None = None,
        permission: str | None = None,
        approval_policy: str | None = None,
        trust: bool | None = None,
        persist: bool | None = None,
        set_options: Mapping[str, str] | None = None,
        events: EventsFilter | None = None,
        client_info: ClientInfo | None = None,
        callback_timeout_ms: int | None = None,
        approval_timeout_ms: int | None = None,
        shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS,
        kill_timeout_ms: int = DEFAULT_KILL_TIMEOUT_MS,
        on_approval: ApprovalHandler | None = None,
        on_elicitation: ElicitationHandler | None = None,
        ui: UiHandlers | None = None,
    ) -> Mare:
        """Spawn `mare --rpc` over stdio and return a synchronous `Mare` client."""
        _ensure_no_running_loop()
        loop_thread = _LoopThread()
        try:
            inner = loop_thread.run(
                AsyncMare.spawn(
                    mare_bin=mare_bin,
                    cwd=cwd,
                    home=home,
                    env=env,
                    args=args,
                    model=model,
                    permission=permission,
                    approval_policy=approval_policy,
                    trust=trust,
                    persist=persist,
                    set_options=set_options,
                    events=events,
                    client_info=client_info,
                    callback_timeout_ms=callback_timeout_ms,
                    approval_timeout_ms=approval_timeout_ms,
                    shutdown_timeout_ms=shutdown_timeout_ms,
                    kill_timeout_ms=kill_timeout_ms,
                    on_approval=on_approval,
                    on_elicitation=on_elicitation,
                    ui=ui,
                )
            )
            return cls(loop_thread, inner)
        except BaseException:
            loop_thread.stop()
            raise

    @classmethod
    def connect(
        cls,
        *,
        url: str,
        token: str | None = None,
        token_file: str | None = None,
        socket_factory: WebSocketFactory | None = None,
        connect_timeout_ms: int | float = DEFAULT_WS_CONNECT_TIMEOUT_MS,
        max_message_bytes: int = DEFAULT_MAX_WS_MESSAGE_BYTES,
        max_buffered_bytes: int = DEFAULT_MAX_WS_BUFFERED_BYTES,
        headers: Mapping[str, str] | None = None,
        auth_transport: WebSocketAuthTransport = "auto",
        proxy: str | bool | None = None,
        ssl: ssl_mod.SSLContext | bool | None = None,
        events: EventsFilter | None = None,
        client_info: ClientInfo | None = None,
        callback_timeout_ms: int | None = None,
        approval_timeout_ms: int | None = None,
        shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS,
        on_approval: ApprovalHandler | None = None,
        on_elicitation: ElicitationHandler | None = None,
        ui: UiHandlers | None = None,
    ) -> Mare:
        """Connect to `mare --web` over WebSocket (`mare-sdk[ws]`) synchronously."""
        _ensure_no_running_loop()
        loop_thread = _LoopThread()
        try:
            inner = loop_thread.run(
                AsyncMare.connect(
                    url=url,
                    token=token,
                    token_file=token_file,
                    socket_factory=socket_factory,
                    connect_timeout_ms=connect_timeout_ms,
                    max_message_bytes=max_message_bytes,
                    max_buffered_bytes=max_buffered_bytes,
                    headers=headers,
                    auth_transport=auth_transport,
                    proxy=proxy,
                    ssl=ssl,
                    events=events,
                    client_info=client_info,
                    callback_timeout_ms=callback_timeout_ms,
                    approval_timeout_ms=approval_timeout_ms,
                    shutdown_timeout_ms=shutdown_timeout_ms,
                    on_approval=on_approval,
                    on_elicitation=on_elicitation,
                    ui=ui,
                )
            )
            return cls(loop_thread, inner)
        except BaseException:
            loop_thread.stop()
            raise

    @classmethod
    def from_transport(
        cls,
        transport_factory: Callable[[], Transport] | Transport,
        *,
        events: EventsFilter | None = None,
        client_info: ClientInfo | None = None,
        callback_timeout_ms: int | None = None,
        approval_timeout_ms: int | None = None,
        shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS,
        on_approval: ApprovalHandler | None = None,
        on_elicitation: ElicitationHandler | None = None,
        ui: UiHandlers | None = None,
    ) -> Mare:
        """Initialize a synchronous `Mare` client over a custom transport.

        Prefer passing a zero-arg `transport_factory` callable so the transport is
        constructed on the private event-loop thread.
        """
        _ensure_no_running_loop()
        loop_thread = _LoopThread()
        try:

            async def init() -> AsyncMare:
                transport = transport_factory() if callable(transport_factory) else transport_factory
                return await AsyncMare.from_transport(
                    transport,
                    events=events,
                    client_info=client_info,
                    callback_timeout_ms=callback_timeout_ms,
                    approval_timeout_ms=approval_timeout_ms,
                    shutdown_timeout_ms=shutdown_timeout_ms,
                    on_approval=on_approval,
                    on_elicitation=on_elicitation,
                    ui=ui,
                )

            inner = loop_thread.run(init())
            return cls(loop_thread, inner)
        except BaseException:
            loop_thread.stop()
            raise

    def __enter__(self) -> Mare:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        self.close()

    @property
    def server(self) -> ServerInfo:
        return self._inner.server

    @property
    def protocol_version(self) -> str:
        return self._inner.protocol_version

    @property
    def startup_session(self) -> Session | None:
        s = self._inner.startup_session
        return Session(self._loop, s) if s is not None else None

    def supports(self, method: str) -> bool:
        return self._inner.supports(method)

    def call(self, method: str, params: Any = None) -> Any:
        return self._loop.run(self._inner.call(method, params))

    def on(self, method: str, handler: NotificationHandler) -> Callable[[], None]:
        off = self._loop.run(_call_sync(lambda: self._inner.on(method, handler)))

        def unsubscribe() -> None:
            try:
                self._loop.run(_call_sync(off))
            except UsageError:
                pass

        return unsubscribe

    def on_approval(self, handler: ApprovalHandler | None) -> None:
        self._loop._check_caller_thread()
        self._loop.run(_call_sync(lambda: self._inner.on_approval(handler)))

    def on_elicitation(self, handler: ElicitationHandler | None) -> None:
        self._loop._check_caller_thread()
        self._loop.run(_call_sync(lambda: self._inner.on_elicitation(handler)))

    def ui(
        self,
        handlers: UiHandlers | None = None,
        *,
        select: UiHandler | None = _UNSET,
        input: UiHandler | None = _UNSET,
        confirm: UiHandler | None = _UNSET,
        editor: UiHandler | None = _UNSET,
        questions: UiHandler | None = _UNSET,
    ) -> None:
        self._loop._check_caller_thread()
        self._loop.run(
            _call_sync(
                lambda: self._inner.ui(
                    handlers,
                    select=select,
                    input=input,
                    confirm=confirm,
                    editor=editor,
                    questions=questions,
                )
            )
        )

    def tool(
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
        session: Session | None = None,
        max_progress_updates: int | None = None,
    ) -> Registration:
        reg = self._loop.run(
            self._inner.tool(
                name=name,
                description=description,
                parameters=parameters,
                execute=execute,
                side_effect=side_effect,
                replace=replace,
                idempotent=idempotent,
                concurrency_safe=concurrency_safe,
                exposure=exposure,
                guidelines=guidelines,
                snippet=snippet,
                timeout_ms=timeout_ms,
                session=session._inner if session is not None else None,
                max_progress_updates=max_progress_updates,
            )
        )
        return Registration(self._loop, reg)

    def hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
        session: Session | None = None,
    ) -> Registration:
        reg = self._loop.run(
            self._inner.hook(
                event,
                handler,
                prepend=prepend,
                timeout_ms=timeout_ms,
                session=session._inner if session is not None else None,
            )
        )
        return Registration(self._loop, reg)

    def start_session(
        self,
        *,
        cwd: str | None = None,
        name: str | None = None,
        request_id: str | None = None,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        session = self._loop.run(
            self._inner.start_session(
                cwd=cwd,
                name=name,
                request_id=request_id,
                on_approval=on_approval,
            )
        )
        return Session(self._loop, session)

    def resume_session(
        self,
        session_id: str,
        *,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        session = self._loop.run(
            self._inner.resume_session(session_id, on_approval=on_approval)
        )
        return Session(self._loop, session)

    def fork_session(
        self,
        session_id: str,
        *,
        before_item_id: str | None = None,
        name: str | None = None,
        request_id: str | None = None,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        session = self._loop.run(
            self._inner.fork_session(
                session_id,
                before_item_id=before_item_id,
                name=name,
                request_id=request_id,
                on_approval=on_approval,
            )
        )
        return Session(self._loop, session)

    def list_sessions(
        self, params: SessionListParams | Mapping[str, Any] | None = None
    ) -> SessionListResult:
        return self._loop.run(self._inner.list_sessions(params))  # type: ignore[no-any-return]

    def archive_session(self, session_id: str) -> SessionArchiveResult:
        return self._loop.run(self._inner.archive_session(session_id))  # type: ignore[no-any-return]

    def unarchive_session(self, session_id: str) -> SessionUnarchiveResult:
        return self._loop.run(self._inner.unarchive_session(session_id))  # type: ignore[no-any-return]

    def delete_session(self, session_id: str) -> SessionDeleteResult:
        """Irreversibly delete a closed session (no client confirmation guard)."""
        return self._loop.run(self._inner.delete_session(session_id))  # type: ignore[no-any-return]

    def close(self) -> None:
        """Shut down the connection, reap any child process, and stop the loop thread."""
        with self._close_lock:
            if self._closed:
                return
            self._closed = True
        with _LIVE_LOCK:
            _LIVE_CLIENTS.discard(self)
        try:
            if threading.current_thread() is not self._loop._thread:
                try:
                    self._loop.run(self._inner.close(), timeout=_CLOSE_JOIN_TIMEOUT_S)
                except (UsageError, TimeoutError, Exception):
                    pass
        finally:
            self._loop.stop()


def _ensure_no_running_loop() -> None:
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return
    raise UsageError(
        "mare_sdk.sync cannot be called from inside a running asyncio event loop; "
        "use the async mare_sdk API instead"
    )


async def _call_sync(fn: Callable[[], _T]) -> _T:
    return fn()


spawn = Mare.spawn
connect = Mare.connect
from_transport = Mare.from_transport

__all__ = [
    "Mare",
    "Registration",
    "Session",
    "TurnHandle",
    "connect",
    "from_transport",
    "spawn",
]
