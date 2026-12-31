"""Optional WebSocket transport for connecting to `mare --web` (`mare-sdk[ws]`)."""

from __future__ import annotations

import asyncio
import inspect
import ipaddress
import logging
import math
import os
import ssl as ssl_mod
from collections import deque
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any, Literal, Protocol
from urllib.parse import parse_qsl, quote, urlencode, urlsplit, urlunsplit

from ._transport import TransportCloseInfo
from .errors import AuthError, TransportClosedError, UsageError, bound_error_message

# Matches stdio / server MAX_LINE (64 MiB).
DEFAULT_MAX_WS_MESSAGE_BYTES = 64 * 1024 * 1024
DEFAULT_MAX_WS_BUFFERED_BYTES = 64 * 1024 * 1024
DEFAULT_WS_CONNECT_TIMEOUT_MS = 10_000
DEFAULT_WS_SHUTDOWN_TIMEOUT_MS = 1_000

WS_CLOSE_AUTH_REVOKED = 4001
WS_CLOSE_UNSUPPORTED_DATA = 1003
WS_CLOSE_MESSAGE_TOO_BIG = 1009
WS_CLOSE_OVERLOADED = 1013

WebSocketAuthTransport = Literal["auto", "header", "query"]

_WS_INSTALL_HINT = (
    'WebSocket support requires the optional "ws" extra; '
    'install it with: pip install "mare-sdk[ws]"'
)

# Silent logger prevents `websockets` from writing Authorization headers or ?token= queries at DEBUG.
_SILENT_LOGGER = logging.getLogger("mare_sdk._ws_silent")
_SILENT_LOGGER.disabled = True
_SILENT_LOGGER.addHandler(logging.NullHandler())
_SILENT_LOGGER.propagate = False


class WebSocketLike(Protocol):
    """Minimal async socket protocol for custom `socket_factory` injection and tests."""

    @property
    def close_code(self) -> int | None: ...

    @property
    def close_reason(self) -> str | None: ...

    async def send(self, data: str) -> None: ...

    async def recv(self) -> str | bytes | bytearray: ...

    async def close(self, code: int = 1000, reason: str = "") -> None: ...


WebSocketFactory = Callable[..., Any]


def redact_token(text: str, token: str | None) -> str:
    """Replace any occurrence of a secret token (raw or URL-encoded) in text."""
    if not token:
        return text
    out = text.replace(token, "[REDACTED]")
    encoded = quote(token, safe="")
    if encoded != token:
        out = out.replace(encoded, "[REDACTED]")
    return out


def _sanitize_url(raw: str) -> str:
    try:
        parsed = urlsplit(raw)
        if not parsed.scheme or not parsed.netloc:
            return "<invalid-url>"
        host = parsed.hostname or ""
        if ":" in host and not host.startswith("["):
            host = f"[{host}]"
        netloc = f"{host}:{parsed.port}" if parsed.port is not None else host
        query = parsed.query
        if query:
            pairs = parse_qsl(query, keep_blank_values=True)
            redacted = [
                (k, "[REDACTED]" if k.lower() == "token" else v)
                for k, v in pairs
            ]
            query = urlencode(redacted)
        return urlunsplit((parsed.scheme, netloc, parsed.path, query, parsed.fragment))
    except ValueError:
        return "<invalid-url>"


def _is_loopback_host(host: str | None) -> bool:
    if not host:
        return False
    normalized = host.strip().lower().rstrip(".")
    if normalized == "localhost" or normalized.endswith(".localhost"):
        return True
    try:
        addr = ipaddress.ip_address(normalized)
    except ValueError:
        return False
    if addr.is_loopback:
        return True
    if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped is not None:
        return addr.ipv4_mapped.is_loopback
    return False


