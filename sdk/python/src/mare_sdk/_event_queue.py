"""Bounded single-consumer async event queue with merged `lagged` gap tracking."""

from __future__ import annotations

import asyncio
from collections import deque
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any, Generic, TypeVar

from .errors import UsageError

DEFAULT_MAX_BUFFER_SIZE = 1024

LaggedEvent = dict[str, Any]
_T = TypeVar("_T")
_END = object()


def assert_valid_max_buffer(max_buffer: int | None) -> int:
    value = DEFAULT_MAX_BUFFER_SIZE if max_buffer is None else max_buffer
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise UsageError(f"max_buffer must be a positive integer, got {max_buffer!r}")
    return value


def is_lagged_marker(value: Any) -> bool:
    return (
        isinstance(value, dict)
        and value.get("type") == "lagged"
        and isinstance(value.get("from_seq"), (int, float))
        and not isinstance(value.get("from_seq"), bool)
        and isinstance(value.get("to_seq"), (int, float))
        and not isinstance(value.get("to_seq"), bool)
    )


@dataclass(slots=True)
class DropRange:
    has_dropped: bool = False
    from_seq: int | None = None
    to_seq: int | None = None
    session_id: str | None = None
    session_epoch: str | None = None
    has_session_id: bool = False
    has_session_epoch: bool = False

    def reset(self) -> None:
        self.has_dropped = False
        self.from_seq = None
        self.to_seq = None
        self.session_id = None
        self.session_epoch = None
        self.has_session_id = False
        self.has_session_epoch = False

    def merge_seq(self, seq: int | None, meta: dict[str, Any]) -> None:
        self.has_dropped = True
        if isinstance(seq, int) and not isinstance(seq, bool):
            self.from_seq = seq if self.from_seq is None else min(self.from_seq, seq)
            self.to_seq = seq if self.to_seq is None else max(self.to_seq, seq)
        if not self.has_session_id and "session_id" in meta:
            self.session_id = meta.get("session_id")
            self.has_session_id = True
        if not self.has_session_epoch and "session_epoch" in meta:
            self.session_epoch = meta.get("session_epoch")
            self.has_session_epoch = True

    def merge_lagged(self, lagged: LaggedEvent) -> None:
        self.has_dropped = True
        from_seq = lagged["from_seq"]
        to_seq = lagged["to_seq"]
        self.from_seq = from_seq if self.from_seq is None else min(self.from_seq, from_seq)
        self.to_seq = to_seq if self.to_seq is None else max(self.to_seq, to_seq)
        if not self.has_session_id and "session_id" in lagged:
            self.session_id = lagged.get("session_id")
            self.has_session_id = True
        if not self.has_session_epoch and "session_epoch" in lagged:
            self.session_epoch = lagged.get("session_epoch")
            self.has_session_epoch = True

    def to_lagged_event(self) -> LaggedEvent | None:
        if not self.has_dropped:
            return None
        marker: LaggedEvent = {
            "type": "lagged",
            "from_seq": 0 if self.from_seq is None else self.from_seq,
            "to_seq": 0 if self.to_seq is None else self.to_seq,
        }
        if self.has_session_id:
            marker["session_id"] = self.session_id
        if self.has_session_epoch:
            marker["session_epoch"] = self.session_epoch
        return marker


class BoundedEventQueue(Generic[_T]):
    """Bounded queue with a reserved terminal slot; drains buffered items before throwing."""

    def __init__(
        self,
        max_size: int,
        get_seq: Callable[[_T], int | None],
        get_meta: Callable[[_T], dict[str, Any]],
        on_overflow: Callable[[LaggedEvent], None] | None = None,
    ) -> None:
        self._max_size = max_size
        self._get_seq = get_seq
        self._get_meta = get_meta
        self._on_overflow = on_overflow
        self._items: deque[_T] = deque()
        self._head_drop = DropRange()
        self._terminal_item: _T | None = None
        self._has_terminal = False
        self._error_value: BaseException | None = None
        self._has_error = False
        self._ended = False
        self._done = False
        self._closed = False
        self._waiter: asyncio.Future[None] | None = None

    @property
    def is_ended(self) -> bool:
        return self._ended or self._closed

    @property
    def is_closed(self) -> bool:
        return self._closed

    @property
    def buffered_count(self) -> int:
        return (
            len(self._items)
            + (1 if self._has_terminal else 0)
            + (1 if self._head_drop.has_dropped else 0)
        )

    def push(self, item: _T) -> None:
        if self._ended or self._closed:
            return
        if len(self._items) >= self._max_size:
            self._evict_oldest()
        self._items.append(item)
        self._wake()

    def push_lagged(self, lagged: LaggedEvent) -> None:
        if self._ended or self._closed:
            return
        if not self._items:
            self._head_drop.merge_lagged(lagged)
            self._wake()
            return
        tail = self._items[-1]
        if is_lagged_marker(tail):
            assert isinstance(tail, dict)
            tail["from_seq"] = min(tail["from_seq"], lagged["from_seq"])
            tail["to_seq"] = max(tail["to_seq"], lagged["to_seq"])
            if "session_id" not in tail and "session_id" in lagged:
                tail["session_id"] = lagged["session_id"]
            if "session_epoch" not in tail and "session_epoch" in lagged:
                tail["session_epoch"] = lagged["session_epoch"]
            self._wake()
            return
        if len(self._items) >= self._max_size:
            self._evict_oldest()
        self._items.append(lagged)  # type: ignore[arg-type]
        self._wake()

    def finish(self, terminal: _T | None = None) -> None:
        if self._ended or self._closed:
            return
        self._ended = True
        if terminal is not None:
            self._terminal_item = terminal
            self._has_terminal = True
        self._wake()

    def fail(self, err: BaseException) -> None:
        if self._ended or self._closed:
            return
        self._ended = True
        self._error_value = err
        self._has_error = True
        self._wake()

    def close_early(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._done = True
        self._items.clear()
        self._terminal_item = None
        self._has_terminal = False
        self._error_value = None
        self._has_error = False
        self._head_drop.reset()
        self._wake()

    async def get(self) -> Any:
        """Return next item, or the module sentinel `_END` when exhausted."""
        while True:
            if self._closed or self._done:
                return _END
            if self._head_drop.has_dropped:
                marker = self._head_drop.to_lagged_event()
                self._head_drop.reset()
                return marker
            if self._items:
                return self._items.popleft()
            if self._has_terminal:
                value = self._terminal_item
                self._terminal_item = None
                self._has_terminal = False
                self._done = True
                return value
            if self._has_error:
                err = self._error_value
                self._error_value = None
                self._has_error = False
                self._done = True
                assert err is not None
                raise err
            if self._ended:
                self._done = True
                return _END
            waiter: asyncio.Future[None] = asyncio.get_running_loop().create_future()
            self._waiter = waiter
            try:
                await waiter
            finally:
                if self._waiter is waiter:
                    self._waiter = None

    def _evict_oldest(self) -> None:
        oldest = self._items.popleft()
        if is_lagged_marker(oldest):
            self._head_drop.merge_lagged(oldest)  # type: ignore[arg-type]
        else:
            self._head_drop.merge_seq(self._get_seq(oldest), self._get_meta(oldest))
        marker = self._head_drop.to_lagged_event()
        if self._on_overflow is not None and marker is not None:
            self._on_overflow(marker)

    def _wake(self) -> None:
        waiter = self._waiter
        self._waiter = None
        if waiter is not None and not waiter.done():
            waiter.set_result(None)


END_SENTINEL = _END
