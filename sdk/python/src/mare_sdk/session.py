"""Session object for running turns and managing per-session approval routing."""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import AsyncIterator, Callable, Mapping, Sequence
from typing import Any, Literal, Protocol

from ._connection import CallbackContext, JsonRpcConnection
from ._events import EventsFilter
from ._protocol_gen import (
    AgentCancelResult,
    AgentPromptResult,
    AgentSteerResult,
    AgentWaitParams,
    AgentWaitResult,
    ApprovalRequestParams,
    EmptyResult,
    MareLiveSession,
    PermissionsSetResult,
    SessionCloseResult,
)
from ._turn_router import SessionTurnRouter
from .errors import (
    MareRpcError,
    TransportClosedError,
    UnsupportedError,
    attach_request_id,
)
from .registrations import (
    HookHandler,
    Registration,
    ToolExposure,
    ToolHandler,
    ToolSideEffect,
)
from .turn import SessionEvent, TurnHandle

ApprovalHandler = Callable[[ApprovalRequestParams, CallbackContext], Any]
TurnResult = dict[str, Any]

CANCEL_WAIT_TIMEOUT_S = 2.0


def _cancel_wait_task(
    connection: JsonRpcConnection,
    session_id: str,
    turn_id: str,
    *,
    wait_for_settle: bool = False,
) -> asyncio.Task[None]:
    loop = asyncio.get_running_loop()

    async def run() -> None:
        deadline = loop.time() + CANCEL_WAIT_TIMEOUT_S
        try:
            remaining = deadline - loop.time()
            if remaining <= 0:
                return
            await asyncio.wait_for(
                connection.request(
                    "agent.cancel",
                    {"session_id": session_id, "turn_id": turn_id},
                ),
                timeout=remaining,
            )
        except Exception:
            return
        if not wait_for_settle or connection.is_closed:
            return
        remaining = deadline - loop.time()
        if remaining <= 0:
            return
        try:
            await asyncio.wait_for(
                connection.request(
                    "agent.wait",
                    {
                        "session_id": session_id,
                        "turn_id": turn_id,
                        "timeout_ms": max(1, int(remaining * 1000)),
                    },
                ),
                timeout=remaining,
            )
        except Exception:
            return

    return loop.create_task(run())


def _delete_queued_task(
    connection: JsonRpcConnection,
    session_id: str,
    input_id: str,
) -> asyncio.Task[None]:
    async def run() -> None:
        try:
            await asyncio.wait_for(
                connection.request(
                    "agent.delete_queued",
                    {"session_id": session_id, "input_id": input_id},
                ),
                timeout=CANCEL_WAIT_TIMEOUT_S,
            )
        except Exception:
            return

    return asyncio.get_running_loop().create_task(run())


class SessionHost(Protocol):
    @property
    def connection(self) -> JsonRpcConnection: ...

    @property
    def events_filter(self) -> EventsFilter | None: ...

    def supports(self, method: str) -> bool: ...

    def sync_capabilities(self) -> None: ...

    async def await_pending_capabilities(self) -> None: ...

    def on_session_closed(self, session_id: str) -> None: ...

    async def register_tool(self, **kwargs: Any) -> Registration: ...

    async def register_hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
        session: Any = None,
    ) -> Registration: ...


def _prompt_error(
    prompt_result: Mapping[str, Any], request_id: str
) -> MareRpcError:
    status = prompt_result.get("status")
    return MareRpcError(
        -32000,
        "internal",
        f'agent.prompt returned status "{status}" without a turn_id',
        dict(prompt_result),
        request_id,
    )


