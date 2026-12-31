"""Private event-loop thread, sync iterator wrapper, and daemon handler offloading."""

from __future__ import annotations

import asyncio
import inspect
import threading
import time
from collections.abc import AsyncIterator, Callable, Iterator, Mapping
from dataclasses import dataclass, field
from typing import Any, TypeVar

from .errors import AbortError, TransportClosedError, UsageError
from .registrations import _run_in_daemon_thread

_T = TypeVar("_T")
_INTERRUPT_POLL_S = 0.05
_INTERRUPT_SETTLE_TIMEOUT_S = 2.5
_CLOSE_JOIN_TIMEOUT_S = 5.0


def ensure_no_running_loop() -> None:
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return
    raise UsageError(
        "mare_sdk.sync cannot be called from inside a running asyncio event loop; "
        "use the async mare_sdk API instead"
    )


async def call_sync(fn: Callable[[], _T]) -> _T:
    return fn()


def _format_base_exception(exc: BaseException) -> str:
    text = str(exc)
    return f"{type(exc).__name__}: {text}" if text else type(exc).__name__


def wrap_sync_handler(handler: Callable[..., Any] | None) -> Callable[..., Any] | None:
    """Run sync callback/hook handlers on their own daemon thread so the loop never stalls."""
    if handler is None or inspect.iscoroutinefunction(handler):
        return handler

    async def offloaded(*args: Any, **kwargs: Any) -> Any:
        loop = asyncio.get_running_loop()
        if kwargs:
            outcome = await _run_in_daemon_thread(
                loop, lambda: handler(*args, **kwargs), thread_name="mare-sdk-handler"
            )
        else:
            outcome = await _run_in_daemon_thread(
                loop, handler, *args, thread_name="mare-sdk-handler"
            )
        if inspect.isawaitable(outcome):
            try:
                return await outcome
            except asyncio.CancelledError:
                raise
            except BaseException as exc:
                if isinstance(exc, Exception):
                    raise
                raise RuntimeError(_format_base_exception(exc)) from None
        return outcome

    return offloaded


def wrap_ui_handlers(
    ui: Mapping[str, Callable[..., Any] | None] | None,
) -> dict[str, Callable[..., Any] | None] | None:
    if ui is None:
        return None
    return {k: wrap_sync_handler(v) for k, v in ui.items()}


@dataclass(eq=False)
class _CallWaiter:
    """Single-shot completion signal covering result, error, cancellation, and loop exit."""

    done: threading.Event = field(default_factory=threading.Event)
    _lock: threading.Lock = field(default_factory=threading.Lock)
    _settled: bool = False
    _has_value: bool = False
    _value: Any = None
    _error: BaseException | None = None
    _cancelled: bool = False
    _unstarted_coro: Any = None

    def clear_unstarted_coro(self) -> None:
        with self._lock:
            self._unstarted_coro = None

    def close_unstarted_coro(self) -> None:
        with self._lock:
            coro = self._unstarted_coro
            self._unstarted_coro = None
        if coro is not None:
            try:
                coro.close()
            except Exception:
                pass

    def set_result(self, value: Any) -> None:
        with self._lock:
            if self._settled:
                return
            self._settled = True
            self._has_value = True
            self._value = value
        self.done.set()

    def set_exception(self, exc: BaseException) -> None:
        with self._lock:
            if self._settled:
                return
            self._settled = True
            self._error = exc
        self.done.set()

    def set_cancelled(self, exc: BaseException | None = None) -> None:
        with self._lock:
            if self._settled:
                return
            self._settled = True
            self._cancelled = True
            self._error = exc
        self.done.set()

    @property
    def is_settled(self) -> bool:
        with self._lock:
            return self._settled

    def unwrap(self) -> Any:
        with self._lock:
            if self._has_value:
                return self._value
            if self._error is not None:
                raise self._error
            if self._cancelled:
                raise AbortError("operation was cancelled")
            raise TransportClosedError("mare_sdk.sync operation ended without a result")


