"""High-level `Mare` client managing handshake, subscriptions, sessions, and callbacks."""

from __future__ import annotations

import asyncio
import re
import ssl as ssl_mod
import time
import uuid
from collections.abc import Callable, Mapping, Sequence
from typing import Any, Literal, overload

from ._connection import CallbackContext, JsonRpcConnection, NotificationHandler
from ._events import EVENTS_SUBSCRIBE_RESERVED_MESSAGE, EventRouter, EventsFilter
from ._protocol_gen import (
    PROTOCOL_VERSION,
    AgentCancelParams,
    AgentCancelResult,
    AgentGetParams,
    AgentGetResult,
    AgentListMessagesParams,
    AgentListMessagesResult,
    AgentListQueueParams,
    AgentListQueueResult,
    AgentPromptParams,
    AgentPromptResult,
    AgentSteerParams,
    AgentSteerResult,
    AgentWaitParams,
    AgentWaitResult,
    ApprovalRequestParams,
    EmptyResult,
    EventsListResult,
    MareLiveSession,
    McpElicitationParams,
    OptionsSetParams,
    PermissionsSetParams,
    PermissionsSetResult,
    ServerInfo,
    SessionArchiveResult,
    SessionCloseParams,
    SessionCloseResult,
    SessionCreateParams,
    SessionDeleteResult,
    SessionForkParams,
    SessionListParams,
    SessionListResult,
    SessionLoadParams,
    SessionUnarchiveResult,
    StrictClientCapabilities,
)
from ._transport import (
    DEFAULT_KILL_TIMEOUT_MS,
    DEFAULT_SHUTDOWN_TIMEOUT_MS,
    StdioLaunchOptions,
    StdioTransport,
    Transport,
)
from ._websocket import (
    DEFAULT_MAX_WS_BUFFERED_BYTES,
    DEFAULT_MAX_WS_MESSAGE_BYTES,
    DEFAULT_WS_CONNECT_TIMEOUT_MS,
    WebSocketAuthTransport,
    WebSocketFactory,
    WebSocketTransport,
)
from .errors import (
    IncompatibleServerError,
    MareRpcError,
    TransportClosedError,
    UnsupportedError,
    UsageError,
    attach_request_id,
)
from .registrations import (
    HookHandler,
    Registration,
    RegistrationRegistry,
    ToolExposure,
    ToolHandler,
    ToolSideEffect,
)
from .session import ApprovalHandler, Session

ClientInfo = dict[str, str]
ElicitationHandler = Callable[[McpElicitationParams, CallbackContext], Any]
UiHandler = Callable[[Any, CallbackContext], Any]
UiHandlers = Mapping[str, UiHandler | None]

_UI_KEYS = ("select", "input", "confirm", "editor", "questions")
_UNSET: Any = object()
_SERVER_PROTOCOL_RE = re.compile(r"server speaks ([^\s)]+)")


def _is_live_session_snapshot(value: Any) -> bool:
    return (
        isinstance(value, dict)
        and isinstance(value.get("session_id"), str)
        and isinstance(value.get("session_epoch"), str)
    )


def _parse_server_protocol(err: MareRpcError) -> str:
    match = _SERVER_PROTOCOL_RE.search(str(err))
    if match:
        return match.group(1)
    if isinstance(err.data, dict) and isinstance(err.data.get("server_protocol"), str):
        return err.data["server_protocol"]
    return "unknown"


def _capabilities_equal(a: dict[str, bool], b: dict[str, bool]) -> bool:
    return (
        a.get("callbacks") == b.get("callbacks")
        and a.get("ui") == b.get("ui")
        and a.get("approvals") == b.get("approvals")
        and a.get("elicitation") == b.get("elicitation")
    )


class _SessionHostAdapter:
    def __init__(self, client: Mare) -> None:
        self._client = client

    @property
    def connection(self) -> JsonRpcConnection:
        return self._client.connection

    @property
    def events_filter(self) -> EventsFilter | None:
        return self._client._events

    def supports(self, method: str) -> bool:
        return self._client.supports(method)

    def sync_capabilities(self) -> None:
        self._client._schedule_capability_sync()

    async def await_pending_capabilities(self) -> None:
        await self._client._await_pending_capabilities()

    def on_session_closed(self, session_id: str) -> None:
        self._client._handle_session_closed(session_id)

    async def register_tool(self, **kwargs: Any) -> Registration:
        return await self._client.tool(**kwargs)

    async def register_hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
        session: Any = None,
    ) -> Registration:
        return await self._client.hook(
            event,
            handler,
            prepend=prepend,
            timeout_ms=timeout_ms,
            session=session,
        )


