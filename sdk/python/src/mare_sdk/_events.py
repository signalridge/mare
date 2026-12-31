"""Connection-wide `events.subscribe` ownership and `session_id` event routing."""

from __future__ import annotations

from collections.abc import Callable, Sequence
from dataclasses import dataclass
from typing import Any, Protocol

from ._connection import JsonRpcConnection

EVENTS_SUBSCRIBE_RESERVED_MESSAGE = (
    "event subscription is managed by the SDK; set the `events` option"
)


@dataclass(slots=True)
class EventsFilter:
    """Filter sent with the single connection-wide `events.subscribe` call."""

    include: Sequence[str] | None = None
    exclude: Sequence[str] | None = None


def _matches_event_pattern(pattern: str, event_type: str) -> bool:
    if pattern.endswith("*"):
        return event_type.startswith(pattern[:-1])
    return pattern == event_type


def event_filter_allows(event_filter: EventsFilter | None, event_type: str) -> bool:
    """Return whether mare's `events.subscribe` filter delivers `event_type`."""
    if event_filter is None:
        return True
    if event_filter.include is not None and not any(
        _matches_event_pattern(p, event_type) for p in event_filter.include
    ):
        return False
    if event_filter.exclude is not None and any(
        _matches_event_pattern(p, event_type) for p in event_filter.exclude
    ):
        return False
    return True


class SessionEventSink(Protocol):
    def on_event(self, event: dict[str, Any]) -> None: ...

    def on_lagged(self, lagged: dict[str, Any]) -> None: ...

    def on_snapshot(self, snapshot: dict[str, Any]) -> None: ...

    def on_close(self, err: BaseException) -> None: ...


class EventRouter:
    """Owns the single `events.subscribe {scope: "all"}` call and routes by `session_id`."""

    def __init__(self, connection: JsonRpcConnection) -> None:
        self._connection = connection
        self._sessions: dict[str, SessionEventSink] = {}
        self._off_event = connection.on("event", self._on_event)
        self._off_lagged = connection.on("lagged", self._on_lagged)
        self._off_snapshot = connection.on("snapshot", self._on_snapshot)
        self._off_close = connection.on_close(self._on_close)

    async def subscribe_all(self, event_filter: EventsFilter | None = None) -> None:
        params: dict[str, Any] = {"scope": "all"}
        if event_filter is not None:
            if event_filter.include is not None:
                params["include"] = list(event_filter.include)
            if event_filter.exclude is not None:
                params["exclude"] = list(event_filter.exclude)
        await self._connection.request("events.subscribe", params)

    def register(self, session_id: str, sink: SessionEventSink) -> Callable[[], None]:
        self._sessions[session_id] = sink

        def off() -> None:
            if self._sessions.get(session_id) is sink:
                self._sessions.pop(session_id, None)

        return off

    def unregister(self, session_id: str) -> None:
        self._sessions.pop(session_id, None)

    def dispose(self) -> None:
        self._off_event()
        self._off_lagged()
        self._off_snapshot()
        self._off_close()
        self._sessions.clear()

    def _on_event(self, params: Any) -> None:
        if not isinstance(params, dict):
            return
        session_id = params.get("session_id")
        if isinstance(session_id, str):
            sink = self._sessions.get(session_id)
            if sink is not None:
                sink.on_event(params)

    def _on_lagged(self, params: Any) -> None:
        if not isinstance(params, dict):
            return
        session_id = params.get("session_id")
        if isinstance(session_id, str):
            sink = self._sessions.get(session_id)
            if sink is not None:
                sink.on_lagged(params)
            return
        for sink in list(self._sessions.values()):
            sink.on_lagged(params)

    def _on_snapshot(self, params: Any) -> None:
        if not isinstance(params, dict):
            return
        session_id = params.get("session_id")
        if isinstance(session_id, str):
            sink = self._sessions.get(session_id)
            if sink is not None:
                sink.on_snapshot(params)
            return
        for sink in list(self._sessions.values()):
            sink.on_snapshot(params)

    def _on_close(self, err: BaseException) -> None:
        sinks = list(self._sessions.values())
        self._sessions.clear()
        for sink in sinks:
            sink.on_close(err)
