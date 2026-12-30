"""Synchronous facade driving the asyncio `mare_sdk` client on a private event-loop thread.

Sync approval, elicitation, UI, hook, and tool handlers run on their own daemon threads so
they never stall the event loop (for example, `input()` in an approval handler lets other
threads call the client, keeps WebSocket keepalives running, and allows re-entrant calls
like `session.set_permission()`).

WARNING: A `mare_sdk.sync.Mare` client owns a background thread, pipes or a WebSocket,
and (for `spawn`) a child process handle. Do not share a live client across `os.fork()`
or `multiprocessing` with the `"fork"` start method; create a client inside each worker
process or use `"spawn"`.
"""

from __future__ import annotations

import atexit
import ssl as ssl_mod
import threading
import weakref
from collections.abc import Callable, Mapping, Sequence
from typing import Any, Literal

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
from ._sync_loop import (
    _CLOSE_JOIN_TIMEOUT_S,
    LoopThread,
    SyncAsyncIterator,
    call_sync,
    ensure_no_running_loop,
    wrap_sync_handler,
    wrap_ui_handlers,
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


class Registration:
    """Synchronous handle for a host tool or hook registration."""

    def __init__(self, loop_thread: LoopThread, inner: AsyncRegistration) -> None:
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

    def __init__(self, loop_thread: LoopThread, inner: AsyncTurnHandle) -> None:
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

    def __iter__(self) -> SyncAsyncIterator[TurnEvent]:
        aiter = self._loop.run(call_sync(self._inner.__aiter__))
        return SyncAsyncIterator(self._loop, aiter)


class Session:
    """Synchronous wrapper for a live mare session."""

    def __init__(self, loop_thread: LoopThread, inner: AsyncSession) -> None:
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
        wrapped = wrap_sync_handler(handler)
        self._loop.run(call_sync(lambda: self._inner.on_approval(wrapped)))

    def turn(self, turn_id: str, *, max_buffer: int | None = None) -> TurnHandle:
        inner = self._loop.run(call_sync(lambda: self._inner.turn(turn_id, max_buffer=max_buffer)))
        return TurnHandle(self._loop, inner)

    def events(self, *, max_buffer: int | None = None) -> SyncAsyncIterator[SessionEvent]:
        aiter = self._loop.run(call_sync(lambda: self._inner.events(max_buffer=max_buffer)))
        return SyncAsyncIterator(self._loop, aiter)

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
        wrapped = wrap_sync_handler(handler)
        assert wrapped is not None
        reg = self._loop.run(
            self._inner.hook(
                event,
                wrapped,
                prepend=prepend,
                timeout_ms=timeout_ms,
            )
        )
        return Registration(self._loop, reg)

    def close(self, *, if_unused: bool | None = None) -> SessionCloseResult:
        return self._loop.run(self._inner.close(if_unused=if_unused))  # type: ignore[no-any-return]


class Mare:
    """Synchronous client facade driving the async `mare_sdk.Mare` on a private loop thread."""

    def __init__(self, loop_thread: LoopThread, inner: AsyncMare) -> None:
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
        ensure_no_running_loop()
        loop_thread = LoopThread()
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
                    on_approval=wrap_sync_handler(on_approval),
                    on_elicitation=wrap_sync_handler(on_elicitation),
                    ui=wrap_ui_handlers(ui),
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
        ensure_no_running_loop()
        loop_thread = LoopThread()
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
                    on_approval=wrap_sync_handler(on_approval),
                    on_elicitation=wrap_sync_handler(on_elicitation),
                    ui=wrap_ui_handlers(ui),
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
        ensure_no_running_loop()
        loop_thread = LoopThread()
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
                    on_approval=wrap_sync_handler(on_approval),
                    on_elicitation=wrap_sync_handler(on_elicitation),
                    ui=wrap_ui_handlers(ui),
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
        off = self._loop.run(call_sync(lambda: self._inner.on(method, handler)))

        def unsubscribe() -> None:
            try:
                self._loop.run(call_sync(off))
            except UsageError:
                pass

        return unsubscribe

    def on_approval(self, handler: ApprovalHandler | None) -> None:
        wrapped = wrap_sync_handler(handler)
        self._loop.run(call_sync(lambda: self._inner.on_approval(wrapped)))

    def on_elicitation(self, handler: ElicitationHandler | None) -> None:
        wrapped = wrap_sync_handler(handler)
        self._loop.run(call_sync(lambda: self._inner.on_elicitation(wrapped)))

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
        wrapped_handlers = wrap_ui_handlers(handlers)
        w_select = _UNSET if select is _UNSET else wrap_sync_handler(select)
        w_input = _UNSET if input is _UNSET else wrap_sync_handler(input)
        w_confirm = _UNSET if confirm is _UNSET else wrap_sync_handler(confirm)
        w_editor = _UNSET if editor is _UNSET else wrap_sync_handler(editor)
        w_questions = _UNSET if questions is _UNSET else wrap_sync_handler(questions)
        self._loop.run(
            call_sync(
                lambda: self._inner.ui(
                    wrapped_handlers,
                    select=w_select,
                    input=w_input,
                    confirm=w_confirm,
                    editor=w_editor,
                    questions=w_questions,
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
        wrapped = wrap_sync_handler(handler)
        assert wrapped is not None
        reg = self._loop.run(
            self._inner.hook(
                event,
                wrapped,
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
                on_approval=wrap_sync_handler(on_approval),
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
            self._inner.resume_session(session_id, on_approval=wrap_sync_handler(on_approval))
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
                on_approval=wrap_sync_handler(on_approval),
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
            if threading.current_thread() is not self._loop.thread:
                try:
                    self._loop.run(self._inner.close(), timeout=_CLOSE_JOIN_TIMEOUT_S)
                except (UsageError, TimeoutError, Exception):
                    pass
        finally:
            self._loop.stop()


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
