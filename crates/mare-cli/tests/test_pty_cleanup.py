"""Resource ownership checks independent of the mare binary."""

import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import pty_cleanup as cleanup


class CleanupTests(unittest.TestCase):
    def test_failure_removes_directories_and_reaps_child(self):
        state = {}

        @cleanup.scoped
        def fail():
            state["directory"] = cleanup.directory("mare-cleanup-test-")
            state["child"] = cleanup.process(
                subprocess.Popen(
                    [sys.executable, "-c", "import time; time.sleep(60)"],
                    start_new_session=True,
                )
            )
            raise TimeoutError("test deadline")

        with self.assertRaises(TimeoutError):
            fail()
        self.assertFalse(Path(state["directory"]).exists())
        self.assertIsNotNone(state["child"].poll())

    def test_signals_clean_worker_resources(self):
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=sig), tempfile.TemporaryDirectory() as directory:
                ready = Path(directory) / "ready"
                program = """
import pathlib, subprocess, sys, threading, time
import pty_cleanup as cleanup
@cleanup.scoped
def worker():
    directory = cleanup.directory("mare-cleanup-signal-")
    child = cleanup.process(subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(60)"], start_new_session=True))
    pathlib.Path(sys.argv[1]).write_text(directory + "\\n" + str(child.pid))
    time.sleep(60)
def main():
    thread = threading.Thread(target=worker, daemon=True)
    thread.start()
    thread.join()
cleanup.main(main)
"""
                child = subprocess.Popen(
                    [sys.executable, "-c", program, str(ready)],
                    cwd=Path(__file__).parent,
                )
                try:
                    import time

                    deadline = time.monotonic() + 5
                    while not ready.exists() and time.monotonic() < deadline:
                        time.sleep(0.01)
                    directory_path, pid = ready.read_text().splitlines()
                    child.send_signal(sig)
                    self.assertEqual(child.wait(timeout=10), 128 + sig)
                    self.assertFalse(Path(directory_path).exists())
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(pid), 0)
                finally:
                    if child.poll() is None:
                        child.kill()
                    child.wait()


if __name__ == "__main__":
    unittest.main()
