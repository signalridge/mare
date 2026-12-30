"""`TurnHandle` streaming handle and event type predicates."""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import AsyncIterator
from typing import Any, Literal, Protocol

from ._connection import JsonRpcConnection
from ._event_queue import END_SENTINEL, BoundedEventQueue, LaggedEvent
from ._protocol_gen import AgentCancelResult, AgentSteerResult, AgentWaitResult
from .errors import MareRpcError, UnsupportedError, UsageError, attach_request_id

SnapshotEvent = dict[str, Any]
TurnEvent = dict[str, Any]
SessionEvent = dict[str, Any]


def is_snapshot_event(item: SessionEvent) -> bool:
    return isinstance(item, dict) and item.get("type") == "snapshot" and "snapshot" in item


def is_lagged_event(item: SessionEvent) -> bool:
    return (
        isinstance(item, dict)
        and item.get("type") == "lagged"
        and isinstance(item.get("from_seq"), (int, float))
        and not isinstance(item.get("from_seq"), bool)
        and isinstance(item.get("to_seq"), (int, float))
        and not isinstance(item.get("to_seq"), bool)
    )


def is_event(item: SessionEvent, event_type: str) -> bool:
    return isinstance(item, dict) and item.get("type") == event_type


def get_session_event_seq(item: SessionEvent) -> int | None:
    if is_snapshot_event(item):
        seq = (item.get("snapshot") or {}).get("seq")
        return seq if isinstance(seq, int) and not isinstance(seq, bool) else None
    if is_lagged_event(item):
        seq = item.get("from_seq")
        return seq if isinstance(seq, int) and not isinstance(seq, bool) else None
    seq = item.get("seq")
    return seq if isinstance(seq, int) and not isinstance(seq, bool) else None


def get_session_event_meta(item: SessionEvent) -> dict[str, Any]:
    src = item.get("snapshot") or {} if is_snapshot_event(item) else item
    out: dict[str, Any] = {}
    if "session_id" in src:
        out["session_id"] = src["session_id"]
    if "session_epoch" in src:
        out["session_epoch"] = src["session_epoch"]
    return out


class TurnHandleHost(Protocol):
    @property
    def session_id(self) -> str: ...

    @property
    def connection(self) -> JsonRpcConnection: ...

    def supports(self, method: str) -> bool: ...

    def detach_handle(self, handle: TurnHandle) -> None: ...

    async def cancel_queued_handle(self, handle: TurnHandle, input_id: str) -> AgentCancelResult: ...

    def recover_queued_handle(self, handle: TurnHandle, input_id: str) -> None: ...


