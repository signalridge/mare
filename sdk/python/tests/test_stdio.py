"""Tests for StdioTransport lifecycle, framing, env, and error handling."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import unittest

from helpers import python_child_script

from mare_sdk import StdioLaunchOptions, StdioTransport, TransportClosedError


class StdioTransportTests(unittest.IsolatedAsyncioTestCase):
    async def test_missing_binary_raises_clear_transport_error(self) -> None:
        with self.assertRaises(TransportClosedError) as ctx:
            await StdioTransport.spawn(
                StdioLaunchOptions(mare_bin="definitely-missing-mare-binary-xyz")
            )
        self.assertIn("definitely-missing-mare-binary-xyz", str(ctx.exception))

    async def test_env_replacement_and_mare_home(self) -> None:
        prev = os.environ.get("MARE_SDK_TEST_SECRET")
        os.environ["MARE_SDK_TEST_SECRET"] = "should-not-leak"
        try:
            code = (
                "import json, os, sys\n"
                "sys.stdout.write(json.dumps(dict(os.environ)) + '\\n')\n"
                "sys.stdout.flush()\n"
            )
            with python_child_script(code) as script:
                lines: list[str] = []
                closed = asyncio.Event()
                transport = await StdioTransport.spawn(
                    StdioLaunchOptions(
                        mare_bin=script,
                        env={"ONLY_THIS": "1"},
                        home="/tmp/mare-sdk-home",
                    )
                )
                transport.on_message(lines.append)
                transport.on_close(lambda _info: closed.set())
                await asyncio.wait_for(closed.wait(), timeout=5.0)
                await transport.close()

            child_env = json.loads(lines[0])
            self.assertEqual(child_env["ONLY_THIS"], "1")
            self.assertEqual(child_env["MARE_HOME"], "/tmp/mare-sdk-home")
            self.assertNotIn("MARE_SDK_TEST_SECRET", child_env)
        finally:
            if prev is None:
                os.environ.pop("MARE_SDK_TEST_SECRET", None)
            else:
                os.environ["MARE_SDK_TEST_SECRET"] = prev

    async def test_drains_stdout_and_bounds_chatty_stderr_to_64_kib(self) -> None:
        code = (
            "import sys\n"
            "sys.stderr.write('X' * 120000 + 'TAIL_MARKER')\n"
            "sys.stderr.flush()\n"
            "sys.stdout.write('{\"line\":1}\\n{\"line\":2}\\n')\n"
            "sys.stdout.flush()\n"
        )
        with python_child_script(code) as script:
            lines: list[str] = []
            closed_info = []
            closed = asyncio.Event()
            transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
            transport.on_message(lines.append)
            transport.on_close(lambda info: (closed_info.append(info), closed.set()))
            await asyncio.wait_for(closed.wait(), timeout=5.0)
            self.assertEqual(lines, ['{"line":1}', '{"line":2}'])
            tail = closed_info[0].stderr_tail or ""
            self.assertTrue(tail.endswith("TAIL_MARKER"))
            self.assertLessEqual(len(tail.encode("utf-8")), 64 * 1024)
            with self.assertRaises(TransportClosedError):
                transport.send('{"late":true}')
            await transport.close()

    async def test_handles_lines_larger_than_64_kib_and_split_utf8(self) -> None:
        # 200 KiB single line plus multi-byte UTF-8 split across 64 KiB read chunks.
        code = (
            "import json, sys, time\n"
            "payload = ('é' * 40000) + ('日' * 40000)\n"
            "raw = (json.dumps({'big': payload}, ensure_ascii=False) + '\\n').encode('utf-8')\n"
            "out = sys.stdout.buffer\n"
            "out.write(raw[:65535])\n"
            "out.flush()\n"
            "time.sleep(0.02)\n"
            "out.write(raw[65535:])\n"
            "out.flush()\n"
        )
        with python_child_script(code) as script:
            lines: list[str] = []
            closed = asyncio.Event()
            transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
            transport.on_message(lines.append)
            transport.on_close(lambda _info: closed.set())
            await asyncio.wait_for(closed.wait(), timeout=5.0)
            await transport.close()
            self.assertEqual(len(lines), 1)
            decoded = json.loads(lines[0])
            self.assertEqual(decoded["big"], ("é" * 40000) + ("日" * 40000))

    async def test_no_writes_to_child_that_closed_stdout(self) -> None:
        # Ported from Codex sdk/python/tests/test_client_transport.py:39.
        code = "import os, sys; os.close(1); sys.stdin.read()\n"
        with python_child_script(code) as script:
            closed = asyncio.Event()
            transport = await StdioTransport.spawn(
                StdioLaunchOptions(mare_bin=script, shutdown_timeout_ms=100, kill_timeout_ms=250)
            )
            transport.on_close(lambda _info: closed.set())
            await asyncio.wait_for(closed.wait(), timeout=5.0)
            with self.assertRaises(TransportClosedError):
                transport.send('{"after":true}')
            await transport.close()

    async def test_close_ladder_eof_sigterm_sigkill_and_concurrent_close(self) -> None:
        # 1. Clean EOF exit + concurrent close.
        with python_child_script("import sys; sys.stdin.read()\n") as script:
            transport = await StdioTransport.spawn(
                StdioLaunchOptions(mare_bin=script, shutdown_timeout_ms=500)
            )
            await asyncio.gather(transport.close(), transport.close())

        if sys.platform == "win32":
            return

        # 2. Ignores EOF, exits on SIGTERM.
        sigterm_code = (
            "import signal, sys, time\n"
            "def h(_s, _f):\n"
            "    sys.stderr.write('got-sigterm'); sys.stderr.flush(); sys.exit(0)\n"
            "signal.signal(signal.SIGTERM, h)\n"
            "sys.stdout.write('ready\\n'); sys.stdout.flush()\n"
            "time.sleep(30)\n"
        )
        with python_child_script(sigterm_code) as script:
            ready = asyncio.Event()
            info_holder = []
            transport = await StdioTransport.spawn(
                StdioLaunchOptions(mare_bin=script, shutdown_timeout_ms=100, kill_timeout_ms=500)
            )
            transport.on_message(lambda line: ready.set() if line == "ready" else None)
            transport.on_close(info_holder.append)
            await asyncio.wait_for(ready.wait(), timeout=5.0)
            await transport.close()
            self.assertIn("got-sigterm", info_holder[0].stderr_tail or "")

        # 3. Ignores EOF and traps SIGTERM, exits on SIGKILL.
        sigkill_code = (
            "import signal, sys, time\n"
            "signal.signal(signal.SIGTERM, lambda _s, _f: (sys.stderr.write('ignored-sigterm'), sys.stderr.flush()))\n"
            "sys.stdout.write('ready\\n'); sys.stdout.flush()\n"
            "time.sleep(30)\n"
        )
        with python_child_script(sigkill_code) as script:
            ready = asyncio.Event()
            info_holder = []
            transport = await StdioTransport.spawn(
                StdioLaunchOptions(mare_bin=script, shutdown_timeout_ms=100, kill_timeout_ms=250)
            )
            transport.on_message(lambda line: ready.set() if line == "ready" else None)
            transport.on_close(info_holder.append)
            await asyncio.wait_for(ready.wait(), timeout=5.0)
            await transport.close()
            self.assertIn("ignored-sigterm", info_holder[0].stderr_tail or "")
            self.assertIsNotNone(info_holder[0].signal)
            self.assertIsNone(info_holder[0].exit_code)

    async def test_reports_exit_code_for_wrong_binary(self) -> None:
        code = "import sys; sys.stderr.write('not mare'); sys.stderr.flush(); sys.exit(42)\n"
        with python_child_script(code) as script:
            closed_info = []
            closed = asyncio.Event()
            transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
            transport.on_close(lambda info: (closed_info.append(info), closed.set()))
            await asyncio.wait_for(closed.wait(), timeout=5.0)
            self.assertEqual(closed_info[0].exit_code, 42)
            self.assertEqual(closed_info[0].stderr_tail, "not mare")
            await transport.close()

    async def test_works_across_two_event_loops_in_one_process(self) -> None:
        code = "import sys; sys.stdout.write('ok\\n'); sys.stdout.flush()\n"
        with python_child_script(code) as script:
            async def run_once() -> list[str]:
                lines: list[str] = []
                closed = asyncio.Event()
                transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
                transport.on_message(lines.append)
                transport.on_close(lambda _info: closed.set())
                await asyncio.wait_for(closed.wait(), timeout=5.0)
                await transport.close()
                return lines

            # Run a fresh child loop inside a thread? No, unittest IsolatedAsyncioTestCase
            # already has one loop; verify a standalone asyncio.run() helper too.
            self.assertEqual(await run_once(), ["ok"])


class TwoLoopsTests(unittest.TestCase):
    def test_two_consecutive_asyncio_runs_in_one_program(self) -> None:
        code = "import sys; sys.stdout.write('ping\\n'); sys.stdout.flush()\n"
        with python_child_script(code) as script:
            async def once() -> list[str]:
                lines: list[str] = []
                closed = asyncio.Event()
                transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
                transport.on_message(lines.append)
                transport.on_close(lambda _info: closed.set())
                await asyncio.wait_for(closed.wait(), timeout=5.0)
                await transport.close()
                return lines

            self.assertEqual(asyncio.run(once()), ["ping"])
            self.assertEqual(asyncio.run(once()), ["ping"])


class LineLimitTests(unittest.IsolatedAsyncioTestCase):
    async def test_rejects_incoming_line_exceeding_max_line_bytes(self) -> None:
        from unittest.mock import patch

        code = "import sys; sys.stdout.write('x' * 500 + '\\n'); sys.stdout.flush()\n"
        with python_child_script(code) as script, patch("mare_sdk._transport.MAX_LINE_BYTES", 128):
            closed_info = []
            closed = asyncio.Event()
            transport = await StdioTransport.spawn(StdioLaunchOptions(mare_bin=script))
            transport.on_close(lambda info: (closed_info.append(info), closed.set()))
            await asyncio.wait_for(closed.wait(), timeout=5.0)
            await transport.close()
            self.assertIsInstance(closed_info[0].error, TransportClosedError)
            self.assertIn("exceeded 128 byte limit", str(closed_info[0].error))

    async def test_relative_cwd_mare_bin_and_home_resolve_against_caller_cwd(self) -> None:
        import tempfile
        from pathlib import Path

        from mare_sdk._transport import resolve_mare_bin

        self.assertEqual(resolve_mare_bin("mare"), "mare")

        with tempfile.TemporaryDirectory(prefix="mare-rel-") as tmp:
            root = Path(tmp)
            bindir = root / "bin"
            proj = root / "proj"
            home = root / "home"
            bindir.mkdir()
            proj.mkdir()
            home.mkdir()
            script = bindir / "child.py"
            script.write_text(
                f"#!{sys.executable}\n"
                "import json, os, sys\n"
                "sys.stdout.write(json.dumps({'cwd': os.getcwd(), 'args': sys.argv[1:], 'home': os.environ.get('MARE_HOME')}) + '\\n')\n"
                "sys.stdout.flush()\n",
                encoding="utf-8",
            )
            if sys.platform != "win32":
                script.chmod(0o755)

            prev_cwd = os.getcwd()
            prev_bin = os.environ.get("MARE_BIN")
            os.chdir(root)
            try:
                for explicit_bin in ("./bin/child.py", None):
                    if explicit_bin is None:
                        os.environ["MARE_BIN"] = "./bin/child.py"
                    lines: list[str] = []
                    closed = asyncio.Event()
                    transport = await StdioTransport.spawn(
                        StdioLaunchOptions(
                            mare_bin=explicit_bin,
                            cwd="proj",
                            home="home",
                        )
                    )
                    transport.on_message(lines.append)
                    transport.on_close(lambda _info: closed.set())
                    await asyncio.wait_for(closed.wait(), timeout=5.0)
                    await transport.close()
                    info = json.loads(lines[0])
                    self.assertEqual(Path(info["cwd"]).resolve(), proj.resolve())
                    self.assertEqual(Path(info["home"]).resolve(), home.resolve())
                    c_idx = info["args"].index("-C")
                    self.assertEqual(Path(info["args"][c_idx + 1]).resolve(), proj.resolve())
            finally:
                os.chdir(prev_cwd)
                if prev_bin is None:
                    os.environ.pop("MARE_BIN", None)
                else:
                    os.environ["MARE_BIN"] = prev_bin


if __name__ == "__main__":
    unittest.main()
