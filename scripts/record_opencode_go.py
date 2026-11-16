#!/usr/bin/env python3
"""Record sanitized opencode-go SSE fixtures via a local HTTP recording proxy.

Stdlib-only helper for `just record`. Starts a local HTTP proxy pointing at
`https://opencode.ai/inference/go` (or `--upstream`), injects `OPENCODE_API_KEY`
only in memory on upstream requests (never printed, logged, or written to disk),
drives a multi-turn `mare --rpc` session (tool call -> compaction -> resume),
and writes sanitized SSE fixtures to `crates/mare-cli/tests/fixtures/recorded/`.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse

DEFAULT_UPSTREAM = "https://opencode.ai/inference/go"
DEFAULT_OUT_DIR = "crates/mare-cli/tests/fixtures/recorded"
SANITIZED_ISO_TS = "1970-01-01T00:00:00Z"

AUTH_HEADER_NAMES = frozenset(
    {"authorization", "x-api-key", "proxy-authorization", "cookie", "set-cookie"}
)
TIMESTAMP_JSON_KEYS = frozenset({"created", "created_at", "timestamp", "ts", "date"})
SESSION_JSON_KEYS = frozenset({"session_id", "sessionId"})

ISO_TS_RE = re.compile(
    r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b"
)
BEARER_RE = re.compile(r"(?i)(Bearer\s+)[A-Za-z0-9._\-]{8,}")
SK_KEY_RE = re.compile(r"\bsk-[A-Za-z0-9_\-]{12,}\b")


def map_session_id(raw_id: str, session_map: dict[str, str]) -> str:
    """Deterministically map a raw session ID to `sess_recorded_NNN`."""
    if not raw_id:
        return raw_id
    if raw_id not in session_map:
        session_map[raw_id] = f"sess_recorded_{len(session_map) + 1:03d}"
    return session_map[raw_id]


def sanitize_text(text: str, session_map: dict[str, str], api_key: str) -> str:
    """Redact secrets, timestamps, and known session IDs from plain text."""
    out = text
    if api_key:
        out = out.replace(api_key, "[REDACTED]")
    out = BEARER_RE.sub(r"\1[REDACTED]", out)
    out = SK_KEY_RE.sub("[REDACTED]", out)
    out = ISO_TS_RE.sub(SANITIZED_ISO_TS, out)
    for raw_sid, clean_sid in session_map.items():
        if raw_sid:
            out = out.replace(raw_sid, clean_sid)
    return out


def sanitize_json_value(
    val: object, session_map: dict[str, str], api_key: str
) -> object:
    """Recursively sanitize timestamps, session IDs, and secrets in JSON."""
    if isinstance(val, dict):
        out: dict[str, object] = {}
        for k, v in val.items():
            if k in TIMESTAMP_JSON_KEYS:
                if isinstance(v, (int, float)) and not isinstance(v, bool):
                    out[k] = 0
                    continue
                if isinstance(v, str):
                    out[k] = SANITIZED_ISO_TS
                    continue
            if k in SESSION_JSON_KEYS and isinstance(v, str) and v:
                out[k] = map_session_id(v, session_map)
                continue
            out[k] = sanitize_json_value(v, session_map, api_key)
        return out
    if isinstance(val, list):
        return [sanitize_json_value(item, session_map, api_key) for item in val]
    if isinstance(val, str):
        return sanitize_text(val, session_map, api_key)
    return val


def sanitize_headers(
    headers: dict[str, str], session_map: dict[str, str], api_key: str
) -> dict[str, str]:
    """Redact auth headers and sanitize session/secret values in headers."""
    clean: dict[str, str] = {}
    for k, v in headers.items():
        kl = k.lower()
        if kl in AUTH_HEADER_NAMES:
            clean[kl] = "[REDACTED]"
        elif kl == "x-opencode-session":
            clean[kl] = map_session_id(v.strip(), session_map)
        else:
            clean[kl] = sanitize_text(v, session_map, api_key)
    return clean


def sanitize_sse_body(
    raw_sse: str, session_map: dict[str, str], api_key: str
) -> str:
    """Sanitize an SSE response body while preserving raw event/chunk framing."""
    lines = raw_sse.splitlines(keepends=True)
    out_lines: list[str] = []
    for line in lines:
        ending = ""
        body = line
        if line.endswith("\r\n"):
            ending = "\r\n"
            body = line[:-2]
        elif line.endswith("\n"):
            ending = "\n"
            body = line[:-1]

        if body.startswith("data:"):
            payload = body[5:].lstrip(" ")
            prefix = body[: len(body) - len(payload)]
            if payload and payload != "[DONE]":
                try:
                    parsed = json.loads(payload)
                    sanitized = sanitize_json_value(parsed, session_map, api_key)
                    serialized = json.dumps(
                        sanitized, separators=(",", ":"), ensure_ascii=False
                    )
                    out_lines.append(f"{prefix}{serialized}{ending}")
                    continue
                except json.JSONDecodeError:
                    pass
        out_lines.append(f"{sanitize_text(body, session_map, api_key)}{ending}")
    return "".join(out_lines)


class RecordingProxy:
    """Local HTTP proxy that forwards to upstream and records sanitized SSE."""

    def __init__(self, upstream_url: str, api_key: str) -> None:
        parsed = urllib.parse.urlsplit(upstream_url.rstrip("/"))
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError(f"invalid upstream URL: {upstream_url}")
        self.scheme = parsed.scheme
        self.host = parsed.hostname
        self.port = parsed.port or (443 if self.scheme == "https" else 80)
        self.base_path = parsed.path.rstrip("/")
        self._api_key = api_key
        self._lock = threading.Lock()
        self._session_map: dict[str, str] = {}
        self._phases: dict[str, list[dict[str, object]]] = {}
        self._current_phase = "default"
        self._server = self._make_server()
        self._thread = threading.Thread(
            target=self._server.serve_forever, daemon=True
        )

    @property
    def base_url(self) -> str:
        addr, port = self._server.server_address[:2]
        return f"http://{addr}:{port}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()

    def set_phase(self, phase: str) -> None:
        with self._lock:
            self._current_phase = phase
            self._phases.setdefault(phase, [])

    def recorded_phases(self) -> dict[str, list[dict[str, object]]]:
        with self._lock:
            return {k: list(v) for k, v in self._phases.items()}

    def _forward(
        self, method: str, path: str, headers: dict[str, str], body: bytes
    ) -> tuple[int, str, bytes]:
        conn_cls = (
            http.client.HTTPSConnection
            if self.scheme == "https"
            else http.client.HTTPConnection
        )
        conn = conn_cls(self.host, self.port, timeout=120)
        try:
            fwd_headers: dict[str, str] = {}
            for k, v in headers.items():
                kl = k.lower()
                if kl in ("host", "content-length", "connection", "accept-encoding"):
                    continue
                if kl in AUTH_HEADER_NAMES:
                    continue
                fwd_headers[k] = v
            fwd_headers["Accept-Encoding"] = "identity"
            if self._api_key:
                fwd_headers["Authorization"] = f"Bearer {self._api_key}"
            target_path = f"{self.base_path}{path}"
            conn.request(method, target_path, body=body, headers=fwd_headers)
            resp = conn.getresponse()
            resp_bytes = resp.read()
            ctype = resp.getheader("Content-Type", "text/event-stream")
            return resp.status, ctype, resp_bytes
        finally:
            conn.close()

    def _record_exchange(
        self, path: str, req_headers: dict[str, str], status: int, resp_bytes: bytes
    ) -> None:
        raw_sse = resp_bytes.decode("utf-8", errors="replace")
        with self._lock:
            clean_headers = sanitize_headers(
                req_headers, self._session_map, self._api_key
            )
            clean_sse = sanitize_sse_body(
                raw_sse, self._session_map, self._api_key
            )
            self._phases.setdefault(self._current_phase, []).append(
                {
                    "path": path,
                    "status": status,
                    "request_headers": clean_headers,
                    "sse": clean_sse,
                }
            )

    def _make_server(self) -> http.server.ThreadingHTTPServer:
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or "0")
                body = self.rfile.read(length) if length > 0 else b""
                req_headers = {k: v for k, v in self.headers.items()}
                try:
                    status, ctype, resp_bytes = proxy._forward(
                        "POST", self.path, req_headers, body
                    )
                except Exception as exc:  # noqa: BLE001
                    msg = sanitize_text(str(exc), proxy._session_map, proxy._api_key)
                    err_bytes = msg.encode("utf-8")
                    self.send_response(502)
                    self.send_header("Content-Type", "text/plain")
                    self.send_header("Content-Length", str(len(err_bytes)))
                    self.end_headers()
                    self.wfile.write(err_bytes)
                    return

                proxy._record_exchange(self.path, req_headers, status, resp_bytes)
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(resp_bytes)))
                self.end_headers()
                self.wfile.write(resp_bytes)

            def log_message(self, format: str, *args: object) -> None:
                return

        return http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)


class RpcSession:
    """Minimal JSON-RPC 2.0 client for `mare --rpc`."""

    def __init__(self, argv: list[str], env: dict[str, str], cwd: pathlib.Path) -> None:
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=cwd,
            text=True,
            bufsize=1,
        )
        self._next_id = 0
        self.session_id: str | None = None

    def call(self, method: str, params: dict[str, object] | None = None) -> object:
        self._next_id += 1
        req_id = self._next_id
        msg = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params or {},
        }
        assert self.proc.stdin is not None
        assert self.proc.stdout is not None
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()

        while True:
            line = self.proc.stdout.readline()
            if not line:
                stderr = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(
                    f"mare --rpc closed stdout waiting for {method}: {stderr}"
                )
            frame = json.loads(line)
            if frame.get("method") == "session" and isinstance(frame.get("params"), dict):
                sid = frame["params"].get("id")
                if isinstance(sid, str) and sid:
                    self.session_id = sid
            if frame.get("id") == req_id:
                if "error" in frame:
                    raise RuntimeError(f"RPC {method} error: {frame['error']}")
                res = frame.get("result")
                if isinstance(res, dict):
                    sid = res.get("sessionId")
                    if isinstance(sid, str) and sid:
                        self.session_id = sid
                return res

    def close(self) -> None:
        try:
            self.call("shutdown")
        except Exception:  # noqa: BLE001
            pass
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=15)


def write_mare_config(mare_home: pathlib.Path, proxy_base: str, route: str) -> None:
    cfg_dir = mare_home / "config"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    init_lua = (
        'mare.plugin("permissions", { enabled = false })\n'
        'mare.plugin("provider-opencode-go", {\n'
        f"  base_url = {json.dumps(proxy_base)},\n"
        f"  default_route = {json.dumps(route)},\n"
        "})\n"
    )
    (cfg_dir / "init.lua").write_text(init_lua, encoding="utf-8")


def prepare_workspace(workspace: pathlib.Path) -> None:
    lines = ["Project notes for recorded session:"]
    for i in range(1, 21):
        lines.append(f"item {i:02d}: alpha-beta-gamma-{i:04d}")
    (workspace / "notes.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")


def find_mare_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    target_dir = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    for candidate in (
        target_dir / "debug" / "mare",
        target_dir / "release" / "mare",
    ):
        if candidate.is_file():
            return str(candidate)
    found = shutil.which("mare")
    if found:
        return found
    raise FileNotFoundError("could not find mare binary; build with `cargo build -p mare-cli`")


def record_session(args: argparse.Namespace) -> pathlib.Path:
    api_key = os.environ.get("OPENCODE_API_KEY", "").strip()
    if not api_key:
        raise RuntimeError("OPENCODE_API_KEY must be set in environment")

    mare_bin = find_mare_bin(args.mare_bin)
    proxy = RecordingProxy(args.upstream, api_key)
    proxy.start()
    try:
        with tempfile.TemporaryDirectory(prefix="mare-record-") as tmp:
            root = pathlib.Path(tmp)
            mare_home = root / "home"
            workspace = root / "work"
            mare_home.mkdir()
            workspace.mkdir()
            write_mare_config(mare_home, proxy.base_url, args.route)
            prepare_workspace(workspace)

            env = dict(os.environ)
            env["MARE_HOME"] = str(mare_home)
            env["OPENCODE_API_KEY"] = "recording"

            model_ref = f"opencode-go/{args.model}"
            base_argv = [
                mare_bin,
                "--rpc",
                "--permission",
                "auto",
                "--model",
                model_ref,
            ]

            # Turn 1: tool call + compaction in a single live session.
            rpc1 = RpcSession(base_argv, env, workspace)
            try:
                rpc1.call("initialize")
                proxy.set_phase("tool_call")
                rpc1.call(
                    "prompt",
                    {
                        "text": (
                            "Use the read tool to read notes.txt (relative path) "
                            "and summarize it in one sentence."
                        )
                    },
                )
                proxy.set_phase("compact")
                rpc1.call(
                    "compact",
                    {"instructions": "Preserve the summary of notes.txt."},
                )
                session_id = rpc1.session_id
            finally:
                rpc1.close()

            if not session_id:
                raise RuntimeError("did not capture session ID from initial RPC session")

            # Turn 2: resume the compacted session and run a follow-up turn.
            rpc2 = RpcSession([*base_argv, "--resume", session_id], env, workspace)
            try:
                rpc2.call("initialize")
                proxy.set_phase("resume")
                rpc2.call(
                    "prompt",
                    {"text": "Confirm what you remember from notes.txt in one sentence."},
                )
            finally:
                rpc2.close()

        phases = proxy.recorded_phases()
    finally:
        proxy.stop()

    turns = [
        {"phase": name, "responses": [entry["sse"] for entry in entries]}
        for name, entries in phases.items()
        if entries
    ]
    corpus = {
        "provider": "opencode-go",
        "model": args.model,
        "route": args.route,
        "turns": turns,
    }
    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    out_path = out_dir / f"opencode-go-{args.model}.json"
    out_path.write_text(
        json.dumps(corpus, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return out_path


class RecordSelfTests(unittest.TestCase):
    """Verify proxy forwarding, raw SSE capture, and sanitization."""

    def test_proxy_captures_and_sanitizes_sse(self) -> None:
        secret = "sk-live-secret-token-1234567890"
        raw_sid = "019abcde-1234-7000-8000-000000000042"
        captured_auth: list[str | None] = []
        raw_sse = (
            'event: message_start\n'
            f'data: {{"type":"message_start","created":1763330000,"session_id":"{raw_sid}","timestamp":"2026-11-17T00:40:00Z"}}\n\n'
            'event: content_block_delta\n'
            f'data: {{"type":"content_block_delta","delta":{{"text":"token={secret} sid={raw_sid}"}}}}\n\n'
            'event: message_stop\n'
            'data: {"type":"message_stop"}\n\n'
        )

        class MockUpstream(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or "0")
                _ = self.rfile.read(length)
                captured_auth.append(self.headers.get("Authorization"))
                payload = raw_sse.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:
                return

        upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockUpstream)
        t = threading.Thread(target=upstream.serve_forever, daemon=True)
        t.start()
        proxy = RecordingProxy(
            f"http://127.0.0.1:{upstream.server_address[1]}", secret
        )
        proxy.start()
        try:
            proxy.set_phase("tool_call")
            conn = http.client.HTTPConnection(
                "127.0.0.1", urllib.parse.urlsplit(proxy.base_url).port, timeout=10
            )
            conn.request(
                "POST",
                "/anthropic/v1/messages",
                body=b'{"model":"glm-5.3-flash"}',
                headers={
                    "Content-Type": "application/json",
                    "Authorization": "Bearer recording",
                    "x-api-key": "client-dummy-key",
                    "x-opencode-session": raw_sid,
                },
            )
            resp = conn.getresponse()
            body = resp.read().decode("utf-8")
            conn.close()

            self.assertEqual(resp.status, 200)
            self.assertEqual(body, raw_sse)
            self.assertEqual(captured_auth, [f"Bearer {secret}"])

            phases = proxy.recorded_phases()
            self.assertIn("tool_call", phases)
            entry = phases["tool_call"][0]
            self.assertEqual(entry["request_headers"]["authorization"], "[REDACTED]")
            self.assertEqual(entry["request_headers"]["x-api-key"], "[REDACTED]")
            self.assertEqual(
                entry["request_headers"]["x-opencode-session"], "sess_recorded_001"
            )
            clean_sse = str(entry["sse"])
            self.assertNotIn(secret, clean_sse)
            self.assertNotIn(raw_sid, clean_sse)
            self.assertNotIn("2026-11-17T00:40:00Z", clean_sse)
            self.assertNotIn("1763330000", clean_sse)
            self.assertIn('"created":0', clean_sse)
            self.assertIn('"session_id":"sess_recorded_001"', clean_sse)
            self.assertIn(f'"timestamp":"{SANITIZED_ISO_TS}"', clean_sse)
            self.assertIn("[REDACTED]", clean_sse)
        finally:
            proxy.stop()
            upstream.shutdown()
            upstream.server_close()


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--model", default="glm-5.3-flash")
    p.add_argument("--route", default="anthropic")
    p.add_argument("--upstream", default=DEFAULT_UPSTREAM)
    p.add_argument("--out-dir", default=DEFAULT_OUT_DIR)
    p.add_argument("--mare-bin", default=None)
    p.add_argument("--self-test", action="store_true")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(RecordSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1
    out_path = record_session(args)
    print(f"recorded sanitized fixture: {out_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