def _resolve_token(token: str | None, token_file: str | None) -> str | None:
    if token is not None and token_file is not None:
        raise UsageError("pass either `token` or `token_file`, not both")
    if token is not None:
        trimmed = token.strip()
        if not trimmed:
            raise UsageError("token must not be empty")
        return trimmed
    if token_file is not None:
        resolved = os.path.abspath(token_file)
        try:
            raw = Path(resolved).read_text(encoding="utf-8")
        except OSError as exc:
            detail = exc.strerror or type(exc).__name__
            raise AuthError(f'failed to read token file "{token_file}" ({detail})') from None
        except UnicodeDecodeError:
            raise AuthError(f'failed to read token file "{token_file}" (invalid UTF-8)') from None
        trimmed = raw.strip()
        if not trimmed:
            raise AuthError(f'token file "{token_file}" is empty')
        return trimmed
    return None


def _append_query_token(url: str, token: str) -> str:
    parsed = urlsplit(url)
    pairs = [(k, v) for k, v in parse_qsl(parsed.query, keep_blank_values=True) if k != "token"]
    pairs.append(("token", token))
    return urlunsplit((parsed.scheme, parsed.netloc, parsed.path, urlencode(pairs), parsed.fragment))


def _validate_positive_ms(value: int | float, name: str) -> float:
    if (
        isinstance(value, bool)
        or not isinstance(value, (int, float))
        or not math.isfinite(value)
        or value < 1
    ):
        raise UsageError(f"{name} must be a positive number")
    return float(value) / 1000.0


def _import_websockets() -> tuple[Any, Any]:
    try:
        from websockets import exceptions as ws_exceptions
        from websockets.asyncio import client as ws_client
    except ImportError as exc:
        raise ImportError(_WS_INSTALL_HINT) from exc
    return ws_client, ws_exceptions


def _extract_http_status(exc: BaseException) -> int | None:
    response = getattr(exc, "response", None)
    status = getattr(response, "status_code", None)
    if isinstance(status, int) and not isinstance(status, bool):
        return status
    status = getattr(exc, "status_code", None)
    if isinstance(status, int) and not isinstance(status, bool):
        return status
    return None


def _format_connect_error(
    exc: BaseException,
    sanitized_url: str,
    token: str | None,
    connect_timeout_ms: int | float,
    ws_exceptions: Any | None,
) -> AuthError | TransportClosedError:
    if isinstance(exc, (AuthError, TransportClosedError, UsageError)):
        return exc  # type: ignore[return-value]
    if ws_exceptions is not None:
        conn_closed = getattr(ws_exceptions, "ConnectionClosed", ())
        if conn_closed and isinstance(exc, conn_closed):
            code = _close_code_from_exc(exc)
            reason = _close_reason_from_exc(exc, token)
            if code == WS_CLOSE_AUTH_REVOKED:
                msg = (
                    f"WebSocket authentication failed (4001): {reason}"
                    if reason
                    else "WebSocket authentication failed (close code 4001)"
                )
                return AuthError(msg, close_code=WS_CLOSE_AUTH_REVOKED, reason=reason)
        invalid_status = getattr(ws_exceptions, "InvalidStatus", ())
        if invalid_status and isinstance(exc, invalid_status):
            status = _extract_http_status(exc)
            if status is not None and 300 <= status < 400:
                return TransportClosedError(
                    f"WebSocket handshake to {sanitized_url} failed with HTTP {status} "
                    "(redirects are not followed)"
                )
            if status is not None:
                return TransportClosedError(
                    f"WebSocket handshake to {sanitized_url} failed with HTTP {status}"
                )
            return TransportClosedError(
                f"WebSocket handshake to {sanitized_url} failed: "
                f"{redact_token(bound_error_message(exc), token)}"
            )
        invalid_proxy = getattr(ws_exceptions, "InvalidProxyStatus", ())
        if invalid_proxy and isinstance(exc, invalid_proxy):
            status = _extract_http_status(exc)
            detail = f"HTTP {status}" if status is not None else redact_token(bound_error_message(exc), token)
            return TransportClosedError(
                f"WebSocket proxy rejected connection to {sanitized_url} ({detail})"
            )
    if isinstance(exc, TimeoutError):
        return TransportClosedError(
            f"WebSocket connect to {sanitized_url} timed out after {int(connect_timeout_ms)}ms"
        )
    if isinstance(exc, ssl_mod.SSLError):
        return TransportClosedError(
            f"WebSocket TLS error connecting to {sanitized_url}: "
            f"{redact_token(bound_error_message(exc), token)}"
        )
    if isinstance(exc, ConnectionRefusedError):
        return TransportClosedError(f"WebSocket connection to {sanitized_url} was refused")
    detail = redact_token(bound_error_message(exc), token)
    return TransportClosedError(f"WebSocket connection to {sanitized_url} failed: {detail}")


