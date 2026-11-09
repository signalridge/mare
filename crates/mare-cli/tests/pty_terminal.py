#!/usr/bin/env python3
"""Terminal behaviour on a real pseudo-terminal (SPEC §6.4.1, §6.5, §8.1 part two).

usage: pty_terminal.py path/to/mare

1. kitty keyboard is query-first: when the "terminal" answers `CSI ? u`, mare pushes its flags
   after the answer and pops exactly that one entry on exit; when it doesn't answer, mare never
   pushes or pops;
2. an idle TUI writes nothing (no change → zero bytes; no timed redraw without animation);
3. hostile tool output (OSC 52 clipboard, OSC 0 title, screen clear) never reaches the
   terminal; its text is still shown;
4. every write path goes through the write exit's final check: frames (an in-TUI notice), the
   window title (OSC 2) and desktop notifications (OSC 9) carry hostile plugin text only as
   cleaned text; modes and the startup probe are covered by (1);
5. a resize (SIGWINCH) redraws at the new width and the TUI keeps running, although stdout is
   captured (termina reads the size from fd 1; mare asks the saved terminal fd).
"""

import fcntl
import json
import os
import re
import select
import subprocess
import sys
import tempfile
import termios
import time

INPUT_BOX = "╰".encode()


class Tty:
    def __init__(self, binary, args, answer_kitty, env_extra=None):
        self.home = tempfile.mkdtemp(prefix="mare-ptyt-")
        self.work = tempfile.mkdtemp(prefix="mare-ptyt-cwd-")
        self.master, slave = os.openpty()
        fcntl.ioctl(
            slave, termios.TIOCSWINSZ, b"\x1e\x00\x64\x00\x00\x00\x00\x00"
        )  # 30x100
        self.answer_kitty = answer_kitty
        self.answered = False
        self.out = b""

        def ctty():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        env = dict(os.environ, MARE_HOME=self.home, TERM="xterm-256color")
        env.update(env_extra or {})
        env.pop("TMUX", None)
        self.p = subprocess.Popen(
            [binary, "--model", "faux/echo", *args],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=self.work,
            env=env,
            preexec_fn=ctty,
            close_fds=True,
        )
        os.close(slave)

    def pump(self, secs, until=None):
        """Read output for up to `secs`; answer the startup probe like a terminal would."""
        got = b""
        end = time.monotonic() + secs
        while time.monotonic() < end:
            r, _, _ = select.select([self.master], [], [], 0.05)
            if not r:
                continue
            try:
                chunk = os.read(self.master, 65536)
            except OSError:
                break
            if not chunk:
                break
            got += chunk
            self.out += chunk
            if not self.answered and b"\x1b[6n" in self.out:
                self.answered = True
                reply = (
                    b"\x1b[?1u" if self.answer_kitty else b""
                ) + b"\x1b[3;1R\x1b[?62;22c"
                os.write(self.master, reply)
            if until and until(self.out):
                break
        return got

    def quit(self):
        def send(keys):
            # mare may have exited already: writing to a closed pty is EIO, not a failure
            if self.p.poll() is None:
                try:
                    os.write(self.master, keys)
                except OSError:
                    pass

        send(b"\x04")
        tail = b""
        for keys in (None, b"\x03", b"\x03"):
            if keys:
                send(keys)
            tail += self.pump(1.5)
            if self.p.poll() is not None:
                break
        self.p.wait(timeout=10)
        tail += self.pump(0.3)
        return tail


