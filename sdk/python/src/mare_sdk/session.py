"""Session object for running turns and managing per-session approval routing."""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import Callable, Mapping
from typing import Any, Protocol

from ._connection import CallbackContext, JsonRpcConnection
from ._protocol_gen import (
    AgentPromptResult,
    AgentWaitParams,
    AgentWaitResult,
    ApprovalRequestParams,
    MareLiveSession,
)
from .errors import MareRpcError, UnsupportedError, attach_request_id

ApprovalHandler = Callable[[ApprovalRequestParams, CallbackContext], Any]
TurnResult = dict[str, Any]

CANCEL_WAIT_TIMEOUT_S = 2.0


def _cancel_wait_task(
    connection: JsonRpcConnection,
    session_id: str,
    turn_id: str,
) -> asyncio.Task[None]:
    async def run() -> None:
        try:
            await asyncio.wait_for(
                connection.request(
                    "agent.cancel",
                    {"session_id": session_id, "turn_id": turn_id},
                ),
                timeout=CANCEL_WAIT_TIMEOUT_S,
            )
        except Exception:
            return

    return asyncio.get_running_loop().create_task(run())


class SessionHost(Protocol):
    @property
    def connection(self) -> JsonRpcConnection: ...

    def supports(self, method: str) -> bool: ...

    def sync_capabilities(self) -> None: ...

    async def await_pending_capabilities(self) -> None: ...

    def on_session_closed(self, session_id: str) -> None: ...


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

    def _dispatch_event(self, event: dict[str, Any]) -> None:
        del event

    def _dispatch_lagged(self, lagged: dict[str, Any]) -> None:
        del lagged

    def _dispatch_snapshot(self, snapshot: dict[str, Any]) -> None:
        del snapshot

    def _dispatch_close(self, err: BaseException) -> None:
        del err
        self._closed = True

    def _track_bg(self, task: asyncio.Task[None]) -> None:
        self._bg_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._bg_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    async def _drain_bg_tasks(self) -> None:
        tasks = list(self._bg_tasks)
        for task in tasks:
            if not task.done():
                task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _best_effort_cancel(self, turn_id: str) -> None:
        if not self._host.supports("agent.cancel") or self._host.connection.is_closed:
            return
        task = _cancel_wait_task(self._host.connection, self.id, turn_id)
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
            if not prompt_task.done():
                def cancel_late(finished: asyncio.Task[Any]) -> None:
                    if finished.cancelled():
                        return
                    exc = finished.exception()
                    if exc is not None:
                        return
                    res = finished.result()
                    late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                    if isinstance(late_turn_id, str) and self._host.supports("agent.cancel"):
                        if not self._host.connection.is_closed:
                            self._track_bg(_cancel_wait_task(self._host.connection, self.id, late_turn_id))

                try:
                    res = await asyncio.wait_for(asyncio.shield(prompt_task), timeout=CANCEL_WAIT_TIMEOUT_S)
                except TimeoutError:
                    prompt_task.add_done_callback(cancel_late)
                except Exception:
                    pass
                else:
                    late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                    if isinstance(late_turn_id, str):
                        await self._best_effort_cancel(late_turn_id)
            else:
                if not prompt_task.cancelled() and prompt_task.exception() is None:
                    res = prompt_task.result()
                    late_turn_id = res.get("turn_id") if isinstance(res, dict) else None
                    if isinstance(late_turn_id, str):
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
