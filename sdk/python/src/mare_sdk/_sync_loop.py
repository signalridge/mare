"""Private event-loop thread, sync iterator wrapper, and daemon handler offloading."""

from __future__ import annotations

import asyncio
import concurrent.futures
import inspect
import threading
import time
from collections.abc import AsyncIterator, Callable, Iterator, Mapping
from typing import Any, TypeVar

from .errors import UsageError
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
            return await outcome
        return outcome

    return offloaded


def wrap_ui_handlers(
    ui: Mapping[str, Callable[..., Any] | None] | None,
) -> dict[str, Callable[..., Any] | None] | None:
    if ui is None:
        return None
    return {k: wrap_sync_handler(v) for k, v in ui.items()}


class LoopThread:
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

    @property
    def thread(self) -> threading.Thread:
        return self._thread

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
        ensure_no_running_loop()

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
            started = False

            def start() -> None:
                nonlocal started
                if done_fut.cancelled():
                    coro.close()
                    return
                started = True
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

            try:
                loop.call_soon_threadsafe(start)
            except RuntimeError:
                coro.close()
                raise UsageError("mare_sdk.sync client is closed") from None

        deadline = None if timeout is None else (time.monotonic() + timeout)
        try:
            while True:
                wait_slice = _INTERRUPT_POLL_S
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        self._cancel_and_settle(loop, task_holder, done_fut, coro, started)
                        raise TimeoutError("mare_sdk.sync operation timed out")
                    wait_slice = min(wait_slice, remaining)
                # Use concurrent.futures.wait() so a caller's own TimeoutError (which is
                # identical to concurrent.futures.TimeoutError in Python 3.11+) is never
                # mistaken for a poll slice expiring.
                done, _ = concurrent.futures.wait((done_fut,), timeout=wait_slice)
                if done:
                    return done_fut.result()
        except KeyboardInterrupt:
            self._cancel_and_settle(loop, task_holder, done_fut, coro, started)
            raise

    @staticmethod
    def _cancel_and_settle(
        loop: asyncio.AbstractEventLoop,
        task_holder: list[asyncio.Task[Any] | None],
        done_fut: concurrent.futures.Future[Any],
        coro: Any,
        started: bool,
    ) -> None:
        def cancel_task() -> None:
            task = task_holder[0]
            if task is not None and not task.done():
                task.cancel()
            elif not done_fut.done():
                done_fut.cancel()
                if not started:
                    try:
                        coro.close()
                    except Exception:
                        pass

        try:
            if not loop.is_closed():
                loop.call_soon_threadsafe(cancel_task)
            elif not started:
                try:
                    coro.close()
                except Exception:
                    pass
                return
        except RuntimeError:
            if not started:
                try:
                    coro.close()
                except Exception:
                    pass
            return

        done, _ = concurrent.futures.wait((done_fut,), timeout=_INTERRUPT_SETTLE_TIMEOUT_S)
        if done:
            try:
                done_fut.result()
            except (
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
