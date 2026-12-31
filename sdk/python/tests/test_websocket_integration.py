"""Integration tests for Python WebSocket transport against a real `mare --web` server."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import unittest
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import mare_sdk
from helpers import resolve_test_mare_bin, temp_base
from mare_sdk import TransportClosedError

HAS_WEBSOCKETS = importlib.util.find_spec("websockets") is not None
REQUIRE_WS = os.environ.get("MARE_REQUIRE_WS_TESTS") == "1"
EXAMPLES_DIR = Path(__file__).resolve().parents[1] / "examples"


def _ws_skip_decorator() -> Any:
    if HAS_WEBSOCKETS or REQUIRE_WS:
        return lambda obj: obj
    return unittest.skip(
        "websockets not installed; install mare-sdk[ws] (pip install 'websockets>=15,<18') "
        "to run mare --web WebSocket integration tests"
    )


@contextmanager
def web_server(
    turns: list[dict[str, Any]],
) -> Iterator[tuple[str, str, str, dict[str, str]]]:
    with tempfile.TemporaryDirectory(prefix="mare-sdk-py-ws-it-", dir=temp_base()) as tmp:
        root = Path(tmp)
        home = root / "home"
        cwd = root / "work"
        config_dir = home / "config"
        script_path = root / "faux.json"
        config_dir.mkdir(parents=True)
        cwd.mkdir(parents=True)
        script_path.write_text(json.dumps(turns), encoding="utf-8")
        (config_dir / "init.lua").write_text(
            'mare.setup { webserver = { accept_partial = { "fs_host_protect" }, auto_install = false } }\n',
            encoding="utf-8",
        )
        env = dict(os.environ)
        env["MARE_HOME"] = str(home)
        env["MARE_OFFLINE"] = "1"
        env["MARE_TEST_OFFLINE"] = "1"
        env["MARE_FAUX_SCRIPT"] = str(script_path)

        proc = subprocess.Popen(
            [
                resolve_test_mare_bin(),
                "--web",
                "--no-web-ui",
                "--web-listen",
                "127.0.0.1:0",
                "--model",
                "faux/echo",
                "--no-session",
                "-C",
                str(cwd),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        stderr_lines: list[str] = []
        ws_url: str | None = None
        token_file: str | None = None
        ready = threading.Event()

        def read_stderr() -> None:
            nonlocal ws_url, token_file
            assert proc.stderr is not None
            for line in proc.stderr:
                stderr_lines.append(line)
                if ws_url is None:
                    m = re.search(r"ws rpc:\s+(ws://127\.0\.0\.1:\d+/rpc)", line)
                    if m:
                        ws_url = m.group(1)
                if token_file is None:
                    m = re.search(r"auth:\s+token file\s+(\S+)", line)
                    if m:
                        token_file = m.group(1)
                if ws_url and token_file:
                    ready.set()

        reader = threading.Thread(target=read_stderr, daemon=True)
        reader.start()
        try:
            if not ready.wait(timeout=15.0):
                raise RuntimeError(
                    "timed out waiting for mare --web banner; stderr:\n" + "".join(stderr_lines)
                )
            assert ws_url is not None and token_file is not None
            yield ws_url, token_file, str(cwd), env
        finally:
            if proc.poll() is None:
                if proc.stdin is not None:
                    proc.stdin.close()
                try:
                    proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    proc.terminate()
                    try:
                        proc.wait(timeout=2.0)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=2.0)
            reader.join(timeout=1.0)
            for stream in (proc.stdout, proc.stderr, proc.stdin):
                if stream is not None and not stream.closed:
                    stream.close()


@_ws_skip_decorator()
class WebSocketIntegrationTests(unittest.IsolatedAsyncioTestCase):
    async def test_header_query_auth_isolation_and_wrong_token(self) -> None:
        if not HAS_WEBSOCKETS:
            self.fail(
                "MARE_REQUIRE_WS_TESTS=1 but websockets is not installed; install mare-sdk[ws]"
            )
        turns = [{"text": "ws-turn-1"}, {"text": "ws-turn-2"}]
        with web_server(turns) as (ws_url, token_file, _cwd, _env):
            wrong_secret = "wrong-token-value-never-leak"
            with self.assertRaises(TransportClosedError) as cm:
                await mare_sdk.connect(
                    url=ws_url,
                    token=wrong_secret,
                    connect_timeout_ms=5000,
                )
            self.assertNotIn(wrong_secret, str(cm.exception))

            client_a = await mare_sdk.connect(url=ws_url, token_file=token_file)
            client_b = await mare_sdk.connect(
                url=ws_url,
                token_file=token_file,
                auth_transport="query",
            )
            try:
                session_b = await client_b.start_session(name="survives-a-close")
                b1 = await session_b.run("first from B")
                self.assertEqual(b1["status"], "completed")
                self.assertEqual(b1["text"], "ws-turn-1")

                session_a = await client_a.start_session(name="short-lived")
                a1 = await session_a.run("hello from A")
                self.assertEqual(a1["status"], "completed")
                self.assertEqual(a1["text"], "ws-turn-1")

                # Closing client_a must not stop the server or client_b's session.
                await client_a.close()
                b2 = await session_b.run("second from B")
                self.assertEqual(b2["status"], "completed")
                self.assertEqual(b2["text"], "ws-turn-2")
            finally:
                await client_a.close()
                await client_b.close()

    async def test_websocket_example_runs_end_to_end(self) -> None:
        if not HAS_WEBSOCKETS:
            self.fail(
                "MARE_REQUIRE_WS_TESTS=1 but websockets is not installed; install mare-sdk[ws]"
            )
        with web_server([{"text": "ws-example-ok"}]) as (ws_url, token_file, cwd, env):
            run_env = {
                **env,
                "MARE_WS_URL": ws_url,
                "MARE_TOKEN_FILE": token_file,
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            proc = await asyncio.to_thread(
                subprocess.run,
                [
                    sys.executable,
                    "-X",
                    "dev",
                    "-W",
                    "error",
                    str(EXAMPLES_DIR / "websocket_connect.py"),
                    "ping",
                ],
                cwd=cwd,
                env=run_env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("ws-example-ok", proc.stdout)


if __name__ == "__main__":
    unittest.main()
