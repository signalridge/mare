"""Unit and integration tests for the synchronous facade (`mare_sdk.sync`)."""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from typing import Any

from fake_server import FakeServer
from helpers import resolve_test_mare_bin, temp_base
from mare_sdk import AbortError, TransportClosedError, UsageError, sync

EXAMPLES_DIR = Path(__file__).resolve().parents[1] / "examples"


def _make_fake_server() -> FakeServer:
    def handler(req: dict[str, Any], srv: FakeServer) -> Any:
        if req.get("method") == "initialize":
            srv.methods = [
                *srv.methods,
                "tools.register",
                "hooks.subscribe",
                "registrations.release",
            ]
            return srv.default_handle(req)
        if req.get("method") == "status.get":
            return {"ok": True, "echo": req.get("params")}
        return srv.default_handle(req)

    return FakeServer(handler)


class SyncFacadeUnitTests(unittest.TestCase):
    def test_basic_context_manager_and_exception_exit_closes_client(self) -> None:
        servers: list[FakeServer] = []

        def factory() -> FakeServer:
            srv = _make_fake_server()
            servers.append(srv)
            return srv

        with self.assertRaisesRegex(RuntimeError, "boom"):
            with sync.from_transport(factory) as mare:
                self.assertTrue(mare.supports("agent.prompt"))
                session = mare.start_session()
                res = session.run("hi")
                self.assertEqual(res["status"], "completed")
                raise RuntimeError("boom")

        self.assertTrue(servers[0].is_closed)
        # Calling close again is idempotent.
        mare.close()

    def test_rejects_calls_inside_running_asyncio_loop(self) -> None:
        async def inside_loop() -> None:
            with self.assertRaises(UsageError) as cm:
                sync.from_transport(_make_fake_server)
            self.assertIn("asyncio", str(cm.exception))

            with self.assertRaises(UsageError):
                with sync.from_transport(_make_fake_server):
                    raise AssertionError("should not have succeeded inside loop")

        asyncio.run(inside_loop())

        # Also calling an already-created sync client inside a running loop fails cleanly.
        with sync.from_transport(_make_fake_server) as mare:
            async def call_existing() -> None:
                with self.assertRaises(UsageError) as cm:
                    mare.call("status.get", {})
                self.assertIn("asyncio", str(cm.exception))

            asyncio.run(call_existing())

    def test_timeout_error_from_operation_propagates_instead_of_hanging(self) -> None:
        def factory() -> FakeServer:
            def handler(req: dict[str, Any], srv: FakeServer) -> Any:
                if req.get("method") == "agent.wait":
                    return {
                        "turn_id": "turn-1",
                        "status": "completed",
                        "text": "ok",
                        "structured": {"a": 1},
                        "started_at_ms": 1,
                        "completed_at_ms": 2,
                        "termination_reason": "completed",
                    }
                return srv.default_handle(req)

            return FakeServer(handler)

        def bad_parse(_v: Any) -> Any:
            raise TimeoutError("caller parse timed out")

        with sync.from_transport(factory) as mare:
            session = mare.start_session()
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                fut = pool.submit(session.run, "x", parse=bad_parse)
                with self.assertRaisesRegex(TimeoutError, "caller parse timed out"):
                    fut.result(timeout=3.0)

    def test_sync_session_turn_runs_on_loop_thread(self) -> None:
        with sync.from_transport(_make_fake_server) as mare:
            session = mare.start_session()
            handle = session.turn("turn-1")
            self.assertEqual(handle.turn_id, "turn-1")
            self.assertFalse(handle.complete)

    def test_blocking_sync_approval_allows_concurrent_call_and_reentrant_call(self) -> None:
        holder: list[sync.Mare] = []
        entered = threading.Event()
        release = threading.Event()
        reentrant_results: list[Any] = []
        servers: list[FakeServer] = []

        def factory() -> FakeServer:
            srv = _make_fake_server()
            servers.append(srv)
            return srv

        def on_approval(_req: Any, _ctx: Any) -> dict[str, str]:
            entered.set()
            release.wait(timeout=5.0)
            reentrant_results.append(holder[0].call("status.get", {"from": "approval"}))
            return {"decision": "allow"}

        with sync.from_transport(factory, on_approval=on_approval) as mare:
            holder.append(mare)
            loop = mare._loop._loop
            assert loop is not None

            async def send_approval() -> dict[str, Any]:
                _, fut = servers[0].send_callback(
                    "approval.request",
                    {"session_id": "sess-1", "kind": "tool", "tool": "bash"},
                )
                return await asyncio.wait_for(fut, timeout=5.0)

            approval_fut = asyncio.run_coroutine_threadsafe(send_approval(), loop)
            self.assertTrue(entered.wait(timeout=3.0))
            # While the sync approval handler blocks, another thread's call must complete immediately.
            concurrent_res = mare.call("status.get", {"from": "other-thread"})
            self.assertEqual(concurrent_res["echo"], {"from": "other-thread"})
            release.set()
            res = approval_fut.result(timeout=5.0)
            self.assertEqual(res["result"]["decision"], "allow")
            self.assertEqual(reentrant_results[0]["echo"], {"from": "approval"})

    def test_async_callback_calling_sync_facade_raises_usage_error_instead_of_deadlocking(self) -> None:
        holder: list[sync.Mare] = []
        callback_errors: list[BaseException] = []
        servers: list[FakeServer] = []

        def factory() -> FakeServer:
            srv = _make_fake_server()
            servers.append(srv)
            return srv

        async def on_approval(_req: Any, _ctx: Any) -> dict[str, str]:
            try:
                holder[0].call("status.get", {})
            except BaseException as exc:
                callback_errors.append(exc)
                return {"decision": "deny", "reason": str(exc)}
            return {"decision": "allow"}

        with sync.from_transport(factory, on_approval=on_approval) as mare:
            holder.append(mare)
            loop = mare._loop._loop
            assert loop is not None

            async def send_and_wait() -> dict[str, Any]:
                _, fut = servers[0].send_callback(
                    "approval.request",
                    {
                        "session_id": "sess-1",
                        "kind": "tool",
                        "tool": "bash",
                    },
                )
                return await asyncio.wait_for(fut, timeout=2.0)

            res = asyncio.run_coroutine_threadsafe(send_and_wait(), loop).result(timeout=3.0)
            self.assertEqual(res["result"]["decision"], "deny")
            self.assertEqual(len(callback_errors), 1)
            self.assertIsInstance(callback_errors[0], UsageError)
            self.assertIn("event-loop thread", str(callback_errors[0]))

    def test_stuck_sync_tool_does_not_block_with_exit_or_process_exit(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-sdk-sync-tool-exit-", dir=temp_base()) as tmp:
            code = (
                "import time\n"
                "from fake_server import FakeServer\n"
                "from mare_sdk import sync\n"
                "def handler(req, srv):\n"
                "    if req.get('method') == 'initialize':\n"
                "        srv.methods = [*srv.methods, 'tools.register', 'registrations.release']\n"
                "        return srv.default_handle(req)\n"
                "    if req.get('method') == 'tools.register':\n"
                "        return {'registration_id': 'r1'}\n"
                "    if req.get('method') == 'registrations.release':\n"
                "        return {}\n"
                "    return srv.default_handle(req)\n"
                "srv_holder = []\n"
                "def make_srv():\n"
                "    s = FakeServer(handler)\n"
                "    srv_holder.append(s)\n"
                "    return s\n"
                "t0 = time.monotonic()\n"
                "with sync.from_transport(make_srv) as mare:\n"
                "    mare.tool(\n"
                "        name='never_returns',\n"
                "        description='Sleeps forever',\n"
                "        parameters={'type': 'object'},\n"
                "        execute=lambda _a, _c: time.sleep(60),\n"
                "    )\n"
                "    import asyncio\n"
                "    asyncio.run_coroutine_threadsafe(\n"
                "        asyncio.sleep(0),\n"
                "        mare._loop._loop,\n"
                "    ).result(timeout=2.0)\n"
                "    def trigger():\n"
                "        srv_holder[0].send_callback('callback.call', {'registration_id': 'r1', 'callback': 'execute', 'arguments': {'args': {}}})\n"
                "    mare._loop._loop.call_soon_threadsafe(trigger)\n"
                "    time.sleep(0.05)\n"
                "print(f'EXIT_WITH={time.monotonic()-t0:.2f}', flush=True)\n"
            )
            env = {
                **os.environ,
                "PYTHONPATH": os.pathsep.join([
                    str(Path(__file__).resolve().parents[1] / "src"),
                    str(Path(__file__).resolve().parent),
                ]),
            }
            t0 = time.monotonic()
            proc = subprocess.run(
                [sys.executable, "-X", "dev", "-W", "error", "-c", code],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            elapsed = time.monotonic() - t0
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertLess(elapsed, 6.0, f"stuck sync tool delayed exit: {elapsed:.2f}s")
            del tmp

    def test_concurrent_calls_from_multiple_threads(self) -> None:
        with sync.from_transport(_make_fake_server) as mare:
            with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
                futs = [pool.submit(mare.call, "status.get", {"n": i}) for i in range(24)]
                results = [f.result(timeout=5.0) for f in futs]
            self.assertEqual([r["echo"]["n"] for r in results], list(range(24)))

    def test_early_break_from_turn_iterator_detaches_without_cancelling_turn(self) -> None:
        cancelled_calls: list[dict[str, Any]] = []
        servers: list[FakeServer] = []

        def factory() -> FakeServer:
            def handler(req: dict[str, Any], srv: FakeServer) -> Any:
                method = req.get("method")
                if method == "agent.cancel":
                    cancelled_calls.append(req)
                    return {"removed": [], "turn_id": (req.get("params") or {}).get("turn_id")}
                if method == "agent.prompt":
                    srv.emit_notification(
                        "event",
                        {
                            "type": "turn/started",
                            "session_id": "sess-1",
                            "seq": 1,
                            "turn_id": "turn-1",
                            "data": {},
                        },
                    )
                    srv.emit_notification(
                        "event",
                        {
                            "type": "item/delta",
                            "session_id": "sess-1",
                            "seq": 2,
                            "turn_id": "turn-1",
                            "data": {"delta": "part-1"},
                        },
                    )
                    return {"status": "started", "turn_id": "turn-1"}
                if method == "agent.wait":
                    return {
                        "turn_id": "turn-1",
                        "status": "completed",
                        "text": "done",
                        "started_at_ms": 1,
                        "completed_at_ms": 2,
                        "termination_reason": "completed",
                    }
                return srv.default_handle(req)

            srv = FakeServer(handler)
            servers.append(srv)
            return srv

        with sync.from_transport(factory) as mare:
            session = mare.start_session()
            turn = session.stream("go")
            seen: list[str] = []
            with iter(turn) as it:
                for ev in it:
                    seen.append(str(ev.get("type")))
                    if ev.get("type") == "item/delta":
                        break
            self.assertEqual(seen, ["turn/started", "item/delta"])
            self.assertTrue(turn._inner._queue.is_closed)
            self.assertEqual(cancelled_calls, [])
            result = turn.wait()
            self.assertEqual(result["status"], "completed")


class SyncFacadeIntegrationTests(unittest.TestCase):
    def test_sync_example_runs_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-sdk-sync-ex-", dir=temp_base()) as tmp:
            root = Path(tmp)
            home = root / "home"
            cwd = root / "work"
            script = root / "faux.json"
            home.mkdir(parents=True)
            cwd.mkdir(parents=True)
            script.write_text(json.dumps([{"text": "hello from sync example"}]), encoding="utf-8")
            env = {
                **os.environ,
                "MARE_BIN": resolve_test_mare_bin(),
                "MARE_HOME": str(home),
                "MARE_TEST_OFFLINE": "1",
                "MARE_FAUX_SCRIPT": str(script),
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            proc = subprocess.run(
                [
                    sys.executable,
                    "-X",
                    "dev",
                    "-W",
                    "error",
                    str(EXAMPLES_DIR / "sync_basic.py"),
                    "hello",
                ],
                cwd=cwd,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("hello from sync example", proc.stdout)

    def test_exit_without_close_does_not_hang_and_leaves_no_mare_process(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-sdk-sync-atexit-", dir=temp_base()) as tmp:
            root = Path(tmp)
            home = root / "home"
            cwd = root / "work"
            script = root / "faux.json"
            home.mkdir(parents=True)
            cwd.mkdir(parents=True)
            script.write_text(json.dumps([{"text": "ok"}]), encoding="utf-8")
            code = (
                "from mare_sdk import sync\n"
                "mare = sync.spawn(persist=False, model='faux/echo', args=['--clean'])\n"
                "pid = mare._inner._transport.pid\n"
                "print(f'PID={pid}', flush=True)\n"
                "s = mare.start_session()\n"
                "r = s.run('hi')\n"
                "assert r['status'] == 'completed'\n"
                "# Intentionally omit mare.close().\n"
            )
            env = {
                **os.environ,
                "MARE_BIN": resolve_test_mare_bin(),
                "MARE_HOME": str(home),
                "MARE_TEST_OFFLINE": "1",
                "MARE_FAUX_SCRIPT": str(script),
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            proc = subprocess.run(
                [sys.executable, "-X", "dev", "-W", "error", "-c", code],
                cwd=cwd,
                env=env,
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            pid_line = next(ln for ln in proc.stdout.splitlines() if ln.startswith("PID="))
            child_pid = int(pid_line.split("=", 1)[1])
            time.sleep(0.1)
            with self.assertRaises(ProcessLookupError):
                os.kill(child_pid, 0)

    def test_pty_ctrl_c_cancels_turn_without_killing_mare_and_sigkill_exits_mare(self) -> None:
        if sys.platform == "win32":
            self.skipTest("PTY test is POSIX-only")
        import fcntl
        import pty
        import termios

        with tempfile.TemporaryDirectory(prefix="mare-sdk-sync-pty-", dir=temp_base()) as tmp:
            root = Path(tmp)
            home = root / "home"
            cwd = root / "work"
            script = root / "faux.json"
            home.mkdir(parents=True)
            cwd.mkdir(parents=True)
            turns = [{"text": "x" * 400, "delay_ms": 150} for _ in range(5)]
            script.write_text(json.dumps(turns), encoding="utf-8")
            code = (
                "import time\n"
                "from mare_sdk import sync\n"
                "with sync.spawn(persist=False, model='faux/echo', args=['--clean']) as mare:\n"
                "    print(f'MARE_PID={mare._inner._transport.pid}', flush=True)\n"
                "    s = mare.start_session()\n"
                "    print('READY', flush=True)\n"
                "    t0 = time.monotonic()\n"
                "    try:\n"
                "        s.run('slow')\n"
                "    except KeyboardInterrupt:\n"
                "        elapsed = time.monotonic() - t0\n"
                "        print(f'INTERRUPTED:{elapsed:.3f}', flush=True)\n"
                "        res = s.run('after-pty-ctrl-c')\n"
                "        assert res['status'] == 'completed', res\n"
                "        print('RECOVERED', flush=True)\n"
                "    else:\n"
                "        raise AssertionError('expected KeyboardInterrupt')\n"
            )
            env = {
                **os.environ,
                "MARE_BIN": resolve_test_mare_bin(),
                "MARE_HOME": str(home),
                "MARE_TEST_OFFLINE": "1",
                "MARE_FAUX_SCRIPT": str(script),
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            master_fd, slave_fd = pty.openpty()

            def setup_ctty() -> None:
                os.setsid()
                fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

            proc = subprocess.Popen(
                [sys.executable, "-X", "dev", "-W", "error", "-c", code],
                cwd=cwd,
                env=env,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                preexec_fn=setup_ctty,
                close_fds=True,
            )
            os.close(slave_fd)
            buf = bytearray()
            try:
                deadline = time.monotonic() + 20.0
                while b"READY" not in buf and time.monotonic() < deadline:
                    if proc.poll() is not None:
                        break
                    import select
                    r, _, _ = select.select([master_fd], [], [], 0.05)
                    if r:
                        try:
                            chunk = os.read(master_fd, 4096)
                        except OSError:
                            break
                        if not chunk:
                            break
                        buf.extend(chunk)
                self.assertIn(b"READY", buf, buf.decode("utf-8", "replace"))
                time.sleep(0.15)
                # Send real terminal Ctrl+C (0x03), hitting the whole foreground process group.
                os.write(master_fd, b"\x03")
                end_deadline = time.monotonic() + 20.0
                while proc.poll() is None and time.monotonic() < end_deadline:
                    import select
                    r, _, _ = select.select([master_fd], [], [], 0.05)
                    if r:
                        try:
                            chunk = os.read(master_fd, 4096)
                        except OSError:
                            break
                        if not chunk:
                            break
                        buf.extend(chunk)
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2.0)
                text = buf.decode("utf-8", "replace")
                self.assertEqual(proc.returncode, 0, text)
                self.assertIn("RECOVERED", text, text)
            finally:
                os.close(master_fd)
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2.0)

            # Verify SIGKILL on Python still causes mare to exit via stdin EOF.
            kill_code = (
                "import time\n"
                "from mare_sdk import sync\n"
                "mare = sync.spawn(persist=False, model='faux/echo', args=['--clean'])\n"
                "print(f'PID={mare._inner._transport.pid}', flush=True)\n"
                "time.sleep(60)\n"
            )
            kp = subprocess.Popen(
                [sys.executable, "-c", kill_code],
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                assert kp.stdout is not None and kp.stderr is not None
                pid_line = kp.stdout.readline().strip()
                self.assertTrue(pid_line.startswith("PID="), pid_line)
                mare_pid = int(pid_line.split("=", 1)[1])
                kp.kill()
                kp.wait(timeout=3.0)
                exited = False
                for _ in range(50):
                    try:
                        os.kill(mare_pid, 0)
                    except ProcessLookupError:
                        exited = True
                        break
                    time.sleep(0.05)
                self.assertTrue(exited, f"mare pid {mare_pid} still alive after host SIGKILL")
            finally:
                if kp.poll() is None:
                    kp.kill()
                    kp.wait(timeout=2.0)
                for s in (kp.stdout, kp.stderr):
                    if s and not s.closed:
                        s.close()

    def test_sigint_during_run_cancels_turn_and_raises_keyboard_interrupt_soon(self) -> None:
        if sys.platform == "win32":
            self.skipTest("SIGINT process test is POSIX-only")
        with tempfile.TemporaryDirectory(prefix="mare-sdk-sync-sigint-", dir=temp_base()) as tmp:
            root = Path(tmp)
            home = root / "home"
            cwd = root / "work"
            script = root / "faux.json"
            home.mkdir(parents=True)
            cwd.mkdir(parents=True)
            turns = [{"text": "x" * 400, "delay_ms": 150} for _ in range(5)]
            script.write_text(json.dumps(turns), encoding="utf-8")
            code = (
                "import time\n"
                "from mare_sdk import sync\n"
                "with sync.spawn(persist=False, model='faux/echo', args=['--clean']) as mare:\n"
                "    s = mare.start_session()\n"
                "    print('READY', flush=True)\n"
                "    t0 = time.monotonic()\n"
                "    try:\n"
                "        s.run('slow')\n"
                "    except KeyboardInterrupt:\n"
                "        elapsed = time.monotonic() - t0\n"
                "        print(f'INTERRUPTED:{elapsed:.3f}', flush=True)\n"
                "        res = s.run('after-interrupt')\n"
                "        assert res['status'] == 'completed', res\n"
                "        print('RECOVERED', flush=True)\n"
                "    else:\n"
                "        raise AssertionError('expected KeyboardInterrupt')\n"
            )
            env = {
                **os.environ,
                "MARE_BIN": resolve_test_mare_bin(),
                "MARE_HOME": str(home),
                "MARE_TEST_OFFLINE": "1",
                "MARE_FAUX_SCRIPT": str(script),
                "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
            }
            proc = subprocess.Popen(
                [sys.executable, "-X", "dev", "-W", "error", "-c", code],
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                assert proc.stdout is not None and proc.stderr is not None
                lines: list[str] = []
                ready = threading.Event()

                def read_out() -> None:
                    for ln in proc.stdout:
                        lines.append(ln.strip())
                        if ln.strip() == "READY":
                            ready.set()

                t = threading.Thread(target=read_out, daemon=True)
                t.start()
                self.assertTrue(ready.wait(timeout=15.0), "child never reached READY")
                time.sleep(0.15)
                proc.send_signal(signal.SIGINT)
                try:
                    rc = proc.wait(timeout=15.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2.0)
                    t.join(timeout=1.0)
                    self.fail(f"SIGINT child timed out; lines={lines}; stderr={proc.stderr.read()}")
                t.join(timeout=1.0)
                stderr_out = proc.stderr.read()
                self.assertEqual(rc, 0, stderr_out)
                self.assertIn("RECOVERED", lines, f"lines={lines}, stderr={stderr_out}")
                interrupted = next(ln for ln in lines if ln.startswith("INTERRUPTED:"))
                elapsed = float(interrupted.split(":", 1)[1])
                self.assertLess(elapsed, 1.0, f"Ctrl+C took too long: {elapsed:.3f}s")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2.0)
                for stream in (proc.stdout, proc.stderr):
                    if stream is not None and not stream.closed:
                        stream.close()

    def test_task_cancelled_from_inside_returns_abort_error_bounded(self) -> None:
        async def self_cancel() -> None:
            task = asyncio.current_task()
            assert task is not None
            task.cancel()
            await asyncio.sleep(1.0)

        with sync.from_transport(_make_fake_server) as mare:
            outcome: dict[str, Any] = {}

            def worker() -> None:
                t0 = time.monotonic()
                try:
                    mare._loop.run(self_cancel())
                except BaseException as exc:
                    outcome["exc"] = exc
                outcome["elapsed"] = time.monotonic() - t0

            t = threading.Thread(target=worker, daemon=True)
            t.start()
            t.join(timeout=2.0)
            self.assertFalse(t.is_alive(), "LoopThread.run hung on self-cancelled task")
            self.assertIsInstance(outcome.get("exc"), AbortError)
            self.assertLess(outcome["elapsed"], 1.0)

    def test_close_from_another_thread_unblocks_run_iteration_and_call(self) -> None:
        def make_slow_server(entered: threading.Event) -> FakeServer:
            async def handler(req: dict[str, Any], srv: FakeServer) -> Any:
                if req.get("method") == "status.get":
                    entered.set()
                    await asyncio.sleep(10.0)
                    return {"ok": True}
                if req.get("method") == "agent.prompt":
                    entered.set()
                    return {
                        "turn_id": "turn-slow",
                        "input_id": "in-slow",
                        "status": "running",
                    }
                if req.get("method") == "agent.wait":
                    await asyncio.sleep(10.0)
                    return {"turn_id": "turn-slow", "status": "completed"}
                return srv.default_handle(req)

            return FakeServer(handler)

        # 1. Close during plain call()
        entered_call = threading.Event()
        mare_call = sync.from_transport(lambda: make_slow_server(entered_call))
        call_err: list[BaseException] = []

        def do_call() -> None:
            try:
                mare_call.call("status.get", {})
            except BaseException as exc:
                call_err.append(exc)

        tc = threading.Thread(target=do_call, daemon=True)
        tc.start()
        self.assertTrue(entered_call.wait(timeout=3.0))
        t0 = time.monotonic()
        mare_call.close()
        tc.join(timeout=2.0)
        self.assertFalse(tc.is_alive(), "call() hung after close() from another thread")
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertEqual(len(call_err), 1)
        self.assertIsInstance(call_err[0], TransportClosedError)

        # 2. Close during run()
        entered_run = threading.Event()
        mare_run = sync.from_transport(lambda: make_slow_server(entered_run))
        session_run = mare_run.start_session()
        run_err: list[BaseException] = []

        def do_run() -> None:
            try:
                session_run.run("hang")
            except BaseException as exc:
                run_err.append(exc)

        tr = threading.Thread(target=do_run, daemon=True)
        tr.start()
        self.assertTrue(entered_run.wait(timeout=3.0))
        time.sleep(0.05)
        t0 = time.monotonic()
        mare_run.close()
        tr.join(timeout=2.0)
        self.assertFalse(tr.is_alive(), "run() hung after close() from another thread")
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertEqual(len(run_err), 1)
        self.assertIsInstance(run_err[0], TransportClosedError)

        # 3. Close during turn iteration
        entered_iter = threading.Event()
        mare_iter = sync.from_transport(lambda: make_slow_server(entered_iter))
        session_iter = mare_iter.start_session()
        turn = session_iter.stream("hang")
        self.assertTrue(entered_iter.wait(timeout=3.0))
        iter_err: list[BaseException] = []

        def do_iter() -> None:
            try:
                with iter(turn) as it:
                    for _ in it:
                        pass
            except BaseException as exc:
                iter_err.append(exc)

        ti = threading.Thread(target=do_iter, daemon=True)
        ti.start()
        time.sleep(0.05)
        t0 = time.monotonic()
        mare_iter.close()
        ti.join(timeout=2.0)
        self.assertFalse(ti.is_alive(), "iteration hung after close() from another thread")
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertEqual(len(iter_err), 1)
        self.assertIsInstance(iter_err[0], TransportClosedError)

    def test_base_exception_in_tools_and_handlers_ends_only_that_call(self) -> None:
        srv_box: list[FakeServer] = []

        def factory() -> FakeServer:
            next_reg = 1

            def handler(req: dict[str, Any], srv: FakeServer) -> Any:
                nonlocal next_reg
                method = req.get("method")
                if method == "initialize":
                    srv.methods = [
                        *srv.methods,
                        "tools.register",
                        "hooks.subscribe",
                        "registrations.release",
                    ]
                    return srv.default_handle(req)
                if method in ("tools.register", "hooks.subscribe"):
                    reg_id = f"reg-{next_reg}"
                    next_reg += 1
                    return {"registration_id": reg_id}
                if method == "registrations.release":
                    return {}
                if method == "status.get":
                    return {"ok": True, "echo": req.get("params")}
                return srv.default_handle(req)

            srv = FakeServer(handler)
            srv_box.append(srv)
            return srv

        def sync_exit_approval(_req: Any, _ctx: Any) -> Any:
            sys.exit(3)

        def sync_exit_tool(_args: dict[str, Any], _ctx: Any) -> str:
            sys.exit(3)

        async def async_exit_tool(_args: dict[str, Any], _ctx: Any) -> str:
            sys.exit(3)

        def sync_exit_hook(_args: list[Any], _ctx: Any) -> Any:
            sys.exit(3)

        async def async_exit_hook(_args: list[Any], _ctx: Any) -> Any:
            sys.exit(3)

        with sync.from_transport(factory, on_approval=sync_exit_approval) as mare:
            srv = srv_box[0]

            # Sync approval handler calling sys.exit(3)
            _, fut_ap_sync = mare._loop.run(
                self._send_cb_async(srv, "approval.request", {"session_id": "sess-1"})
            )
            res_ap_sync = mare._loop.run(self._await_fut(fut_ap_sync))
            self.assertIn("error", res_ap_sync)
            self.assertIn("SystemExit: 3", res_ap_sync["error"]["message"])

            # Sync tool calling sys.exit(3)
            reg_sync_tool = mare.tool(
                name="exit_sync",
                description="sync exit",
                side_effect="read",
                parameters={"type": "object"},
                execute=sync_exit_tool,
            )
            _, fut_t_sync = mare._loop.run(
                self._send_cb_async(
                    srv,
                    "callback.call",
                    {
                        "registration_id": reg_sync_tool.id,
                        "callback": "execute",
                        "arguments": {"args": {}},
                    },
                )
            )
            res_t_sync = mare._loop.run(self._await_fut(fut_t_sync))
            self.assertTrue(res_t_sync["result"]["is_error"], res_t_sync)
            self.assertIn("SystemExit: 3", res_t_sync["result"]["content"])

            # Async tool calling sys.exit(3)
            reg_async_tool = mare.tool(
                name="exit_async",
                description="async exit",
                side_effect="read",
                parameters={"type": "object"},
                execute=async_exit_tool,
            )
            _, fut_t_async = mare._loop.run(
                self._send_cb_async(
                    srv,
                    "callback.call",
                    {
                        "registration_id": reg_async_tool.id,
                        "callback": "execute",
                        "arguments": {"args": {}},
                    },
                )
            )
            res_t_async = mare._loop.run(self._await_fut(fut_t_async))
            self.assertTrue(res_t_async["result"]["is_error"], res_t_async)
            self.assertIn("SystemExit: 3", res_t_async["result"]["content"])

            # Sync hook calling sys.exit(3)
            reg_sync_hook = mare.hook("tool/before", sync_exit_hook)
            _, fut_h_sync = mare._loop.run(
                self._send_cb_async(
                    srv,
                    "callback.call",
                    {
                        "registration_id": reg_sync_hook.id,
                        "callback": "handle",
                        "arguments": {"event": "tool/before", "mode": "policy", "args": []},
                    },
                )
            )
            res_h_sync = mare._loop.run(self._await_fut(fut_h_sync))
            self.assertIn("error", res_h_sync)
            self.assertIn("SystemExit: 3", res_h_sync["error"]["message"])

            # Async hook calling sys.exit(3)
            reg_async_hook = mare.hook("tool/before", async_exit_hook)
            _, fut_h_async = mare._loop.run(
                self._send_cb_async(
                    srv,
                    "callback.call",
                    {
                        "registration_id": reg_async_hook.id,
                        "callback": "handle",
                        "arguments": {"event": "tool/before", "mode": "policy", "args": []},
                    },
                )
            )
            res_h_async = mare._loop.run(self._await_fut(fut_h_async))
            self.assertIn("error", res_h_async)
            self.assertIn("SystemExit: 3", res_h_async["error"]["message"])

            # Client and event loop remain healthy.
            self.assertEqual(mare.call("status.get", {"x": 1})["ok"], True)

        # Async approval handler calling sys.exit(3)
        srv_box2: list[FakeServer] = []

        def factory2() -> FakeServer:
            srv = _make_fake_server()
            srv_box2.append(srv)
            return srv

        async def async_exit_approval(_req: Any, _ctx: Any) -> Any:
            sys.exit(3)

        with sync.from_transport(factory2, on_approval=async_exit_approval) as mare2:
            srv2 = srv_box2[0]
            _, fut_ap_async = mare2._loop.run(
                self._send_cb_async(srv2, "approval.request", {"session_id": "sess-1"})
            )
            res_ap_async = mare2._loop.run(self._await_fut(fut_ap_async))
            self.assertIn("error", res_ap_async)
            self.assertIn("SystemExit: 3", res_ap_async["error"]["message"])
            self.assertEqual(mare2.call("status.get", {"x": 2})["ok"], True)

    def test_unexpected_loop_thread_death_wakes_waiting_callers(self) -> None:
        mare = sync.from_transport(_make_fake_server)
        try:
            started = threading.Event()
            err_box: list[BaseException] = []

            async def hang() -> None:
                started.set()
                await asyncio.sleep(10.0)

            def waiter() -> None:
                try:
                    mare._loop.run(hang())
                except BaseException as exc:
                    err_box.append(exc)

            t = threading.Thread(target=waiter, daemon=True)
            t.start()
            self.assertTrue(started.wait(timeout=2.0))
            assert mare._loop._loop is not None
            mare._loop._loop.call_soon_threadsafe(mare._loop._loop.stop)
            t.join(timeout=2.0)
            self.assertFalse(t.is_alive(), "caller hung after loop thread died")
            self.assertEqual(len(err_box), 1)
            self.assertIsInstance(err_box[0], TransportClosedError)
        finally:
            mare.close()

    @staticmethod
    async def _send_cb_async(
        srv: FakeServer, method: str, params: dict[str, Any]
    ) -> tuple[str | int, asyncio.Future[dict[str, Any]]]:
        return srv.send_callback(method, params)

    @staticmethod
    async def _await_fut(fut: asyncio.Future[dict[str, Any]]) -> dict[str, Any]:
        return await asyncio.wait_for(fut, timeout=3.0)


if __name__ == "__main__":
    unittest.main()
