"""Per-session turn router with unified bounded unclaimed buffer and lag recovery."""

from __future__ import annotations

import asyncio
from collections import deque
from collections.abc import AsyncIterator
from typing import Any, Literal

from ._connection import JsonRpcConnection
from ._event_queue import (
    DEFAULT_MAX_BUFFER_SIZE,
    END_SENTINEL,
    BoundedEventQueue,
    DropRange,
    LaggedEvent,
    assert_valid_max_buffer,
)
from ._events import EventsFilter, event_filter_allows
from ._protocol_gen import AgentCancelResult
from .errors import AbortError, MareError, UnsupportedError, UsageError
from .turn import (
    SessionEvent,
    TurnHandle,
    get_session_event_meta,
    get_session_event_seq,
)


def _extract_message_input_id(event: dict[str, Any]) -> str | None:
    if event.get("type") not in ("item/started", "item/completed"):
        return None
    data = event.get("data")
    if not isinstance(data, dict):
        return None
    item = data.get("item")
    if not isinstance(item, dict):
        return None
    message = item.get("message")
    if not isinstance(message, dict):
        return None
    input_id = message.get("input_id")
    return input_id if isinstance(input_id, str) and input_id else None


def _to_lagged_event(lagged: dict[str, Any]) -> LaggedEvent:
    out: LaggedEvent = {
        "type": "lagged",
        "from_seq": lagged["from_seq"],
        "to_seq": lagged["to_seq"],
    }
    if "session_id" in lagged:
        out["session_id"] = lagged["session_id"]
    if "session_epoch" in lagged:
        out["session_epoch"] = lagged["session_epoch"]
    return out


