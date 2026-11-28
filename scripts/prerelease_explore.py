#!/usr/bin/env python3
"""Manual pre-release exploratory runner for a candidate `mare` binary.

Drives a release-candidate `mare` binary through a pseudo-terminal along the
first-time user path:
  1. startup & version check
  2. onboarding state
  3. empty-session common slash commands (/help, /status, /usage, /model)
  4. /side on an empty session
  5. first prompt with tool output
  6. keybindings: Ctrl+O (expand + collapse), Ctrl+T (transcript + Esc), Shift+Tab, Esc
  7. /side after a completed turn
  8. permission approval prompt
  9. subagent task
 10. /new (welcome banner restore)
 11. /resume picker + restore
 12. clean quit (Ctrl+D)

Saves the rendered terminal screen after each step into `--out DIR` along with
`manifest.json` and `review-prompt.md` pointing to
`docs/prerelease-exploratory-checklist.md` for a second-model parity review
against Claude Code, Codex, and Kimi Code.

Not a CI gate. Uses the real low-cost model (`opencode-go/glm-5.3-flash` by
default, reading `OPENCODE_API_KEY` or `MARE_LIVE_OPENCODE_KEY` through a 0600
file deleted before exec — never on argv, never logged). Pass `--faux` with a
faux-enabled debug binary for an offline smoke run of the driver itself.
"""

from __future__ import annotations

import argparse
import codecs
import contextlib
import dataclasses
import fcntl
import json
import os
import pty
import re
import select
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata
from collections.abc import Callable, Iterator
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_MARE = ROOT / "target" / "release" / "mare"
DEFAULT_MODEL = os.environ.get("MARE_LIVE_MODEL", "opencode-go/glm-5.3-flash")
CHECKLIST_PATH = ROOT / "docs" / "prerelease-exploratory-checklist.md"
RESUME_HISTORY_MARKER = "Start a general subagent to reply with one sentence and wait for it."

COLS = 110
ROWS = 30

# Offline scripted turns used only when `--faux` is explicitly selected.
FAUX_SCRIPT = [
    {"text": "Empty session side reply ok."},
    {"tool_calls": [{"name": "read", "arguments": {"path": "README.md"}}]},
    {"text": "Read README.md successfully."},
    {"text": "Post-turn side reply ok."},
    {"tool_calls": [{"name": "write", "arguments": {"path": "draft.txt", "content": "hello\n"}}]},
    {"text": "Wrote draft.txt after approval."},
    {
        "tool_calls": [
            {
                "name": "subagent",
                "arguments": {
                    "type": "general",
                    "description": "summarize readme",
                    "prompt": "Reply with one sentence.",
                    "wait": True,
                },
            }
        ]
    },
    {"text": "Subagent completed cleanly."},
]


@dataclasses.dataclass
class StepRecord:
    index: int
    name: str
    description: str
    capture_file: str
    ok: bool
    duration_s: float
    note: str = ""
    captures: list[str] = dataclasses.field(default_factory=list)


def _char_width(ch: str) -> int:
    """Return terminal cell width (0, 1, or 2) for a Unicode code point."""
    if unicodedata.combining(ch) or unicodedata.category(ch) in ("Mn", "Me", "Cf"):
        return 0
    if unicodedata.east_asian_width(ch) in ("W", "F"):
        return 2
    return 1