def _close_code_from_exc(exc: BaseException) -> int | None:
    rcvd = getattr(exc, "rcvd", None)
    code = getattr(rcvd, "code", None)
    if isinstance(code, int) and not isinstance(code, bool):
        return code
    raw = getattr(exc, "code", None)
    if isinstance(raw, int) and not isinstance(raw, bool):
        return raw
    return None


def _close_reason_from_exc(exc: BaseException, token: str | None) -> str | None:
    rcvd = getattr(exc, "rcvd", None)
    raw = getattr(rcvd, "reason", None)
    if not isinstance(raw, str) or not raw:
        raw = getattr(exc, "reason", None)
    if isinstance(raw, str) and raw:
        return redact_token(bound_error_message(raw), token)
    return None


class WebSocketTransport:
    """Asyncio WebSocket transport for `mare --web` with zero auto-reconnect."""

    def __init__(
        self,
        ws: WebSocketLike,
        sanitized_url: str,
        token: str | None,
        *,
        max_message_bytes: int = DEFAULT_MAX_WS_MESSAGE_BYTES,
        max_buffered_bytes: int = DEFAULT_MAX_WS_BUFFERED_BYTES,
        shutdown_timeout_ms: int | float = DEFAULT_WS_SHUTDOWN_TIMEOUT_MS,
        ws_exceptions: Any | None = None,
    ) -> None:
        self._ws = ws
        self._sanitized_url = sanitized_url
        self._token = token
        self._max_message_bytes = max_message_bytes
        self._max_buffered_bytes = max_buffered_bytes
        self._shutdown_timeout_s = max(0.0, float(shutdown_timeout_ms) / 1000.0)
        self._ws_exceptions = ws_exceptions
        self._loop = asyncio.get_running_loop()

        self._message_listeners: list[Callable[[str], None]] = []
        self._close_listeners: list[Callable[[TransportCloseInfo], None]] = []
        self._outbox: deque[tuple[str, int]] = deque()
        self._buffered_bytes = 0
        self._outbox_event = asyncio.Event()
        self._close_emitted = False
        self._closing_by_client = False
        self._last_close_info: TransportCloseInfo | None = None
        self._close_task: asyncio.Task[None] | None = None
        self._bg_tasks: set[asyncio.Task[None]] = set()

        self._reader_task = self._loop.create_task(self._read_loop())
        self._writer_task = self._loop.create_task(self._write_loop())
        for task in (self._reader_task, self._writer_task):
            task.add_done_callback(self._consume_exception)

    @classmethod
    async def connect(
        cls,
        *,
        url: str,
        token: str | None = None,
        token_file: str | None = None,
        socket_factory: WebSocketFactory | None = None,
        connect_timeout_ms: int | float = DEFAULT_WS_CONNECT_TIMEOUT_MS,
        shutdown_timeout_ms: int | float = DEFAULT_WS_SHUTDOWN_TIMEOUT_MS,
        max_message_bytes: int = DEFAULT_MAX_WS_MESSAGE_BYTES,
        max_buffered_bytes: int = DEFAULT_MAX_WS_BUFFERED_BYTES,
        headers: Mapping[str, str] | None = None,
        auth_transport: WebSocketAuthTransport = "auto",
        proxy: str | bool | None = None,
        ssl: ssl_mod.SSLContext | bool | None = None,
    ) -> WebSocketTransport:
        """Connect to a `mare --web` WebSocket RPC endpoint (`ws://` or `wss://`)."""
        parsed = urlsplit(url)
        if parsed.scheme not in ("ws", "wss"):
            raise UsageError(
                f'unsupported WebSocket protocol "{parsed.scheme}:"; expected ws: or wss:'
            )
        if not parsed.hostname:
            raise UsageError(f"invalid WebSocket URL: {_sanitize_url(url)}")
        if parsed.scheme == "ws" and ssl is not None:
            raise UsageError("`ssl` option is only valid for wss:// URLs")
        if auth_transport not in ("auto", "header", "query"):
            raise UsageError(f'invalid auth_transport "{auth_transport}"')

        timeout_s = _validate_positive_ms(connect_timeout_ms, "connect_timeout_ms")
        _validate_positive_ms(shutdown_timeout_ms, "shutdown_timeout_ms")

        if isinstance(max_message_bytes, bool) or not isinstance(max_message_bytes, int) or max_message_bytes < 1:
            raise UsageError("max_message_bytes must be a positive integer")
        if isinstance(max_buffered_bytes, bool) or not isinstance(max_buffered_bytes, int) or max_buffered_bytes < 1:
            raise UsageError("max_buffered_bytes must be a positive integer")

        resolved_token = _resolve_token(token, token_file)

        ws_client: Any | None = None
        ws_exceptions: Any | None = None
        if socket_factory is None:
            ws_client, ws_exceptions = _import_websockets()

        req_headers: dict[str, str] = dict(headers) if headers is not None else {}
        connect_url = url
        if resolved_token is not None:
            if auth_transport in ("auto", "header"):
                req_headers["Authorization"] = f"Bearer {resolved_token}"
            else:
                connect_url = _append_query_token(url, resolved_token)

        sanitized_url = _sanitize_url(connect_url)

        # Bypass ambient HTTP(S)_PROXY/WS(S)_PROXY/ALL_PROXY for loopback targets unless
        # the caller explicitly passes proxy=True or a proxy URL, so tokens stay local.
        if proxy is None:
            effective_proxy: str | bool | None = None if _is_loopback_host(parsed.hostname) else True
        elif proxy is False:
            effective_proxy = None
        else:
            effective_proxy = proxy

        ws: WebSocketLike
        try:
            if socket_factory is not None:
                raw_ws = socket_factory(
                    connect_url,
                    headers=req_headers if req_headers else None,
                    proxy=effective_proxy,
                    ssl=ssl,
                )
                if inspect.isawaitable(raw_ws):
                    ws = await asyncio.wait_for(raw_ws, timeout=timeout_s)
                else:
                    ws = raw_ws
            else:
                assert ws_client is not None
                kwargs: dict[str, Any] = {
                    "additional_headers": req_headers if req_headers else None,
                    "open_timeout": timeout_s,
                    "close_timeout": max(0.0, float(shutdown_timeout_ms) / 1000.0),
                    "max_size": max_message_bytes,
                    "proxy": effective_proxy,
                    "logger": _SILENT_LOGGER,
                }
                if ssl is not None:
                    kwargs["ssl"] = ssl

                # Refuse all redirects (same-origin and cross-origin) so auth tokens are
                # never forwarded on 3xx responses (websockets 15.0.1 forwarded Authorization).
                class _NoRedirectConnect(ws_client.connect):  # type: ignore[name-defined,misc]
                    def process_redirect(self, exc: Exception) -> Exception:
                        return exc

                ws = await asyncio.wait_for(
                    _NoRedirectConnect(connect_url, **kwargs),
                    timeout=timeout_s,
                )
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            raise _format_connect_error(
                exc,
                sanitized_url,
                resolved_token,
                connect_timeout_ms,
                ws_exceptions,
            ) from None

        return cls(
            ws,
            sanitized_url,
            resolved_token,
            max_message_bytes=max_message_bytes,
            max_buffered_bytes=max_buffered_bytes,
            shutdown_timeout_ms=shutdown_timeout_ms,
            ws_exceptions=ws_exceptions,
        )

    @property
    def url(self) -> str:
        return self._sanitized_url

    def __repr__(self) -> str:
        return f"WebSocketTransport({self._sanitized_url})"

    def __str__(self) -> str:
        return f"WebSocketTransport({self._sanitized_url})"

    def send(self, line: str) -> None:
        if self._close_emitted or self._closing_by_client:
            raise TransportClosedError(f"WebSocket transport is closed ({self._sanitized_url})")
        byte_len = len(line.encode("utf-8"))
        if byte_len > self._max_message_bytes:
            raise TransportClosedError(
                f"outbound WebSocket message ({byte_len} bytes) exceeds limit ({self._max_message_bytes} bytes)"
            )
        if self._buffered_bytes + byte_len > self._max_buffered_bytes:
            err = TransportClosedError(
                f"WebSocket outbound buffer exceeded {self._max_buffered_bytes} bytes (slow reader)"
            )
            self._emit_close(error=err)
            self._spawn_safe_close(WS_CLOSE_OVERLOADED, "overloaded")
            raise err
        self._outbox.append((line, byte_len))
        self._buffered_bytes += byte_len
        self._outbox_event.set()

    def on_message(self, listener: Callable[[str], None]) -> Callable[[], None]:
        self._message_listeners.append(listener)

        def off() -> None:
            try:
                self._message_listeners.remove(listener)
            except ValueError:
                pass

        return off

    def on_close(self, listener: Callable[[TransportCloseInfo], None]) -> Callable[[], None]:
        self._close_listeners.append(listener)
        if self._close_emitted:
            listener(self._last_close_info or TransportCloseInfo(reason="WebSocket closed"))

        def off() -> None:
            try:
                self._close_listeners.remove(listener)
            except ValueError:
                pass

        return off

    async def close(self) -> None:
        """Close this WebSocket connection only; never stops the `mare --web` server."""
        if self._close_task is None:
            self._closing_by_client = True
            self._outbox_event.set()
            self._close_task = self._loop.create_task(self._perform_close())
            self._close_task.add_done_callback(self._consume_exception)
        await asyncio.shield(self._close_task)

    @staticmethod
    def _consume_exception(task: asyncio.Task[Any]) -> None:
        if not task.cancelled():
            task.exception()

    async def _write_loop(self) -> None:
        try:
            while True:
                while self._outbox:
                    line, byte_len = self._outbox.popleft()
                    self._buffered_bytes -= byte_len
                    if self._close_emitted:
                        return
                    try:
                        await self._ws.send(line)
                    except asyncio.CancelledError:
                        raise
                    except Exception as exc:
                        self._handle_socket_exception(exc)
                        return
                if self._closing_by_client or self._close_emitted:
                    return
                self._outbox_event.clear()
                if not self._outbox and not self._closing_by_client and not self._close_emitted:
                    await self._outbox_event.wait()
        except asyncio.CancelledError:
            raise

    async def _read_loop(self) -> None:
        try:
            while not self._close_emitted:
                try:
                    data = await self._ws.recv()
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    self._handle_socket_exception(exc)
                    return

                if self._close_emitted:
                    return
                if not isinstance(data, str):
                    self._emit_close(
                        error=TransportClosedError("received unsupported binary WebSocket frame")
                    )
                    self._spawn_safe_close(WS_CLOSE_UNSUPPORTED_DATA, "binary frames not supported")
                    return
                byte_len = len(data.encode("utf-8"))
                if byte_len > self._max_message_bytes:
                    self._emit_close(
                        error=TransportClosedError(
                            f"received WebSocket message ({byte_len} bytes) exceeding limit ({self._max_message_bytes} bytes)"
                        )
                    )
                    self._spawn_safe_close(WS_CLOSE_MESSAGE_TOO_BIG, "message too large")
                    return
                for listener in list(self._message_listeners):
                    try:
                        listener(data)
                    except Exception as exc:
                        self._loop.call_exception_handler(
                            {
                                "message": "unhandled exception in WebSocket message listener",
                                "exception": exc,
                            }
                        )
        except asyncio.CancelledError:
            raise

    def _handle_socket_exception(self, exc: BaseException) -> None:
        if self._close_emitted:
            return
        if self._ws_exceptions is not None:
            payload_too_big = getattr(self._ws_exceptions, "PayloadTooBig", ())
            if payload_too_big and isinstance(exc, payload_too_big):
                self._emit_close(
                    error=TransportClosedError(
                        f"received WebSocket message exceeding limit ({self._max_message_bytes} bytes)"
                    )
                )
                return

        code = _close_code_from_exc(exc)
        if code is None:
            raw_code = getattr(self._ws, "close_code", None)
            if isinstance(raw_code, int) and not isinstance(raw_code, bool):
                code = raw_code
        reason = _close_reason_from_exc(exc, self._token)
        if reason is None:
            raw_reason = getattr(self._ws, "close_reason", None)
            if isinstance(raw_reason, str) and raw_reason:
                reason = redact_token(bound_error_message(raw_reason), self._token)

        if code == WS_CLOSE_AUTH_REVOKED:
            msg = (
                f"WebSocket authentication failed (4001): {reason}"
                if reason
                else "WebSocket authentication failed (close code 4001)"
            )
            self._emit_close(
                reason=reason,
                error=AuthError(msg, close_code=WS_CLOSE_AUTH_REVOKED, reason=reason),
            )
            return
        if self._closing_by_client:
            self._emit_close(reason=reason or "closed")
            return
        if code is not None:
            detail = f"code {code}: {reason}" if reason else f"code {code}"
            self._emit_close(reason=detail)
            return
        self._emit_close(reason=redact_token(bound_error_message(exc), self._token))

    def _emit_close(
        self,
        *,
        reason: str | None = None,
        error: BaseException | None = None,
    ) -> None:
        if self._close_emitted:
            return
        self._close_emitted = True
        self._outbox.clear()
        self._buffered_bytes = 0
        self._outbox_event.set()
        info = TransportCloseInfo(reason=reason, error=error)
        self._last_close_info = info
        for listener in list(self._close_listeners):
            try:
                listener(info)
            except Exception as exc:
                self._loop.call_exception_handler(
                    {
                        "message": "unhandled exception in WebSocket close listener",
                        "exception": exc,
                    }
                )

    def _spawn_safe_close(self, code: int, reason: str) -> None:
        async def run() -> None:
            try:
                await asyncio.wait_for(
                    self._ws.close(code, reason),
                    timeout=self._shutdown_timeout_s,
                )
            except Exception:
                pass

        task = self._loop.create_task(run())
        self._bg_tasks.add(task)

        def done(finished: asyncio.Task[None]) -> None:
            self._bg_tasks.discard(finished)
            if not finished.cancelled():
                finished.exception()

        task.add_done_callback(done)

    async def _perform_close(self) -> None:
        # Stop waiting on new sends; let queued frames flush briefly if socket is open.
        if not self._close_emitted and self._outbox and not self._writer_task.done():
            await asyncio.wait([self._writer_task], timeout=self._shutdown_timeout_s)
        try:
            await asyncio.wait_for(
                self._ws.close(1000, "client closing"),
                timeout=self._shutdown_timeout_s,
            )
        except Exception:
            pass
        self._emit_close(reason="closed")
        for task in (self._reader_task, self._writer_task):
            if not task.done():
                task.cancel()
        pending = [t for t in (self._reader_task, self._writer_task, *self._bg_tasks) if not t.done()]
        if pending:
            await asyncio.wait(pending, timeout=self._shutdown_timeout_s)