class SessionTurnRouter:
    """Routes events, lagged, and snapshot markers for one `Session`."""

    def __init__(
        self,
        session_id: str,
        connection: JsonRpcConnection,
        supports_fn: Any,
        events_filter: EventsFilter | None = None,
    ) -> None:
        self.session_id = session_id
        self.connection = connection
        self._supports_fn = supports_fn
        self._events_filter = events_filter
        self._active_turns: dict[str, list[TurnHandle]] = {}
        self._queued_watchers: dict[str, TurnHandle] = {}
        self._recovering_inputs: set[str] = set()
        self._event_subscribers: list[BoundedEventQueue[SessionEvent]] = []
        self._unclaimed: deque[dict[str, Any]] = deque()
        self._dropped_by_turn: dict[str, DropRange] = {}
        self._dropped_unknown = DropRange()
        self._pending_prompts = 0
        self._bg_tasks: set[asyncio.Task[None]] = set()
        self._closed_mode: Literal["session", "transport"] | None = None
        self._closed_error: BaseException | None = None

    def supports(self, method: str) -> bool:
        return bool(self._supports_fn(method))

    def begin_pending_prompt(self) -> None:
        self._pending_prompts += 1

    def end_pending_prompt(self) -> None:
        if self._pending_prompts > 0:
            self._pending_prompts -= 1
        self._prune_unclaimed_if_idle()

    def create_started_handle(self, turn_id: str, max_buffer: int | None = None) -> TurnHandle:
        cap = assert_valid_max_buffer(max_buffer)
        handle = TurnHandle(
            self,
            turn_id=turn_id,
            complete=True,
            is_late_join=False,
            max_buffer=cap,
        )
        self._replay_unclaimed_for_turn(handle, turn_id)
        if not handle.ended:
            self._add_active_handle(turn_id, handle)
        return handle

    def create_queued_handle(self, input_id: str, max_buffer: int | None = None) -> TurnHandle:
        cap = assert_valid_max_buffer(max_buffer)
        can_observe = event_filter_allows(self._events_filter, "item/started") or event_filter_allows(
            self._events_filter, "item/completed"
        )
        if not can_observe:
            raise UsageError(
                f'cannot follow queued prompt "{input_id}" when the events filter excludes both '
                '"item/started" and "item/completed"; include one of them or pass when_busy="reject"'
            )

        handle = TurnHandle(
            self,
            input_id=input_id,
            complete=True,
            is_late_join=False,
            max_buffer=cap,
        )
        matched_turn_id = self._find_unclaimed_turn_for_input(input_id)
        if matched_turn_id is not None:
            self._replay_unclaimed_for_turn(handle, matched_turn_id, bind=True)
            if not handle.ended:
                self._add_active_handle(matched_turn_id, handle)
            return handle

        self._queued_watchers[input_id] = handle
        return handle

    def join_turn(self, turn_id: str, max_buffer: int | None = None) -> TurnHandle:
        cap = assert_valid_max_buffer(max_buffer)
        handle = TurnHandle(
            self,
            turn_id=turn_id,
            complete=False,
            is_late_join=True,
            max_buffer=cap,
        )
        if self._closed_mode is not None:
            assert self._closed_error is not None
            handle._fail(self._closed_error)
            return handle
        self._add_active_handle(turn_id, handle)
        return handle

    def subscribe_events(self, max_buffer: int | None = None) -> AsyncIterator[SessionEvent]:
        cap = assert_valid_max_buffer(max_buffer)
        queue: BoundedEventQueue[SessionEvent] = BoundedEventQueue(
            cap,
            get_session_event_seq,
            get_session_event_meta,
        )
        if self._closed_mode == "session":
            queue.finish()
        elif self._closed_mode == "transport":
            assert self._closed_error is not None
            queue.fail(self._closed_error)
        else:
            self._event_subscribers.append(queue)

        def cleanup() -> None:
            queue.close_early()
            try:
                self._event_subscribers.remove(queue)
            except ValueError:
                pass

        async def _iterate() -> AsyncIterator[SessionEvent]:
            try:
                while True:
                    item = await queue.get()
                    if item is END_SENTINEL:
                        return
                    yield item
            finally:
                cleanup()

        return _iterate()

    def detach_handle(self, handle: TurnHandle) -> None:
        turn_id = handle.turn_id
        if turn_id is not None:
            handles = self._active_turns.get(turn_id)
            if handles is not None:
                try:
                    handles.remove(handle)
                except ValueError:
                    pass
                if not handles:
                    self._active_turns.pop(turn_id, None)
        input_id = handle.input_id
        if input_id is not None and self._queued_watchers.get(input_id) is handle:
            self._queued_watchers.pop(input_id, None)
            self._prune_unclaimed_if_idle()

    async def cancel_queued_handle(self, handle: TurnHandle, input_id: str) -> AgentCancelResult:
        if not self.supports("agent.delete_queued"):
            raise UnsupportedError("agent.delete_queued")
        await self.connection.request(
            "agent.delete_queued",
            {"session_id": self.session_id, "input_id": input_id},
        )
        self.detach_handle(handle)
        handle._fail(AbortError("queued prompt cancelled"))
        return {"removed": []}

    def recover_queued_handle(self, handle: TurnHandle, input_id: str) -> None:
        if handle.turn_id is not None or handle.ended:
            return
        if input_id in self._recovering_inputs:
            return
        self._recovering_inputs.add(input_id)
        loop = asyncio.get_running_loop()

        async def run() -> None:
            try:
                await self._run_queued_recovery(handle, input_id)
            finally:
                self._recovering_inputs.discard(input_id)

        task = loop.create_task(run())
        self._bg_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._bg_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    def handle_event(self, event: dict[str, Any]) -> None:
        for sub in list(self._event_subscribers):
            sub.push(event)

        raw_turn_id = event.get("turn_id")
        turn_id = raw_turn_id if isinstance(raw_turn_id, str) else None

        if event.get("type") == "queue/changed" and self._queued_watchers:
            self._check_queue_removed(event)

        if turn_id is not None and self._queued_watchers:
            matched_input_id = _extract_message_input_id(event)
            if matched_input_id is not None:
                watcher = self._queued_watchers.get(matched_input_id)
                if watcher is not None:
                    self._bind_queued_watcher(matched_input_id, watcher, turn_id)

        if turn_id is not None:
            handles = self._active_turns.get(turn_id)
            if handles:
                if event.get("type") == "turn/completed":
                    for handle in list(handles):
                        handle._push_terminal(event)
                    self._active_turns.pop(turn_id, None)
                else:
                    for handle in list(handles):
                        handle._push_event(event)

        if self._pending_prompts > 0 or self._queued_watchers:
            self._push_unclaimed(event)
            if (
                event.get("type") == "turn/completed"
                and turn_id is not None
                and self._pending_prompts == 0
            ):
                self._prune_completed_turn(turn_id)

    def handle_lagged(self, lagged: dict[str, Any]) -> None:
        marker = _to_lagged_event(lagged)
        for sub in list(self._event_subscribers):
            sub.push_lagged(dict(marker))
        for handles in list(self._active_turns.values()):
            for handle in list(handles):
                handle._push_lagged(dict(marker))
        for watcher in list(self._queued_watchers.values()):
            watcher._push_lagged(dict(marker))
        if self._pending_prompts > 0 or self._queued_watchers:
            self._dropped_unknown.merge_lagged(marker)

    def handle_snapshot(self, snapshot: dict[str, Any]) -> None:
        marker: SessionEvent = {"type": "snapshot", "snapshot": snapshot}
        for sub in list(self._event_subscribers):
            sub.push(marker)

    def handle_session_closed(self, err: BaseException) -> None:
        if self._closed_mode is None:
            self._closed_mode = "session"
            self._closed_error = err
        subs = list(self._event_subscribers)
        self._event_subscribers.clear()
        for sub in subs:
            sub.finish()
        self._fail_all_turns(err)

    def handle_transport_closed(self, err: BaseException) -> None:
        if self._closed_mode is None:
            self._closed_mode = "transport"
            self._closed_error = err
        subs = list(self._event_subscribers)
        self._event_subscribers.clear()
        for sub in subs:
            sub.fail(err)
        self._fail_all_turns(err)

    async def drain_tasks(self) -> None:
        tasks = list(self._bg_tasks)
        self._bg_tasks.clear()
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _run_queued_recovery(self, handle: TurnHandle, input_id: str) -> None:
        if handle.turn_id is not None or handle.ended:
            return
        if self.supports("agent.list_messages"):
            try:
                messages_result = await self.connection.request(
                    "agent.list_messages", {"session_id": self.session_id}
                )
            except asyncio.CancelledError:
                return
            except Exception as exc:
                if handle.turn_id is None and not handle.ended:
                    self.detach_handle(handle)
                    handle._fail(exc)
                return
            if handle.turn_id is not None or handle.ended:
                return
            data = messages_result.get("data") if isinstance(messages_result, dict) else None
            if isinstance(data, list):
                for msg in data:
                    if (
                        isinstance(msg, dict)
                        and msg.get("input_id") == input_id
                        and isinstance(msg.get("turn_id"), str)
                    ):
                        tid = msg["turn_id"]
                        self._queued_watchers.pop(input_id, None)
                        handle._bind_turn(tid)
                        if not handle.ended:
                            self._add_active_handle(tid, handle)
                        handle._resolve_after_gap(tid)
                        self._prune_unclaimed_if_idle()
                        return

        if self.supports("agent.list_queue"):
            try:
                queue_result = await self.connection.request(
                    "agent.list_queue", {"session_id": self.session_id}
                )
            except asyncio.CancelledError:
                return
            except Exception as exc:
                if handle.turn_id is None and not handle.ended:
                    self.detach_handle(handle)
                    handle._fail(exc)
                return
            if handle.turn_id is not None or handle.ended:
                return
            data = queue_result.get("data") if isinstance(queue_result, dict) else None
            if isinstance(data, list) and any(
                isinstance(item, dict) and item.get("input_id") == input_id for item in data
            ):
                return

        if handle.turn_id is None and not handle.ended:
            self.detach_handle(handle)
            handle._fail(
                MareError(f'queued prompt "{input_id}" was not found after lagged events')
            )

    def _fail_all_turns(self, err: BaseException) -> None:
        active = [h for handles in self._active_turns.values() for h in handles]
        self._active_turns.clear()
        for handle in active:
            for t in (handle._probe_task, handle._wait_fallback_task):
                if t is not None:
                    self._bg_tasks.add(t)
            handle._fail(err)
        watchers = list(self._queued_watchers.values())
        self._queued_watchers.clear()
        for watcher in watchers:
            for t in (watcher._probe_task, watcher._wait_fallback_task):
                if t is not None:
                    self._bg_tasks.add(t)
            watcher._fail(err)
        self._clear_unclaimed_buffer()

    def _add_active_handle(self, turn_id: str, handle: TurnHandle) -> None:
        self._active_turns.setdefault(turn_id, []).append(handle)

    def _check_queue_removed(self, event: dict[str, Any]) -> None:
        data = event.get("data")
        if not isinstance(data, dict) or data.get("action") == "consumed":
            return
        remaining: set[str] = set()
        items = data.get("items")
        if isinstance(items, list):
            for item in items:
                if isinstance(item, dict) and isinstance(item.get("input_id"), str):
                    remaining.add(item["input_id"])
        for input_id, watcher in list(self._queued_watchers.items()):
            if input_id not in remaining:
                self._queued_watchers.pop(input_id, None)
                watcher._fail(AbortError("queued prompt was removed before starting"))
        self._prune_unclaimed_if_idle()

    def _bind_queued_watcher(self, input_id: str, watcher: TurnHandle, turn_id: str) -> None:
        self._queued_watchers.pop(input_id, None)
        self._replay_unclaimed_for_turn(watcher, turn_id, bind=True)
        if not watcher.ended:
            self._add_active_handle(turn_id, watcher)
        self._prune_unclaimed_if_idle()

    def _find_unclaimed_turn_for_input(self, input_id: str) -> str | None:
        for event in self._unclaimed:
            if _extract_message_input_id(event) == input_id and isinstance(
                event.get("turn_id"), str
            ):
                return event["turn_id"]
        return None

    def _replay_unclaimed_for_turn(
        self, handle: TurnHandle, turn_id: str, *, bind: bool = False
    ) -> None:
        lagged = self._dropped_lagged_for_turn(turn_id)
        if lagged is not None:
            handle._push_lagged(lagged)
        if bind:
            handle._bind_turn(turn_id)
        for event in self._unclaimed:
            if event.get("turn_id") != turn_id:
                continue
            if event.get("type") == "turn/completed":
                handle._push_terminal(event)
            else:
                handle._push_event(event)

    def _dropped_lagged_for_turn(self, turn_id: str) -> LaggedEvent | None:
        combined = DropRange()
        by_turn = self._dropped_by_turn.get(turn_id)
        if by_turn is not None:
            marker = by_turn.to_lagged_event()
            if marker is not None:
                combined.merge_lagged(marker)
        unknown_marker = self._dropped_unknown.to_lagged_event()
        if unknown_marker is not None:
            combined.merge_lagged(unknown_marker)
        return combined.to_lagged_event()

    def _push_unclaimed(self, event: dict[str, Any]) -> None:
        if len(self._unclaimed) >= DEFAULT_MAX_BUFFER_SIZE:
            evicted = self._unclaimed.popleft()
            raw_turn_id = evicted.get("turn_id")
            raw_seq = evicted.get("seq")
            seq = raw_seq if isinstance(raw_seq, int) and not isinstance(raw_seq, bool) else None
            meta = {k: evicted[k] for k in ("session_id", "session_epoch") if k in evicted}
            if isinstance(raw_turn_id, str):
                rng = self._dropped_by_turn.setdefault(raw_turn_id, DropRange())
                rng.merge_seq(seq, meta)
            else:
                self._dropped_unknown.merge_seq(seq, meta)
        self._unclaimed.append(event)

    def _prune_completed_turn(self, turn_id: str) -> None:
        self._unclaimed = deque(e for e in self._unclaimed if e.get("turn_id") != turn_id)
        self._dropped_by_turn.pop(turn_id, None)

    def _prune_unclaimed_if_idle(self) -> None:
        if self._pending_prompts == 0 and not self._queued_watchers:
            self._clear_unclaimed_buffer()

    def _clear_unclaimed_buffer(self) -> None:
        self._unclaimed.clear()
        self._dropped_by_turn.clear()
        self._dropped_unknown.reset()
