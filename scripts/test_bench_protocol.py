"""Unix-only integration checks for the protocol guards in scripts/bench.py."""

import io
import json
import os
import socket
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

if sys.platform != "win32":
    from scripts import bench
else:
    bench = None


@unittest.skipIf(sys.platform == "win32", "scripts/bench.py uses fcntl, pty, and Unix sockets")
class BenchProtocolTests(unittest.TestCase):
    def temporary_directory(self):
        root = Path(bench.temp_root())
        root.mkdir(parents=True, exist_ok=True)
        return tempfile.TemporaryDirectory(dir=root)

    def call_rpc(self, version):
        errors = []
        with self.temporary_directory() as home:
            socket_dir = Path(home, "state", "peers")
            socket_dir.mkdir(parents=True)
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.settimeout(3)
            listener_path = socket_dir / f"{os.getpid()}.sock"
            listener.bind(str(listener_path))
            listener.listen()

            def serve():
                try:
                    connection, _ = listener.accept()
                    with connection:
                        connection.settimeout(3)
                        with connection.makefile("rb") as stream:
                            initialize = json.loads(stream.readline())
                            connection.sendall(
                                json.dumps({"jsonrpc": "2.0", "id": initialize["id"], "result": {"protocol_version": version}}).encode() + b"\n"
                            )
                            request = stream.readline()
                            if request:
                                call = json.loads(request)
                                connection.sendall(
                                    json.dumps({"jsonrpc": "2.0", "id": call["id"], "result": {"state": "idle"}}).encode() + b"\n"
                                )
                except (OSError, json.JSONDecodeError, KeyError) as exc:  # surfaced in the test thread
                    errors.append(exc)

            thread = threading.Thread(target=serve, daemon=True)
            thread.start()
            try:
                return bench.rpc(home, os.getpid(), "status.get", {})
            finally:
                thread.join(timeout=4)
                listener.close()
                self.assertFalse(thread.is_alive(), "RPC fixture server did not stop")
                self.assertFalse(errors, f"RPC fixture server failed: {errors}")

    def test_rpc_initialize_accepts_3x_and_rejects_invalid_versions(self):
        for version in ("3.1", "3.99"):
            with self.subTest(version=version):
                self.assertEqual(self.call_rpc(version), {"state": "idle"})
        for version in ("2.9", "4.0", "3.1.0"):
            with self.subTest(version=version), self.assertRaisesRegex(RuntimeError, "protocol 3.x"):
                self.call_rpc(version)

    def call_headless(self, version):
        servers = []

        class FakeHTTPServer:
            def __init__(self, *_args):
                self.server_port = 1
                servers.append(self)

            def serve_forever(self, **_kwargs):
                pass

            def shutdown(self):
                pass

            def server_close(self):
                pass

        class FakeProcess:
            def __init__(self, stdout):
                self.stdout = stdout
                self.stderr = io.BytesIO()
                self.pid = os.getpid()
                self.returncode = None

            def poll(self):
                return self.returncode

            def kill(self):
                self.returncode = -9

            def wait(self, timeout=None):
                if self.returncode is None:
                    self.returncode = 0
                return self.returncode

        with self.temporary_directory() as root:
            home = Path(root, "home")
            work = Path(root, "work")
            (home / "config").mkdir(parents=True)
            (home / "config" / "init.lua").write_text("-- bench protocol fixture\n", encoding="utf-8")
            work.mkdir()
            events = [
                {"type": "session", "data": {"protocol_version": version}},
                {"type": "turn/started", "data": {"turn_id": "turn-1"}},
                {"type": "item/delta", "data": {"kind": "text", "delta": "reply", "turn_id": "turn-1"}},
                {"type": "turn/completed", "data": {"turn_id": "turn-1", "status": "completed"}},
                {"type": "settled", "data": {"exit_code": 0, "text": "BENCH_REPLY"}},
            ]
            event_bytes = b"".join(json.dumps(event).encode() + b"\n" for event in events)

            def fake_popen(*_args, **_kwargs):
                server = servers[-1]
                server.requests.append((bench.time.monotonic(), "/v1/chat/completions", {}))
                read_fd, write_fd = os.pipe()
                stdout = os.fdopen(read_fd, "rb", buffering=0)
                try:
                    os.write(write_fd, event_bytes)
                finally:
                    os.close(write_fd)
                return FakeProcess(stdout)

            with mock.patch.object(bench, "HTTPServer", FakeHTTPServer), mock.patch.object(
                bench.subprocess, "Popen", side_effect=fake_popen
            ), mock.patch.object(bench, "cpu_ms", side_effect=(10.0, 12.0)), mock.patch.object(
                bench, "validate_request"
            ):
                return bench.bench_headless(str(home), str(work))

    def test_headless_events_accept_3x_and_reject_invalid_versions(self):
        for version in ("3.1", "3.99"):
            with self.subTest(version=version):
                self.assertEqual(len(self.call_headless(version)), 4)
        for version in ("2.9", "4.0", "3.1.0"):
            with self.subTest(version=version), self.assertRaisesRegex(RuntimeError, "headless output is not protocol 3.x"):
                self.call_headless(version)


if __name__ == "__main__":
    unittest.main()
