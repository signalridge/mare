#!/usr/bin/env python3
"""The project-trust overlay on a real pseudo-terminal (SPEC §3.3 part four).

usage: pty_trust.py path/to/mare

In a folder with a project plugin and no saved decision:
1. the first frame (the input box) is drawn, then "Trust this folder?" appears over it — the
   question never blocks the first frame;
2. Esc = "Not now": nothing is saved and the project plugin doesn't load;
3. Enter on "Trust and load": the decision is saved and the project plugin loads now.
"""

import fcntl
import json
import os
import select
import sys
import termios
import time

import pty_cleanup as cleanup

INPUT_BOX = "╰".encode()
# every wait below returns the moment its condition holds, so a generous limit costs nothing on a
# quiet machine and only matters when the machine is loaded
SLOW = 60


@cleanup.scoped
def run(binary, keys):
    home = cleanup.directory(prefix="mare-trust-")
    work = cleanup.directory(prefix="mare-trust-cwd-")
    os.makedirs(os.path.join(work, ".mare", "plugins"))
    marker = os.path.join(work, "loaded.txt")
    with open(os.path.join(work, ".mare", "plugins", "projplug.lua"), "w") as f:
        f.write(
            "return { name = 'projplug', apply = function(ctx) "
            f"local f = io.open({json.dumps(marker)}, 'w'); f:write('yes'); f:close() end }}"
        )
    master, slave = os.openpty()
    cleanup.descriptor(master)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, b"\x1e\x00\x64\x00\x00\x00\x00\x00")  # 30x100

    def ctty():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    env = dict(os.environ, MARE_HOME=home, HOME=home, TERM="xterm-256color")
    env.pop("TMUX", None)
    p = cleanup.spawn(
        slave,
        [binary, "--model", "faux/echo", "--no-session"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=work,
        env=env,
        preexec_fn=ctty,
        close_fds=True,
    )
    out = b""

    def pump(until, secs=SLOW):
        nonlocal out
        end = time.time() + secs
        while time.time() < end:
            if until(out):
                return True
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                try:
                    out += os.read(master, 65536)
                except OSError:
                    break
        return until(out)

    assert pump(lambda o: b"Trust this folder?" in o), "the trust overlay never appeared"
    first_box = out.find(INPUT_BOX)
    question = out.find(b"Trust this folder?")
    assert 0 <= first_box < question, "the first frame (input box) comes before the question"
    before = out
    os.write(master, keys)
    trust_file = os.path.join(home, "state", "trust.json")
    # wait for the answer's effects (a saved decision / the project plugin), not for fixed time:
    # loading the project resources takes longer on a busy machine
    want_effect = keys == b"\r"
    end = time.time() + SLOW
    if want_effect:
        while time.time() < end:
            pump(lambda o: False, 0.1)
            if os.path.exists(trust_file) and os.path.exists(marker):
                break
    else:
        # Esc must have been handled before we look for a wrongly saved decision, and keys are
        # handled in order: once the overlay is gone, text typed after the Esc reaches the input
        # box, so its echo proves the Esc (and anything it might have saved) is done. No sleep.
        os.write(master, b"zq7")
        assert pump(lambda o: b"zq7" in o[len(before):]), "the input box never took keys after Esc"
    # how mare quits isn't under test here: end it cleanly with SIGTERM (graceful shutdown).
    # Keep reading the pty while waiting: closing a terminal waits until its output is read, so
    # a process whose last writes nobody drains never finishes exiting.
    def reap(secs):
        end = time.time() + secs
        while p.poll() is None and time.time() < end:
            pump(lambda o: False, 0.1)
        return p.poll() is not None

    p.terminate()
    if not reap(SLOW):
        p.kill()
        reap(SLOW)
    saved = {}
    if os.path.exists(trust_file):
        with open(trust_file) as trust:
            saved = json.load(trust)
    if os.path.exists(trust_file):
        assert saved.get("version") == 1, f"trust.json carries its format version: {saved}"
    return saved.get("decisions", {}), os.path.exists(marker), work


def main():
    binary = sys.argv[1]
    saved, loaded, _ = run(binary, b"\x1b")
    assert saved == {} or all(v is None for v in saved.values()), f"Esc saved a decision: {saved}"
    assert not loaded, "Esc (Not now) loaded the project plugin"
    saved, loaded, _ = run(binary, b"\r")
    assert any(v is True for v in saved.values()), f"Trust and load wasn't saved: {saved}"
    assert loaded, "Trust and load didn't load the project plugin"
    print("ok")


if __name__ == "__main__":
    cleanup.main(main)