class Session:
    """Represents one live mare session on a `Mare` connection."""

    def __init__(
        self,
        host: SessionHost,
        snapshot: MareLiveSession,
        *,
        on_approval: ApprovalHandler | None = None,
    ) -> None:
        self._host = host
        self.id: str = snapshot["session_id"]
        self._snapshot: MareLiveSession = snapshot
        self._approval_handler: ApprovalHandler | None = on_approval
        self._closed = False
        self._bg_tasks: set[asyncio.Task[None]] = set()
        self._router = SessionTurnRouter(
            self.id,
            self._host.connection,
            self._host.supports,
            self._host.events_filter,
        )

    @property
    def epoch(self) -> str:
        return self._snapshot["session_epoch"]

    @property
    def snapshot(self) -> MareLiveSession:
        return self._snapshot

    @property
    def approval_handler(self) -> ApprovalHandler | None:
        return self._approval_handler

    @property
    def is_closed(self) -> bool:
        return self._closed

    def _update_snapshot(self, snapshot: MareLiveSession) -> None:
        self._snapshot = snapshot

    def on_approval(self, handler: ApprovalHandler | None) -> None:
        """Install or clear the approval handler for this session."""
        self._approval_handler = handler
        self._host.sync_capabilities()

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
        max_progress_updates: int | None = None,
    ) -> Registration:
        """Register a host tool scoped to this session (`scope="session"`).

        WARNING: Host tools execute in this Python process outside mare's sandbox.
        """
        return await self._host.register_tool(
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
            session=self,
            max_progress_updates=max_progress_updates,
        )

    async def hook(
        self,
        event: str,
        handler: HookHandler,
        *,
        prepend: bool | None = None,
        timeout_ms: int | float | None = None,
    ) -> Registration:
        """Subscribe a hook handler scoped to this session (`scope="session"`)."""
        return await self._host.register_hook(
            event,
            handler,
            prepend=prepend,
            timeout_ms=timeout_ms,
            session=self,
        )

    def _dispatch_event(self, event: dict[str, Any]) -> None:
        self._router.handle_event(event)

    def _dispatch_lagged(self, lagged: dict[str, Any]) -> None:
        self._router.handle_lagged(lagged)

    def _dispatch_snapshot(self, snapshot: dict[str, Any]) -> None:
        self._router.handle_snapshot(snapshot)

    def _dispatch_close(self, err: BaseException) -> None:
        self._closed = True
        self._router.handle_transport_closed(err)

    def turn(self, turn_id: str, *, max_buffer: int | None = None) -> TurnHandle:
        """Late-join an already-started turn (receives future events only)."""
        return self._router.join_turn(turn_id, max_buffer=max_buffer)

    def events(self, *, max_buffer: int | None = None) -> AsyncIterator[SessionEvent]:
        """Stream all events for this session, including `snapshot` and `lagged` markers."""
        return self._router.subscribe_events(max_buffer=max_buffer)

    async def stream(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        when_busy: Literal["queue", "reject"] = "queue",
        output_schema: dict[str, Any] | None = None,
        effort: str | None = None,
        request_id: str | None = None,
        max_buffer: int | None = None,
    ) -> TurnHandle:
        """Submit a prompt and return a `TurnHandle` for streaming, steering, and cancellation."""
        if not self._host.supports("agent.prompt"):
            raise UnsupportedError("agent.prompt")

        req_id = request_id if request_id is not None else str(uuid.uuid4())
        await self._host.await_pending_capabilities()

        params: dict[str, Any] = {
            "session_id": self.id,
            "input": prompt,
            "request_id": req_id,
            "when_busy": when_busy,
        }
        if output_schema is not None:
            params["output_schema"] = output_schema
        if effort is not None:
            params["effort"] = effort

        handle: TurnHandle | None = None
        handle_error: BaseException | None = None
        cancelled = False

        def on_result(raw: Any) -> None:
            nonlocal handle, handle_error
            if cancelled or not isinstance(raw, dict):
                return
            try:
                turn_id = raw.get("turn_id")
                if isinstance(turn_id, str) and turn_id:
                    handle = self._router.create_started_handle(turn_id, max_buffer=max_buffer)
                elif raw.get("status") == "queued" and isinstance(raw.get("input_id"), str) and raw["input_id"]:
                    handle = self._router.create_queued_handle(raw["input_id"], max_buffer=max_buffer)
            except BaseException as exc:
                handle_error = exc

        self._router.begin_pending_prompt()
        loop = asyncio.get_running_loop()
        prompt_task: asyncio.Task[Any] = loop.create_task(
            self._host.connection.request("agent.prompt", params, on_result=on_result)
        )
        self._track_bg(prompt_task)
        try:
            prompt_result = await asyncio.shield(prompt_task)
        except asyncio.CancelledError:
            cancelled = True
            self._cancel_stream_prompt_in_flight(prompt_task)
            raise
        except Exception as exc:
            if handle_error is not None:
                raise handle_error from None
            raise attach_request_id(exc, req_id) from None
        finally:
            self._router.end_pending_prompt()

        if handle_error is not None:
            raise handle_error
        if handle is None:
            raise _prompt_error(prompt_result, req_id)
        return handle

    def _cancel_stream_prompt_in_flight(self, prompt_task: asyncio.Task[Any]) -> None:
        def cleanup(finished: asyncio.Task[Any]) -> None:
            if finished.cancelled() or finished.exception() is not None:
                return
            if self._host.connection.is_closed:
                return
            res = finished.result()
            if not isinstance(res, dict):
                return
            turn_id = res.get("turn_id")
            if isinstance(turn_id, str) and turn_id and self._host.supports("agent.cancel"):
                self._track_bg(_cancel_wait_task(self._host.connection, self.id, turn_id))
            elif (
                res.get("status") == "queued"
                and isinstance(res.get("input_id"), str)
                and res["input_id"]
                and self._host.supports("agent.delete_queued")
            ):
                self._track_bg(_delete_queued_task(self._host.connection, self.id, res["input_id"]))

        if prompt_task.done():
            cleanup(prompt_task)
        else:
            prompt_task.add_done_callback(cleanup)

    async def steer(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        expected_turn_id: str | None = None,
        request_id: str | None = None,
        client_id: str | None = None,
        source: str | None = None,
    ) -> AgentSteerResult:
        """Inject steering input into the session's active turn."""
        if not self._host.supports("agent.steer"):
            raise UnsupportedError("agent.steer")
        req_id = request_id if request_id is not None else str(uuid.uuid4())
        params: dict[str, Any] = {
            "session_id": self.id,
            "input": prompt,
            "request_id": req_id,
        }
        if expected_turn_id is not None:
            params["expected_turn_id"] = expected_turn_id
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
        turn_id: str | None = None,
        halt: bool = False,
        clear_queue: bool | None = None,
        reason: str | None = None,
        request_id: str | None = None,
    ) -> AgentCancelResult:
        """Cancel or halt a turn on this session."""
        if not self._host.supports("agent.cancel"):
            raise UnsupportedError("agent.cancel")
        params: dict[str, Any] = {
            "session_id": self.id,
            "mode": "halt" if halt else "cancel",
        }
        if turn_id is not None:
            params["turn_id"] = turn_id
        if clear_queue is not None:
            params["clear_queue"] = clear_queue
        if reason is not None:
            params["reason"] = reason
        if request_id is not None:
            params["request_id"] = request_id
        return await self._host.connection.request("agent.cancel", params)

    async def set_options(self, values: Mapping[str, Any]) -> EmptyResult:
        """Set session options via `options.set`."""
        if not self._host.supports("options.set"):
            raise UnsupportedError("options.set")
        return await self._host.connection.request(
            "options.set",
            {"session_id": self.id, "values": dict(values)},
        )

    async def set_permission(
        self,
        name: str,
        *,
        confirm: bool | None = None,
    ) -> PermissionsSetResult:
        """Switch the session's permission preset via `permissions.set`."""
        if not self._host.supports("permissions.set"):
            raise UnsupportedError("permissions.set")
        params: dict[str, Any] = {"session_id": self.id, "name": name}
        if confirm is not None:
            params["confirm"] = confirm
        return await self._host.connection.request("permissions.set", params)

    async def close(self, *, if_unused: bool | None = None) -> SessionCloseResult:
        """Close this session via `session.close` and detach active listeners if closed."""
        if not self._host.supports("session.close"):
            raise UnsupportedError("session.close")
        params: dict[str, Any] = {"session_id": self.id}
        if if_unused is not None:
            params["if_unused"] = if_unused
        result: SessionCloseResult = await self._host.connection.request("session.close", params)
        if result.get("closed") is not False:
            self._closed = True
            self._router.handle_session_closed(TransportClosedError("session closed"))
            await self._drain_bg_tasks()
            self._host.on_session_closed(self.id)
        return result

    def _track_bg(self, task: asyncio.Task[None]) -> None:
        self._bg_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._bg_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    async def _drain_bg_tasks(self) -> None:
        await self._router.drain_tasks()
        tasks = list(self._bg_tasks)
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _best_effort_cancel(self, turn_id: str) -> None:
        if not self._host.supports("agent.cancel") or self._host.connection.is_closed:
            return
        task = _cancel_wait_task(
            self._host.connection,
            self.id,
            turn_id,
            wait_for_settle=self._host.supports("agent.wait"),
        )
        self._track_bg(task)
        try:
            await asyncio.shield(task)
        except asyncio.CancelledError:
            # Keep the cancellation request running in the background while CancelledError propagates.
            pass

    async def run(
        self,
        prompt: str | list[dict[str, Any]],
        *,
        output_schema: dict[str, Any] | None = None,
        parse: Callable[[Any], Any] | None = None,
        request_id: str | None = None,
        effort: str | None = None,
    ) -> TurnResult:
        """Submit a prompt with `when_busy="reject"` and await `agent.wait`.

        When the awaiting task is cancelled, sends `agent.cancel` for the turn and
        re-raises `asyncio.CancelledError`.
        """
        if not self._host.supports("agent.prompt"):
            raise UnsupportedError("agent.prompt")
        if not self._host.supports("agent.wait"):
            raise UnsupportedError("agent.wait")

        req_id = request_id if request_id is not None else str(uuid.uuid4())
        await self._host.await_pending_capabilities()

        params: dict[str, Any] = {
            "session_id": self.id,
            "input": prompt,
            "request_id": req_id,
            "when_busy": "reject",
        }
        if output_schema is not None:
            params["output_schema"] = output_schema
        if effort is not None:
            params["effort"] = effort

        loop = asyncio.get_running_loop()
        prompt_task: asyncio.Task[Any] = loop.create_task(
            self._host.connection.request("agent.prompt", params)
        )
        self._track_bg(prompt_task)
        try:
            prompt_result: AgentPromptResult = await asyncio.shield(prompt_task)
        except asyncio.CancelledError:
            # Register the late cancel callback BEFORE awaiting so a second CancelledError
            # during cleanup cannot drop the cancellation and leave the turn running.
            cancel_started = False
            late_cancel_task: asyncio.Task[None] | None = None

            def start_late_cancel(finished: asyncio.Task[Any]) -> None:
                nonlocal cancel_started, late_cancel_task
                if cancel_started or finished.cancelled() or finished.exception() is not None:
                    return
                res = finished.result()
                late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                if (
                    isinstance(late_turn_id, str)
                    and late_turn_id
                    and self._host.supports("agent.cancel")
                    and not self._host.connection.is_closed
                ):
                    cancel_started = True
                    late_cancel_task = _cancel_wait_task(
                        self._host.connection,
                        self.id,
                        late_turn_id,
                        wait_for_settle=self._host.supports("agent.wait"),
                    )
                    self._track_bg(late_cancel_task)

            if not prompt_task.done():
                prompt_task.add_done_callback(start_late_cancel)
                try:
                    res = await asyncio.wait_for(
                        asyncio.shield(prompt_task), timeout=CANCEL_WAIT_TIMEOUT_S
                    )
                except TimeoutError:
                    pass
                except Exception:
                    pass
                else:
                    if late_cancel_task is not None:
                        await asyncio.shield(late_cancel_task)
                    elif not cancel_started:
                        late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                        if isinstance(late_turn_id, str) and late_turn_id:
                            cancel_started = True
                            await self._best_effort_cancel(late_turn_id)
            else:
                if not prompt_task.cancelled() and prompt_task.exception() is None:
                    res = prompt_task.result()
                    late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                    if isinstance(late_turn_id, str) and late_turn_id:
                        cancel_started = True
                        await self._best_effort_cancel(late_turn_id)
            raise
        except Exception as exc:
            raise attach_request_id(exc, req_id) from None

        turn_id = prompt_result.get("turn_id")
        if not isinstance(turn_id, str) or not turn_id:
            raise _prompt_error(prompt_result, req_id)

        wait_params: AgentWaitParams = {
            "session_id": self.id,
            "turn_id": turn_id,
        }
        try:
            wait_result: AgentWaitResult = await self._host.connection.request(
                "agent.wait", wait_params
            )
        except asyncio.CancelledError:
            await self._best_effort_cancel(turn_id)
            raise
        except Exception as exc:
            raise attach_request_id(exc, req_id) from None

        result: dict[str, Any] = dict(wait_result)
        if (
            parse is not None
            and result.get("status") == "completed"
            and "structured" in result
            and result["structured"] is not None
        ):
            result["parsed"] = parse(result["structured"])
        return result
