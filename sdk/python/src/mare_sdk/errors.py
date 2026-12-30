"""Typed error hierarchy for the mare Python SDK."""

from __future__ import annotations

from typing import Any, Final

REJECTED_BEFORE_COMMIT_CODES: Final[frozenset[str]] = frozenset(
    {
        "parse_error",
        "invalid_request",
        "method_not_found",
        "overloaded",
        "denied",
        "invalid_arguments",
        "unknown_session",
        "unsupported",
        "request_id_conflict",
        "busy",
        "agent.rejected",
        "agent.no_active_turn",
        "agent.turn_mismatch",
    }
)


def is_rejected_before_commit(data_code: str) -> bool:
    """Return True if mare rejected the request before committing any state."""
    return data_code in REJECTED_BEFORE_COMMIT_CODES


def bound_error_message(err: BaseException | str, max_len: int = 512) -> str:
    """Extract a bounded message string from an exception without tracebacks."""
    raw = str(err) if isinstance(err, BaseException) else err
    if len(raw) <= max_len:
        return raw
    return f"{raw[: max(0, max_len - 3)]}..."


class MareError(Exception):
    """Base class for all errors raised by the mare SDK."""


class MareRpcError(MareError):
    """JSON-RPC error returned by mare."""

    def __init__(
        self,
        code: int,
        data_code: str,
        message: str,
        data: Any = None,
        request_id: str | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.data_code = data_code
        self.data = data
        self.request_id = request_id
        self.retryable_before_commit = is_rejected_before_commit(data_code)


class BusyError(MareRpcError):
    """Raised when `agent.prompt` with `when_busy="reject"` hits a busy session."""

    def __init__(
        self,
        code: int,
        message: str,
        data: Any = None,
        request_id: str | None = None,
    ) -> None:
        super().__init__(code, "busy", message, data, request_id)


class TransportClosedError(MareError):
    """Raised when the underlying transport closes or fails."""

    def __init__(
        self,
        message: str,
        *,
        stderr_tail: str | None = None,
        exit_code: int | None = None,
        signal: int | None = None,
        request_id: str | None = None,
        cause: BaseException | None = None,
    ) -> None:
        self.base_message = message
        suffix = f"\nstderr tail:\n{stderr_tail}" if stderr_tail else ""
        super().__init__(f"{message}{suffix}")
        self.stderr_tail = stderr_tail
        self.exit_code = exit_code
        self.signal = signal
        self.request_id = request_id
        if cause is not None:
            self.__cause__ = cause


class IncompatibleServerError(MareError):
    """Raised when the server reports an incompatible RPC protocol major version."""

    def __init__(self, sdk_protocol: str, server_protocol: str) -> None:
        super().__init__(
            f"incompatible RPC protocol version: SDK speaks {sdk_protocol}, server speaks {server_protocol}"
        )
        self.sdk_protocol = sdk_protocol
        self.server_protocol = server_protocol


class UnsupportedError(MareError):
    """Raised locally when the server did not advertise a required RPC method."""

    def __init__(self, method: str) -> None:
        super().__init__(f'server does not support method "{method}"')
        self.method = method


class UsageError(MareError):
    """Raised on invalid SDK usage."""


class AbortError(MareError):
    """Raised when a queued prompt or operation is aborted before completing."""

    def __init__(self, message: str = "operation aborted", request_id: str | None = None) -> None:
        super().__init__(message)
        self.request_id = request_id


class AuthError(MareError):
    """Raised when authentication fails."""

    def __init__(
        self,
        message: str,
        *,
        close_code: int | None = None,
        reason: str | None = None,
    ) -> None:
        super().__init__(message)
        self.close_code = close_code
        self.reason = reason


def attach_request_id(err: BaseException, request_id: str) -> BaseException:
    """Attach `request_id` to indeterminate errors for safe caller-driven retries."""
    if isinstance(err, TransportClosedError) and err.request_id is None:
        return TransportClosedError(
            err.base_message,
            stderr_tail=err.stderr_tail,
            exit_code=err.exit_code,
            signal=err.signal,
            request_id=request_id,
            cause=err.__cause__,
        )
    if (
        isinstance(err, MareRpcError)
        and not err.retryable_before_commit
        and err.request_id is None
    ):
        return MareRpcError(err.code, err.data_code, str(err), err.data, request_id)
    if isinstance(err, AbortError) and err.request_id is None:
        return AbortError(str(err), request_id)
    return err