class SimpleScreen:
    """Minimal stdlib-only VT100 screen tracker (used when `pyte` is not installed).

    Maintains a `rows x cols` grid handling incremental UTF-8 decoding across
    arbitrary PTY read boundaries, East Asian display widths and combining
    marks, common CSI cursor/erase sequences, alternate screen switches,
    CR/LF, and OSC/APC stripping.
    """

    def __init__(self, cols: int, rows: int) -> None:
        self.cols = cols
        self.rows = rows
        self._main = self._blank()
        self._alt = self._blank()
        self._use_alt = False
        self._buf = self._main
        self.row = 0
        self.col = 0
        self._scroll_top = 0
        self._scroll_bottom = rows - 1
        self._saved = (0, 0)
        self._state = "text"
        self._esc = ""
        self._decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

    def _blank(self) -> list[list[str]]:
        return [[" "] * self.cols for _ in range(self.rows)]

    def _newline(self) -> None:
        if self._scroll_top <= self.row <= self._scroll_bottom and self.row == self._scroll_bottom:
            self._scroll_up(self._scroll_top, self._scroll_bottom, 1)
        elif self.row + 1 < self.rows:
            self.row += 1

    def _scroll_up(self, top: int, bottom: int, count: int) -> None:
        for _ in range(min(count, bottom - top + 1)):
            self._buf.pop(top)
            self._buf.insert(bottom, [" "] * self.cols)

    def _scroll_down(self, top: int, bottom: int, count: int) -> None:
        for _ in range(min(count, bottom - top + 1)):
            self._buf.pop(bottom)
            self._buf.insert(top, [" "] * self.cols)

    def _clear_cell(self, row: int, col: int) -> None:
        if not (0 <= row < self.rows and 0 <= col < self.cols):
            return
        line = self._buf[row]
        if line[col] == "" and col > 0:
            line[col - 1] = " "
        elif col + 1 < self.cols and line[col + 1] == "":
            line[col + 1] = " "
        line[col] = " "

    def _put(self, ch: str) -> None:
        if ch < " " and ch != "\t":
            return
        if ch == "\t":
            nxt = min(self.cols - 1, ((self.col // 8) + 1) * 8)
            self.col = nxt
            return
        width = _char_width(ch)
        if width == 0:
            target_col = self.col - 1
            while target_col >= 0 and self._buf[self.row][target_col] == "":
                target_col -= 1
            if target_col >= 0:
                self._buf[self.row][target_col] += ch
            return
        if width == 2:
            if self.col + 2 > self.cols:
                self.col = 0
                self._newline()
            self._clear_cell(self.row, self.col)
            if self.col + 1 < self.cols:
                self._clear_cell(self.row, self.col + 1)
                self._buf[self.row][self.col] = ch
                self._buf[self.row][self.col + 1] = ""
                self.col += 2
            else:
                self._buf[self.row][self.col] = ch
                self.col += 1
            return
        if self.col >= self.cols:
            self.col = 0
            self._newline()
        self._clear_cell(self.row, self.col)
        self._buf[self.row][self.col] = ch
        self.col += 1

    def _apply_csi(self, params: str, final: str) -> None:
        private = params.startswith("?")
        raw = params[1:] if private else params
        nums = [int(p) if p.isdigit() else 0 for p in raw.split(";")] if raw else []
        n1 = nums[0] if nums and nums[0] > 0 else 1

        if private:
            if final in ("h", "l") and any(p in (1049, 1047, 47) for p in nums):
                enter = final == "h"
                if enter and not self._use_alt:
                    self._saved = (self.row, self.col)
                    self._alt = self._blank()
                    self._use_alt = True
                    self._buf = self._alt
                    self.row, self.col = 0, 0
                elif not enter and self._use_alt:
                    self._use_alt = False
                    self._buf = self._main
                    self.row, self.col = self._saved
            return

        if final == "A":
            self.row = max(0, self.row - n1)
        elif final == "B":
            self.row = min(self.rows - 1, self.row + n1)
        elif final == "C":
            self.col = min(self.cols - 1, self.col + n1)
        elif final == "D":
            self.col = max(0, self.col - n1)
        elif final == "G":
            self.col = max(0, min(self.cols - 1, n1 - 1))
        elif final in ("H", "f"):
            r = (nums[0] if len(nums) >= 1 and nums[0] > 0 else 1) - 1
            c = (nums[1] if len(nums) >= 2 and nums[1] > 0 else 1) - 1
            self.row = max(0, min(self.rows - 1, r))
            self.col = max(0, min(self.cols - 1, c))
        elif final == "r":
            top = (nums[0] - 1) if len(nums) >= 1 and nums[0] > 0 else 0
            bottom = (nums[1] - 1) if len(nums) >= 2 and nums[1] > 0 else self.rows - 1
            if 0 <= top < bottom < self.rows:
                self._scroll_top = top
                self._scroll_bottom = bottom
                self.row = 0
                self.col = 0
        elif final == "L":
            if self._scroll_top <= self.row <= self._scroll_bottom:
                self._scroll_down(self.row, self._scroll_bottom, n1)
        elif final == "M":
            if self._scroll_top <= self.row <= self._scroll_bottom:
                self._scroll_up(self.row, self._scroll_bottom, n1)
        elif final == "S":
            self._scroll_up(self._scroll_top, self._scroll_bottom, n1)
        elif final == "T":
            self._scroll_down(self._scroll_top, self._scroll_bottom, n1)
        elif final == "J":
            mode = nums[0] if nums else 0
            if mode in (2, 3):
                for r in range(self.rows):
                    self._buf[r] = [" "] * self.cols
            elif mode == 0:
                for c in range(self.col, self.cols):
                    self._clear_cell(self.row, c)
                for r in range(self.row + 1, self.rows):
                    self._buf[r] = [" "] * self.cols
            elif mode == 1:
                for r in range(0, self.row):
                    self._buf[r] = [" "] * self.cols
                for c in range(0, min(self.cols, self.col + 1)):
                    self._clear_cell(self.row, c)
        elif final == "K":
            mode = nums[0] if nums else 0
            if mode == 0:
                for c in range(self.col, self.cols):
                    self._clear_cell(self.row, c)
            elif mode == 1:
                for c in range(0, min(self.cols, self.col + 1)):
                    self._clear_cell(self.row, c)
            elif mode == 2:
                self._buf[self.row] = [" "] * self.cols

    def feed(self, data: bytes) -> None:
        text = self._decoder.decode(data, final=False)
        for ch in text:
            if self._state == "text":
                if ch == "\x1b":
                    self._state = "esc"
                    self._esc = ""
                elif ch == "\r":
                    self.col = 0
                elif ch == "\n":
                    self._newline()
                elif ch == "\b":
                    self.col = max(0, self.col - 1)
                else:
                    self._put(ch)
            elif self._state == "esc":
                if ch == "[":
                    self._state = "csi"
                    self._esc = ""
                elif ch == "]":
                    self._state = "osc"
                    self._esc = ""
                elif ch in ("_", "P", "^"):
                    self._state = "st"
                    self._esc = ""
                elif ch == "7":
                    self._saved = (self.row, self.col)
                    self._state = "text"
                elif ch == "8":
                    self.row, self.col = self._saved
                    self._state = "text"
                else:
                    self._state = "text"
            elif self._state == "csi":
                if "@" <= ch <= "~":
                    self._apply_csi(self._esc, ch)
                    self._state = "text"
                else:
                    self._esc += ch
                    if len(self._esc) > 64:
                        self._state = "text"
            elif self._state == "osc":
                if ch == "\x07":
                    self._state = "text"
                elif ch == "\x1b":
                    self._state = "osc_esc"
            elif self._state == "osc_esc":
                self._state = "text"
            elif self._state == "st":
                if ch == "\x1b":
                    self._state = "osc_esc"

    def render(self) -> str:
        return "\n".join("".join(row).rstrip() for row in self._buf).rstrip() + "\n"


def make_screen(cols: int, rows: int):
    """Prefer `pyte` when available, otherwise fall back to `SimpleScreen`."""
    try:
        import pyte  # type: ignore[import-not-found]

        screen = pyte.Screen(cols, rows)
        stream = pyte.ByteStream(screen)

        class _PyteAdapter:
            def feed(self, data: bytes) -> None:
                stream.feed(data)

            def render(self) -> str:
                return "\n".join(line.rstrip() for line in screen.display).rstrip() + "\n"

        return _PyteAdapter()
    except ImportError:
        return SimpleScreen(cols, rows)


def redact(text: str, secret: str) -> str:
    if not secret:
        return text
    return text.replace(secret, "[REDACTED]")


def resolve_api_key() -> str:
    for var in ("MARE_LIVE_OPENCODE_KEY", "OPENCODE_API_KEY"):
        val = os.environ.get(var, "").strip()
        if val:
            return val
    return ""


BUSY_MARKERS = ("Responding…", "Thinking…", "Working…", "Esc to interrupt")
MODEL_PICKER_MARKER = "Select model (current:"
RESUME_PICKER_MARKER = "Resume session"


def screen_is_busy(text: str) -> bool:
    return any(marker in text for marker in BUSY_MARKERS)


def has_model_picker(text: str) -> bool:
    return MODEL_PICKER_MARKER in text


def has_resume_picker(text: str) -> bool:
    return RESUME_PICKER_MARKER in text


def has_resumed_session_history(text: str, marker: str) -> bool:
    return marker in text and not has_resume_picker(text)


class PtyDriver:
    """Drives a `mare` process attached to a real Unix PTY."""

    def __init__(self, argv: list[str], cwd: Path, env: dict[str, str], cols: int, rows: int) -> None:
        self.cols = cols
        self.rows = rows
        self.screen = make_screen(cols, rows)
        self.raw_log = bytearray()
        self._exit_code: int | None = None

        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(cwd)
            os.execvpe(argv[0], argv, env)
        self.pid = pid
        self.fd = fd
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    def alive(self) -> bool:
        if self._exit_code is not None:
            return False
        try:
            wpid, status = os.waitpid(self.pid, os.WNOHANG)
            if wpid == 0:
                return True
            self._exit_code = os.waitstatus_to_exitcode(status)
            return False
        except ChildProcessError:
            return False

    def pump(self, seconds: float) -> None:
        end = time.monotonic() + seconds
        while (left := end - time.monotonic()) > 0:
            ready, _, _ = select.select([self.fd], [], [], min(left, 0.05))
            if not ready:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            if not data:
                return
            if b"\x1b[6n" in data:
                os.write(self.fd, b"\x1b[1;1R")
            if b"\x1b]11;?" in data:
                os.write(self.fd, b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\")
            self.raw_log.extend(data)
            self.screen.feed(data)

    def wait_for(self, pred: Callable[[str], bool], timeout_s: float, what: str) -> str:
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            self.pump(0.15)
            txt = self.screen.render()
            if pred(txt):
                return txt
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{txt}")
        raise TimeoutError(f"timed out waiting for {what}\n{self.screen.render()}")

    def wait_until_idle(
        self,
        timeout_s: float,
        what: str,
        *,
        require_change_from: str | None = None,
        extra_pred: Callable[[str], bool] | None = None,
        settle_s: float = 0.6,
    ) -> str:
        """Wait until the screen satisfies `extra_pred`, is not busy, and has settled."""
        end = time.monotonic() + timeout_s
        last_txt: str | None = None
        stable_since: float | None = None
        saw_change = require_change_from is None
        while time.monotonic() < end:
            self.pump(0.15)
            txt = self.screen.render()
            if not saw_change and txt != require_change_from:
                saw_change = True
            ready = saw_change and not screen_is_busy(txt) and (extra_pred is None or extra_pred(txt))
            if ready:
                if txt == last_txt:
                    if stable_since is not None and (time.monotonic() - stable_since) >= settle_s:
                        return txt
                else:
                    last_txt = txt
                    stable_since = time.monotonic()
            else:
                last_txt = txt
                stable_since = None
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{txt}")
        raise TimeoutError(f"timed out waiting for {what}\n{self.screen.render()}")

    def wait_exit(self, timeout_s: float) -> int:
        """Pump remaining PTY output until the process exits and return its exit code."""
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            self.pump(0.1)
            if not self.alive():
                return 0 if self._exit_code is None else self._exit_code
        raise TimeoutError(f"mare did not exit within {timeout_s:.1f}s\n{self.screen.render()}")

    def send_bytes(self, payload: bytes, settle_s: float = 0.25) -> None:
        os.write(self.fd, payload)
        self.pump(settle_s)

    def send_line(self, line: str, settle_s: float = 0.4) -> None:
        for ch in line:
            os.write(self.fd, ch.encode("utf-8"))
            self.pump(0.01)
        os.write(self.fd, b"\r")
        self.pump(settle_s)

    def close(self) -> int | None:
        exit_code: int | None = self._exit_code
        try:
            if self.alive():
                os.kill(self.pid, signal.SIGTERM)
                end = time.monotonic() + 5.0
                while time.monotonic() < end:
                    if not self.alive():
                        exit_code = self._exit_code
                        break
                    time.sleep(0.05)
                else:
                    os.kill(self.pid, signal.SIGKILL)
                    _, status = os.waitpid(self.pid, 0)
                    exit_code = os.waitstatus_to_exitcode(status)
                    self._exit_code = exit_code
            else:
                exit_code = self._exit_code
        except ChildProcessError:
            pass
        finally:
            with contextlib.suppress(OSError):
                os.close(self.fd)
        return exit_code


def build_wrapper_and_env(
    home: Path,
    mare_bin: Path,
    model: str,
    api_key: str,
    faux: bool,
    extra_args: list[str],
) -> tuple[list[str], dict[str, str]]:
    """Create isolated MARE_HOME config and a 0600 keyfile wrapper (never putting keys on argv)."""
    cfg_dir = home / "config"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    init_lines = [
        f'mare.setup {{ model = "{ "faux/echo" if faux else model }", logo = true, update_check = false, news = false }}',
        'mare.plugin("permissions", { preset = "read-only" })',
        'mare.plugin("onboarding", { plugins = true })',
    ]
    if faux:
        init_lines.append(f'mare.plugin("provider-faux", {{ script_json = [==[{json.dumps(FAUX_SCRIPT)}]==] }})')
    (cfg_dir / "init.lua").write_text("\n".join(init_lines) + "\n", encoding="utf-8")

    env = {
        "HOME": str(home),
        "MARE_HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "PATH": os.environ.get("PATH", ""),
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "LANG": "en_US.UTF-8",
    }

    if faux or not api_key:
        return [str(mare_bin), *extra_args], env

    keyfile = home / "api.key"
    fd = os.open(keyfile, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.write(fd, api_key.encode("utf-8"))
    finally:
        os.close(fd)

    wrapper = home / "run-mare.sh"
    quoted_args = " ".join(f"'{a}'" for a in extra_args)
    wrapper.write_text(
        "#!/bin/sh\n"
        f'OPENCODE_API_KEY="$(cat "{keyfile}")"; export OPENCODE_API_KEY\n'
        f'rm -f "{keyfile}"\n'
        f'exec "{mare_bin}" {quoted_args}\n',
        encoding="utf-8",
    )
    os.chmod(wrapper, stat.S_IRWXU)
    return [str(wrapper)], env


def write_review_prompt(out_dir: Path, metadata: dict[str, object], records: list[StepRecord]) -> Path:
    """Write a ready-to-use review prompt for a second model comparing captures to the checklist."""
    checklist_rel = "docs/prerelease-exploratory-checklist.md"
    lines = [
        "# Pre-Release Exploratory Review Prompt",
        "",
        "Review the terminal screen captures below against the reference-parity checklist in",
        f"`{checklist_rel}` (Claude Code, Codex, and Kimi Code parity).",
        "",
        "## Run Metadata",
        f"- Date (UTC): `{metadata['timestamp_utc']}`",
        f"- Candidate binary version: `{metadata['mare_version']}`",
        f"- Model: `{metadata['model']}`",
        f"- Terminal size: `{metadata['cols']}x{metadata['rows']}`",
        "",
        "## Captures",
        "",
        "| # | Step | Status | Duration | File | Note |",
        "|---|---|---|---|---|---|",
    ]
    for r in records:
        status = "PASS" if r.ok else "FAIL"
        files = r.captures if r.captures else [r.capture_file]
        file_col = ", ".join(f"`captures/{f}`" for f in files)
        lines.append(f"| {r.index:02d} | `{r.name}` | {status} | {r.duration_s:.1f}s | {file_col} | {r.note} |")
    lines.extend(
        [
            "",
            "## Instructions for Reviewer Model",
            "",
            "1. Read `docs/prerelease-exploratory-checklist.md` and every file under `captures/`.",
            "2. Check all global invariants (no duplicated prompt boxes, no overflowing borders,",
            "   no Lua tracebacks or raw error codes, no duplicate answer blocks, no occluded modals).",
            "3. Compare each step against Claude Code, Codex, and Kimi Code conventions.",
            "4. Report findings grouped by severity (`blocker`, `major`, `minor`) with capture filename,",
            "   exact quoted evidence, and suggested GitHub issue title.",
            "",
        ]
    )
    prompt_path = out_dir / "review-prompt.md"
    prompt_path.write_text("\n".join(lines), encoding="utf-8")
    return prompt_path


def run_exploratory(args: argparse.Namespace) -> int:
    mare_bin = Path(args.mare).resolve()
    if not mare_bin.is_file():
        print(f"error: mare binary not found at {mare_bin}", file=sys.stderr)
        return 2

    api_key = "" if args.faux else resolve_api_key()
    if not args.faux and not api_key:
        print(
            "error: set OPENCODE_API_KEY or MARE_LIVE_OPENCODE_KEY (or pass --faux for offline smoke test)",
            file=sys.stderr,
        )
        return 2

    ver_proc = subprocess.run([str(mare_bin), "--version"], capture_output=True, text=True, check=False)
    mare_version = (ver_proc.stdout.strip() or ver_proc.stderr.strip() or "unknown").splitlines()[0]

    out_dir = Path(args.out).resolve()
    cap_dir = out_dir / "captures"
    cap_dir.mkdir(parents=True, exist_ok=True)

    tmp_root = next((v for k in ("MARE_TMPDIR", "TMPDIR", "TEMP", "TMP") if (v := os.environ.get(k))), None)
    work_root = Path(tempfile.mkdtemp(prefix="mare-rc-explore-", dir=tmp_root))
    home = work_root / "home"
    project = work_root / "project"
    home.mkdir(parents=True, mode=0o700)
    project.mkdir(parents=True)
    (project / "README.md").write_text(
        "\n".join(f"Line {i}: sample project documentation for exploratory testing." for i in range(1, 31)) + "\n",
        encoding="utf-8",
    )
    subprocess.run(["git", "init", "-q", str(project)], check=False)

    argv, env = build_wrapper_and_env(home, mare_bin, args.model, api_key, args.faux, [])
    timeout_s = float(args.timeout)
    records: list[StepRecord] = []
    driver: PtyDriver | None = None

    def record_step(
        idx: int,
        name: str,
        description: str,
        fn: Callable[[PtyDriver, Callable[[str], str]], str | None],
    ) -> None:
        assert driver is not None
        t0 = time.monotonic()
        ok = True
        note = ""
        saved: list[str] = []

        def capture(label: str = "") -> str:
            assert driver is not None
            suffix = f"_{label}" if label else ""
            fname = f"{idx:02d}_{name}{suffix}.txt"
            screen_txt = redact(driver.screen.render(), api_key)
            (cap_dir / fname).write_text(screen_txt, encoding="utf-8")
            saved.append(fname)
            return fname

        try:
            res = fn(driver, capture)
            if res:
                note = res
        except Exception as exc:  # noqa: BLE001 — capture screen and continue exploratory path
            ok = False
            note = re.sub(r"\s+", " ", redact(str(exc), api_key))[:220]
            capture("error")
        if not saved:
            capture()
        records.append(StepRecord(idx, name, description, saved[-1], ok, time.monotonic() - t0, note, list(saved)))

    try:
        driver = PtyDriver(argv, project, env, args.cols, args.rows)

        def step_startup(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.wait_for(lambda s: "╰" in s or "mare" in s.lower(), 30, "startup screen")
            d.pump(0.4)
            cap("initial")
            return "started"

        record_step(1, "startup", "Cold start in an untrusted project directory", step_startup)

        def step_onboarding(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.pump(0.8)
            screen = d.screen.render()
            if (
                "Enter confirm" in screen
                or "Esc skip" in screen
                or "onboarding" in screen.lower()
                or "Trust this" in screen
            ):
                cap("open")
                d.send_bytes(b"\x1b", 0.5)
                d.wait_until_idle(15, "onboarding dismissal", require_change_from=screen, settle_s=0.3)
                cap("dismissed")
                return "onboarding observed, captured open, and dismissed"
            cap("not_shown")
            return "no onboarding modal shown"

        record_step(2, "onboarding", "First-run onboarding view and dismissal", step_onboarding)

        def step_slash_commands(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_line("/help", 0.5)
            d.wait_for(lambda s: "Help" in s or "Commands" in s or " of " in s, 15, "/help overlay")
            cap("help_open")
            d.send_bytes(b"\x1b", 0.4)
            d.wait_until_idle(15, "/help dismissal", settle_s=0.3)
            d.send_line("/status", 0.5)
            d.wait_until_idle(15, "/status output", require_change_from=before, settle_s=0.3)
            cap("status")
            after_status = d.screen.render()
            d.send_line("/usage", 0.5)
            d.wait_until_idle(15, "/usage output", require_change_from=after_status, settle_s=0.3)
            cap("usage")
            d.send_line("/model", 0.5)
            d.wait_for(has_model_picker, 15, "/model picker on empty session")
            cap("model_picker")
            d.send_bytes(b"\x1b", 0.4)
            d.wait_for(lambda s: not has_model_picker(s), 15, "/model picker dismissal")
            cap("model_closed")
            return "captured /help, /status, /usage, and an openable /model picker on empty session"

        record_step(3, "empty_session_commands", "Common slash commands on an empty session", step_slash_commands)

        def step_empty_side(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_line("/side Quick hello from an empty session", 0.5)
            d.wait_for(lambda s: "SIDE" in s, timeout_s, "/side banner on empty session")
            d.wait_until_idle(
                timeout_s,
                "/side reply completion",
                require_change_from=before,
                extra_pred=lambda s: "SIDE" in s and ("●" in s or "Empty session side reply" in s),
                settle_s=0.8,
            )
            cap("open")
            d.send_bytes(b"\x1b", 0.4)
            d.wait_for(lambda s: "SIDE" not in s, 15, "exit /side")
            cap("closed")
            return "empty-session /side captured open and dismissed cleanly"

        record_step(4, "empty_side", "/side on an empty session", step_empty_side)

        def step_first_prompt(d: PtyDriver, cap: Callable[[str], str]) -> str:
            prompt_text = "Inspect README.md using the read tool and summarize it in one sentence."
            before = d.screen.render()
            d.send_line(prompt_text, 0.5)
            # Wait for actual assistant/tool output (not merely the user's echoed prompt) and turn idle.
            d.wait_until_idle(
                timeout_s,
                "first prompt completion",
                require_change_from=before,
                extra_pred=lambda s: (
                    any(line.lstrip().startswith("●") for line in s.splitlines())
                    or "Read README.md" in s
                    or "Ctrl+O" in s
                ),
                settle_s=0.8,
            )
            cap("completed")
            return "completed first tool-using turn"

        record_step(5, "first_prompt", "First prompt reading a project file", step_first_prompt)

        def step_ctrl_o(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_bytes(b"\x0f", 0.5)  # Ctrl+O expand
            d.wait_until_idle(10, "Ctrl+O expand", require_change_from=before, settle_s=0.3)
            expanded = d.screen.render()
            cap("expanded")
            d.send_bytes(b"\x0f", 0.5)  # Ctrl+O collapse back
            d.wait_until_idle(10, "Ctrl+O collapse", require_change_from=expanded, settle_s=0.3)
            cap("collapsed")
            return "captured Ctrl+O expanded and collapsed states"

        record_step(6, "keybinding_ctrl_o", "Ctrl+O expand and second press collapse", step_ctrl_o)

        def step_ctrl_t(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.send_bytes(b"\x14", 0.5)  # Ctrl+T transcript
            d.wait_for(lambda s: "Transcript" in s, 15, "Ctrl+T transcript overlay")
            cap("open")
            d.send_bytes(b"\x1b", 0.4)  # Esc back
            d.wait_for(lambda s: "Transcript" not in s, 15, "Ctrl+T transcript close")
            cap("closed")
            return "captured Ctrl+T transcript open and Esc return"

        record_step(7, "keybinding_ctrl_t", "Ctrl+T transcript overlay and Esc return", step_ctrl_t)

        def step_shift_tab(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_bytes(b"\x1b[Z", 0.5)  # Shift+Tab
            d.wait_until_idle(
                15,
                "Shift+Tab permission picker or mode change",
                require_change_from=before,
                settle_s=0.3,
            )
            opened = d.screen.render()
            cap("open")
            d.send_bytes(b"\x1b", 0.4)  # Esc dismiss picker if opened
            d.wait_until_idle(10, "Shift+Tab picker dismiss", settle_s=0.3)
            cap("closed")
            return (
                "captured Shift+Tab picker open and Esc cancel"
                if "Permissions" in opened or "read-only" in opened
                else "captured Shift+Tab mode transition"
            )

        record_step(8, "keybinding_shift_tab", "Shift+Tab preset picker in untrusted folder", step_shift_tab)

        def step_side_after_turn(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_line("/side What file did we just read?", 0.5)
            d.wait_for(lambda s: "SIDE" in s, timeout_s, "/side banner after turn")
            d.wait_until_idle(
                timeout_s,
                "/side reply after turn",
                require_change_from=before,
                extra_pred=lambda s: "SIDE" in s and ("●" in s or "Post-turn side reply" in s),
                settle_s=0.8,
            )
            cap("open")
            d.send_bytes(b"\x1b", 0.4)
            d.wait_for(lambda s: "SIDE" not in s, 15, "exit /side after turn")
            cap("closed")
            return "captured /side after turn open and dismissed"

        record_step(9, "side_after_turn", "/side after a completed turn", step_side_after_turn)

        def step_permission_prompt(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.send_line("Use the write tool to create draft.txt containing hello.", 0.5)
            d.wait_for(lambda s: "Allow" in s, timeout_s, "permission approval prompt")
            cap("open")
            d.send_bytes(b"y", 0.5)
            d.wait_until_idle(
                timeout_s,
                "post-approval turn completion",
                extra_pred=lambda s: "Allow once" not in s,
                settle_s=0.8,
            )
            cap("after")
            return "captured approval modal open, allowed once, and completed turn"

        record_step(
            10, "permission_prompt", "Permission approval dialog on write in read-only mode", step_permission_prompt
        )

        def step_subagent(d: PtyDriver, cap: Callable[[str], str]) -> str:
            before = d.screen.render()
            d.send_line(RESUME_HISTORY_MARKER, 0.5)
            end = time.monotonic() + timeout_s
            saw_approval = False
            while time.monotonic() < end:
                d.pump(0.2)
                txt = d.screen.render()
                if "Allow once" in txt and not saw_approval:
                    saw_approval = True
                    cap("approval_open")
                    d.send_bytes(b"y", 0.5)
                    continue
                if txt != before and not screen_is_busy(txt) and "Allow once" not in txt:
                    d.wait_until_idle(min(15.0, max(1.0, end - time.monotonic())), "subagent completion", settle_s=0.8)
                    cap("completed")
                    return "subagent completed" + (" (with approval captured)" if saw_approval else "")
                if not d.alive():
                    raise RuntimeError(f"mare exited early during subagent flow\n{txt}")
            raise TimeoutError(f"timed out waiting for subagent completion\n{d.screen.render()}")

        record_step(11, "subagent", "Subagent delegation turn", step_subagent)

        def step_new(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.send_line("/new", 0.5)
            d.wait_until_idle(
                15,
                "welcome banner after /new",
                extra_pred=lambda s: "/model" in s or "mare v" in s,
                settle_s=0.4,
            )
            cap("welcome")
            return "/new restored welcome banner"

        record_step(12, "new_session", "/new clears screen and restores welcome banner", step_new)

        def step_resume(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.send_line("/resume", 0.5)
            d.wait_for(has_resume_picker, 15, "/resume session picker")
            cap("picker")
            d.send_bytes(b"\r", 0.5)
            d.wait_until_idle(
                15,
                "restored prior-session history",
                extra_pred=lambda s: has_resumed_session_history(s, RESUME_HISTORY_MARKER),
                settle_s=0.5,
            )
            cap("restored")
            return f"selected a session and confirmed its history contains {RESUME_HISTORY_MARKER!r}"

        record_step(13, "resume_session", "/resume session picker and restore", step_resume)

        def step_quit(d: PtyDriver, cap: Callable[[str], str]) -> str:
            d.send_bytes(b"\x04", 0.2)
            exit_code = d.wait_exit(10.0)
            cap("exited")
            if exit_code != 0:
                raise RuntimeError(f"mare exited with non-zero status {exit_code} on Ctrl+D")
            return "clean exit with code 0 on Ctrl+D"

        record_step(14, "quit", "Clean quit with Ctrl+D", step_quit)
    finally:
        if driver is not None:
            driver.close()
        shutil.rmtree(work_root, ignore_errors=True)

    metadata: dict[str, object] = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mare_version": mare_version,
        "model": "faux/echo" if args.faux else args.model,
        "cols": args.cols,
        "rows": args.rows,
        "checklist": str(CHECKLIST_PATH.relative_to(ROOT)),
        "steps": [dataclasses.asdict(r) for r in records],
    }
    (out_dir / "manifest.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
    prompt_path = write_review_prompt(out_dir, metadata, records)

    passed = sum(1 for r in records if r.ok)
    print(f"Exploratory run finished: {passed}/{len(records)} steps succeeded")
    print(f"Captures:      {cap_dir}")
    print(f"Review prompt: {prompt_path}")
    return 0 if passed == len(records) else 1


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Drive a candidate mare binary through a PTY along the first-time user exploratory path."
    )
    parser.add_argument("--mare", default=str(DEFAULT_MARE), help="Path to the candidate mare binary")
    parser.add_argument("--model", default=DEFAULT_MODEL, help="Real model ID to use (default: %(default)s)")
    parser.add_argument("--out", default="prerelease-explore-out", help="Directory to store captures and review prompt")
    parser.add_argument("--cols", type=int, default=COLS, help="PTY width in columns")
    parser.add_argument("--rows", type=int, default=ROWS, help="PTY height in rows")
    parser.add_argument("--timeout", type=float, default=90.0, help="Per-step wait timeout in seconds")
    parser.add_argument(
        "--faux",
        action="store_true",
        help="Run against offline provider-faux (requires a faux-enabled binary) for driver self-testing",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    return run_exploratory(parse_args(argv))


if __name__ == "__main__":
    sys.exit(main())
