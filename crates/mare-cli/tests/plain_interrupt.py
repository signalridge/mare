#!/usr/bin/env python3
"""A real TERM=dumb session survives a turn-only interrupt beyond the shutdown grace."""
import errno
import json
import os
import select
import signal
import sys
import time

import pty_cleanup as cleanup


@cleanup.scoped
def run():
    home = cleanup.directory("mare-plain-interrupt-")
    master, slave = os.openpty()
    cleanup.descriptor(master)
    script = os.path.join(home, "faux.json")
    with open(script, "w") as output:
        json.dump([
            {"text": "MODEL-FIRST-BEGAN\n\n" + "interrupt-me " * 1000, "delay_ms": 25},
            {"text": "SECOND-REQUEST-SUCCEEDED"},
        ], output)
    entered = os.path.join(home, "provider-entered")
    plugins = os.path.join(home, "config", "plugins")
    os.makedirs(plugins)
    with open(os.path.join(plugins, "mark-first-stream.lua"), "w") as output:
        output.write("return {name='mark-first-stream', apply=function(ctx) local marked=false; "
                     "ctx:on('agent/stream',function() if not marked then marked=true; "
                     "local f=assert(io.open(" + json.dumps(entered) + ",'w')); f:write('entered'); f:close() "
                     "end end) end}")
    child = cleanup.spawn(
        slave,
        [sys.argv[1], "--model", "faux/echo", "--no-session", "--yolo", "--approve"],
        stdin=slave, stdout=slave, stderr=slave, cwd=home, start_new_session=True,
        env=dict(os.environ, TERM="dumb", MARE_HOME=home, MARE_FAUX_SCRIPT=script),
    )
    transcript = bytearray()

    def wait_for(marker, count=1, ready=None):
        deadline = time.monotonic() + 15
        while not (ready() if ready else transcript.count(marker) >= count):
            assert child.poll() is None, (child.returncode, transcript.decode(errors="replace"))
            assert time.monotonic() < deadline, (marker, transcript.decode(errors="replace"))
            if select.select([master], [], [], 0.05)[0]:
                try:
                    data = os.read(master, 65536)
                except OSError as error:
                    if error.errno == errno.EIO:
                        raise AssertionError(transcript.decode(errors="replace")) from error
                    raise
                assert data, transcript.decode(errors="replace")
                transcript.extend(data)

    wait_for(b"> ")
    os.write(master, b"first request\n")
    wait_for(b"Ctrl+C interrupts")
    wait_for(b"first provider stream", ready=lambda: os.path.exists(entered))
    os.kill(child.pid, signal.SIGINT)
    wait_for(b"> ", 2)
    time.sleep(6)  # Intentionally cross the old five-second, now cancelled exit deadline.
    assert child.poll() is None, ("turn cancellation killed plain mode", child.returncode)
    os.write(master, b"second request\n")
    wait_for(b"SECOND-REQUEST-SUCCEEDED")
    os.write(master, b"/exit\n")
    assert child.wait(timeout=10) == 0, transcript.decode(errors="replace")


if __name__ == "__main__":
    cleanup.main(run)
