#!/usr/bin/env python3
"""Invariant (SPEC §8 #6): after mare quits under a PTY the terminal is back to normal.

usage: pty_restore.py path/to/mare

Runs the TUI on a fresh pseudo-terminal (as its controlling tty), waits for the input box,
checks the line discipline was switched to raw mode, quits (Ctrl+D, then Ctrl+C twice as a
fallback), and verifies: the process exits, the tty is back in cooked mode (ICANON + ECHO), and
the output ends by undoing what startup enabled (bracketed paste, focus reporting, keyboard
enhancement flags) with the cursor visible.
"""

import fcntl
import os
import select
import subprocess
import sys
import tempfile
import termios
import time

INPUT_BOX = "╰"  # bottom border of the input box: first frame is up


def read_until(fd, pred, timeout):
    buf = b""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk
            if pred(buf):
                break
    return buf


def cooked(fd):
    lflag = termios.tcgetattr(fd)[3]
    return bool(lflag & termios.ICANON) and bool(lflag & termios.ECHO)


def main():
    binary = sys.argv[1]
    home = tempfile.mkdtemp(prefix="mare-pty-")
    work = tempfile.mkdtemp(prefix="mare-pty-cwd-")
    master, slave = os.openpty()
    fcntl.ioctl(
        slave, termios.TIOCSWINSZ, b"\x1e\x00\x64\x00\x00\x00\x00\x00"
    )  # 30x100
    assert cooked(slave), "a fresh pty starts in cooked mode"

    def ctty():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    env = dict(os.environ, MARE_HOME=home, TERM="xterm-256color")
    # a shell owns the session (like the user's shell) and records the tty state after mare exits
    stty_file = os.path.join(home, "stty-after")
    p = subprocess.Popen(
        ["sh", "-c", '"$0" --model faux/echo; stty -a > "$1"', binary, stty_file],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=work,
        env=env,
        preexec_fn=ctty,
        close_fds=True,
    )
    out = read_until(master, lambda b: INPUT_BOX.encode() in b, 20)
    assert INPUT_BOX.encode() in out, f"no input box: {out[-400:]!r}"
    assert not cooked(slave), "the TUI should put the tty in raw mode"

    os.write(master, b"\x04")  # Ctrl+D on an empty input quits
    tail = b""
    for keys in (None, b"\x03", b"\x03"):
        if keys:
            os.write(master, keys)
        tail += read_until(master, lambda b: False, 1.5)
        if p.poll() is not None:
            break
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()
        raise AssertionError(f"mare did not quit: {tail[-400:]!r}")
    tail += read_until(master, lambda b: False, 0.3)

    with open(stty_file) as f:
        stty = f.read()
    flags = stty.replace("\n", " ").split()
    assert "icanon" in flags and "echo" in flags, f"tty left in raw mode after exit: {stty}"
    restore = tail[-600:]
    for seq, what in (
        (b"\x1b[?2004l", "bracketed paste disabled"),
        (b"\x1b[?25h", "cursor shown"),
    ):
        assert seq in restore, f"missing {what}: {restore!r}"
    if b"\x1b[?1004h" in out:
        assert b"\x1b[?1004l" in restore, f"focus reporting left on: {restore!r}"
    if b"\x1b[>" in out and b"u" in out:  # keyboard enhancement pushed
        assert b"\x1b[<" in restore, (
            f"keyboard enhancement flags not popped: {restore!r}"
        )
    print("ok")


if __name__ == "__main__":
    main()