class _RegistrationHostAdapter:
    def __init__(self, client: Mare) -> None:
        self._client = client

    def supports(self, method: str) -> bool:
        return self._client.supports(method)

    async def flush_capabilities(self) -> None:
        await self._client._flush_capabilities()

    def schedule_capability_sync(self) -> None:
        self._client._schedule_capability_sync()


class Mare:
    """Async client for `mare --rpc`."""

    def __init__(
        self,
        transport: Transport,
        *,
        events: EventsFilter | None = None,
        client_info: ClientInfo | None = None,
        callback_timeout_ms: int | None = None,
        approval_timeout_ms: int | None = None,
        shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS,
        on_approval: ApprovalHandler | None = None,
        on_elicitation: ElicitationHandler | None = None,
        ui: UiHandlers | None = None,
    ) -> None:
        self._transport = transport
        self._events = events
        self._client_info = client_info
        self._callback_timeout_ms = callback_timeout_ms
        self._approval_timeout_ms = approval_timeout_ms
        self._shutdown_timeout_s = max(0.0, shutdown_timeout_ms / 1000.0)
        self._client_approval_handler: ApprovalHandler | None = on_approval
        self._elicitation_handler: ElicitationHandler | None = None
        self._ui_handlers: dict[str, UiHandler] = {}
        self._loop = asyncio.get_running_loop()

        self.connection = JsonRpcConnection(
            transport,
            callback_timeout_ms=callback_timeout_ms,
            approval_timeout_ms=approval_timeout_ms,
        )
        self._event_router = EventRouter(self.connection)
        self._registrations = RegistrationRegistry(self.connection, _RegistrationHostAdapter(self))
        self._sessions: dict[str, Session] = {}
        self._host_adapter = _SessionHostAdapter(self)
        self._sent_capabilities: dict[str, bool] = {
            "callbacks": False,
            "ui": False,
            "approvals": False,
            "elicitation": False,
        }
        self._pending_session_approvals = 0
        self._server: ServerInfo | None = None
        self._protocol_version: str | None = None
        self._startup_session: Session | None = None
        self._method_set: set[str] = set()
        self._initialized = False
        self._closing = False
        self._close_task: asyncio.Task[None] | None = None
        self._pending_capability_task: asyncio.Task[None] | None = None
        self._pending_capability_error: BaseException | None = None

        self.connection.set_callback_handler("approval.request", self._handle_approval)
        if on_elicitation is not None:
            self._apply_elicitation_handler(on_elicitation)
        if ui is not None:
            self._apply_ui_handlers(ui)

    @classmethod
    async def spawn(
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
        """Spawn `mare --rpc` over stdio, complete handshake, and subscribe to events."""
        transport = await StdioTransport.spawn(
            StdioLaunchOptions(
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
                shutdown_timeout_ms=shutdown_timeout_ms,
                kill_timeout_ms=kill_timeout_ms,
            )
        )
        return await cls.from_transport(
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

    @classmethod
    async def connect(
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
        """Connect to a running `mare --web` WebSocket RPC endpoint (`mare-sdk[ws]`)."""
        deadline = time.monotonic() + (float(connect_timeout_ms) / 1000.0)
        transport = await WebSocketTransport.connect(
            url=url,
            token=token,
            token_file=token_file,
            socket_factory=socket_factory,
            connect_timeout_ms=connect_timeout_ms,
            shutdown_timeout_ms=shutdown_timeout_ms,
            max_message_bytes=max_message_bytes,
            max_buffered_bytes=max_buffered_bytes,
            headers=headers,
            auth_transport=auth_transport,
            proxy=proxy,
            ssl=ssl,
        )
        remaining_s = deadline - time.monotonic()
        if remaining_s <= 0:
            await transport.close()
            raise TransportClosedError(
                f"WebSocket handshake to {transport.url} timed out after {int(connect_timeout_ms)}ms"
            )
        try:
            return await asyncio.wait_for(
                cls.from_transport(
                    transport,
                    events=events,
                    client_info=client_info,
                    callback_timeout_ms=callback_timeout_ms,
                    approval_timeout_ms=approval_timeout_ms,
                    shutdown_timeout_ms=shutdown_timeout_ms,
                    on_approval=on_approval,
                    on_elicitation=on_elicitation,
                    ui=ui,
                ),
                timeout=remaining_s,
            )
        except TimeoutError:
            await transport.close()
            raise TransportClosedError(
                f"WebSocket handshake to {transport.url} timed out after {int(connect_timeout_ms)}ms"
            ) from None

    @classmethod
    async def from_transport(
        cls,
        transport: Transport,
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
        """Initialize a `Mare` client over any custom `Transport`."""
        client = cls(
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
        try:
            await client._handshake()
            await client._event_router.subscribe_all(events)
            return client
        except BaseException:
            await client.close()
            raise

    async def __aenter__(self) -> Mare:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        await self.close()

    @property
    def server(self) -> ServerInfo:
        if self._server is None:
            raise UsageError("client has not completed initialization")
        return self._server

    @property
    def protocol_version(self) -> str:
        if self._protocol_version is None:
            raise UsageError("client has not completed initialization")
        return self._protocol_version

    @property
    def startup_session(self) -> Session | None:
        return self._startup_session

    def supports(self, method: str) -> bool:
        """Return True if the server advertised `method` during `initialize`."""
        return method in self._method_set

    @overload
    async def call(self, method: Literal["agent.cancel"], params: AgentCancelParams | None = ...) -> AgentCancelResult: ...
    @overload
    async def call(self, method: Literal["agent.get"], params: AgentGetParams | None = ...) -> AgentGetResult: ...
    @overload
    async def call(self, method: Literal["agent.list_messages"], params: AgentListMessagesParams | None = ...) -> AgentListMessagesResult: ...
    @overload
    async def call(self, method: Literal["agent.list_queue"], params: AgentListQueueParams | None = ...) -> AgentListQueueResult: ...
    @overload
    async def call(self, method: Literal["agent.prompt"], params: AgentPromptParams | None = ...) -> AgentPromptResult: ...
    @overload
    async def call(self, method: Literal["agent.steer"], params: AgentSteerParams | None = ...) -> AgentSteerResult: ...
    @overload
    async def call(self, method: Literal["agent.wait"], params: AgentWaitParams | None = ...) -> AgentWaitResult: ...
    @overload
    async def call(self, method: Literal["events.list"], params: Mapping[str, Any] | None = ...) -> EventsListResult: ...
    @overload
    async def call(self, method: Literal["options.set"], params: OptionsSetParams | None = ...) -> EmptyResult: ...
    @overload
    async def call(self, method: Literal["permissions.set"], params: PermissionsSetParams | None = ...) -> PermissionsSetResult: ...
    @overload
    async def call(self, method: Literal["session.archive"], params: Mapping[str, Any] | None = ...) -> SessionArchiveResult: ...
    @overload
    async def call(self, method: Literal["session.close"], params: SessionCloseParams | None = ...) -> SessionCloseResult: ...
    @overload
    async def call(self, method: Literal["session.create"], params: SessionCreateParams | None = ...) -> MareLiveSession: ...
    @overload
    async def call(self, method: Literal["session.delete"], params: Mapping[str, Any] | None = ...) -> SessionDeleteResult: ...
    @overload
    async def call(self, method: Literal["session.fork"], params: SessionForkParams | None = ...) -> MareLiveSession: ...
    @overload
    async def call(self, method: Literal["session.list"], params: SessionListParams | None = ...) -> SessionListResult: ...
    @overload
    async def call(self, method: Literal["session.load"], params: SessionLoadParams | None = ...) -> MareLiveSession: ...
    @overload
    async def call(self, method: Literal["session.unarchive"], params: Mapping[str, Any] | None = ...) -> SessionUnarchiveResult: ...
    @overload
    async def call(self, method: str, params: Any = ...) -> Any: ...

    async def call(self, method: str, params: Any = None) -> Any:
        """Invoke an RPC method (typed for built-in methods, untyped for plugin services)."""
        if method == "events.subscribe":
            raise UsageError(EVENTS_SUBSCRIBE_RESERVED_MESSAGE)
        return await self.connection.request(method, params)

    def on(self, method: str, handler: NotificationHandler) -> Callable[[], None]:
        """Subscribe to raw server-to-client notifications."""
        return self.connection.on(method, handler)

    def on_approval(self, handler: ApprovalHandler | None) -> None:
        """Install or clear the client-level approval handler."""
        self._client_approval_handler = handler
        self._schedule_capability_sync()

    def on_elicitation(self, handler: ElicitationHandler | None) -> None:
        """Install or clear the `mcp.elicitation` callback handler."""
        self._apply_elicitation_handler(handler)
        self._schedule_capability_sync()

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
        """Merge UI callback handlers; pass `None` for a key to remove it."""
        merged: dict[str, UiHandler | None] = dict(handlers) if handlers is not None else {}
        for key, value in (
            ("select", select),
            ("input", input),
            ("confirm", confirm),
            ("editor", editor),
            ("questions", questions),
        ):
            if value is not _UNSET:
                merged[key] = value
        self._apply_ui_handlers(merged)
        self._schedule_capability_sync()

    async def tool(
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
        """Register a host tool (`scope="all"` unless `session` is passed).

        WARNING: Host tools execute in this Python process outside mare's sandbox.
        """
        return await self._registrations.register_tool(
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
            session=session,
            max_progress_updates=max_progress_updates,
        )

    async def hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
        session: Session | None = None,
    ) -> Registration:
        """Subscribe a hook handler shaped from the runtime `mode` supplied by mare."""
        return await self._registrations.register_hook(
            event,
            handler,
            prepend=prepend,
            timeout_ms=timeout_ms,
            session=session,
        )

    async def fork_session(
        self,
        session_id: str,
        *,
        before_item_id: str | None = None,
        name: str | None = None,
        request_id: str | None = None,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        """Fork an existing session with an idempotent `request_id`."""
        if not self.supports("session.fork"):
            raise UnsupportedError("session.fork")
        reserves_approval = on_approval is not None
        if reserves_approval:
            self._pending_session_approvals += 1
        try:
            await self._sync_capabilities_for_approval(reserves_approval)
            req_id = request_id if request_id is not None else str(uuid.uuid4())
            params: dict[str, Any] = {"session_id": session_id, "request_id": req_id}
            if before_item_id is not None:
                params["before_item_id"] = before_item_id
            if name is not None:
                params["name"] = name

            registered: Session | None = None

            def on_result(raw: Any) -> None:
                nonlocal registered
                registered = self._register_session(raw, on_approval=on_approval)

            try:
                await self.connection.request("session.fork", params, on_result=on_result)
            except Exception as exc:
                raise attach_request_id(exc, req_id) from None
            assert registered is not None
            return registered
        finally:
            if reserves_approval:
                self._pending_session_approvals -= 1
                self._schedule_capability_sync()

    async def list_sessions(
        self, params: SessionListParams | Mapping[str, Any] | None = None
    ) -> SessionListResult:
        """List sessions via `session.list`."""
        if not self.supports("session.list"):
            raise UnsupportedError("session.list")
        return await self.connection.request("session.list", {} if params is None else dict(params))

    async def archive_session(self, session_id: str) -> SessionArchiveResult:
        """Archive a closed session via `session.archive`."""
        if not self.supports("session.archive"):
            raise UnsupportedError("session.archive")
        return await self.connection.request("session.archive", {"session_id": session_id})

    async def unarchive_session(self, session_id: str) -> SessionUnarchiveResult:
        """Unarchive a session via `session.unarchive`."""
        if not self.supports("session.unarchive"):
            raise UnsupportedError("session.unarchive")
        return await self.connection.request("session.unarchive", {"session_id": session_id})

    async def delete_session(self, session_id: str) -> SessionDeleteResult:
        """Irreversibly delete a closed session via `session.delete` (no client confirmation guard)."""
        if not self.supports("session.delete"):
            raise UnsupportedError("session.delete")
        return await self.connection.request("session.delete", {"session_id": session_id})

    async def start_session(
        self,
        *,
        cwd: str | None = None,
        name: str | None = None,
        request_id: str | None = None,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        """Create a new session with an idempotent `request_id`."""
        if not self.supports("session.create"):
            raise UnsupportedError("session.create")
        reserves_approval = on_approval is not None
        if reserves_approval:
            self._pending_session_approvals += 1
        try:
            await self._sync_capabilities_for_approval(reserves_approval)
            req_id = request_id if request_id is not None else str(uuid.uuid4())
            params: dict[str, Any] = {"request_id": req_id}
            if cwd is not None:
                params["cwd"] = cwd
            if name is not None:
                params["name"] = name

            registered: Session | None = None

            def on_result(raw: Any) -> None:
                nonlocal registered
                registered = self._register_session(raw, on_approval=on_approval)

            try:
                await self.connection.request("session.create", params, on_result=on_result)
            except Exception as exc:
                raise attach_request_id(exc, req_id) from None
            assert registered is not None
            return registered
        finally:
            if reserves_approval:
                self._pending_session_approvals -= 1
                self._schedule_capability_sync()

    async def resume_session(
        self,
        session_id: str,
        *,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        """Load an existing session by ID; never falls back to creating a new session."""
        if not self.supports("session.load"):
            raise UnsupportedError("session.load")
        reserves_approval = on_approval is not None
        if reserves_approval:
            self._pending_session_approvals += 1
        try:
            await self._sync_capabilities_for_approval(reserves_approval)
            registered: Session | None = None

            def on_result(raw: Any) -> None:
                nonlocal registered
                registered = self._register_session(raw, on_approval=on_approval)

            await self.connection.request(
                "session.load",
                {"session_id": session_id},
                on_result=on_result,
            )
            assert registered is not None
            return registered
        finally:
            if reserves_approval:
                self._pending_session_approvals -= 1
                self._schedule_capability_sync()

    async def close(self) -> None:
        """Shut down the connection and reap any child process; idempotent."""
        if self._close_task is None:
            self._closing = True
            self._close_task = self._loop.create_task(self._perform_close())
            self._close_task.add_done_callback(self._consume_exception)
        await asyncio.shield(self._close_task)

    @staticmethod
    def _consume_exception(task: asyncio.Task[None]) -> None:
        if not task.cancelled():
            task.exception()

    def _apply_elicitation_handler(self, handler: ElicitationHandler | None) -> None:
        self._elicitation_handler = handler
        if handler is None:
            self.connection.set_callback_handler("mcp.elicitation", None)
        else:
            self.connection.set_callback_handler(
                "mcp.elicitation",
                lambda params, ctx: handler(params, ctx),
            )

    def _apply_ui_handlers(self, handlers: UiHandlers) -> None:
        for key in _UI_KEYS:
            if key not in handlers:
                continue
            fn = handlers[key]
            if fn is None:
                self._ui_handlers.pop(key, None)
                self.connection.set_callback_handler(f"ui.{key}", None)
            else:
                self._ui_handlers[key] = fn
                self.connection.set_callback_handler(
                    f"ui.{key}",
                    lambda params, ctx, _fn=fn: _fn(params, ctx),
                )

    def _handle_approval(self, params: Any, ctx: CallbackContext) -> Any:
        req: ApprovalRequestParams = params
        session = self._sessions.get(req.get("session_id", ""))
        handler = session.approval_handler if (session is not None and session.approval_handler is not None) else self._client_approval_handler
        if handler is None:
            return {"decision": "deny", "reason": "no approval handler installed"}
        return handler(req, ctx)

    def _desired_capabilities(self) -> StrictClientCapabilities:
        has_approval = self._client_approval_handler is not None or self._pending_session_approvals > 0
        if not has_approval:
            has_approval = any(s.approval_handler is not None for s in self._sessions.values())
        return {
            "callbacks": self._registrations.wants_callbacks,
            "ui": bool(self._ui_handlers),
            "approvals": has_approval,
            "elicitation": self._elicitation_handler is not None,
        }

    async def _handshake(self) -> None:
        initial_caps = self._desired_capabilities()
        params: dict[str, Any] = {
            "protocol_version": PROTOCOL_VERSION,
            "client": self._client_info or {"name": "mare-sdk-python"},
            "capabilities": dict(initial_caps),
        }
        if self._callback_timeout_ms is not None:
            params["callback_timeout_ms"] = self._callback_timeout_ms
        if self._approval_timeout_ms is not None:
            params["approval_timeout_ms"] = self._approval_timeout_ms

        def on_result(raw: Any) -> None:
            if isinstance(raw, dict) and _is_live_session_snapshot(raw.get("session")):
                self._startup_session = self._register_session(raw["session"])

        try:
            result = await self.connection.request("initialize", params, on_result=on_result)
        except MareRpcError as exc:
            if exc.data_code == "unsupported_version":
                raise IncompatibleServerError(PROTOCOL_VERSION, _parse_server_protocol(exc)) from None
            raise

        self._protocol_version = result["protocol_version"]
        self._server = result["server"]
        caps = result.get("capabilities") or {}
        self._method_set = set(caps.get("methods") or [])
        active = caps.get("callbacks") or {}
        self._sent_capabilities = {
            "callbacks": bool(active.get("callbacks", initial_caps["callbacks"])),
            "ui": bool(active.get("ui", initial_caps["ui"])),
            "approvals": bool(active.get("approvals", initial_caps["approvals"])),
            "elicitation": bool(active.get("elicitation", initial_caps["elicitation"])),
        }
        self._initialized = True

    def _register_session(
        self,
        snapshot: MareLiveSession,
        *,
        on_approval: ApprovalHandler | None = None,
    ) -> Session:
        session_id = snapshot["session_id"]
        existing = self._sessions.get(session_id)
        if existing is not None:
            existing._update_snapshot(snapshot)
            if on_approval is not None:
                existing.on_approval(on_approval)
            return existing
        session = Session(self._host_adapter, snapshot, on_approval=on_approval)
        self._sessions[session.id] = session

        class _Sink:
            def on_event(self, event: dict[str, Any]) -> None:
                session._dispatch_event(event)

            def on_lagged(self, lagged: dict[str, Any]) -> None:
                session._dispatch_lagged(lagged)

            def on_snapshot(self, snap: dict[str, Any]) -> None:
                session._dispatch_snapshot(snap)

            def on_close(self, err: BaseException) -> None:
                session._dispatch_close(err)

        self._event_router.register(session.id, _Sink())
        return session

    def _handle_session_closed(self, session_id: str) -> None:
        self._sessions.pop(session_id, None)
        self._event_router.unregister(session_id)
        self._registrations.on_session_closed(session_id)
        self._schedule_capability_sync()

    async def _sync_capabilities_for_approval(self, has_approval: bool) -> None:
        if not has_approval or self._sent_capabilities.get("approvals"):
            return
        await self._flush_capabilities()

    def _schedule_capability_sync(self) -> None:
        if not self._initialized or self._closing or self.connection.is_closed:
            return
        if _capabilities_equal(dict(self._desired_capabilities()), self._sent_capabilities):
            return
        if self._pending_capability_task is not None and not self._pending_capability_task.done():
            return
        task = self._loop.create_task(self._run_capability_sync())
        self._pending_capability_task = task
        task.add_done_callback(self._consume_exception)

    async def _flush_capabilities(self) -> None:
        if not self._initialized or self._closing or self.connection.is_closed:
            return
        if self._pending_capability_task is not None and not self._pending_capability_task.done():
            await asyncio.shield(self._pending_capability_task)
            if _capabilities_equal(dict(self._desired_capabilities()), self._sent_capabilities):
                return
        if not self.supports("connection.set_capabilities"):
            err = UnsupportedError("connection.set_capabilities")
            self._pending_capability_error = err
            raise err
        task = self._loop.create_task(self._run_capability_sync())
        self._pending_capability_task = task
        task.add_done_callback(self._consume_exception)
        await asyncio.shield(task)

    async def _run_capability_sync(self) -> None:
        self._pending_capability_error = None
        try:
            while not self._closing and not self.connection.is_closed:
                target = dict(self._desired_capabilities())
                if _capabilities_equal(target, self._sent_capabilities):
                    return
                await self.connection.request(
                    "connection.set_capabilities",
                    {"capabilities": target},
                )
                self._sent_capabilities = target
        except Exception as exc:
            if not self._closing and not self.connection.is_closed:
                self._pending_capability_error = exc
                raise
        finally:
            if self._pending_capability_task is asyncio.current_task():
                self._pending_capability_task = None

    async def _await_pending_capabilities(self) -> None:
        if self._pending_capability_task is not None and not self._pending_capability_task.done():
            await asyncio.shield(self._pending_capability_task)
        if self._pending_capability_error is not None:
            err = self._pending_capability_error
            self._pending_capability_error = None
            raise err

    async def _perform_close(self) -> None:
        if self._initialized and not self.connection.is_closed:
            try:
                await asyncio.wait_for(
                    self.connection.request("shutdown", {}),
                    timeout=self._shutdown_timeout_s,
                )
            except Exception:
                pass
        if self._pending_capability_task is not None and not self._pending_capability_task.done():
            self._pending_capability_task.cancel()
            await asyncio.gather(self._pending_capability_task, return_exceptions=True)
        sessions = list(self._sessions.values())
        await self._registrations.dispose()
        await self.connection.dispose()
        for session in sessions:
            await session._drain_bg_tasks()
        self._event_router.dispose()
        self._sessions.clear()
        await self._transport.close()