class TurnHandle:
    """Single-reader async iterable and control handle for one turn (started, queued, or late-joined)."""

    def __init__(
        self,
        host: TurnHandleHost,
        *,
        max_buffer: int,
        complete: bool,
        is_late_join: bool,
        turn_id: str | None = None,
        input_id: str | None = None,
    ) -> None:
        self._host = host
        self._turn_id = turn_id
        self._input_id = input_id
        self._complete = complete
        self._is_late_join = is_late_join
        self._ended = False
        self._received_event = False
        self._terminal_error: BaseException | None = None
        self._iterator_started = False
        self._bind_waiters: list[asyncio.Future[str]] = []
        self._probe_task: asyncio.Task[None] | None = None
        self._wait_fallback_task: asyncio.Task[None] | None = None
        self._queue: BoundedEventQueue[TurnEvent] = BoundedEventQueue(
            max_buffer,
            get_session_event_seq,
            get_session_event_meta,
            on_overflow=self._on_overflow,
        )

    @property
    def turn_id(self) -> str | None:
        return self._turn_id

    @property
    def input_id(self) -> str | None:
        return self._input_id

    @property
    def complete(self) -> bool:
        return self._complete

    @property
    def ended(self) -> bool:
        return self._ended

    @property
    def status(self) -> Literal["queued", "running", "ended"]:
        if self._ended:
            return "ended"
        if self._turn_id is None:
            return "queued"
        return "running"

    def _on_overflow(self, _marker: LaggedEvent) -> None:
        self._complete = False

    def _bind_turn(self, turn_id: str) -> None:
        if self._turn_id is not None:
            return
        self._turn_id = turn_id
        waiters = self._bind_waiters[:]
        self._bind_waiters.clear()
        for waiter in waiters:
            if not waiter.done():
                waiter.set_result(turn_id)
        if not self._complete and not self._ended:
            self._start_wait_fallback(turn_id)
        elif self._iterator_started and not self._is_late_join and not self._ended:
            self._start_wait_fallback(turn_id)

    def _push_event(self, event: dict[str, Any]) -> None:
        if self._ended:
            return
        self._received_event = True
        self._queue.push(event)

    def _push_lagged(self, lagged: LaggedEvent) -> None:
        if self._ended:
            return
        self._complete = False
        self._queue.push_lagged(lagged)
        if self._turn_id is not None:
            self._start_wait_fallback(self._turn_id)
        elif self._input_id is not None:
            self._host.recover_queued_handle(self, self._input_id)

    def _push_terminal(self, event: dict[str, Any]) -> None:
        if self._ended:
            return
        self._received_event = True
        self._ended = True
        self._cancel_tasks()
        self._queue.finish(event)

    def _fail(self, err: BaseException) -> None:
        if self._ended:
            return
        self._ended = True
        self._terminal_error = err
        self._cancel_tasks()
        self._queue.fail(err)
        waiters = self._bind_waiters[:]
        self._bind_waiters.clear()
        for waiter in waiters:
            if not waiter.done():
                waiter.set_exception(err)

    def _resolve_after_gap(self, turn_id: str) -> None:
        self._start_wait_fallback(turn_id)

    async def steer(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        request_id: str | None = None,
        client_id: str | None = None,
        source: str | None = None,
    ) -> AgentSteerResult:
        """Inject steering input into this running turn with `expected_turn_id`."""
        if not self._host.supports("agent.steer"):
            raise UnsupportedError("agent.steer")
        if self._turn_id is None:
            raise UsageError("cannot steer a queued prompt before its turn starts")
        req_id = request_id if request_id is not None else str(uuid.uuid4())
        params: dict[str, Any] = {
            "session_id": self._host.session_id,
            "input": prompt,
            "expected_turn_id": self._turn_id,
            "request_id": req_id,
        }
        if client_id is not None:
            params["client_id"] = client_id
        if source is not None:
            params["source"] = source
        try:
            return await self._host.connection.request("agent.steer", params)
        except Exception as exc:
            raise attach_request_id(exc, req_id) from None

    async def cancel(
        self,
        *,
        halt: bool = False,
        clear_queue: bool | None = None,
        reason: str | None = None,
        request_id: str | None = None,
    ) -> AgentCancelResult:
        """Stop this turn (`halt=False` cancels immediately; `halt=True` waits for running tool)."""
        if self._turn_id is None and self._input_id is not None:
            if self._ended:
                return {"removed": []}
            return await self._host.cancel_queued_handle(self, self._input_id)
        if not self._host.supports("agent.cancel"):
            raise UnsupportedError("agent.cancel")
        params: dict[str, Any] = {
            "session_id": self._host.session_id,
            "turn_id": self._turn_id,
            "mode": "halt" if halt else "cancel",
        }
        if clear_queue is not None:
            params["clear_queue"] = clear_queue
        if reason is not None:
            params["reason"] = reason
        if request_id is not None:
            params["request_id"] = request_id
        return await self._host.connection.request("agent.cancel", params)

    async def wait(self, *, timeout_ms: int | None = None) -> AgentWaitResult:
        """Wait for this turn to settle and return the authoritative `agent.wait` result."""
        if not self._host.supports("agent.wait"):
            raise UnsupportedError("agent.wait")
        turn_id = self._turn_id
        if turn_id is None:
            if self._terminal_error is not None:
                raise self._terminal_error
            fut: asyncio.Future[str] = asyncio.get_running_loop().create_future()
            self._bind_waiters.append(fut)
            try:
                turn_id = await fut
            finally:
                if fut in self._bind_waiters:
                    self._bind_waiters.remove(fut)
        params: dict[str, Any] = {
            "session_id": self._host.session_id,
            "turn_id": turn_id,
        }
        if timeout_ms is not None:
            params["timeout_ms"] = timeout_ms
        return await self._host.connection.request("agent.wait", params)

    def __aiter__(self) -> AsyncIterator[TurnEvent]:
        if self._iterator_started:
            raise UsageError(
                "TurnHandle supports a single reader; use session.events() or session.turn(id) for another reader"
            )
        self._iterator_started = True
        if not self._ended and self._turn_id is not None:
            if self._is_late_join:
                self._start_late_join_probe(self._turn_id)
            else:
                self._start_wait_fallback(self._turn_id)

        async def _iterate() -> AsyncIterator[TurnEvent]:
            try:
                while True:
                    item = await self._queue.get()
                    if item is END_SENTINEL:
                        return
                    yield item
            finally:
                self._cleanup_iterator()

        return _iterate()

    def _cleanup_iterator(self) -> None:
        self._cancel_tasks()
        self._queue.close_early()
        self._host.detach_handle(self)

    def _start_late_join_probe(self, turn_id: str) -> None:
        if self._probe_task is not None or not self._host.supports("agent.wait"):
            return
        if self._host.connection.is_closed:
            return
        loop = asyncio.get_running_loop()

        async def probe() -> None:
            try:
                result = await self._host.connection.request(
                    "agent.wait",
                    {
                        "session_id": self._host.session_id,
                        "turn_id": turn_id,
                        "timeout_ms": 0,
                    },
                )
            except asyncio.CancelledError:
                return
            except MareRpcError as exc:
                if not self._ended and not self._received_event:
                    self._fail(exc)
                    self._host.detach_handle(self)
                return
            except Exception:
                return
            if self._ended:
                return
            if isinstance(result, dict) and result.get("status") != "running":
                self._ended = True
                self._cancel_wait_fallback()
                self._queue.finish()
                self._host.detach_handle(self)
                return
            self._start_wait_fallback(turn_id)

        task = loop.create_task(probe())
        self._probe_task = task
        task.add_done_callback(self._consume_task_exception)

    def _start_wait_fallback(self, turn_id: str) -> None:
        if self._wait_fallback_task is not None or self._ended:
            return
        if self._host.connection.is_closed:
            return
        if not self._host.supports("agent.wait"):
            self._fail(UnsupportedError("agent.wait"))
            self._host.detach_handle(self)
            return
        loop = asyncio.get_running_loop()

        async def wait_end() -> None:
            try:
                await self._host.connection.request(
                    "agent.wait",
                    {
                        "session_id": self._host.session_id,
                        "turn_id": turn_id,
                    },
                )
            except asyncio.CancelledError:
                return
            except MareRpcError as exc:
                if not self._ended:
                    self._fail(exc)
                    self._host.detach_handle(self)
                return
            except Exception:
                return
            if self._ended:
                return
            self._ended = True
            self._cancel_probe()
            self._queue.finish()
            self._host.detach_handle(self)

        task = loop.create_task(wait_end())
        self._wait_fallback_task = task
        task.add_done_callback(self._consume_task_exception)

    def _cancel_probe(self) -> None:
        task = self._probe_task
        self._probe_task = None
        if task is not None and not task.done():
            task.cancel()

    def _cancel_wait_fallback(self) -> None:
        task = self._wait_fallback_task
        self._wait_fallback_task = None
        if task is not None and not task.done():
            task.cancel()

    def _cancel_tasks(self) -> None:
        self._cancel_probe()
        self._cancel_wait_fallback()

    async def _drain_tasks(self) -> None:
        tasks = [t for t in (self._probe_task, self._wait_fallback_task) if t is not None]
        self._probe_task = None
        self._wait_fallback_task = None
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    @staticmethod
    def _consume_task_exception(task: asyncio.Task[None]) -> None:
        if not task.cancelled():
            task.exception()