class LoopThread:
    """Private daemon thread running a dedicated asyncio event loop."""

    def __init__(self) -> None:
        self._loop: asyncio.AbstractEventLoop | None = None
        self._ready = threading.Event()
        self._stopped = threading.Event()
        self._lock = threading.Lock()
        self._waiters: set[_CallWaiter] = set()
        self._closed = False
        self._closing_loop = False
        self._loop_died_error: TransportClosedError | None = None
        self._thread = threading.Thread(
            target=self._main,
            name="mare-sdk-loop",
            daemon=True,
        )
        self._thread.start()
        self._ready.wait(timeout=5.0)
        if self._loop is None:
            raise RuntimeError("failed to start mare_sdk.sync event-loop thread")

    @property
    def thread(self) -> threading.Thread:
        return self._thread

    def _fail_all_waiters(self, err: TransportClosedError) -> None:
        with self._lock:
            if self._loop_died_error is None:
                self._loop_died_error = err
            waiters = list(self._waiters)
            self._waiters.clear()
        for waiter in waiters:
            waiter.close_unstarted_coro()
            waiter.set_exception(err)

    def _main(self) -> None:
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        self._loop = loop
        self._ready.set()
        death_reason = "mare_sdk.sync client was closed"
        try:
            loop.run_forever()
        except BaseException as exc:
            death_reason = f"mare_sdk.sync event-loop thread stopped ({_format_base_exception(exc)})"
        finally:
            with self._lock:
                self._closing_loop = True
                closed = self._closed
                if not closed and self._loop_died_error is None:
                    self._loop_died_error = TransportClosedError(death_reason)
            try:
                for _ in range(2):
                    pending = [t for t in asyncio.all_tasks(loop) if not t.done()]
                    if not pending:
                        break
                    for task in pending:
                        task.cancel()
                    loop.run_until_complete(asyncio.wait(pending, timeout=0.5))
                loop.run_until_complete(loop.shutdown_asyncgens())
                loop.run_until_complete(loop.shutdown_default_executor())
            except Exception:
                pass
            finally:
                with self._lock:
                    closed = self._closed
                msg = (
                    "mare_sdk.sync client was closed"
                    if closed
                    else death_reason
                )
                self._fail_all_waiters(TransportClosedError(msg))
                asyncio.set_event_loop(None)
                loop.close()
                self._stopped.set()

    def _check_caller_thread(self) -> None:
        if threading.current_thread() is self._thread:
            raise UsageError(
                "cannot call mare_sdk.sync from inside a callback running on the SDK "
                "event-loop thread; use the async Mare client or run the call in another thread"
            )
        ensure_no_running_loop()

    def run(self, coro: Any, *, timeout: float | None = None) -> Any:
        try:
            self._check_caller_thread()
        except BaseException:
            coro.close()
            raise

        waiter = _CallWaiter(_unstarted_coro=coro)
        with self._lock:
            loop = self._loop
            if self._closed or self._stopped.is_set() or loop is None or loop.is_closed():
                waiter.close_unstarted_coro()
                if self._loop_died_error is not None and not self._closed:
                    raise self._loop_died_error
                raise UsageError("mare_sdk.sync client is closed")
            self._waiters.add(waiter)
            task_holder: list[asyncio.Task[Any] | None] = [None]
            started = False

            def start() -> None:
                nonlocal started
                waiter.clear_unstarted_coro()
                with self._lock:
                    closing_loop = self._closing_loop
                    closed = self._closed
                    died_err = self._loop_died_error
                if waiter.is_settled or closing_loop:
                    coro.close()
                    if closing_loop and not waiter.is_settled:
                        err: BaseException = (
                            TransportClosedError("mare_sdk.sync client was closed")
                            if closed
                            else (
                                died_err
                                or TransportClosedError("mare_sdk.sync event-loop thread stopped")
                            )
                        )
                        waiter.set_exception(err)
                    return
                started = True
                task = loop.create_task(coro)
                task_holder[0] = task

                def on_done(finished: asyncio.Task[Any]) -> None:
                    with self._lock:
                        self._waiters.discard(waiter)
                        closed = self._closed
                        died_err = self._loop_died_error
                    if finished.cancelled():
                        if closed:
                            waiter.set_cancelled(
                                TransportClosedError("mare_sdk.sync client was closed")
                            )
                        elif died_err is not None:
                            waiter.set_exception(died_err)
                        else:
                            waiter.set_cancelled(AbortError("operation was cancelled"))
                        return
                    exc = finished.exception()
                    if exc is not None:
                        if isinstance(exc, asyncio.CancelledError):
                            if closed:
                                err: BaseException = TransportClosedError(
                                    "mare_sdk.sync client was closed"
                                )
                            elif died_err is not None:
                                err = died_err
                            else:
                                err = AbortError("operation was cancelled")
                            waiter.set_cancelled(err)
                        elif not isinstance(exc, Exception):
                            waiter.set_exception(RuntimeError(_format_base_exception(exc)))
                        else:
                            waiter.set_exception(exc)
                    else:
                        waiter.set_result(finished.result())

                task.add_done_callback(on_done)

            try:
                loop.call_soon_threadsafe(start)
            except RuntimeError:
                self._waiters.discard(waiter)
                waiter.close_unstarted_coro()
                if self._loop_died_error is not None and not self._closed:
                    raise self._loop_died_error from None
                raise UsageError("mare_sdk.sync client is closed") from None

        deadline = None if timeout is None else (time.monotonic() + timeout)
        try:
            while True:
                wait_slice = _INTERRUPT_POLL_S
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        self._cancel_and_settle(loop, task_holder, waiter, coro, started)
                        raise TimeoutError("mare_sdk.sync operation timed out")
                    wait_slice = min(wait_slice, remaining)
                if waiter.done.wait(timeout=wait_slice):
                    return waiter.unwrap()
                if self._stopped.is_set() and not waiter.is_settled:
                    with self._lock:
                        self._waiters.discard(waiter)
                        err = self._loop_died_error or TransportClosedError(
                            "mare_sdk.sync event-loop thread stopped"
                        )
                    waiter.set_exception(err)
                    return waiter.unwrap()
        except KeyboardInterrupt:
            self._cancel_and_settle(loop, task_holder, waiter, coro, started)
            raise
        finally:
            with self._lock:
                self._waiters.discard(waiter)

    def _cancel_and_settle(
        self,
        loop: asyncio.AbstractEventLoop,
        task_holder: list[asyncio.Task[Any] | None],
        waiter: _CallWaiter,
        coro: Any,
        started: bool,
    ) -> None:
        def cancel_task() -> None:
            task = task_holder[0]
            if task is not None and not task.done():
                task.cancel()
            elif not waiter.is_settled:
                waiter.set_cancelled(AbortError("operation was cancelled"))
                if not started:
                    waiter.close_unstarted_coro()

        try:
            if not loop.is_closed():
                loop.call_soon_threadsafe(cancel_task)
            elif not started:
                waiter.close_unstarted_coro()
                return
        except RuntimeError:
            if not started:
                waiter.close_unstarted_coro()
            return

        waiter.done.wait(timeout=_INTERRUPT_SETTLE_TIMEOUT_S)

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
        if not self._stopped.is_set():
            self._fail_all_waiters(TransportClosedError("mare_sdk.sync client was closed"))


class SyncAsyncIterator(Iterator[_T]):
    """Synchronous iterator wrapper over an async iterator with early-close cleanup."""

    def __init__(self, loop_thread: LoopThread, aiter: AsyncIterator[_T]) -> None:
        self._loop = loop_thread
        self._aiter = aiter
        self._closed = False

    def __iter__(self) -> SyncAsyncIterator[_T]:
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

    def __enter__(self) -> SyncAsyncIterator[_T]:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        del exc_type, exc, tb
        self.close()

    def __del__(self) -> None:
        if self._closed:
            return
        try:
            loop = self._loop._loop
            if loop is not None and not loop.is_closed():
                aclose = getattr(self._aiter, "aclose", None)
                if aclose is not None:

                    def schedule() -> None:
                        task = loop.create_task(aclose())
                        task.add_done_callback(
                            lambda t: None if t.cancelled() else t.exception()
                        )

                    loop.call_soon_threadsafe(schedule)
        except Exception:
            pass
