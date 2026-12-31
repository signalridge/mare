"""Top-level convenience entrypoints (`spawn`, `connect`, `from_transport`)."""

from __future__ import annotations

import ssl as ssl_mod
from collections.abc import Mapping, Sequence

from ._events import EventsFilter
from ._transport import DEFAULT_KILL_TIMEOUT_MS, DEFAULT_SHUTDOWN_TIMEOUT_MS, Transport
from ._websocket import (
    DEFAULT_MAX_WS_BUFFERED_BYTES,
    DEFAULT_MAX_WS_MESSAGE_BYTES,
    DEFAULT_WS_CONNECT_TIMEOUT_MS,
    WebSocketAuthTransport,
    WebSocketFactory,
)
from .client import ClientInfo, ElicitationHandler, Mare, UiHandlers
from .session import ApprovalHandler


async def spawn(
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
    """Convenience wrapper for `Mare.spawn(...)`."""
    return await Mare.spawn(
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


async def connect(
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
    """Convenience wrapper for `Mare.connect(...)`."""
    return await Mare.connect(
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


async def from_transport(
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
    """Convenience wrapper for `Mare.from_transport(...)`."""
    return await Mare.from_transport(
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
