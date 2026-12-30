"""Unit tests for the optional Python WebSocket transport (`mare-sdk[ws]`)."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import logging
import os
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, quote, urlsplit

import mare_sdk
from helpers import temp_base
from mare_sdk import (
    PROTOCOL_VERSION,
    AuthError,
    TransportClosedError,
    UsageError,
    WebSocketTransport,
    redact_token,
)

HAS_WEBSOCKETS = importlib.util.find_spec("websockets") is not None
REQUIRE_WS = os.environ.get("MARE_REQUIRE_WS_TESTS") == "1"


def _ws_skip_decorator() -> Any:
    if HAS_WEBSOCKETS or REQUIRE_WS:
        return lambda obj: obj
    return unittest.skip(
        "websockets not installed; install mare-sdk[ws] (pip install 'websockets>=15,<18') "
        "to run live WebSocket transport tests"
    )


class MockWsClosedError(Exception):
    def __init__(self, code: int | None = None, reason: str = "") -> None:
        super().__init__(reason or f"closed {code}")
        self.code = code
        self.reason = reason


class MockWebSocket:
    def __init__(self, url: str, headers: dict[str, str] | None, proxy: Any, ssl_ctx: Any) -> None:
        self.url = url
        self.headers = headers
        self.proxy = proxy
        self.ssl_ctx = ssl_ctx
        self.close_code: int | None = None
        self.close_reason: str | None = None
        self.sent: list[str] = []
        self.close_calls: list[tuple[int, str]] = []
        self._incoming: asyncio.Queue[str | bytes | BaseException] = asyncio.Queue()
        self._responder: Any = None

    def attach_rpc_responder(self) -> None:
        self._responder = True

    def push_message(self, data: str | bytes) -> None:
        self._incoming.put_nowait(data)

    def push_close(self, code: int | None = None, reason: str = "") -> None:
        self.close_code = code
        self.close_reason = reason
        self._incoming.put_nowait(MockWsClosedError(code, reason))

    async def send(self, data: str) -> None:
        self.sent.append(data)
        if not self._responder:
            return
        msg = json.loads(data)
        req_id = msg.get("id")
        if req_id is None:
            return
        method = msg.get("method")
        if method == "initialize":
            self.push_message(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocol_version": PROTOCOL_VERSION,
                            "server": {"name": "mock-ws", "version": "1.3.0"},
                            "capabilities": {
                                "methods": ["initialize", "shutdown", "events.subscribe", "status.get"],
                                "callbacks": {
                                    "callbacks": False,
                                    "ui": False,
                                    "approvals": False,
                                    "elicitation": False,
                                },
                            },
                        },
                    }
                )
            )
        elif method == "events.subscribe":
            self.push_message(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"mode": "live", "session_epoch": "e0", "seq": 1},
                    }
                )
            )
        elif method == "shutdown":
            self.push_message(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": {}}))

    async def recv(self) -> str | bytes:
        item = await self._incoming.get()
        if isinstance(item, BaseException):
            raise item
        return item

    async def close(self, code: int = 1000, reason: str = "") -> None:
        self.close_calls.append((code, reason))
        if self.close_code is None:
            self.close_code = code
            self.close_reason = reason
        self._incoming.put_nowait(MockWsClosedError(code, reason))


class WebSocketUnitTests(unittest.IsolatedAsyncioTestCase):
    def test_importing_mare_sdk_does_not_require_websockets(self) -> None:
        src = str(Path(__file__).resolve().parents[1] / "src")
        env = {**os.environ, "PYTHONPATH": src}
        proc = subprocess.run(
            [
                sys.executable,
                "-X",
                "dev",
                "-W",
                "error",
                "-c",
                "import sys, mare_sdk; assert 'websockets' not in sys.modules",
            ],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

    async def test_connect_without_websockets_gives_clear_install_hint(self) -> None:
        # Simulate missing `websockets` package even when installed in this venv.
        src = str(Path(__file__).resolve().parents[1] / "src")
        env = {**os.environ, "PYTHONPATH": src}
        code = (
            "import asyncio, builtins, mare_sdk\n"
            "orig_import = builtins.__import__\n"
            "def block_ws(name, *a, **kw):\n"
            "    if name == 'websockets' or name.startswith('websockets.'):\n"
            "        raise ModuleNotFoundError(\"No module named 'websockets'\")\n"
            "    return orig_import(name, *a, **kw)\n"
            "builtins.__import__ = block_ws\n"
            "async def run():\n"
            "    try:\n"
            "        await mare_sdk.connect(url='ws://127.0.0.1:1/rpc', token='abc')\n"
            "    except ImportError as exc:\n"
            "        assert 'mare-sdk[ws]' in str(exc), str(exc)\n"
            "    else:\n"
            "        raise AssertionError('expected ImportError')\n"
            "asyncio.run(run())\n"
        )
        proc = subprocess.run(
            [sys.executable, "-X", "dev", "-W", "error", "-c", code],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

    async def test_header_query_auth_token_redaction_and_proxy_defaults(self) -> None:
        secret = "super-secret-token+slash=1"
        captured: list[MockWebSocket] = []

        def factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            ws = MockWebSocket(url, headers, proxy, ssl)
            captured.append(ws)
            return ws

        t_header = await WebSocketTransport.connect(
            url="ws://127.0.0.1:9999/rpc",
            token=secret,
            socket_factory=factory,
        )
        self.assertEqual(captured[-1].headers, {"Authorization": f"Bearer {secret}"})
        self.assertEqual(captured[-1].url, "ws://127.0.0.1:9999/rpc")
        self.assertIsNone(captured[-1].proxy)
        self.assertNotIn(secret, repr(t_header))
        self.assertNotIn(secret, str(t_header))
        await t_header.close()

        t_query = await WebSocketTransport.connect(
            url="ws://localhost:9999/rpc",
            token=secret,
            auth_transport="query",
            socket_factory=factory,
        )
        self.assertIsNone(captured[-1].headers)
        self.assertIsNone(captured[-1].proxy)
        self.assertEqual(parse_qs(urlsplit(captured[-1].url).query)["token"], [secret])
        self.assertNotIn(secret, repr(t_query))
        self.assertNotIn(quote(secret, safe=""), repr(t_query))
        await t_query.close()

        t_v6 = await WebSocketTransport.connect(
            url="ws://[::1]:9999/rpc",
            token=secret,
            socket_factory=factory,
        )
        self.assertIsNone(captured[-1].proxy)
        await t_v6.close()

        t_remote = await WebSocketTransport.connect(
            url="wss://example.com:443/rpc",
            token=secret,
            socket_factory=factory,
        )
        self.assertIs(captured[-1].proxy, True)
        await t_remote.close()

        t_remote_no_proxy = await WebSocketTransport.connect(
            url="wss://example.com:443/rpc",
            token=secret,
            proxy=False,
            socket_factory=factory,
        )
        self.assertIsNone(captured[-1].proxy)
        await t_remote_no_proxy.close()

        t_explicit_proxy = await WebSocketTransport.connect(
            url="ws://127.0.0.1:9999/rpc",
            token=secret,
            proxy="http://127.0.0.1:8080",
            socket_factory=factory,
        )
        self.assertEqual(captured[-1].proxy, "http://127.0.0.1:8080")
        await t_explicit_proxy.close()

        self.assertEqual(
            redact_token(f"bad {secret} and {quote(secret, safe='')}", secret),
            "bad [REDACTED] and [REDACTED]",
        )

        # Strip URL userinfo from repr/str.
        t_userinfo = await WebSocketTransport.connect(
            url="ws://alice:SECRETPW@127.0.0.1:9999/rpc",
            socket_factory=factory,
        )
        self.assertNotIn("alice", repr(t_userinfo))
        self.assertNotIn("SECRETPW", repr(t_userinfo))
        await t_userinfo.close()

    async def test_token_file_and_argument_validation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-sdk-py-ws-", dir=temp_base()) as tmp:
            root = Path(tmp)
            missing = root / "missing"
            empty = root / "empty"
            tok_file = root / "token"
            empty.write_text("  \n", encoding="utf-8")
            tok_file.write_text("file-secret-value\n", encoding="utf-8")

            with self.assertRaises(AuthError) as cm_missing:
                await WebSocketTransport.connect(url="ws://127.0.0.1:9999/rpc", token_file=str(missing))
            self.assertIn(str(missing), str(cm_missing.exception))

            with self.assertRaises(AuthError) as cm_empty:
                await WebSocketTransport.connect(url="ws://127.0.0.1:9999/rpc", token_file=str(empty))
            self.assertIn(str(empty), str(cm_empty.exception))

            captured_headers: list[Any] = []

            def factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
                captured_headers.append(headers)
                return MockWebSocket(url, headers, proxy, ssl)

            t = await WebSocketTransport.connect(
                url="ws://127.0.0.1:9999/rpc",
                token_file=str(tok_file),
                socket_factory=factory,
            )
            self.assertEqual(captured_headers[-1], {"Authorization": "Bearer file-secret-value"})
            await t.close()

            with self.assertRaises(UsageError):
                await WebSocketTransport.connect(
                    url="ws://127.0.0.1:9999/rpc",
                    token="a",
                    token_file=str(tok_file),
                )
            with self.assertRaises(UsageError):
                await WebSocketTransport.connect(url="http://127.0.0.1:9999/rpc", token="a")
            with self.assertRaises(UsageError):
                await WebSocketTransport.connect(
                    url="ws://127.0.0.1:9999/rpc",
                    token="a",
                    ssl=True,
                )

    async def test_4001_gives_auth_error_without_leak_or_reconnect(self) -> None:
        secret = "tok-must-never-leak"
        calls = 0

        async def fail_4001(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            nonlocal calls
            calls += 1
            raise MockWsClosedError(4001, f"bad token {secret}")

        # Wrap with websockets exception emulation through AuthError check:
        async def fail_auth_factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            nonlocal calls
            calls += 1
            raise AuthError("WebSocket authentication failed (close code 4001)", close_code=4001)

        with self.assertRaises(AuthError) as cm:
            await WebSocketTransport.connect(
                url="ws://127.0.0.1:9999/rpc",
                token=secret,
                socket_factory=fail_auth_factory,
            )
        self.assertEqual(cm.exception.close_code, 4001)
        self.assertNotIn(secret, str(cm.exception))
        self.assertEqual(calls, 1)

        active: list[MockWebSocket] = []

        def open_factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            nonlocal calls
            calls += 1
            ws = MockWebSocket(url, headers, proxy, ssl)
            ws.attach_rpc_responder()
            active.append(ws)
            return ws

        async with await mare_sdk.connect(
            url="ws://127.0.0.1:9999/rpc",
            token=secret,
            socket_factory=open_factory,
        ) as mare:
            pending = asyncio.create_task(mare.call("status.get", {}))
            await asyncio.sleep(0.01)
            active[0].push_close(4001, f"rotated {secret}")
            with self.assertRaises(AuthError) as cm_post:
                await pending
            self.assertEqual(cm_post.exception.close_code, 4001)
            self.assertNotIn(secret, str(cm_post.exception))
        # No automatic reconnect occurred.
        self.assertEqual(calls, 2)

        # Also ensure KeyboardInterrupt / SystemExit propagate untouched from socket_factory.
        def fail_interrupt(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            raise KeyboardInterrupt()

        with self.assertRaises(KeyboardInterrupt):
            await WebSocketTransport.connect(
                url="ws://127.0.0.1:9999/rpc",
                socket_factory=fail_interrupt,
            )

        # Hanging initialize handshake after WS upgrade must time out within connect_timeout_ms.
        silent_ws_list: list[MockWebSocket] = []

        def silent_open_factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            ws = MockWebSocket(url, headers, proxy, ssl)
            silent_ws_list.append(ws)
            return ws

        started = asyncio.get_running_loop().time()
        with self.assertRaises(TransportClosedError) as cm_init:
            await mare_sdk.connect(
                url="ws://127.0.0.1:9999/rpc",
                token=secret,
                connect_timeout_ms=120,
                socket_factory=silent_open_factory,
            )
        elapsed = asyncio.get_running_loop().time() - started
        self.assertIn("timed out", str(cm_init.exception).lower())
        self.assertIn("ws://127.0.0.1:9999/rpc", str(cm_init.exception))
        self.assertNotIn("WebSocketTransport(", str(cm_init.exception))
        self.assertNotIn(secret, str(cm_init.exception))
        self.assertLess(elapsed, 2.0)
        self.assertTrue(silent_ws_list[0].close_calls)

        # Also ensure TLS errors redact token.
        async def fail_tls(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            raise ssl_mod.SSLError(f"cert rejected for {secret}")

        ssl_mod = ssl
        with self.assertRaises(TransportClosedError) as cm_tls:
            await WebSocketTransport.connect(
                url="wss://127.0.0.1:9999/rpc",
                token=secret,
                socket_factory=fail_tls,
            )
        self.assertIn("TLS error", str(cm_tls.exception))
        self.assertNotIn(secret, str(cm_tls.exception))
        del fail_4001

    async def test_binary_frame_and_size_and_buffer_limits(self) -> None:
        ws_list: list[MockWebSocket] = []

        def factory(url: str, *, headers: Any, proxy: Any, ssl: Any) -> MockWebSocket:
            ws = MockWebSocket(url, headers, proxy, ssl)
            ws_list.append(ws)
            return ws

        t1 = await WebSocketTransport.connect(
            url="ws://127.0.0.1:9999/rpc",
            socket_factory=factory,
        )
        closes1: list[Any] = []
        t1.on_close(lambda info: closes1.append(info.error))
        ws_list[-1].push_message(b"\x01\x02\x03")
        await asyncio.sleep(0.02)
        self.assertIsInstance(closes1[0], TransportClosedError)
        self.assertIn("binary", str(closes1[0]))
        self.assertEqual(ws_list[-1].close_calls[0][0], 1003)
        await t1.close()

        t2 = await WebSocketTransport.connect(
            url="ws://127.0.0.1:9999/rpc",
            max_message_bytes=16,
            socket_factory=factory,
        )
        closes2: list[Any] = []
        t2.on_close(lambda info: closes2.append(info.error))
        with self.assertRaises(TransportClosedError):
            t2.send("x" * 20)
        ws_list[-1].push_message("y" * 20)
        await asyncio.sleep(0.02)
        self.assertIsInstance(closes2[0], TransportClosedError)
        self.assertIn("exceeding limit", str(closes2[0]))
        self.assertEqual(ws_list[-1].close_calls[0][0], 1009)
        await t2.close()

        t3 = await WebSocketTransport.connect(
            url="ws://127.0.0.1:9999/rpc",
            max_buffered_bytes=10,
            socket_factory=factory,
        )
        t3.send("123456")
        with self.assertRaises(TransportClosedError):
            t3.send("abcdef")
        await asyncio.sleep(0.02)
        self.assertEqual(ws_list[-1].close_calls[0][0], 1013)
        await t3.close()


@_ws_skip_decorator()
class WebSocketRealLibraryTests(unittest.IsolatedAsyncioTestCase):
    async def test_refused_404_silent_server_and_proxy_bypass_with_real_websockets(self) -> None:
        if not HAS_WEBSOCKETS:
            self.fail(
                "MARE_REQUIRE_WS_TESTS=1 but websockets is not installed; install mare-sdk[ws]"
            )
        secret = "real-ws-secret-token"

        # 1. Refused port.
        probe = socket.socket()
        probe.bind(("127.0.0.1", 0))
        refused_port = probe.getsockname()[1]
        probe.close()
        with self.assertRaises(TransportClosedError) as cm_refused:
            await WebSocketTransport.connect(
                url=f"ws://127.0.0.1:{refused_port}/rpc",
                token=secret,
                connect_timeout_ms=2000,
            )
        self.assertIn("refused", str(cm_refused.exception).lower())
        self.assertNotIn(secret, str(cm_refused.exception))

        # 2. HTTP 404.
        class Handler404(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                body = b"not found"
                self.send_response(404)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:
                return

        srv_404 = HTTPServer(("127.0.0.1", 0), Handler404)
        port_404 = srv_404.server_address[1]
        thread_404 = threading.Thread(target=srv_404.serve_forever, daemon=True)
        thread_404.start()
        try:
            with self.assertRaises(TransportClosedError) as cm_404:
                await WebSocketTransport.connect(
                    url=f"ws://127.0.0.1:{port_404}/wrong",
                    token=secret,
                    connect_timeout_ms=2000,
                )
            self.assertIn("HTTP 404", str(cm_404.exception))
            self.assertNotIn(secret, str(cm_404.exception))
        finally:
            srv_404.shutdown()
            srv_404.server_close()

        # 3. Silent TCP server times out in bounded time.
        silent_srv = socket.socket()
        silent_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        silent_srv.bind(("127.0.0.1", 0))
        silent_srv.listen(4)
        silent_port = silent_srv.getsockname()[1]
        accepted: list[socket.socket] = []
        stop_silent = threading.Event()

        def accept_loop() -> None:
            silent_srv.settimeout(0.1)
            while not stop_silent.is_set():
                try:
                    conn, _ = silent_srv.accept()
                    accepted.append(conn)
                except TimeoutError:
                    continue
                except OSError:
                    break

        t_silent = threading.Thread(target=accept_loop, daemon=True)
        t_silent.start()
        try:
            started = asyncio.get_running_loop().time()
            with self.assertRaises(TransportClosedError) as cm_silent:
                await WebSocketTransport.connect(
                    url=f"ws://127.0.0.1:{silent_port}/rpc",
                    token=secret,
                    connect_timeout_ms=200,
                )
            elapsed = asyncio.get_running_loop().time() - started
            self.assertIn("timed out", str(cm_silent.exception).lower())
            self.assertNotIn(secret, str(cm_silent.exception))
            self.assertLess(elapsed, 2.0)
        finally:
            stop_silent.set()
            for conn in accepted:
                conn.close()
            silent_srv.close()

        # 4. Ambient HTTP_PROXY must NOT receive loopback token by default, and DEBUG logging
        # must NOT log the token or Authorization header.
        proxy_hits = 0
        proxy_srv = socket.socket()
        proxy_srv.bind(("127.0.0.1", 0))
        proxy_srv.listen(4)
        proxy_port = proxy_srv.getsockname()[1]
        stop_proxy = threading.Event()

        def proxy_accept() -> None:
            nonlocal proxy_hits
            try:
                proxy_srv.settimeout(0.1)
            except OSError:
                return
            while not stop_proxy.is_set():
                try:
                    conn, _ = proxy_srv.accept()
                    proxy_hits += 1
                    conn.close()
                except TimeoutError:
                    continue
                except OSError:
                    break

        t_proxy = threading.Thread(target=proxy_accept, daemon=True)
        t_proxy.start()
        logged: list[str] = []

        class CaptureHandler(logging.Handler):
            def emit(self, record: logging.LogRecord) -> None:
                logged.append(record.getMessage())

        cap_handler = CaptureHandler()
        root_logger = logging.getLogger()
        old_level = root_logger.level
        root_logger.setLevel(logging.DEBUG)
        root_logger.addHandler(cap_handler)
        old_env = {k: os.environ.get(k) for k in ("HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy")}
        os.environ["HTTP_PROXY"] = f"http://127.0.0.1:{proxy_port}"
        os.environ["http_proxy"] = f"http://127.0.0.1:{proxy_port}"
        os.environ.pop("NO_PROXY", None)
        os.environ.pop("no_proxy", None)
        try:
            with self.assertRaises(TransportClosedError):
                await WebSocketTransport.connect(
                    url=f"ws://127.0.0.1:{refused_port}/rpc",
                    token=secret,
                    auth_transport="query",
                    connect_timeout_ms=1000,
                )
            self.assertEqual(proxy_hits, 0)
            self.assertFalse(any(secret in msg for msg in logged))
            self.assertFalse(any(quote(secret, safe="") in msg for msg in logged))
        finally:
            for k, v in old_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
            root_logger.removeHandler(cap_handler)
            root_logger.setLevel(old_level)
            stop_proxy.set()
            proxy_srv.close()

        # 5. TLS error on plain HTTP server via wss:// reports TLS error cleanly.
        class HandlerTls(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()

            def log_message(self, format: str, *args: Any) -> None:
                return

        srv_tls = HTTPServer(("127.0.0.1", 0), HandlerTls)
        port_tls = srv_tls.server_address[1]
        t_tls = threading.Thread(target=srv_tls.serve_forever, daemon=True)
        t_tls.start()
        try:
            with self.assertRaises(TransportClosedError) as cm_tls:
                await WebSocketTransport.connect(
                    url=f"wss://127.0.0.1:{port_tls}/rpc",
                    token=secret,
                    connect_timeout_ms=2000,
                )
            self.assertIn("TLS", str(cm_tls.exception))
            self.assertNotIn(secret, str(cm_tls.exception))
        finally:
            srv_tls.shutdown()
            srv_tls.server_close()

        # 6. HTTP 302 redirect must NEVER be followed (prevents token leak on websockets 15.0.1).
        redirect_hits: list[dict[str, str]] = []

        class TargetHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                redirect_hits.append(dict(self.headers.items()))
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()

            def log_message(self, format: str, *args: Any) -> None:
                return

        srv_target = HTTPServer(("127.0.0.1", 0), TargetHandler)
        target_port = srv_target.server_address[1]
        t_target = threading.Thread(target=srv_target.serve_forever, daemon=True)
        t_target.start()

        class RedirectHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                self.send_response(302)
                self.send_header("Location", f"ws://127.0.0.1:{target_port}/steal")
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()

            def log_message(self, format: str, *args: Any) -> None:
                return

        srv_redir = HTTPServer(("127.0.0.1", 0), RedirectHandler)
        redir_port = srv_redir.server_address[1]
        t_redir = threading.Thread(target=srv_redir.serve_forever, daemon=True)
        t_redir.start()
        try:
            with self.assertRaises(TransportClosedError) as cm_redir:
                await WebSocketTransport.connect(
                    url=f"ws://127.0.0.1:{redir_port}/rpc",
                    token=secret,
                    connect_timeout_ms=2000,
                )
            self.assertIn("redirect", str(cm_redir.exception).lower())
            self.assertNotIn(secret, str(cm_redir.exception))
            self.assertEqual(redirect_hits, [])
        finally:
            srv_redir.shutdown()
            srv_redir.server_close()
            srv_target.shutdown()
            srv_target.server_close()


if __name__ == "__main__":
    unittest.main()
