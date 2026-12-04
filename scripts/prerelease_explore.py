#!/usr/bin/env python3
"""Manual pre-release exploratory runner for a candidate `mare` binary.

Drives a release-candidate `mare` binary through an isolated `herdr` pane along
the first-time user path:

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

The run observes a real terminal: screen reads, key input and agent-state waits
go through the same `herdr` helpers as `scripts/tui_e2e.py` (`pane read`,
`pane send-keys`, `pane wait-output`, `pane get`). There is no second VT/CSI
emulator and no synthetic cursor-position reply. UI predicates read the visible
screen; restored-history predicates read the full unwrapped transcript/scrollback
(`--source recent-unwrapped`), so wrapping and off-screen history do not cause a
false failure.

Saves the visible terminal screen after each step into `--out DIR` along with
`manifest.json` and `review-prompt.md` pointing to
`docs/prerelease-exploratory-checklist.md` for a second-model UX review.

This is a manual release-candidate step, not a CI gate. It uses the real
low-cost model (`opencode-go/glm-5.3-flash` by default, reading
`OPENCODE_API_KEY` or `MARE_LIVE_OPENCODE_KEY` through a 0600 file deleted
before exec — never on argv, never logged). Pass `--faux` with a faux-enabled
debug binary for an offline smoke run of the driver itself. Runs only inside a
`herdr` pane (`HERDR_ENV=1`) with `herdr` on PATH, like `scripts/tui_e2e.py`.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from datetime import datetime, timezone
from pathlib import Path
from typing import Protocol

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import tui_e2e  # noqa: E402 — the repository's herdr terminal driver helpers

ROOT = SCRIPT_DIR.parent
DEFAULT_MARE = ROOT / "target" / "release" / "mare"
DEFAULT_MODEL = os.environ.get("MARE_LIVE_MODEL", "opencode-go/glm-5.3-flash")
CHECKLIST_PATH = ROOT / "docs" / "prerelease-exploratory-checklist.md"
HERDR_INIT = ROOT / "examples" / "herdr" / "init.lua"
RESUME_HISTORY_MARKER = "Start a general subagent to reply with one sentence and wait for it."

# `pane read --source recent*` defaults to the last 80 rendered rows, which is shorter
# than a normal subagent turn; read a generous scrollback so the prior-session marker
# cannot fall out of range.
SCROLLBACK_LINES = 10000

IDLE_STATES = ("idle", "done")
AGENT_READY_STATES = ("idle", "done", "working", "blocked")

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


BUSY_MARKERS = ("Responding…", "Thinking…", "Working…", "Esc to interrupt")
MODEL_PICKER_MARKER = "Select model (current:"
RESUME_PICKER_MARKER = "Resume session"


def has_model_picker(text: str) -> bool:
    return MODEL_PICKER_MARKER in text


def has_resume_picker(text: str) -> bool:
    return RESUME_PICKER_MARKER in text


def _layout_text(text: str) -> str:
    """Collapse terminal and Mare layout wrapping into single spaces."""
    return " ".join(text.split())


def transcript_has_marker(transcript: str, marker: str) -> bool:
    """Whether the transcript contains `marker` after normal layout wrapping.

    Mare wraps user messages itself (`ui_components.lua` adds a two-cell indent and
    `mare-tui` emits one rendered row per wrapped line), so neither the visible
    viewport nor `recent-unwrapped` can be searched for the raw prompt. Collapsing
    whitespace rejoins application-level line wraps without requiring the prompt to
    stay contiguous on one terminal row.
    """
    return _layout_text(marker) in _layout_text(transcript)


def has_resumed_session_history(transcript: str, marker: str) -> bool:
    """Prior-session history restored into the full transcript/scrollback.

    `transcript` must be a sufficiently complete terminal history
    (`read_full` uses `recent-unwrapped` with a large `--lines` limit), not the
    visible viewport: a long prompt may wrap at a narrow width or scroll above the
    viewport, yet still prove the resumed session's history was restored. A picker
    still showing the session title is not committed history.
    """
    return transcript_has_marker(transcript, marker) and not has_resume_picker(transcript)


def screen_is_busy(text: str) -> bool:
    return any(marker in text for marker in BUSY_MARKERS)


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


class Driver(Protocol):
    """The slice of the herdr terminal driver the exploratory steps use."""

    work: Path
    prior_session_id: str
    fresh_session_id: str

    def read_full(self) -> str: ...

    def read_visible(self) -> str: ...

    def state(self) -> str: ...

    def alive(self) -> bool: ...

    def wait_agent_ready(self, timeout_s: float) -> None: ...

    def session_id(self) -> str: ...

    def tool_result(self, tool: str, path: str | None = None) -> dict | None: ...

    def wait_tool_result(self, tool: str, path: str | None, timeout_s: float, what: str) -> dict: ...

    def message_count(self) -> int: ...

    def subagent_outcome(self, since: int = 0) -> tuple[str, dict | None] | None: ...

    def send_line(self, line: str) -> None: ...

    def send_keys(self, key: str) -> None: ...

    def wait_visible(self, pred: Callable[[str], bool], timeout_s: float, what: str) -> str: ...

    def wait_full(self, pred: Callable[[str], bool], timeout_s: float, what: str) -> str: ...

    def wait_until_idle(
        self,
        timeout_s: float,
        what: str,
        *,
        require_change_from: str | None = None,
        extra_pred: Callable[[str], bool] | None = None,
        settle_s: float = 0.6,
    ) -> str: ...

    def wait_output(self, needle: str, timeout_s: float) -> None: ...

    def wait_exit(self, timeout_s: float) -> int: ...


class HerdrDriver:
    """Drives a `mare` process inside a real herdr pane.

    Reuses `scripts/tui_e2e.py`'s screen read (`pane read`), input
    (`send-text`/`send-keys`), output wait (`wait-output`) and agent-state
    (`pane get`) helpers. `read_full` is herdr's unwrapped recent scrollback;
    `read_visible` is the viewport used for captures and overlay state.
    """

    def __init__(self, pane: str, home: Path, work: Path) -> None:
        self.pane = pane
        self.home = home
        self.work = work
        self.exit_file = home / "exit_code"
        self.prior_session_id = ""
        self.fresh_session_id = ""

    def read_full(self) -> str:
        return tui_e2e.read(self.pane, "recent-unwrapped", lines=SCROLLBACK_LINES)

    def read_visible(self) -> str:
        return tui_e2e.read(self.pane, "visible")

    def state(self) -> str:
        return str(tui_e2e.pane_info(self.pane).get("agent_status") or "")

    def alive(self) -> bool:
        return tui_e2e.pane_info(self.pane).get("agent") == "mare"

    def wait_agent_ready(self, timeout_s: float) -> None:
        """Wait until Mare's status hooks have registered the pane with herdr.

        Reuses `tui_e2e.wait_state`; the driver keys `alive()` and idle waits on
        herdr's `agent`/`agent_status`, which only appear after
        `examples/herdr/init.lua` reports the first state.
        """
        tui_e2e.wait_state(self.pane, AGENT_READY_STATES, timeout_s)

    def session_id(self) -> str:
        """The active Mare session id, from herdr's report or Mare's own /status overlay.

        Herdr exposes `agent_session` only for its official integrations, so a custom
        integration like Mare falls back to the session id Mare already renders in the
        existing /status overlay. The overlay is closed immediately after reading it.
        """
        session = tui_e2e.pane_info(self.pane).get("agent_session")
        if isinstance(session, dict) and session.get("value"):
            return str(session["value"])
        opened = status_overlay(self.read_visible())
        if not opened:
            self.send_line("/status")
        screen = self.wait_visible(status_overlay, 15, "/status session identity")
        try:
            return parse_status_session(screen)
        finally:
            if not opened:
                self.send_keys("esc")
                self.wait_visible(lambda s: not status_overlay(s), 15, "/status session close")

    def _session_file(self) -> Path | None:
        """The main session transcript, never a child subagent transcript."""
        root = self.home / "state" / "sessions"
        files = [p for p in root.rglob("*.jsonl") if ".snapshots" not in p.parts]
        main_for_cwd: list[Path] = []
        newest_main: Path | None = None
        for path in files:
            try:
                with path.open(encoding="utf-8") as f:
                    first = json.loads(f.readline())
                mtime = path.stat().st_mtime
            except (OSError, json.JSONDecodeError):
                continue
            if first.get("type") != "session" or first.get("parent_session_id"):
                continue
            if newest_main is None or mtime > newest_main.stat().st_mtime:
                newest_main = path
            cwd = first.get("cwd")
            if cwd and Path(str(cwd)).resolve() == self.work.resolve():
                main_for_cwd.append(path)
        candidates = main_for_cwd or ([newest_main] if newest_main is not None else [])
        return max(candidates, key=lambda p: p.stat().st_mtime) if candidates else None

    def messages(self) -> list[dict]:
        """Messages from the main saved session transcript (the same source tui_e2e uses)."""
        path = self._session_file()
        if path is None:
            return []
        try:
            entries = path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return []
        messages = []
        for line in entries:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            if entry.get("type") == "message":
                message = entry.get("message")
                if isinstance(message, dict):
                    messages.append(message)
        return messages

    def tool_result(self, tool: str, path: str | None = None) -> dict | None:
        calls = {}
        for message in self.messages():
            content = message.get("content")
            if message.get("role") == "assistant" and isinstance(content, list):
                for part in content:
                    if not isinstance(part, dict) or part.get("type") != "tool_call":
                        continue
                    if part.get("name") != tool:
                        continue
                    arguments = part.get("arguments") or {}
                    if path is not None and os.path.basename(str(arguments.get("path", ""))) != path:
                        continue
                    calls[str(part.get("id") or "")] = part
            elif message.get("role") == "tool_result" and message.get("tool_call_id") in calls:
                return message
        return None

    def wait_tool_result(self, tool: str, path: str | None, timeout_s: float, what: str) -> dict:
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            result = self.tool_result(tool, path)
            if result is not None:
                return result
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{self.read_visible()}")
            time.sleep(0.2)
        raise TimeoutError(f"timed out waiting for {what}\n{self.read_visible()}")

    def message_count(self) -> int:
        return len(self.messages())

    def subagent_outcome(self, since: int = 0) -> tuple[str, dict | None] | None:
        """Final outcome of the current turn's subagent call.

        `since` is the message count captured before the step sent its prompt, so
        earlier turns' subagent calls are ignored. Supports both `subagent` with
        `wait = true` and the default background start followed by `subagent_wait`.
        """
        calls: list[list] = []
        by_id: dict[str, list] = {}
        for message in self.messages()[since:]:
            content = message.get("content")
            if message.get("role") == "assistant" and isinstance(content, list):
                for part in content:
                    if isinstance(part, dict) and part.get("type") == "tool_call":
                        entry = [part, None]
                        calls.append(entry)
                        by_id[str(part.get("id") or "")] = entry
            elif message.get("role") == "tool_result":
                entry = by_id.get(str(message.get("tool_call_id") or ""))
                if entry is not None:
                    entry[1] = message

        indices = [i for i, (call, _) in enumerate(calls) if call.get("name") == "subagent"]
        if not indices:
            return None
        index = indices[-1]
        call, result = calls[index]
        if result is None:
            return ("running", None)
        details = result.get("details") if isinstance(result.get("details"), dict) else {}
        subagent_id = str(details.get("subagent_id") or "")
        name = str(details.get("name") or (call.get("arguments") or {}).get("name") or "")
        status = details.get("status")
        terminal_failure = ("failed", "cancelled", "interrupted", "timeout", "error")
        if result.get("is_error") or status in terminal_failure:
            return ("failed", result)
        if status == "completed":
            return ("completed", result)
        if status != "running":
            return ("failed", result)

        for wait_call, wait_result in calls[index + 1 :]:
            if wait_call.get("name") != "subagent_wait":
                continue
            wait_details = wait_result.get("details") if wait_result and isinstance(wait_result.get("details"), dict) else {}
            wait_id = str(wait_details.get("subagent_id") or (wait_call.get("arguments") or {}).get("id") or "")
            if subagent_id and wait_id and wait_id not in (subagent_id, name):
                continue
            if wait_result is None:
                continue
            wait_status = wait_details.get("status")
            if wait_result.get("is_error") or wait_status in terminal_failure:
                return ("failed", wait_result)
            if wait_status == "completed":
                return ("completed", wait_result)
        return ("running", None)

    def send_line(self, line: str) -> None:
        tui_e2e.send_line(self.pane, line)

    def send_keys(self, key: str) -> None:
        tui_e2e.herdr("pane", "send-keys", self.pane, key)

    def wait_visible(self, pred: Callable[[str], bool], timeout_s: float, what: str) -> str:
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            txt = self.read_visible()
            if pred(txt):
                return txt
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{txt}")
            time.sleep(0.2)
        raise TimeoutError(f"timed out waiting for {what}\n{self.read_visible()}")

    def wait_full(self, pred: Callable[[str], bool], timeout_s: float, what: str) -> str:
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            txt = self.read_full()
            if pred(txt):
                return txt
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{txt}")
            time.sleep(0.2)
        raise TimeoutError(f"timed out waiting for {what} in the full transcript\n{self.read_full()}")

    def wait_until_idle(
        self,
        timeout_s: float,
        what: str,
        *,
        require_change_from: str | None = None,
        extra_pred: Callable[[str], bool] | None = None,
        settle_s: float = 0.6,
    ) -> str:
        """Wait until `extra_pred` holds, the agent is idle, and the visible screen settles."""
        end = time.monotonic() + timeout_s
        last_txt: str | None = None
        stable_since: float | None = None
        was_ready = False
        saw_change = require_change_from is None
        while time.monotonic() < end:
            txt = self.read_visible()
            if not saw_change and txt != require_change_from:
                saw_change = True
            ready = (
                saw_change
                and self.state() in IDLE_STATES
                and not screen_is_busy(txt)
                and (extra_pred is None or extra_pred(txt))
            )
            if ready:
                # Start the settle clock on the first ready poll even when the text is
                # identical to the last non-ready poll: herdr's idle report can arrive
                # after the final frame is already on screen.
                if not was_ready or txt != last_txt:
                    stable_since = time.monotonic()
                if stable_since is not None and (time.monotonic() - stable_since) >= settle_s:
                    return txt
            else:
                stable_since = None
            was_ready = ready
            last_txt = txt
            if not self.alive():
                raise RuntimeError(f"mare exited early while waiting for {what}\n{txt}")
            time.sleep(0.2)
        raise TimeoutError(f"timed out waiting for {what}\n{self.read_visible()}")

    def wait_output(self, needle: str, timeout_s: float) -> None:
        tui_e2e.wait_output(self.pane, needle, int(timeout_s * 1000), "recent-unwrapped")

    def wait_exit(self, timeout_s: float) -> int:
        end = time.monotonic() + timeout_s
        while time.monotonic() < end:
            if not self.alive() and self.exit_file.is_file():
                return int(self.exit_file.read_text(encoding="utf-8").strip() or "0")
            time.sleep(0.2)
        raise TimeoutError(f"mare did not exit within {timeout_s:.1f}s\n{self.read_visible()}")

    def close(self) -> None:
        tui_e2e.herdr("pane", "close", self.pane, check=False)


def _quote(value: str) -> str:
    return "'" + value.replace("'", "'\\''") + "'"


def pane_size(pane: str) -> tuple[int, int]:
    """Return the real pane's (columns, rows) from herdr's live layout."""
    snapshot = tui_e2e.herdr_json("api", "snapshot")["result"]["snapshot"]
    for layout in snapshot.get("layouts", []):
        for info in layout.get("panes", []):
            if info.get("pane_id") == pane:
                rect = info["rect"]
                return int(rect["width"]), int(rect["height"])
    raise RuntimeError(f"pane {pane} not found in herdr layout")


def build_wrapper_and_env(
    home: Path,
    mare_bin: Path,
    model: str,
    api_key: str,
    faux: bool,
    extra_args: list[str],
    project: Path | None = None,
) -> tuple[list[str], dict[str, str]]:
    """Create an isolated MARE_HOME config and a 0600 keyfile wrapper.

    Keys reach `mare` only through the 0600 file, deleted before exec; they are never
    on argv or in the captured environment. The decimal exit status is written to
    `<home>/exit_code` so the quit step can verify a clean Ctrl+D exit in herdr.
    """
    cfg_dir = home / "config"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    init_lines = [
        f'mare.setup {{ model = "{ "faux/echo" if faux else model }", logo = true, update_check = false, news = false }}',
        'mare.plugin("permissions", { preset = "read-only" })',
        'mare.plugin("onboarding", { plugins = true })',
    ]
    if faux:
        init_lines.append(f'mare.plugin("provider-faux", {{ script_json = [==[{json.dumps(FAUX_SCRIPT)}]==] }})')
    # Report mare's status, session identity and exit to herdr (the same config
    # `scripts/tui_e2e.py` injects). Without it herdr never learns the pane's agent,
    # so the driver cannot tell a live Mare from an exited one.
    init_lines.append(HERDR_INIT.read_text(encoding="utf-8").rstrip("\n"))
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

    keyfile = home / "api.key"
    if api_key:
        fd = os.open(keyfile, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.write(fd, api_key.encode("utf-8"))
        finally:
            os.close(fd)

    script = ["#!/bin/sh"]
    script.extend(f"export {name}={_quote(value)}" for name, value in env.items())
    if api_key:
        script.append(f'OPENCODE_API_KEY="$(cat {_quote(str(keyfile))})"; export OPENCODE_API_KEY')
        script.append(f"rm -f {_quote(str(keyfile))}")
    if project is not None:
        script.append(f"cd {_quote(str(project))}")
    args = " ".join(_quote(a) for a in extra_args)
    script.append(f"{_quote(str(mare_bin))} {args}".rstrip())
    script.append("code=$?")
    script.append(f'printf "%s" "$code" > {_quote(str(home / "exit_code"))}')
    script.append("exit $code")

    wrapper = home / "run-mare.sh"
    wrapper.write_text("\n".join(script) + "\n", encoding="utf-8")
    os.chmod(wrapper, stat.S_IRWXU)
    return [str(wrapper)], env


def write_review_prompt(out_dir: Path, metadata: dict[str, object], records: list[StepRecord]) -> Path:
    """Write a ready-to-use review prompt for a second model comparing captures to the checklist."""
    checklist_rel = "docs/prerelease-exploratory-checklist.md"
    lines = [
        "# Pre-Release Exploratory Review Prompt",
        "",
        "Review the terminal screen captures below against the UX checklist in",
        f"`{checklist_rel}`.",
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
            "3. Compare each step against standard terminal coding-agent conventions.",
            "4. Report findings grouped by severity (`blocker`, `major`, `minor`) with capture filename,",
            "   exact quoted evidence, and suggested GitHub issue title.",
            "",
        ]
    )
    prompt_path = out_dir / "review-prompt.md"
    prompt_path.write_text("\n".join(lines), encoding="utf-8")
    return prompt_path


Capture = Callable[..., str]


def step_startup(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.wait_output("╰", 30)
    d.wait_agent_ready(30)
    time.sleep(0.4)
    cap("initial")
    return "started; herdr reports mare's state"


def onboarding_visible(screen: str) -> bool:
    return (
        "Choose optional plugins" in screen
        or "Discover ·" in screen
        or "Enter Install" in screen
        or "onboarding" in screen.lower()
    )


def step_onboarding(d: Driver, cap: Capture, timeout_s: float) -> str:
    time.sleep(0.8)
    screen = d.read_visible()
    handled: list[str] = []
    if "Trust this folder?" in screen:
        cap("trust_open")
        d.send_keys("esc")
        d.wait_visible(lambda s: "Trust this folder?" not in s, 15, "trust prompt dismissal")
        handled.append("trust prompt")
        time.sleep(0.4)
        screen = d.read_visible()
    if not onboarding_visible(screen):
        # The plugin picker can appear only after the trust prompt closes and the
        # catalog loads; give it time instead of racing the next Esc.
        try:
            d.wait_visible(onboarding_visible, 20, "plugin onboarding")
        except TimeoutError:
            pass
        screen = d.read_visible()
    if onboarding_visible(screen):
        cap("open")
        d.send_keys("esc")
        try:
            d.wait_visible(lambda s: not onboarding_visible(s), 5, "onboarding dismissal")
        except TimeoutError:
            # A dropped Esc while the modal gains focus: retry once.
            d.send_keys("esc")
            d.wait_visible(lambda s: not onboarding_visible(s), 15, "onboarding dismissal")
        handled.append("plugin onboarding")
    d.wait_until_idle(15, "onboarding dismissal", settle_s=0.3)
    cap("dismissed")
    if handled:
        return "dismissed " + " and ".join(handled)
    cap("not_shown")
    return "no onboarding modal shown"


def help_overlay(screen: str) -> bool:
    return "╭─ Help" in screen


def status_overlay(screen: str) -> bool:
    return "╭─ Status" in screen


def usage_overlay(screen: str) -> bool:
    return "╭─ Usage" in screen


def permission_picker(screen: str) -> bool:
    return "Permissions (untrusted folder)" in screen or ("╭─ Permissions" in screen and "read-only" in screen)


def write_approval(screen: str) -> bool:
    return "Allow write?" in screen and "Allow once" in screen


def read_tool_card(screen: str) -> bool:
    lines = screen.splitlines()
    for index, line in enumerate(lines):
        if not re.match(r"^\s*●\s*Read \d+ files?\b", line):
            continue
        for body in lines[index + 1 :]:
            if not body.strip() or body.lstrip().startswith("●"):
                break
            if "(failed)" in body or "(exit " in body:
                continue
            # Grouped cards put the first label on the `└` line and later labels on
            # indented continuation lines (e.g. "List ." then "Read README.md").
            # The verb must start the label so a "Search Read README.md" line is not a read.
            if re.match(r"^\s*(?:[└`-]\s*)?Read\b.*\bREADME\.md\b", body):
                return True
    return False


def read_output_expanded(screen: str) -> bool:
    return re.search(r"Read \d+ lines\b", screen) is not None


def read_output_compact(screen: str) -> bool:
    return re.search(r"Read \d+ files?\b", screen) is not None and not read_output_expanded(screen)


def parse_status_session(screen: str) -> str:
    match = re.search(r"session\s+([0-9a-f][0-9a-f-]{7,})", screen)
    return match.group(1) if match else ""


def step_slash_commands(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_line("/help")
    d.wait_visible(help_overlay, 15, "/help overlay")
    cap("help_open")
    d.send_keys("esc")
    d.wait_visible(lambda s: not help_overlay(s), 15, "/help overlay close")

    d.send_line("/status")
    d.wait_visible(status_overlay, 15, "/status overlay")
    cap("status")
    d.send_keys("esc")
    d.wait_visible(lambda s: not status_overlay(s), 15, "/status overlay close")

    d.send_line("/usage")
    d.wait_visible(usage_overlay, 15, "/usage overlay")
    cap("usage")
    d.send_keys("esc")
    d.wait_visible(lambda s: not usage_overlay(s), 15, "/usage overlay close")

    d.send_line("/model")
    d.wait_visible(has_model_picker, 15, "/model picker on empty session")
    cap("model_picker")
    d.send_keys("esc")
    d.wait_visible(lambda s: not has_model_picker(s), 15, "/model picker dismissal")
    cap("model_closed")
    return "captured and closed /help, /status, /usage, and the /model picker"


def side_has_reply(screen: str, prompt_text: str = "") -> bool:
    """Return True once the /side view shows an assistant reply after `You:`."""
    if "SIDE" not in screen:
        return False
    lines = screen.splitlines()
    side_idx = next((i for i, line in enumerate(lines) if "SIDE" in line), -1)
    if side_idx < 0:
        return False
    after_side = lines[side_idx + 1 :]
    after_text = "\n".join(after_side)
    if "Empty session side reply" in after_text or "Post-turn side reply" in after_text:
        return True
    you_indices = [i for i, line in enumerate(after_side) if line.lstrip().startswith("You:")]
    if not you_indices:
        return False
    rest = after_side[you_indices[-1] + 1 :]
    saw_blank = False
    for line in rest:
        stripped = line.strip()
        if line.lstrip().startswith("╭"):
            break
        if not stripped:
            saw_blank = True
            continue
        if not saw_blank and prompt_text and stripped in prompt_text:
            continue
        if stripped.startswith(("Parent:", "Ready for a side question", "Thinking", "Working", "╭", "│", "╰")):
            continue
        return True
    return False


def step_empty_side(d: Driver, cap: Capture, timeout_s: float) -> str:
    before = d.read_visible()
    d.send_line("/side Quick hello from an empty session")
    d.wait_visible(lambda s: "SIDE" in s, timeout_s, "/side banner on empty session")
    d.wait_until_idle(
        timeout_s,
        "/side reply completion",
        require_change_from=before,
        extra_pred=lambda s: side_has_reply(s, "Quick hello from an empty session"),
        settle_s=0.8,
    )
    cap("open")
    d.send_keys("esc")
    d.wait_visible(lambda s: "SIDE" not in s, 15, "exit /side")
    cap("closed")
    return "empty-session /side captured open and dismissed cleanly"


def step_first_prompt(d: Driver, cap: Capture, timeout_s: float) -> str:
    prompt_text = "Inspect README.md using the read tool and summarize it in one sentence."
    before = d.read_visible()
    d.send_line(prompt_text)
    # Verify the saved read tool result itself; the assistant's wording is free-form.
    result = d.wait_tool_result("read", "README.md", timeout_s, "Read README.md tool result")
    if result.get("is_error"):
        raise RuntimeError(f"read tool failed: {result.get('content')}")
    d.wait_until_idle(
        timeout_s,
        "first prompt completion",
        require_change_from=before,
        settle_s=0.8,
    )
    # The card may scroll above the viewport in a long turn; check the full transcript.
    if not read_tool_card(d.read_full()):
        raise RuntimeError("Read README.md tool card is missing from the transcript")
    cap("completed")
    return "completed first turn with a successful Read README.md tool result"


def step_ctrl_o(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_keys("ctrl+o")  # expand
    d.wait_visible(read_output_expanded, min(10.0, timeout_s), "Ctrl+O expanded tool output")
    cap("expanded")
    d.send_keys("ctrl+o")  # collapse back
    d.wait_visible(read_output_compact, min(10.0, timeout_s), "Ctrl+O collapsed tool output")
    cap("collapsed")
    return "verified Ctrl+O expanded the read output and collapsed it back"


def step_ctrl_t(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_keys("ctrl+t")
    d.wait_visible(lambda s: "Transcript" in s, 15, "Ctrl+T transcript overlay")
    cap("open")
    d.send_keys("esc")
    d.wait_visible(lambda s: "Transcript" not in s, 15, "Ctrl+T transcript close")
    cap("closed")
    return "captured Ctrl+T transcript open and Esc return"


def step_shift_tab(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_keys("shift+tab")
    # The untrusted-folder step must open the real permission picker; no picker is a failure.
    end = time.monotonic() + min(15.0, timeout_s)
    opened = d.read_visible()
    while time.monotonic() < end:
        opened = d.read_visible()
        if permission_picker(opened):
            break
        if not d.alive():
            raise RuntimeError(f"mare exited early during Shift+Tab\n{opened}")
        time.sleep(0.2)
    else:
        raise TimeoutError(f"Shift+Tab did not open the permission picker\n{opened}")
    cap("open")
    d.send_keys("esc")
    d.wait_visible(lambda s: not permission_picker(s), 15, "Shift+Tab picker dismiss")
    cap("closed")
    return "captured Shift+Tab permission picker open and Esc cancel"


def step_side_after_turn(d: Driver, cap: Capture, timeout_s: float) -> str:
    before = d.read_visible()
    d.send_line("/side What file did we just read?")
    d.wait_visible(lambda s: "SIDE" in s, timeout_s, "/side banner after turn")
    d.wait_until_idle(
        timeout_s,
        "/side reply after turn",
        require_change_from=before,
        extra_pred=lambda s: side_has_reply(s, "What file did we just read?"),
        settle_s=0.8,
    )
    cap("open")
    d.send_keys("esc")
    d.wait_visible(lambda s: "SIDE" not in s, 15, "exit /side after turn")
    cap("closed")
    return "captured /side after turn open and dismissed"


def step_permission_prompt(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_line("Use the write tool to create draft.txt containing hello.")
    d.wait_visible(write_approval, timeout_s, "write approval prompt")
    cap("open")
    d.send_keys("y")
    d.wait_until_idle(
        timeout_s,
        "post-approval turn completion",
        extra_pred=lambda s: not write_approval(s),
        settle_s=0.8,
    )
    cap("after")
    written = d.work / "draft.txt"
    if not written.is_file() or written.read_text(encoding="utf-8").strip() != "hello":
        raise RuntimeError(f"approved write did not create draft.txt with hello: {written}")
    return "captured write approval, allowed once, and verified draft.txt"


def step_subagent(d: Driver, cap: Capture, timeout_s: float) -> str:
    before = d.read_visible()
    # Only consider calls produced by this step, not subagents from earlier turns.
    mark = d.message_count()
    d.send_line(RESUME_HISTORY_MARKER)
    end = time.monotonic() + timeout_s
    saw_approval = False
    while time.monotonic() < end:
        txt = d.read_visible()
        if "Allow once" in txt and not saw_approval:
            saw_approval = True
            cap("approval_open")
            d.send_keys("enter")
            time.sleep(0.5)
            continue
        outcome = d.subagent_outcome(mark)
        if outcome is not None:
            state, result = outcome
            if state == "failed":
                details = result.get("details") if result and isinstance(result.get("details"), dict) else {}
                raise RuntimeError(
                    f"subagent did not complete successfully: {result.get('content') if result else ''} ({details})"
                )
            if state == "completed":
                d.wait_until_idle(
                    min(15.0, max(1.0, end - time.monotonic())),
                    "subagent completion",
                    extra_pred=lambda s: ("Agent " in s or "Subagent(" in s),
                    settle_s=0.8,
                )
                cap("completed")
                return "subagent completed successfully" + (" (with approval captured)" if saw_approval else "")
        if not d.alive():
            raise RuntimeError(f"mare exited early during subagent flow\n{txt}")
        time.sleep(0.2)
    raise TimeoutError(f"timed out waiting for a successful subagent result\n{d.read_visible()}")


def step_new(d: Driver, cap: Capture, timeout_s: float) -> str:
    # The prior turn's history must be observable before the switch, including when a
    # long subagent reply pushed the marker deep into scrollback.
    prior = d.session_id()
    if not prior:
        raise RuntimeError("could not identify the prior session before /new")
    before = d.read_full()
    if not transcript_has_marker(before, RESUME_HISTORY_MARKER):
        raise RuntimeError("prior-session history is missing before /new")

    d.send_line("/new")
    d.wait_until_idle(
        15,
        "welcome banner after /new",
        extra_pred=lambda s: "/model" in s or "mare v" in s,
        settle_s=0.4,
    )
    # Save the switched-session screen before the /status identity query can replace it.
    cap("welcome")
    # /new must create a different session, not just clear the rendered transcript.
    fresh = d.session_id()
    if not fresh:
        raise RuntimeError("could not identify the fresh session after /new")
    if fresh == prior:
        raise RuntimeError(f"/new did not switch sessions (still {fresh})")
    # The old history must leave the new session's full transcript.
    after = d.read_full()
    if transcript_has_marker(after, RESUME_HISTORY_MARKER):
        raise RuntimeError("prior-session history is still present after /new")
    d.prior_session_id = prior
    d.fresh_session_id = fresh
    return f"/new switched {prior} -> {fresh}, cleared the old transcript, and restored the welcome banner"


def step_resume(d: Driver, cap: Capture, timeout_s: float) -> str:
    # /new above must have switched to a fresh session: its full transcript/scrollback
    # cannot still hold the prior session's prompt before /resume runs.
    fresh = d.session_id()
    if not fresh:
        raise RuntimeError("could not identify the fresh session before /resume")
    if d.fresh_session_id and fresh != d.fresh_session_id:
        raise RuntimeError(f"session changed before /resume: {fresh} != {d.fresh_session_id}")
    before = d.read_full()
    if transcript_has_marker(before, RESUME_HISTORY_MARKER):
        raise RuntimeError("the fresh /new session still shows the previous session's history")

    d.send_line("/resume")
    d.wait_visible(has_resume_picker, 15, "/resume session picker")
    cap("picker")
    d.send_keys("enter")
    # Restored history is checked against the full unwrapped transcript/scrollback, so a
    # prompt wrapped at a narrow width or scrolled above the viewport still passes.
    d.wait_full(
        lambda s: has_resumed_session_history(s, RESUME_HISTORY_MARKER),
        timeout_s,
        "restored prior-session history",
    )
    # Save the restored screen and the deep history before the /status identity query.
    cap("restored")
    cap("history", full=True)
    restored = d.session_id()
    if not d.prior_session_id or not restored:
        raise RuntimeError("could not verify the restored session identity")
    if restored != d.prior_session_id:
        raise RuntimeError(f"/resume restored {restored}, expected {d.prior_session_id}")
    if restored == fresh:
        raise RuntimeError(f"/resume did not leave the fresh session {fresh}")
    return f"/resume restored {restored} with its full history"


def step_quit(d: Driver, cap: Capture, timeout_s: float) -> str:
    d.send_keys("ctrl+d")
    exit_code = d.wait_exit(10.0)
    cap("exited")
    if exit_code != 0:
        raise RuntimeError(f"mare exited with non-zero status {exit_code} on Ctrl+D")
    return "clean exit with code 0 on Ctrl+D"


STEPS: list[tuple[int, str, str, Callable[[Driver, Capture, float], str]]] = [
    (1, "startup", "Cold start in an untrusted project directory", step_startup),
    (2, "onboarding", "First-run onboarding view and dismissal", step_onboarding),
    (3, "empty_session_commands", "Common slash commands on an empty session", step_slash_commands),
    (4, "empty_side", "/side on an empty session", step_empty_side),
    (5, "first_prompt", "First prompt reading a project file", step_first_prompt),
    (6, "keybinding_ctrl_o", "Ctrl+O expand and second press collapse", step_ctrl_o),
    (7, "keybinding_ctrl_t", "Ctrl+T transcript overlay and Esc return", step_ctrl_t),
    (8, "keybinding_shift_tab", "Shift+Tab preset picker in untrusted folder", step_shift_tab),
    (9, "side_after_turn", "/side after a completed turn", step_side_after_turn),
    (10, "permission_prompt", "Permission approval dialog on write in read-only mode", step_permission_prompt),
    (11, "subagent", "Subagent delegation turn", step_subagent),
    (12, "new_session", "/new clears screen and restores welcome banner", step_new),
    (13, "resume_session", "/resume session picker and restore", step_resume),
    (14, "quit", "Clean quit with Ctrl+D", step_quit),
]


def run_exploratory(args: argparse.Namespace) -> int:
    mare_bin = Path(args.mare).resolve()
    if not mare_bin.is_file():
        print(f"error: mare binary not found at {mare_bin}", file=sys.stderr)
        return 2

    if os.environ.get("HERDR_ENV") != "1" or not shutil.which("herdr"):
        print("skipped: run inside a herdr pane (HERDR_ENV=1) with herdr on PATH")
        return 0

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

    argv, _env = build_wrapper_and_env(home, mare_bin, args.model, api_key, args.faux, [], project)
    timeout_s = float(args.timeout)
    records: list[StepRecord] = []
    driver: HerdrDriver | None = None
    pane: str | None = None
    cols = rows = 0

    def record_step(
        idx: int,
        name: str,
        description: str,
        fn: Callable[[Driver, Capture, float], str],
    ) -> None:
        assert driver is not None
        t0 = time.monotonic()
        ok = True
        note = ""
        saved: list[str] = []

        def capture(label: str = "", *, full: bool = False) -> str:
            assert driver is not None
            suffix = f"_{label}" if label else ""
            if full:
                suffix += "_full"
            fname = f"{idx:02d}_{name}{suffix}.txt"
            screen_txt = redact(driver.read_full() if full else driver.read_visible(), api_key)
            (cap_dir / fname).write_text(screen_txt, encoding="utf-8")
            saved.append(fname)
            return fname

        try:
            res = fn(driver, capture, timeout_s)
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
        split = tui_e2e.herdr_json(
            "pane", "split", "--current", "--direction", "right", "--cwd", str(project), "--no-focus"
        )
        pane = split["result"]["pane"]["pane_id"]
        cols, rows = pane_size(pane)
        tui_e2e.herdr("pane", "run", pane, str(argv[0]))
        driver = HerdrDriver(pane, home, project)
        for idx, name, description, fn in STEPS:
            record_step(idx, name, description, fn)
    finally:
        if driver is not None:
            driver.close()
        elif pane is not None:
            tui_e2e.herdr("pane", "close", pane, check=False)
        shutil.rmtree(work_root, ignore_errors=True)

    metadata: dict[str, object] = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mare_version": mare_version,
        "model": "faux/echo" if args.faux else args.model,
        "cols": cols,
        "rows": rows,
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
        description="Drive a candidate mare binary through a herdr pane along the first-time user exploratory path."
    )
    parser.add_argument("--mare", default=str(DEFAULT_MARE), help="Path to the candidate mare binary")
    parser.add_argument("--model", default=DEFAULT_MODEL, help="Real model ID to use (default: %(default)s)")
    parser.add_argument("--out", default="prerelease-explore-out", help="Directory to store captures and review prompt")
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