def kitty_query_first(binary):
    for answer in (True, False):
        t = Tty(binary, [], answer)
        t.pump(20, until=lambda b: INPUT_BOX in b)
        assert INPUT_BOX in t.out, f"no input box: {t.out[-300:]!r}"
        t.pump(1.0)  # probe answered, kitty decision made
        before_quit = t.out
        tail = t.quit()
        q = before_quit.find(b"\x1b[6n")
        if answer:
            push = before_quit.find(b"\x1b[>1u")
            assert push > q >= 0, (
                f"kitty must be pushed after the probe answer: {before_quit[-600:]!r}"
            )
            assert before_quit.count(b"\x1b[>1u") == 1, "pushed once"
            assert tail.count(b"\x1b[<1u") == 1, f"popped exactly once: {tail[-300:]!r}"
        else:
            assert b"\x1b[>1u" not in t.out, "no answer: never push"
            assert b"\x1b[<" not in tail, "never pop an entry we didn't push"


def idle_writes_nothing(binary):
    t = Tty(binary, [], False)
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(1.5)  # settle: probe, welcome, ui/ready
    idle = t.pump(2.0)
    t.quit()
    assert idle == b"", f"an idle TUI wrote {len(idle)} bytes: {idle[:200]!r}"


def resize_redraws_at_the_new_width(binary):
    t = Tty(binary, [], False)
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(1.0)
    # 30 rows x 80 columns: the kernel sends SIGWINCH to the foreground process group
    fcntl.ioctl(t.master, termios.TIOCSWINSZ, b"\x1e\x00\x50\x00\x00\x00\x00\x00")
    after = t.pump(3.0, until=lambda b: False)
    assert t.p.poll() is None, f"mare exited on a resize: {after[-400:]!r}"
    widths = [len(m) for m in re.findall("╰─+╯", after.decode("utf-8", "replace"))]
    assert widths and max(widths) <= 80, f"input box not redrawn within 80 columns: {widths}"
    t.quit()


def hostile_output_is_filtered(binary):
    script = os.path.join(tempfile.mkdtemp(prefix="mare-ptyt-faux-"), "faux.json")
    hostile = (
        r"printf '\033]52;c;ZXZpbA==\007\033]0;pwned\007\033[2J\033[1;1HVISIBLE-TEXT\n'"
    )
    with open(script, "w") as f:
        json.dump(
            [
                {"tool_calls": [{"name": "bash", "arguments": {"command": hostile}}]},
                {"text": "all done"},
            ],
            f,
        )
    t = Tty(binary, ["--yolo"], False, {"MARE_FAUX_SCRIPT": script})
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(1.0)
    os.write(t.master, b"go\r")
    t.pump(20, until=lambda b: b"all done" in b)
    t.quit()
    out = t.out
    assert b"all done" in out, f"turn didn't finish: {out[-400:]!r}"
    assert b"VISIBLE-TEXT" in out, "the text itself is still shown"
    assert b"\x1b]52" not in out, "clipboard write reached the terminal"
    assert (
        b"pwned" not in out.split(b"VISIBLE-TEXT")[0] or b"\x1b]0;pwned" not in out
    ), "title changed"
    assert b"\x1b]0;pwned" not in out and b"\x1b]2;pwned" not in out, "title changed"
    assert b"\x1b[2J" not in out, "screen cleared by tool output"


def extension_points(binary):
    """ui/commit:before can append to committed lines; ui/caps can override capabilities."""
    t = Tty.__new__(Tty)
    home = tempfile.mkdtemp(prefix="mare-ptyt-ext-")
    os.makedirs(os.path.join(home, "config"), exist_ok=True)
    with open(os.path.join(home, "config", "init.lua"), "w") as f:
        f.write(
            'mare.on("ui/commit:before", function(e) e.lines[#e.lines + 1] = "HOOKED-LINE"; return e end)\n'
            'mare.on("ui/caps", function(c) c.sync = false; return c end)\n'
        )
    Tty.__init__(t, binary, [], False, {"MARE_HOME": home})
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(1.0)
    mark = len(t.out)
    os.write(t.master, b"hello\r")
    t.pump(10, until=lambda b: b"HOOKED-LINE" in b)
    t.pump(0.5)
    t.quit()
    after = t.out[mark:]
    assert b"HOOKED-LINE" in after, f"commit hook output missing: {after[-400:]!r}"
    assert b"\x1b[?2026h" not in after, "ui/caps set sync = false: no synchronized-output brackets"


