#!/usr/bin/env python3
import fcntl
import json
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

with tempfile.TemporaryDirectory(prefix="mare-theme-pty-") as directory:
    root = Path(directory)
    home = root / "home"
    plugin = home / "config/plugins/theme-probe"
    plugin.mkdir(parents=True)
    result = root / "theme.json"
    (home / "config/init.lua").write_text("mare.setup { model=\"faux/echo\" }\n")
    (plugin / "init.lua").write_text(r'''
return {
 name = "theme-probe", inject = { "theme", "ui" },
 apply = function(ctx)
   local theme = ctx:inject("theme")
   theme:register({ name="aaa-preview", base="dark", palette={accent="#123456", green="#123456"} })
   ctx.ui:widget("code-sample", {order=-1000, render=function()
      return ui.Markdown("```rust\nfn theme_sample() {}\n```\n```diff\n+syntax addition\n```")
   end})
   local ended = 0
   local function snapshot()
      local value = theme:get(); value.ended = ended
      assert(mare.fs.write(mare.env("THEME_PTY_RESULT"), mare.json.encode(value)))
   end
   ctx:on("theme/changed", snapshot)
   ctx:on("app/ready", snapshot)
   ctx:on("agent/end", function() ended = ended + 1; snapshot() end)
 end,
}
''')
    script = root / "faux.json"
    script.write_text(json.dumps([{"text": "```rust\nfn history_syntax() {}\n```\nseed complete"}, {"text": "theme faux complete"}]))
    env = dict(os.environ, MARE_HOME=str(home), MARE_FAUX_SCRIPT=str(script), THEME_PTY_RESULT=str(result), TERM="xterm-256color", COLORTERM="truecolor")
    env.pop("NO_COLOR", None)
    env.pop("TERM_PROGRAM", None)
    output = bytearray()
    observations = []
    def start():
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 100, 0, 0))
        process = subprocess.Popen([sys.argv[1], "--no-session"], cwd=root, env=env, stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        return process, master
    process, master = start()
    def wait(predicate, label):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if select.select([master], [], [], .05)[0]:
                try:
                    output.extend(os.read(master, 65536))
                except OSError:
                    break
            try:
                snapshot = json.loads(result.read_text())
            except (FileNotFoundError, json.JSONDecodeError):
                snapshot = {}
            if predicate(snapshot):
                observations.append({"step": label, "snapshot": snapshot})
                return snapshot
            assert process.poll() is None, (label, output.decode(errors="replace"))
        raise AssertionError((label, snapshot, output[-6000:].decode(errors="replace")))
    def send(data):
        os.write(master, data)
    try:
        wait(lambda s: s.get("preference") == "auto" and b"theme_sample" in output, "initial code render")
        send(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\")
        baseline = wait(lambda s: s.get("appearance") == "light" and s.get("active") == "light", "actual OSC11 light background")
        send(b"seed history\r")
        wait(lambda s: s.get("ended", 0) >= 1 and b"history_syntax" in output, "committed syntax history")
        send(b"/theme\r")
        wait(lambda s: s.get("preview") == "auto", "picker opened")
        before_preview = len(output)
        send(b"\x1b[B")
        wait(lambda s: s.get("preview") == "aaa-preview", "highlight preview")
        wait(lambda s: b"\x1b[3J" in output[before_preview:] and b"history_syntax" in output[before_preview:], "existing syntax history replayed")
        wait(lambda s: b"38;2;18;52;86" in output, "preview actual RGB")
        send(b"\x1b")
        restored = wait(lambda s: s.get("preview") is None and s.get("active") == baseline["active"], "escape restore")
        assert restored["preference"] == "auto"
        send(b"/theme\r")
        wait(lambda s: s.get("preview") == "auto", "picker reopened")
        send(b"\x1b[B")
        wait(lambda s: s.get("preview") == "aaa-preview", "second preview")
        send(b"\r")
        wait(lambda s: s.get("preview") is None and s.get("preference") == "aaa-preview", "confirmed saved selection")
        send(b"check theme\r")
        wait(lambda s: b"theme faux complete" in output, "faux after selection")
    finally:
        process.terminate()
        process.wait(timeout=5)
        os.close(master)
    result.unlink()
    process, master = start()
    try:
        wait(lambda s: s.get("preference") == "aaa-preview" and s.get("active") == "aaa-preview", "restart persisted theme")
    finally:
        process.terminate()
        process.wait(timeout=5)
        os.close(master)
    if os.environ.get("MARE_THEME_ARTIFACTS"):
        artifacts = Path(os.environ["MARE_THEME_ARTIFACTS"])
        artifacts.mkdir(parents=True, exist_ok=True)
        (artifacts / "pty.ansi").write_bytes(output)
        (artifacts / "pty-observations.json").write_text(json.dumps(observations, indent=2))
print("theme PTY preview/cancel/commit/restart and actual RGB passed")
