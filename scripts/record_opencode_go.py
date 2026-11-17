#!/usr/bin/env python3
"""Record sanitized opencode-go SSE fixtures via a local HTTP recording proxy.

Stdlib-only helper for `just record`. Starts a local HTTP proxy pointing at
`https://opencode.ai/inference/go` (or `--upstream`), injects `OPENCODE_API_KEY`
only in memory on upstream requests (never printed, logged, or written to disk),
drives a multi-turn `mare --rpc` session (tool call -> compaction -> resume),
and writes sanitized SSE fixtures to `crates/mare-cli/tests/fixtures/replay/`.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import pathlib
import re
import selectors
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

DEFAULT_UPSTREAM = "https://opencode.ai/inference/go"
DEFAULT_OUT_DIR = "crates/mare-cli/tests/fixtures/replay"
SANITIZED_ISO_TS = "1970-01-01T00:00:00Z"
PROMPT_TURN_1 = (
    "请使用 read 工具读取相对路径 corpus.txt（不要传绝对路径），"
    "简短用中文总结其中包含的中文测试句和最后一行行号。"
)
PROMPT_TURN_2 = "请用中文简短确认会话已恢复。"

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
        self,
        path: str,
        req_headers: dict[str, str],
        status: int,
        content_type: str,
        resp_bytes: bytes,
    ) -> None:
        raw_body = resp_bytes.decode("utf-8", errors="replace")
        with self._lock:
            clean_headers = sanitize_headers(
                req_headers, self._session_map, self._api_key
            )
            clean_ctype = sanitize_text(
                content_type, self._session_map, self._api_key
            )
            if "json" in clean_ctype.lower():
                try:
                    parsed = json.loads(raw_body)
                    sanitized = sanitize_json_value(
                        parsed, self._session_map, self._api_key
                    )
                    clean_body = json.dumps(
                        sanitized, separators=(",", ":"), ensure_ascii=False
                    )
                except json.JSONDecodeError:
                    clean_body = sanitize_text(
                        raw_body, self._session_map, self._api_key
                    )
            else:
                clean_body = sanitize_sse_body(
                    raw_body, self._session_map, self._api_key
                )
            self._phases.setdefault(self._current_phase, []).append(
                {
                    "path": path,
                    "status": status,
                    "content_type": clean_ctype,
                    "request_headers": clean_headers,
                    "body": clean_body,
                    "sse": clean_body,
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

                proxy._record_exchange(self.path, req_headers, status, ctype, resp_bytes)
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(resp_bytes)))
                self.end_headers()
                self.wfile.write(resp_bytes)

            def log_message(self, format: str, *args: object) -> None:
                return

        return http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)


class RpcSession:
    """Minimal JSON-RPC 2.0 client for `mare --rpc` with bounded deadlines."""

    def __init__(
        self,
        argv: list[str],
        env: dict[str, str],
        cwd: pathlib.Path,
        *,
        default_timeout: float = 120.0,
        turn_timeout: float = 300.0,
    ) -> None:
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=cwd,
        )
        self._stdout_buf = bytearray()
        self._stderr_lock = threading.Lock()
        self._stderr_tail = bytearray()
        self._stderr_max_bytes = 64 * 1024
        self._default_timeout = default_timeout
        self._turn_timeout = turn_timeout
        self._next_id = 0
        self.session_id: str | None = None
        self._completed_turns: list[tuple[str | None, object]] = []
        self._stderr_thread: threading.Thread | None = None
        if self.proc.stderr is not None:
            self._stderr_thread = threading.Thread(
                target=self._drain_stderr, daemon=True
            )
            self._stderr_thread.start()

    def _drain_stderr(self) -> None:
        if self.proc.stderr is None:
            return
        fd = self.proc.stderr.fileno()
        while True:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            with self._stderr_lock:
                self._stderr_tail.extend(chunk)
                excess = len(self._stderr_tail) - self._stderr_max_bytes
                if excess > 0:
                    del self._stderr_tail[:excess]

    def _get_stderr_tail(self) -> str:
        with self._stderr_lock:
            return bytes(self._stderr_tail).decode("utf-8", errors="replace")

    def _readline_with_deadline(self, deadline: float, context: str) -> str:
        assert self.proc.stdout is not None
        fd = self.proc.stdout.fileno()
        sel = selectors.DefaultSelector()
        sel.register(fd, selectors.EVENT_READ)
        try:
            while True:
                nl = self._stdout_buf.find(b"\n")
                if nl != -1:
                    raw = bytes(self._stdout_buf[: nl + 1])
                    del self._stdout_buf[: nl + 1]
                    return raw.decode("utf-8", errors="replace")

                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    stderr = self._get_stderr_tail()
                    raise TimeoutError(
                        f"timed out waiting for {context} from mare --rpc: {stderr}"
                    )

                events = sel.select(timeout=remaining)
                if not events:
                    stderr = self._get_stderr_tail()
                    raise TimeoutError(
                        f"timed out waiting for {context} from mare --rpc: {stderr}"
                    )

                chunk = os.read(fd, 4096)
                if not chunk:
                    if self._stdout_buf:
                        raw = bytes(self._stdout_buf)
                        self._stdout_buf.clear()
                        return raw.decode("utf-8", errors="replace")
                    stderr = self._get_stderr_tail()
                    raise RuntimeError(
                        f"mare --rpc closed stdout waiting for {context}: {stderr}"
                    )
                self._stdout_buf.extend(chunk)
        finally:
            sel.close()

    def _read_frame(self, context: str, deadline: float) -> dict[str, object]:
        while True:
            line = self._readline_with_deadline(deadline, context)
            if line.strip():
                break
        frame = json.loads(line)
        self._observe_notification(frame)
        return frame

    def _observe_notification(self, frame: dict[str, object]) -> None:
        if frame.get("method") != "event":
            return
        params = frame.get("params")
        if not isinstance(params, dict):
            return
        ev_type = params.get("type")
        if ev_type in ("session/changed", "session/start"):
            data = params.get("data")
            if isinstance(data, dict) and isinstance(data.get("id"), str) and data["id"]:
                self.session_id = data["id"]
        sid = params.get("sessionId")
        if isinstance(sid, str) and sid:
            self.session_id = sid
        if ev_type == "agent/end":
            tid = params.get("turnId")
            self._completed_turns.append((tid if isinstance(tid, str) else None, params.get("data")))

    def call(
        self,
        method: str,
        params: dict[str, object] | None = None,
        *,
        timeout: float | None = None,
        deadline: float | None = None,
    ) -> object:
        effective_deadline = (
            deadline
            if deadline is not None
            else time.monotonic() + (self._default_timeout if timeout is None else timeout)
        )
        self._next_id += 1
        req_id = self._next_id
        msg = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params or {},
        }
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

        while True:
            frame = self._read_frame(method, effective_deadline)
            if frame.get("id") == req_id:
                if "error" in frame:
                    raise RuntimeError(f"RPC {method} error: {frame['error']}")
                res = frame.get("result")
                if isinstance(res, dict):
                    sid = res.get("session_id") or res.get("id")
                    if isinstance(sid, str) and sid:
                        self.session_id = sid
                return res

    def run_turn(self, text: str, *, timeout: float | None = None) -> object:
        """Send `prompt` and wait until `agent/end` confirms turn completion."""
        deadline = time.monotonic() + (self._turn_timeout if timeout is None else timeout)
        self._completed_turns.clear()
        res = self.call("prompt", {"text": text}, deadline=deadline)
        turn_id = res.get("turnId") if isinstance(res, dict) and isinstance(res.get("turnId"), str) else None
        settled = isinstance(res, dict) and res.get("result") is not None

        end_data: object = None
        while not settled:
            for idx, (ev_tid, data) in enumerate(self._completed_turns):
                if turn_id is None or ev_tid is None or ev_tid == turn_id:
                    end_data = data
                    self._completed_turns.pop(idx)
                    settled = True
                    break
            if not settled:
                self._read_frame("agent/end", deadline)

        if isinstance(end_data, dict) and (
            end_data.get("error") or end_data.get("termination_reason") == "error"
        ):
            raise RuntimeError(f"prompt turn failed: {end_data}")
        return end_data if end_data is not None else res

    def close(self, timeout: float = 15.0) -> None:
        deadline = time.monotonic() + timeout
        try:
            self.call("shutdown", deadline=deadline)
        except Exception:  # noqa: BLE001
            pass
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except Exception:  # noqa: BLE001
                pass
        remaining = max(0.0, deadline - time.monotonic())
        try:
            self.proc.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            try:
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                pass
        if self._stderr_thread is not None:
            self._stderr_thread.join(timeout=1.0)


def write_mare_config(mare_home: pathlib.Path, proxy_base: str, route: str) -> None:
    cfg_dir = mare_home / "config"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    init_lua = (
        'mare.plugin("permissions", { enabled = false })\n'
        'mare.plugin("compact", { keep_recent_tokens = 1, recent_user_tokens = 0 })\n'
        'mare.plugin("provider-opencode-go", {\n'
        f"  base_url = {json.dumps(proxy_base)},\n"
        f"  default_route = {json.dumps(route)},\n"
        "})\n"
    )
    (cfg_dir / "init.lua").write_text(init_lua, encoding="utf-8")


def prepare_workspace(workspace: pathlib.Path) -> None:
    lines = ["中文跨字节边界测试：你好世界，协议回放验证。"]
    for i in range(1, 141):
        lines.append(f"line {i:03d}: 边界数据_alpha_beta_gamma_0123456789abcdef")
    (workspace / "corpus.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")


def find_mare_bin(explicit: str | None) -> str:
    if explicit:
        p = pathlib.Path(explicit)
        if p.is_file():
            return str(p.resolve())
        found = shutil.which(explicit)
        if found:
            return str(pathlib.Path(found).resolve())
        raise FileNotFoundError(f"mare binary not found: {explicit}")
    target_dir = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    for candidate in (
        target_dir / "debug" / "mare",
        target_dir / "release" / "mare",
    ):
        if candidate.is_file():
            return str(candidate.resolve())
    found = shutil.which("mare")
    if found:
        return str(pathlib.Path(found).resolve())
    raise FileNotFoundError("could not find mare binary; build with `cargo build -p mare-cli`")


def _validate_replay_response(item: object, label: str) -> None:
    if isinstance(item, str):
        if not item:
            raise ValueError(f"{label} string must be non-empty")
        return
    if not isinstance(item, dict):
        raise ValueError(f"{label} must be a string or response object")
    allowed = {"status", "content_type", "body"}
    unknown = set(item.keys()) - allowed
    if unknown:
        raise ValueError(f"{label} has unexpected keys: {sorted(unknown)}")
    status = item.get("status")
    if not isinstance(status, int) or isinstance(status, bool) or not (100 <= status <= 599):
        raise ValueError(f"{label}.status must be an HTTP status integer in 100..=599")
    if "content_type" in item:
        ctype = item["content_type"]
        if not isinstance(ctype, str) or not ctype:
            raise ValueError(f"{label}.content_type must be a non-empty string")
    body = item.get("body")
    if not isinstance(body, str):
        raise ValueError(f"{label}.body must be a string")


def validate_replay_corpus(
    corpus: object, *, expected_turns: int | None = None
) -> None:
    """Validate that `corpus` matches `ReplayCorpus` in `replay_corpus.rs`."""
    if not isinstance(corpus, dict):
        raise ValueError("corpus must be a JSON object")
    for key in ("provider", "model", "route"):
        val = corpus.get(key)
        if not isinstance(val, str) or not val:
            raise ValueError(f"corpus.{key} must be a non-empty string")
    turns = corpus.get("turns")
    if expected_turns is not None:
        if not isinstance(turns, list) or len(turns) != expected_turns:
            raise ValueError(
                f"corpus.turns must be a {expected_turns}-element list"
            )
    elif not isinstance(turns, list) or len(turns) not in (2, 3):
        raise ValueError("corpus.turns must be a 2- or 3-element list (initial, [compact], resume)")
    for idx, turn in enumerate(turns):
        if not isinstance(turn, dict) or set(turn.keys()) != {"responses"}:
            raise ValueError(f"corpus.turns[{idx}] must only contain 'responses'")
        resps = turn.get("responses")
        if not isinstance(resps, list) or not resps:
            raise ValueError(f"corpus.turns[{idx}].responses must be a non-empty list")
        for r_idx, item in enumerate(resps):
            _validate_replay_response(item, f"corpus.turns[{idx}].responses[{r_idx}]")


def find_cargo_bin() -> str | None:
    cargo_slot = pathlib.Path.home() / ".cache" / "mare-dev" / "bin" / "cargo-slot"
    if cargo_slot.is_file():
        return str(cargo_slot)
    return shutil.which("cargo-slot") or shutil.which("cargo")


def verify_replay_corpus_artifact(corpus_path: pathlib.Path) -> None:
    """Verify a recorded corpus JSON replays cleanly through `replay_corpus.rs`."""
    cargo_bin = find_cargo_bin()
    if not cargo_bin:
        raise RuntimeError("neither cargo-slot nor cargo found for replay verification")
    env = dict(os.environ)
    env["MARE_REPLAY_CORPUS_PATH"] = str(corpus_path.resolve())
    proc = subprocess.run(
        [
            cargo_bin,
            "test",
            "-p",
            "mare-cli",
            "--test",
            "all",
            "suite::replay_corpus::replay_corpus_from_env_path",
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=900,
    )
    combined = f"{proc.stdout}\n{proc.stderr}"
    if proc.returncode != 0 or "1 passed" not in combined:
        raise RuntimeError(f"replay_corpus verification failed:\n{combined}")


def _atomic_write_text(out_path: pathlib.Path, content: str) -> None:
    """Write `content` to a sibling temp file and atomically replace `out_path`."""
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{out_path.name}.", suffix=".tmp", dir=out_path.parent
    )
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, out_path)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def _serialize_recorded_response(entry: dict[str, object]) -> str | dict[str, object]:
    status_obj = entry.get("status", 200)
    status = status_obj if isinstance(status_obj, int) and not isinstance(status_obj, bool) else 200
    ctype = str(entry.get("content_type", "text/event-stream"))
    body = str(entry.get("body", entry.get("sse", "")))
    if status == 200 and "text/event-stream" in ctype.lower():
        return body
    return {
        "status": status,
        "content_type": ctype,
        "body": body,
    }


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
                "--effort",
                "high",
            ]

            # Turn 1: tool call + compaction in a single live session.
            rpc1 = RpcSession(base_argv, env, workspace)
            try:
                rpc1.call("initialize")
                rpc1.call("session.new")
                proxy.set_phase("turn_1")
                rpc1.run_turn(PROMPT_TURN_1)
                proxy.set_phase("compact")
                compact_res = rpc1.call(
                    "compact",
                    {"instructions": "Preserve the summary of corpus.txt."},
                )
                if not isinstance(compact_res, dict) or compact_res.get("ok") is not True:
                    raise RuntimeError(
                        f"compact RPC failed or returned not-ok: {compact_res!r}"
                    )
                if not proxy.recorded_phases().get("compact"):
                    raise RuntimeError("compact RPC produced 0 provider responses")
                session_id = rpc1.session_id
            finally:
                rpc1.close()

            if not session_id:
                raise RuntimeError("did not capture session ID from initial RPC session")

            # Turn 2: resume the compacted session and run a follow-up turn.
            rpc2 = RpcSession([*base_argv, "--resume", session_id], env, workspace)
            try:
                rpc2.call("initialize")
                proxy.set_phase("turn_2")
                rpc2.run_turn(PROMPT_TURN_2)
            finally:
                rpc2.close()

        phases = proxy.recorded_phases()
    finally:
        proxy.stop()

    expected_phases = ("turn_1", "compact", "turn_2")
    missing_phases = [name for name in expected_phases if not phases.get(name)]
    if missing_phases:
        raise RuntimeError(
            f"recording missing required non-empty phases: {', '.join(missing_phases)}"
        )

    turns = [
        {"responses": [_serialize_recorded_response(entry) for entry in phases[name]]}
        for name in expected_phases
    ]
    corpus = {
        "provider": "opencode-go",
        "model": args.model,
        "route": args.route,
        "turns": turns,
    }
    validate_replay_corpus(corpus, expected_turns=3)
    payload = json.dumps(corpus, indent=2, ensure_ascii=False) + "\n"
    name = f"opencode-go-{args.model}.json"
    if not getattr(args, "verify_replay", True):
        # An unverified corpus never replaces the committed fixture: it lands in a fresh
        # scratch directory only (the formal out_dir is only written after a real replay passes).
        scratch = pathlib.Path(tempfile.mkdtemp(prefix="mare-record-unverified-"))
        scratch_path = scratch / name
        _atomic_write_text(scratch_path, payload)
        print(
            f"replay verification skipped; unverified corpus written to {scratch_path} "
            f"(fixture in {args.out_dir} left unchanged)",
            file=sys.stderr,
        )
        return scratch_path
    with tempfile.TemporaryDirectory(prefix="mare-replay-verify-") as verify_tmp:
        tmp_corpus = pathlib.Path(verify_tmp) / name
        tmp_corpus.write_text(payload, encoding="utf-8")
        verify_replay_corpus_artifact(tmp_corpus)

    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    out_path = out_dir / name
    _atomic_write_text(out_path, payload)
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

    def test_find_mare_bin_resolves_relative_path(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-bin-test-") as tmp:
            bin_path = pathlib.Path(tmp) / "mare"
            bin_path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            rel = os.path.relpath(bin_path, pathlib.Path.cwd())
            resolved = find_mare_bin(rel)
            self.assertTrue(os.path.isabs(resolved))
            self.assertEqual(resolved, str(bin_path.resolve()))

    def _start_mock_anthropic_upstream(
        self,
        secret: str,
        raw_sid: str,
        prepend_responses: list[tuple[int, str, str]] | None = None,
    ) -> tuple[http.server.ThreadingHTTPServer, list[str]]:
        sse_tool_use = (
            'event: message_start\n'
            f'data: {{"type":"message_start","message":{{"id":"msg_1","type":"message","role":"assistant","model":"glm-5.3-flash","content":[],"stop_reason":null,"stop_sequence":null,"usage":{{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}\n\n'
            'event: content_block_start\n'
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}\n\n'
            'event: content_block_delta\n'
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"path\\": \\"corpus.txt\\"}"}}\n\n'
            'event: content_block_stop\n'
            'data: {"type":"content_block_stop","index":0}\n\n'
            'event: message_delta\n'
            'data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"input_tokens":10,"output_tokens":12}}\n\n'
            'event: message_stop\n'
            'data: {"type":"message_stop"}\n\n'
        )
        sse_text = (
            'event: message_start\n'
            f'data: {{"type":"message_start","message":{{"id":"msg_2","type":"message","role":"assistant","model":"glm-5.3-flash","content":[],"stop_reason":null,"stop_sequence":null,"usage":{{"input_tokens":20,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}\n\n'
            'event: content_block_start\n'
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}\n\n'
            'event: content_block_delta\n'
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Thinking about corpus.txt."}}\n\n'
            'event: content_block_stop\n'
            'data: {"type":"content_block_stop","index":0}\n\n'
            'event: content_block_start\n'
            'data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}\n\n'
            'event: content_block_delta\n'
            f'data: {{"type":"content_block_delta","index":1,"delta":{{"type":"text_delta","text":"中文总结：已读取 corpus.txt (sid={raw_sid} key={secret})"}}}}\n\n'
            'event: content_block_stop\n'
            'data: {"type":"content_block_stop","index":1}\n\n'
            'event: message_delta\n'
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":20,"output_tokens":15}}\n\n'
            'event: message_stop\n'
            'data: {"type":"message_stop"}\n\n'
        )
        sse_compact = (
            'event: message_start\n'
            'data: {"type":"message_start","message":{"id":"msg_3","type":"message","role":"assistant","model":"glm-5.3-flash","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":15,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}\n\n'
            'event: content_block_start\n'
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            'event: content_block_delta\n'
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Compacted summary of corpus.txt."}}\n\n'
            'event: content_block_stop\n'
            'data: {"type":"content_block_stop","index":0}\n\n'
            'event: message_delta\n'
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":15,"output_tokens":8}}\n\n'
            'event: message_stop\n'
            'data: {"type":"message_stop"}\n\n'
        )
        sse_resume = (
            'event: message_start\n'
            'data: {"type":"message_start","message":{"id":"msg_4","type":"message","role":"assistant","model":"glm-5.3-flash","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":25,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}\n\n'
            'event: content_block_start\n'
            'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
            'event: content_block_delta\n'
            'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"会话已恢复确认。"}}\n\n'
            'event: content_block_stop\n'
            'data: {"type":"content_block_stop","index":0}\n\n'
            'event: message_delta\n'
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":25,"output_tokens":10}}\n\n'
            'event: message_stop\n'
            'data: {"type":"message_stop"}\n\n'
        )
        queue: list[tuple[int, str, str]] = list(prepend_responses or []) + [
            (200, "text/event-stream", sse_tool_use),
            (200, "text/event-stream", sse_text),
            (200, "text/event-stream", sse_compact),
            (200, "text/event-stream", sse_resume),
        ]
        lock = threading.Lock()
        seen_paths: list[str] = []

        class Upstream(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or "0")
                _ = self.rfile.read(length)
                with lock:
                    seen_paths.append(self.path)
                    status, ctype, body = (
                        queue.pop(0)
                        if queue
                        else (200, "text/event-stream", sse_resume)
                    )
                payload = body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:
                return

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return srv, seen_paths

    def _run_rust_replay_corpus(self, corpus_path: pathlib.Path) -> None:
        if not find_cargo_bin():
            self.skipTest("neither cargo-slot nor cargo found")
        try:
            verify_replay_corpus_artifact(corpus_path)
        except RuntimeError as exc:
            self.fail(str(exc))

    def _build_mock_rpc_script(self, raw_sid: str, compact_mode: str = "ok") -> str:
        if compact_mode == "error":
            compact_branch = (
                '            emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32603, "message": "compact failed"}})\n'
            )
        elif compact_mode == "not_ok":
            compact_branch = (
                '            emit({"jsonrpc": "2.0", "id": rid, "result": {"ok": False}})\n'
            )
        elif compact_mode == "zero_responses":
            compact_branch = (
                '            emit({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})\n'
            )
        else:
            compact_branch = (
                '            post_sse()\n'
                '            emit({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})\n'
            )
        return (
            '#!/usr/bin/env python3\n'
            'import http.client, json, os, pathlib, re, sys, threading, time, urllib.parse\n'
            'args = sys.argv[1:]\n'
            'resume_sid = args[args.index("--resume") + 1] if "--resume" in args else None\n'
            'cfg = (pathlib.Path(os.environ["MARE_HOME"]) / "config" / "init.lua").read_text()\n'
            'base_url = re.search(r\'base_url = "([^"]+)"\', cfg).group(1)\n'
            'u = urllib.parse.urlsplit(base_url)\n'
            'log_path = pathlib.Path(os.environ["MARE_HOME"]) / "rpc_calls.log"\n'
            'busy = False\n'
            'lock = threading.Lock()\n'
            'def emit(obj):\n'
            '    with lock:\n'
            '        sys.stdout.write(json.dumps(obj) + "\\n")\n'
            '        sys.stdout.flush()\n'
            'def post_sse():\n'
            '    for _ in range(3):\n'
            '        conn = http.client.HTTPConnection(u.hostname, u.port, timeout=10)\n'
            '        conn.request("POST", "/anthropic/v1/messages", body=b"{}", headers={"x-opencode-session": ' + repr(raw_sid) + '})\n'
            '        r = conn.getresponse(); r.read(); status = r.status; conn.close()\n'
            '        if status != 429:\n'
            '            break\n'
            'for line in sys.stdin:\n'
            '    req = json.loads(line)\n'
            '    m, rid = req["method"], req["id"]\n'
            '    with log_path.open("a") as f: f.write(m + "\\n")\n'
            '    if m == "initialize":\n'
            '        res = {"protocolVersion": "1", "server": {"name": "mock", "version": "0"}, "capabilities": {"methods": []}}\n'
            '        if resume_sid: res["session_id"] = resume_sid\n'
            '        emit({"jsonrpc": "2.0", "id": rid, "result": res})\n'
            '    elif m == "session.new":\n'
            '        emit({"jsonrpc": "2.0", "id": rid, "result": {"session_id": ' + repr(raw_sid) + '}})\n'
            '    elif m == "prompt":\n'
            '        busy = True\n'
            '        tid = "t2" if resume_sid else "t1"\n'
            '        emit({"jsonrpc": "2.0", "id": rid, "result": {"started": True, "queued": False, "turnId": tid}})\n'
            '        def run_bg():\n'
            '            global busy\n'
            '            post_sse()\n'
            '            if not resume_sid: post_sse()\n'
            '            time.sleep(0.05)\n'
            '            busy = False\n'
            '            emit({"jsonrpc": "2.0", "method": "event", "params": {"type": "agent/end", "turnId": tid, "data": {"text": "ok"}}})\n'
            '        threading.Thread(target=run_bg, daemon=True).start()\n'
            '    elif m == "compact":\n'
            '        if busy:\n'
            '            emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32603, "message": "agent is busy; cannot compact"}})\n'
            '        else:\n'
            + compact_branch
            + '    elif m == "shutdown":\n'
            '        emit({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})\n'
            '        break\n'
        )

    def test_recording_flow_end_to_end_mock_rpc(self) -> None:
        secret = "sk-live-secret-token-9876543210"
        raw_sid = "019abcde-1234-7000-8000-000000000099"
        upstream, _ = self._start_mock_anthropic_upstream(secret, raw_sid)
        mock_script = self._build_mock_rpc_script(raw_sid, compact_mode="ok")
        try:
            with tempfile.TemporaryDirectory(prefix="mare-e2e-mock-") as tmp:
                tmp_path = pathlib.Path(tmp)
                mock_bin = tmp_path / "mock-mare"
                mock_bin.write_text(mock_script, encoding="utf-8")
                mock_bin.chmod(0o755)
                out_dir = tmp_path / "replay"
                rel_bin = os.path.relpath(mock_bin, pathlib.Path.cwd())
                old_key = os.environ.get("OPENCODE_API_KEY")
                os.environ["OPENCODE_API_KEY"] = secret
                try:
                    ns = argparse.Namespace(
                        model="glm-5.3-flash",
                        route="anthropic",
                        upstream=f"http://127.0.0.1:{upstream.server_address[1]}",
                        out_dir=str(out_dir),
                        mare_bin=rel_bin,
                    )
                    out_path = record_session(ns)
                finally:
                    if old_key is None:
                        os.environ.pop("OPENCODE_API_KEY", None)
                    else:
                        os.environ["OPENCODE_API_KEY"] = old_key

                corpus = json.loads(out_path.read_text(encoding="utf-8"))
                validate_replay_corpus(corpus)
                self.assertEqual(len(corpus["turns"]), 3)
                self.assertEqual(len(corpus["turns"][0]["responses"]), 2)
                self.assertEqual(len(corpus["turns"][1]["responses"]), 1)
                self.assertEqual(len(corpus["turns"][2]["responses"]), 1)
                serialized = json.dumps(corpus)
                self.assertNotIn(secret, serialized)
                self.assertNotIn(raw_sid, serialized)
                self.assertIn("sess_recorded_001", serialized)
                self._run_rust_replay_corpus(out_path)
        finally:
            upstream.shutdown()
            upstream.server_close()

    def test_compact_failure_preserves_existing_fixture(self) -> None:
        secret = "sk-live-secret-token-compact-fail"
        raw_sid = "019abcde-1234-7000-8000-0000000000bb"
        sentinel = '{"sentinel":"existing-fixture-must-not-be-overwritten"}\n'
        for mode in ("error", "not_ok", "zero_responses"):
            with self.subTest(compact_mode=mode):
                upstream, _ = self._start_mock_anthropic_upstream(secret, raw_sid)
                try:
                    with tempfile.TemporaryDirectory(prefix=f"mare-compact-{mode}-") as tmp:
                        tmp_path = pathlib.Path(tmp)
                        mock_bin = tmp_path / "mock-mare"
                        mock_bin.write_text(
                            self._build_mock_rpc_script(raw_sid, compact_mode=mode),
                            encoding="utf-8",
                        )
                        mock_bin.chmod(0o755)
                        out_dir = tmp_path / "replay"
                        out_dir.mkdir(parents=True, exist_ok=True)
                        existing = out_dir / "opencode-go-glm-5.3-flash.json"
                        existing.write_text(sentinel, encoding="utf-8")

                        old_key = os.environ.get("OPENCODE_API_KEY")
                        os.environ["OPENCODE_API_KEY"] = secret
                        try:
                            ns = argparse.Namespace(
                                model="glm-5.3-flash",
                                route="anthropic",
                                upstream=f"http://127.0.0.1:{upstream.server_address[1]}",
                                out_dir=str(out_dir),
                                mare_bin=str(mock_bin),
                            )
                            with self.assertRaises(RuntimeError):
                                record_session(ns)
                        finally:
                            if old_key is None:
                                os.environ.pop("OPENCODE_API_KEY", None)
                            else:
                                os.environ["OPENCODE_API_KEY"] = old_key

                        self.assertEqual(existing.read_text(encoding="utf-8"), sentinel)
                        leftovers = [p.name for p in out_dir.iterdir() if p.name != existing.name]
                        self.assertEqual(leftovers, [])
                finally:
                    upstream.shutdown()
                    upstream.server_close()

    def test_no_verify_replay_never_replaces_fixture(self) -> None:
        secret = "sk-live-secret-token-no-verify"
        raw_sid = "019abcde-1234-7000-8000-0000000000cc"
        sentinel = '{"sentinel":"unverified-corpus-must-not-replace-fixture"}\n'
        upstream, _ = self._start_mock_anthropic_upstream(secret, raw_sid)
        try:
            with tempfile.TemporaryDirectory(prefix="mare-no-verify-") as tmp:
                tmp_path = pathlib.Path(tmp)
                mock_bin = tmp_path / "mock-mare"
                mock_bin.write_text(self._build_mock_rpc_script(raw_sid, compact_mode="ok"), encoding="utf-8")
                mock_bin.chmod(0o755)
                out_dir = tmp_path / "replay"
                out_dir.mkdir(parents=True, exist_ok=True)
                existing = out_dir / "opencode-go-glm-5.3-flash.json"
                existing.write_text(sentinel, encoding="utf-8")
                old_key = os.environ.get("OPENCODE_API_KEY")
                os.environ["OPENCODE_API_KEY"] = secret
                try:
                    ns = argparse.Namespace(
                        model="glm-5.3-flash",
                        route="anthropic",
                        upstream=f"http://127.0.0.1:{upstream.server_address[1]}",
                        out_dir=str(out_dir),
                        mare_bin=str(mock_bin),
                        verify_replay=False,
                    )
                    out_path = record_session(ns)
                finally:
                    if old_key is None:
                        os.environ.pop("OPENCODE_API_KEY", None)
                    else:
                        os.environ["OPENCODE_API_KEY"] = old_key
                try:
                    self.assertEqual(existing.read_text(encoding="utf-8"), sentinel)
                    self.assertEqual([p.name for p in out_dir.iterdir()], [existing.name])
                    self.assertNotEqual(out_path.parent.resolve(), out_dir.resolve())
                    validate_replay_corpus(json.loads(out_path.read_text(encoding="utf-8")))
                finally:
                    shutil.rmtree(out_path.parent, ignore_errors=True)
        finally:
            upstream.shutdown()
            upstream.server_close()

    def test_rpc_session_readline_and_close_deadlines(self) -> None:
        hung_script = (
            "import signal, sys, time\n"
            "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "time.sleep(30)\n"
        )
        with tempfile.TemporaryDirectory(prefix="mare-rpc-timeout-") as tmp:
            cwd = pathlib.Path(tmp)
            rpc = RpcSession(
                [sys.executable, "-c", hung_script],
                dict(os.environ),
                cwd,
                default_timeout=0.2,
                turn_timeout=0.2,
            )
            t0 = time.monotonic()
            with self.assertRaises(TimeoutError):
                rpc.call("initialize")
            self.assertLess(time.monotonic() - t0, 2.0)

            t1 = time.monotonic()
            rpc.close(timeout=0.3)
            self.assertLess(time.monotonic() - t1, 2.0)
            self.assertIsNotNone(rpc.proc.poll())

    def test_recording_flow_with_real_mare_if_built(self) -> None:
        try:
            mare_bin = find_mare_bin(None)
        except FileNotFoundError:
            self.skipTest("mare binary not built")
        secret = "sk-live-secret-token-real-mare"
        raw_sid = "019abcde-1234-7000-8000-0000000000aa"
        upstream, seen_paths = self._start_mock_anthropic_upstream(secret, raw_sid)
        try:
            with tempfile.TemporaryDirectory(prefix="mare-e2e-real-") as tmp:
                out_dir = pathlib.Path(tmp) / "replay"
                old_key = os.environ.get("OPENCODE_API_KEY")
                os.environ["OPENCODE_API_KEY"] = secret
                try:
                    ns = argparse.Namespace(
                        model="glm-5.3-flash",
                        route="anthropic",
                        upstream=f"http://127.0.0.1:{upstream.server_address[1]}",
                        out_dir=str(out_dir),
                        mare_bin=mare_bin,
                    )
                    out_path = record_session(ns)
                finally:
                    if old_key is None:
                        os.environ.pop("OPENCODE_API_KEY", None)
                    else:
                        os.environ["OPENCODE_API_KEY"] = old_key

                corpus = json.loads(out_path.read_text(encoding="utf-8"))
                validate_replay_corpus(corpus)
                self.assertEqual(len(corpus["turns"]), 3)
                self.assertGreaterEqual(len(seen_paths), 4)
                serialized = json.dumps(corpus)
                self.assertNotIn(secret, serialized)
                self._run_rust_replay_corpus(out_path)
        finally:
            upstream.shutdown()
            upstream.server_close()

    def test_rpc_session_concurrent_stderr_drain(self) -> None:
        noisy_script = (
            "import json, sys\n"
            "sys.stderr.write('x' * 262144)\n"
            "sys.stderr.flush()\n"
            "for line in sys.stdin:\n"
            "    req = json.loads(line)\n"
            "    rid = req['id']\n"
            "    if req['method'] == 'initialize':\n"
            "        sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'ok':True}}) + '\\n')\n"
            "        sys.stdout.flush()\n"
            "    elif req['method'] == 'shutdown':\n"
            "        sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'ok':True}}) + '\\n')\n"
            "        sys.stdout.flush()\n"
            "        break\n"
        )
        with tempfile.TemporaryDirectory(prefix="mare-rpc-stderr-") as tmp:
            rpc = RpcSession(
                [sys.executable, "-c", noisy_script],
                dict(os.environ),
                pathlib.Path(tmp),
                default_timeout=5.0,
                turn_timeout=5.0,
            )
            try:
                t0 = time.monotonic()
                res = rpc.call("initialize")
                self.assertLess(time.monotonic() - t0, 3.0)
                self.assertEqual(res, {"ok": True})
            finally:
                rpc.close(timeout=3.0)
            self.assertEqual(len(rpc._get_stderr_tail()), 64 * 1024)

    def test_429_retry_preserved_and_replay_failure_preserves_existing_fixture(self) -> None:
        if not find_cargo_bin():
            self.skipTest("neither cargo-slot nor cargo found")
        secret = "sk-live-secret-token-429-retry"
        raw_sid = "019abcde-1234-7000-8000-0000000000cc"
        rate_limit_body = json.dumps(
            {"error": {"message": f"rate limited key={secret}", "created": 1763330000}}
        )
        upstream, _ = self._start_mock_anthropic_upstream(
            secret,
            raw_sid,
            prepend_responses=[(429, "application/json", rate_limit_body)],
        )
        mock_script = self._build_mock_rpc_script(raw_sid, compact_mode="ok")
        try:
            with tempfile.TemporaryDirectory(prefix="mare-429-replay-") as tmp:
                tmp_path = pathlib.Path(tmp)
                mock_bin = tmp_path / "mock-mare"
                mock_bin.write_text(mock_script, encoding="utf-8")
                mock_bin.chmod(0o755)
                out_dir = tmp_path / "replay"

                old_key = os.environ.get("OPENCODE_API_KEY")
                os.environ["OPENCODE_API_KEY"] = secret
                try:
                    ns = argparse.Namespace(
                        model="glm-5.3-flash",
                        route="anthropic",
                        upstream=f"http://127.0.0.1:{upstream.server_address[1]}",
                        out_dir=str(out_dir),
                        mare_bin=str(mock_bin),
                        verify_replay=True,
                    )
                    out_path = record_session(ns)
                finally:
                    if old_key is None:
                        os.environ.pop("OPENCODE_API_KEY", None)
                    else:
                        os.environ["OPENCODE_API_KEY"] = old_key

                corpus = json.loads(out_path.read_text(encoding="utf-8"))
                validate_replay_corpus(corpus, expected_turns=3)
                turn1_resps = corpus["turns"][0]["responses"]
                self.assertEqual(len(turn1_resps), 3)
                self.assertIsInstance(turn1_resps[0], dict)
                self.assertEqual(turn1_resps[0]["status"], 429)
                self.assertEqual(turn1_resps[0]["content_type"], "application/json")
                self.assertNotIn(secret, turn1_resps[0]["body"])
                self.assertIn("[REDACTED]", turn1_resps[0]["body"])
                self.assertIsInstance(turn1_resps[1], str)
                self.assertIsInstance(turn1_resps[2], str)
        finally:
            upstream.shutdown()
            upstream.server_close()

        # Verify that if replay verification fails, an existing fixture is NOT overwritten.
        sentinel = '{"sentinel":"replay-failure-must-not-overwrite"}\n'
        bad_upstream, _ = self._start_mock_anthropic_upstream(
            secret,
            raw_sid,
            prepend_responses=[
                (200, "text/event-stream", "data: not-valid-sse\n\n"),
                (200, "text/event-stream", "data: not-valid-sse\n\n"),
            ],
        )
        try:
            with tempfile.TemporaryDirectory(prefix="mare-replay-fail-") as tmp:
                tmp_path = pathlib.Path(tmp)
                mock_bin = tmp_path / "mock-mare"
                mock_bin.write_text(mock_script, encoding="utf-8")
                mock_bin.chmod(0o755)
                out_dir = tmp_path / "replay"
                out_dir.mkdir(parents=True, exist_ok=True)
                existing = out_dir / "opencode-go-glm-5.3-flash.json"
                existing.write_text(sentinel, encoding="utf-8")

                old_key = os.environ.get("OPENCODE_API_KEY")
                os.environ["OPENCODE_API_KEY"] = secret
                try:
                    ns = argparse.Namespace(
                        model="glm-5.3-flash",
                        route="anthropic",
                        upstream=f"http://127.0.0.1:{bad_upstream.server_address[1]}",
                        out_dir=str(out_dir),
                        mare_bin=str(mock_bin),
                        verify_replay=True,
                    )
                    with self.assertRaises(RuntimeError):
                        record_session(ns)
                finally:
                    if old_key is None:
                        os.environ.pop("OPENCODE_API_KEY", None)
                    else:
                        os.environ["OPENCODE_API_KEY"] = old_key

                self.assertEqual(existing.read_text(encoding="utf-8"), sentinel)
                leftovers = [p.name for p in out_dir.iterdir() if p.name != existing.name]
                self.assertEqual(leftovers, [])
        finally:
            bad_upstream.shutdown()
            bad_upstream.server_close()


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--model", default="glm-5.3-flash")
    p.add_argument("--route", default="anthropic")
    p.add_argument("--upstream", default=DEFAULT_UPSTREAM)
    p.add_argument("--out-dir", default=DEFAULT_OUT_DIR)
    p.add_argument("--mare-bin", default=None)
    p.add_argument(
        "--verify-replay",
        dest="verify_replay",
        action="store_true",
        default=True,
        help="Verify recorded corpus replays through replay_corpus.rs before replacing fixture (default: enabled)",
    )
    p.add_argument(
        "--no-verify-replay",
        dest="verify_replay",
        action="store_false",
        help="Skip replay_corpus.rs verification; the corpus then goes to a scratch directory and never replaces the fixture",
    )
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
