"""Official Python client SDK for mare RPC."""

from ._connection import CallbackContext
from ._events import EventsFilter
from ._protocol_gen import MARE_VERSION, PROTOCOL_VERSION
from ._transport import (
    MAX_LINE_BYTES,
    StdioLaunchOptions,
    StdioTransport,
    Transport,
    TransportCloseInfo,
)
from .client import ClientInfo, Mare, from_transport, spawn
from .errors import (
    REJECTED_BEFORE_COMMIT_CODES,
    AbortError,
    AuthError,
    BusyError,
    IncompatibleServerError,
    MareError,
    MareRpcError,
    TransportClosedError,
    UnsupportedError,
    UsageError,
    attach_request_id,
    bound_error_message,
    is_rejected_before_commit,
)
from .session import ApprovalHandler, Session, TurnResult

__all__ = [
    "MARE_VERSION",
    "MAX_LINE_BYTES",
    "PROTOCOL_VERSION",
    "REJECTED_BEFORE_COMMIT_CODES",
    "AbortError",
    "ApprovalHandler",
    "AuthError",
    "BusyError",
    "CallbackContext",
    "ClientInfo",
    "EventsFilter",
    "IncompatibleServerError",
    "Mare",
    "MareError",
    "MareRpcError",
    "Session",
    "StdioLaunchOptions",
    "StdioTransport",
    "Transport",
    "TransportCloseInfo",
    "TransportClosedError",
    "TurnResult",
    "UnsupportedError",
    "UsageError",
    "attach_request_id",
    "bound_error_message",
    "from_transport",
    "is_rejected_before_commit",
    "spawn",
]