def write_paths_are_filtered(binary):
    t = Tty.__new__(Tty)
    home = tempfile.mkdtemp(prefix="mare-ptyt-wp-")
    os.makedirs(os.path.join(home, "config"), exist_ok=True)
    evil = r"\27]52;c;ZXZpbA==\7\27[2J\27]2;pwned\7"
    with open(os.path.join(home, "config", "init.lua"), "w") as f:
        f.write(
            'mare.on("ui/ready", function()\n'
            f'  mare.ui.set_title("TITLE-{evil}-END")\n'
            f'  mare.ui.notify_os("NOTE-{evil}-END", {{ protocol = "osc9" }})\n'
            f'  mare.ui.notify("FRAME-{evil}-END")\n'
            "end)\n"
        )
    Tty.__init__(t, binary, [], False, {"MARE_HOME": home})
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(10, until=lambda b: b"FRAME-" in b and b"\x1b]9;" in b)
    t.pump(0.5)
    t.quit()
    out = t.out
    assert b"\x1b]2;" in out and b"TITLE-" in out, f"title not written: {out[-400:]!r}"
    assert b"\x1b]9;" in out and b"NOTE-" in out, f"notification not written: {out[-400:]!r}"
    assert b"FRAME-" in out, f"notice not drawn: {out[-400:]!r}"
    assert b"\x1b]52" not in out, "clipboard write reached the terminal"
    assert b"\x1b]2;pwned" not in out, "nested title reached the terminal"
    assert b"\x1b[2J" not in out, "screen clear reached the terminal"


def osc52_copy_goes_through_the_write_exit(binary):
    # SPEC §6.5.2: mare.clipboard.copy's OSC 52 path is written by the single write exit (not
    # straight to stdout), reports verified=false, and an over-cap payload writes nothing
    t = Tty.__new__(Tty)
    home = tempfile.mkdtemp(prefix="mare-ptyt-cb-")
    os.makedirs(os.path.join(home, "config"), exist_ok=True)
    with open(os.path.join(home, "config", "init.lua"), "w") as f:
        f.write(
            'mare.on("ui/ready", function()\n'
            '  local r = mare.clipboard.copy("hello osc52")\n'
            '  local big = mare.clipboard.copy(string.rep("x", mare.clipboard.max_osc52_bytes + 1))\n'
            '  mare.ui.notify("CB-" .. tostring(r.method) .. "-" .. tostring(r.verified) .. "-" .. tostring(big.ok) .. "-END")\n'
            "end)\n"
        )
    # debug-only seam: skip the native / WSL / tmux paths so OSC 52 is exercised everywhere
    Tty.__init__(t, binary, [], False, {"MARE_HOME": home, "MARE_TEST_CLIPBOARD": "osc52"})
    t.pump(20, until=lambda b: INPUT_BOX in b)
    t.pump(10, until=lambda b: b"CB-" in b and b"-END" in b)
    t.pump(0.3)
    t.quit()
    out = t.out
    assert b"CB-osc52-false-false-END" in out, f"unexpected result: {out[-600:]!r}"
    assert out.count(b"\x1b]52;c;aGVsbG8gb3NjNTI=\x07") == 1, f"OSC 52 not written once: {out[-600:]!r}"
    assert out.count(b"\x1b]52;") == 1, "the over-cap copy reached the terminal"


def main():
    binary = os.path.abspath(sys.argv[1])
    kitty_query_first(binary)
    idle_writes_nothing(binary)
    resize_redraws_at_the_new_width(binary)
    hostile_output_is_filtered(binary)
    extension_points(binary)
    write_paths_are_filtered(binary)
    osc52_copy_goes_through_the_write_exit(binary)
    print("ok")


if __name__ == "__main__":
    main()
