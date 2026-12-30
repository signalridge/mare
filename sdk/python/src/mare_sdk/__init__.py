"""Official Python client SDK for mare RPC."""

from ._connection import CallbackContext
from ._event_queue import DEFAULT_MAX_BUFFER_SIZE, LaggedEvent
from ._events import EventsFilter
from ._protocol_gen import MARE_VERSION, PROTOCOL_VERSION
from ._transport import (
    MAX_LINE_BYTES,
    StdioLaunchOptions,
    StdioTransport,
    Transport,
    TransportCloseInfo,
)
from .client import ClientInfo, ElicitationHandler, Mare, UiHandler, UiHandlers, from_transport, spawn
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
from .turn import (
    SessionEvent,
    SnapshotEvent,
    TurnEvent,
    TurnHandle,
    is_event,
    is_lagged_event,
    is_snapshot_event,
)

__all__ = [
    "DEFAULT_MAX_BUFFER_SIZE",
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
    "ElicitationHandler",
    "EventsFilter",
    "IncompatibleServerError",
    "LaggedEvent",
    "Mare",
    "MareError",
    "MareRpcError",
    "Session",
    "SessionEvent",
    "SnapshotEvent",
    "StdioLaunchOptions",
    "StdioTransport",
    "Transport",
    "TransportCloseInfo",
    "TransportClosedError",
    "TurnEvent",
    "TurnHandle",
    "TurnResult",
    "UiHandler",
    "UiHandlers",
    "UnsupportedError",
    "UsageError",
    "attach_request_id",
    "bound_error_message",
    "from_transport",
    "is_event",
    "is_lagged_event",
    "is_rejected_before_commit",
    "is_snapshot_event",
    "spawn",
]
