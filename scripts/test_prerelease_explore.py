#!/usr/bin/env python3
"""Unit tests for scripts/prerelease_explore.py."""

import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import prerelease_explore as pe  # noqa: E402


class FakeDriver:
    """In-memory stand-in for the herdr driver used by the step-level regressions."""

    def __init__(
        self,
        visible: str,
        full: str | None = None,
        restore_history: bool = True,
        restored_visible: str = "❯ ",
        restored_full: str | None = None,
        new_clears_history: bool = True,
        session: str = "ses_fresh",
        new_session: str = "ses_fresh",
        restored_session: str | None = None,
        picker: bool = True,
        read_tool: bool = True,
        read_failed: bool = False,
        read_reply: str = "Read README.md successfully.",
        read_body: str = "  └ Read README.md",
        card_in_full_only: bool = False,
        subagent: bool = True,
        subagent_result: dict | None = None,
        subagent_wait_result: dict | None = None,
        subagent_outcomes: list[tuple[str, dict | None]] | None = None,
        message_mark: int = 0,
        approval: bool = True,
        write_file: bool = True,
        ctrl_o: bool = True,
    ) -> None:
        self.visible_text = visible
        self.full_text = visible if full is None else full
        self.restore_history = restore_history
        self.restored_visible = restored_visible
        self.restored_full = restored_full
        self.new_clears_history = new_clears_history
        self.session = session
        self.new_session = new_session
        self.restored_session = restored_session
        self.prior_session_id = "ses_prior"
        self.fresh_session_id = ""
        self.picker = picker
        self.read_tool = read_tool
        self.read_failed = read_failed
        self.read_reply = read_reply
        self.read_body = read_body
        self.card_in_full_only = card_in_full_only
        self.subagent = subagent
        self.subagent_wait_result = subagent_wait_result
        self.subagent_outcomes = subagent_outcomes
        self.message_mark = message_mark
        self.subagent_since: int | None = None
        self.approval = approval
        self.write_file = write_file
        self.ctrl_o = ctrl_o
        self.expanded = False
        self.tool_results = {
            "read": (
                {
                    "role": "tool_result",
                    "tool_call_id": "read-1",
                    "is_error": read_failed,
                    "content": "failed to read README.md" if read_failed else "README.md",
                }
                if read_tool
                else None
            ),
            "subagent": (
                subagent_result
                if subagent_result is not None
                else {
                    "role": "tool_result",
                    "tool_call_id": "subagent-1",
                    "is_error": False,
                    "details": {"status": "completed"},
                    "content": "child finished",
                }
                if subagent
                else None
            ),
        }
        self._tmp = tempfile.TemporaryDirectory(prefix="pe-fake-")
        self.work = Path(self._tmp.name)
        self.calls: list[tuple[str, str]] = []
        self.exit_status = 0

    def read_full(self) -> str:
        return self.full_text

    def read_visible(self) -> str:
        return self.visible_text

    def state(self) -> str:
        return "idle"

    def alive(self) -> bool:
        return True

    def wait_agent_ready(self, timeout_s: float) -> None:
        self.calls.append(("wait_agent_ready", "mare"))

    def session_id(self) -> str:
        return self.session

    def tool_result(self, tool: str, path: str | None = None) -> dict | None:
        return self.tool_results.get(tool)

    def wait_tool_result(self, tool: str, path: str | None, timeout_s: float, what: str) -> dict:
        result = self.tool_result(tool, path)
        if result is None:
            raise TimeoutError(what)
        return result

    def message_count(self) -> int:
        return self.message_mark

    def subagent_outcome(self, since: int = 0) -> tuple[str, dict | None] | None:
        self.subagent_since = since
        if self.subagent_outcomes is not None:
            if self.subagent_outcomes:
                return self.subagent_outcomes.pop(0)
            return ("running", None)
        result = self.tool_results.get("subagent")
        if result is None:
            return None
        details = result.get("details") if isinstance(result.get("details"), dict) else {}
        status = details.get("status")
        failure = ("failed", "cancelled", "interrupted", "timeout", "error")
        if result.get("is_error") or status in failure:
            return ("failed", result)
        if status == "completed":
            return ("completed", result)
        if status != "running":
            return ("failed", result)
        wait = self.subagent_wait_result
        if wait is None:
            return ("running", None)
        wait_details = wait.get("details") if isinstance(wait.get("details"), dict) else {}
        wait_status = wait_details.get("status")
        if wait.get("is_error") or wait_status in failure:
            return ("failed", wait)
        if wait_status == "completed":
            return ("completed", wait)
        return ("running", None)

    def send_line(self, line: str) -> None:
        self.calls.append(("send_line", line))
        if line == "/help":
            self.visible_text = "╭─ Help ─╮\nCommands"
        elif line == "/status":
            self.visible_text = f"╭─ Status ─╮\nsession     {self.session}"
        elif line == "/usage":
            self.visible_text = "╭─ Usage ─╮\nrequests 0"
        elif line == "/model":
            self.visible_text = "╭ Select model (current: none) ╮"
        elif line == "/resume":
            self.visible_text = "╭ Resume session ╮"
        elif line == "/new":
            self.visible_text = "mare v0.0 /model"
            self.session = self.new_session
            if self.new_clears_history:
                self.full_text = self.visible_text
        elif "Inspect README.md" in line:
            if self.read_tool:
                body = "  └ Read README.md (failed)" if self.read_failed else self.read_body
                self.visible_text = f"● Read 1 file\n{body}\n\n● {self.read_reply}"
                self.full_text = (
                    self.visible_text
                    if not self.card_in_full_only
                    else f"● Read 1 file\n{body}\n\n● {self.read_reply}"
                )
                if self.card_in_full_only:
                    self.visible_text = f"● {self.read_reply}"
            else:
                self.visible_text = "● Post-turn side reply ok."
        elif "Use the write tool" in line:
            if self.approval:
                self.visible_text = "╭─ Allow write? draft.txt ─╮\nAllow once\nDeny"
            else:
                self.visible_text = "● wrote without asking"
        elif line == pe.RESUME_HISTORY_MARKER:
            if self.subagent:
                result = self.tool_results.get("subagent") or {}
                body = str(result.get("content") or "(no output)")
                self.visible_text = f"● Subagent(summarize readme)\n  ⎿  {body}"
            else:
                self.visible_text = f"● echo: {line}"
        elif line.startswith("/side"):
            self.visible_text = "SIDE · Esc / /side back\n● side reply"
        else:
            self.visible_text = f"reply to {line}"

    def send_keys(self, key: str) -> None:
        self.calls.append(("send_keys", key))
        if key == "esc":
            self.visible_text = "back"
        elif key == "enter" and "Resume session" in self.visible_text:
            # The restored history lives in the full transcript, not the visible viewport.
            self.visible_text = self.restored_visible
            self.session = self.restored_session or self.prior_session_id
            if self.restore_history:
                self.full_text = (
                    self.restored_full
                    if self.restored_full is not None
                    else f"prior turn\n{pe.RESUME_HISTORY_MARKER}\n❯ "
                )
        elif key == "y" and "Allow write?" in self.visible_text:
            if self.write_file:
                (self.work / "draft.txt").write_text("hello\n", encoding="utf-8")
            self.visible_text = "● wrote draft.txt"
        elif key == "ctrl+o" and self.ctrl_o:
            self.expanded = not self.expanded
            if self.expanded:
                self.visible_text = "● Read README.md\n  ⎿  Read 30 lines"
            else:
                self.visible_text = "● Read 1 file\n  └ Read README.md"
        elif key == "shift+tab" and self.picker:
            self.visible_text = "╭─ Permissions (untrusted folder) ─╮\nREAD  read-only\nAUTO  auto\nFULL  full-access"

    def wait_visible(self, pred, timeout_s: float, what: str) -> str:
        self.calls.append(("wait_visible", what))
        if not pred(self.visible_text):
            raise TimeoutError(what)
        return self.visible_text

    def wait_full(self, pred, timeout_s: float, what: str) -> str:
        self.calls.append(("wait_full", what))
        if not pred(self.full_text):
            raise TimeoutError(what)
        return self.full_text

    def wait_until_idle(
        self,
        timeout_s: float,
        what: str,
        *,
        require_change_from: str | None = None,
        extra_pred=None,
        settle_s: float = 0.6,
    ) -> str:
        self.calls.append(("wait_until_idle", what))
        if require_change_from is not None and self.visible_text == require_change_from:
            raise TimeoutError(what)
        if extra_pred is not None and not extra_pred(self.visible_text):
            raise TimeoutError(what)
        return self.visible_text

    def wait_output(self, needle: str, timeout_s: float) -> None:
        if needle not in self.full_text:
            raise TimeoutError(needle)

    def wait_exit(self, timeout_s: float) -> int:
        return self.exit_status


def capture(label: str = "", *, full: bool = False) -> str:
    return f"capture{label}{'_full' if full else ''}"


class TestPrereleaseExplore(unittest.TestCase):
    def write_session(
        self,
        home: Path,
        entries: list[dict],
        *,
        name: str = "session.jsonl",
        session_id: str = "ses_main",
        parent: str | None = None,
    ) -> Path:
        session = home / "state" / "sessions" / "project" / name
        session.parent.mkdir(parents=True, exist_ok=True)
        header = {"type": "session", "session_id": session_id, "cwd": str(home), "version": 1}
        if parent:
            header["parent_session_id"] = parent
        session.write_text(
            "\n".join(json.dumps(entry) for entry in [header, *entries]) + "\n",
            encoding="utf-8",
        )
        return session

    def test_predicates_require_model_picker_and_resume_picker(self) -> None:
        self.assertTrue(pe.has_model_picker("╭ Select model (current: none) ╮"))
        self.assertFalse(pe.has_model_picker("Model changed to faux/model"))
        self.assertTrue(pe.has_resume_picker("╭ Resume session ╮"))
        self.assertFalse(pe.has_resume_picker("Screen changed after /resume"))

    def test_resumed_history_handles_application_wrapping_and_offscreen_transcript(self) -> None:
        marker = pe.RESUME_HISTORY_MARKER
        # Mare applies its own two-cell indent and word wrap; the prompt is never one row.
        wrapped_app = "❯ Start a general subagent to reply with one sentence and\n  wait for it.\n❯ "
        self.assertTrue(pe.transcript_has_marker(wrapped_app, marker))
        self.assertTrue(pe.has_resumed_session_history(wrapped_app, marker))
        # A 60-column soft wrap splits the same sentence without the prompt indent.
        wrapped_60 = "Start a general subagent to reply with one sentence\nand wait for it.\n❯ "
        self.assertTrue(pe.has_resumed_session_history(wrapped_60, marker))
        # Scrolled above the viewport: only the full transcript still holds it.
        offscreen = ("old output\n" * 400) + marker + "\n❯ "
        self.assertTrue(pe.has_resumed_session_history(offscreen, marker))
        # A picker title showing the same text is not committed history.
        self.assertFalse(pe.has_resumed_session_history(f"Resume session\n{marker}", marker))
        self.assertFalse(pe.has_resumed_session_history("Welcome to Mare", marker))

    def test_slash_commands_step_requires_the_model_picker_predicate(self) -> None:
        driver = FakeDriver("welcome")
        seen: list[str] = []
        real = pe.has_model_picker

        def spy(text: str) -> bool:
            seen.append(text)
            return real(text)

        with mock.patch.object(pe, "has_model_picker", spy):
            note = pe.step_slash_commands(driver, capture, 5.0)

        self.assertIn("/model", note)
        self.assertIn(("send_line", "/model"), driver.calls)
        self.assertTrue(any(pe.MODEL_PICKER_MARKER in text for text in seen), "step must wait for the real picker")

    def test_resume_step_requires_full_transcript_history_predicate(self) -> None:
        driver = FakeDriver("welcome", full="fresh session without prior turns")
        seen: list[str] = []
        real = pe.has_resumed_session_history

        def spy(text: str, marker: str) -> bool:
            seen.append(text)
            return real(text, marker)

        with mock.patch.object(pe, "has_resumed_session_history", spy):
            note = pe.step_resume(driver, capture, 5.0)

        self.assertIn("full history", note)
        self.assertTrue(seen, "step must check the restored history predicate")
        self.assertIn(("wait_full", "restored prior-session history"), driver.calls)

    def test_resume_step_rejects_a_fresh_session_that_still_shows_old_history(self) -> None:
        driver = FakeDriver("welcome", full=f"stale turn\n{pe.RESUME_HISTORY_MARKER}\n❯ ")
        with self.assertRaises(RuntimeError):
            pe.step_resume(driver, capture, 5.0)
        self.assertNotIn(("send_line", "/resume"), driver.calls)

    def test_resume_step_fails_when_restored_history_is_missing(self) -> None:
        driver = FakeDriver("welcome", full="fresh session", restore_history=False)
        # A restored-looking screen without the prompt in the full transcript must not pass.
        with self.assertRaises(TimeoutError):
            pe.step_resume(driver, capture, 0.2)

    def test_resume_step_accepts_history_wrapped_at_60_columns_and_offscreen(self) -> None:
        # A 60-column viewport wraps the 66-character prompt with Mare's two-cell indent,
        # so the visible screen never contains it contiguously.
        wrapped_visible = "❯ Start a general subagent to reply with one sentence and\n  wait for it.\n❯ "
        self.assertTrue(pe.transcript_has_marker(wrapped_visible, pe.RESUME_HISTORY_MARKER))
        restored = wrapped_visible + "\n".join(f"assistant output {i}" for i in range(200)) + "\n❯ "
        driver = FakeDriver(
            "welcome",
            full="fresh session after /new",
            restored_visible=wrapped_visible,
            restored_full=restored,
        )
        note = pe.step_resume(driver, capture, 5.0)
        self.assertIn("full history", note)
        self.assertIn(("wait_full", "restored prior-session history"), driver.calls)

    def test_new_then_resume_requires_old_history_and_a_deep_tail(self) -> None:
        wrapped = "❯ Start a general subagent to reply with one sentence and\n  wait for it.\n"
        tail = "\n".join(f"assistant output {i}" for i in range(200))
        old_history = wrapped + tail + "\n❯ "
        driver = FakeDriver(
            "conversation",
            full=old_history,
            restored_visible=wrapped,
            restored_full=old_history,
            session="ses_prior",
            new_session="ses_fresh",
        )

        new_note = pe.step_new(driver, capture, 5.0)
        self.assertIn("cleared", new_note)
        self.assertNotIn(pe.RESUME_HISTORY_MARKER, driver.full_text)

        resume_note = pe.step_resume(driver, capture, 5.0)
        self.assertIn("full history", resume_note)
        self.assertIn(("send_line", "/new"), driver.calls)
        self.assertIn(("send_line", "/resume"), driver.calls)

    def test_new_step_rejects_a_fresh_session_that_kept_old_history(self) -> None:
        driver = FakeDriver(
            "conversation",
            full=f"old turn\n{pe.RESUME_HISTORY_MARKER}\n❯ ",
            new_clears_history=False,
            session="ses_prior",
            new_session="ses_fresh",
        )
        with self.assertRaises(RuntimeError):
            pe.step_new(driver, capture, 5.0)
        self.assertIn(("send_line", "/new"), driver.calls)

    def test_new_step_requires_old_history_before_the_switch(self) -> None:
        driver = FakeDriver("welcome", full="fresh session", session="ses_prior", new_session="ses_fresh")
        with self.assertRaises(RuntimeError):
            pe.step_new(driver, capture, 5.0)
        self.assertNotIn(("send_line", "/new"), driver.calls)

    def test_startup_waits_for_herdr_state_reporting(self) -> None:
        driver = FakeDriver("╰ welcome")
        pe.step_startup(driver, capture, 5.0)
        self.assertIn(("wait_agent_ready", "mare"), driver.calls)

    def test_wait_agent_ready_reuses_tui_e2e_wait_state(self) -> None:
        driver = pe.HerdrDriver("w1:p1", Path("/tmp"), Path("/tmp"))
        with mock.patch.object(pe.tui_e2e, "wait_state") as wait:
            driver.wait_agent_ready(5.0)
        wait.assert_called_once_with("w1:p1", pe.AGENT_READY_STATES, 5.0)

    def test_shift_tab_step_requires_the_permission_picker(self) -> None:
        with self.assertRaises(TimeoutError):
            pe.step_shift_tab(FakeDriver("welcome", picker=False), capture, 0.2)

    def test_first_prompt_step_requires_the_read_tool_result(self) -> None:
        with self.assertRaises(TimeoutError):
            pe.step_first_prompt(FakeDriver("welcome", read_tool=False), capture, 0.2)

    def test_first_prompt_step_accepts_different_natural_language_replies(self) -> None:
        for reply in ("The README documents a sample project.", "It lists thirty documentation lines."):
            driver = FakeDriver("welcome", read_reply=reply)
            note = pe.step_first_prompt(driver, capture, 5.0)
            self.assertIn("successful Read README.md", note)

    def test_first_prompt_step_rejects_a_failed_read_tool_result(self) -> None:
        with self.assertRaises(RuntimeError):
            pe.step_first_prompt(FakeDriver("welcome", read_failed=True), capture, 5.0)

    def test_read_tool_card_accepts_relative_absolute_and_grouped_cards(self) -> None:
        cards = (
            "  └ Read README.md",
            "  └ Read ./README.md",
            "  └ Read /tmp/project/README.md",
            "  └ Read LICENSE, README.md",
            "  └ List src\n    Read README.md",
            "  └ List .\n    Read README.md",
        )
        for body in cards:
            self.assertTrue(pe.read_tool_card(f"● Read 1 file\n{body}"), body)
        self.assertTrue(
            pe.read_tool_card("● Read 1 file, listed 1 directory\n  └ List .\n    Read README.md"),
            "actual multi-line grouped read card",
        )
        self.assertTrue(
            pe.read_tool_card("● Read 1 file, listed 1 directory\n  `- List .\n    Read README.md"),
            "ASCII grouped read card",
        )
        self.assertFalse(pe.read_tool_card("● Read 1 file\n  └ Read README.md (failed)"))
        self.assertFalse(pe.read_tool_card("● Read 1 file\n  └ Read other.md"))
        self.assertFalse(
            pe.read_tool_card("● Read 1 file, searched 1 pattern\n  └ Search Read README.md"),
            "a search label mentioning README.md is not a read",
        )

    def test_first_prompt_step_accepts_relative_absolute_and_grouped_cards(self) -> None:
        for body in (
            "  └ Read ./README.md",
            "  └ Read /tmp/project/README.md",
            "  └ List src\n    Read README.md",
            "  └ List .\n    Read README.md",
        ):
            note = pe.step_first_prompt(FakeDriver("welcome", read_body=body), capture, 5.0)
            self.assertIn("successful Read README.md", note)

    def test_first_prompt_step_accepts_card_outside_the_viewport(self) -> None:
        driver = FakeDriver("welcome", card_in_full_only=True)
        note = pe.step_first_prompt(driver, capture, 5.0)
        self.assertIn("successful Read README.md", note)

    def test_subagent_step_accepts_background_start_then_wait_completion(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_result={
                "is_error": False,
                "content": "started",
                "details": {"subagent_id": "ses_child", "status": "running"},
            },
            subagent_wait_result={
                "is_error": False,
                "content": "done",
                "details": {"subagent_id": "ses_child", "status": "completed"},
            },
        )
        note = pe.step_subagent(driver, capture, 5.0)
        self.assertIn("successfully", note)

    def test_subagent_step_scopes_outcome_to_this_turn(self) -> None:
        driver = FakeDriver("welcome", message_mark=7)
        pe.step_subagent(driver, capture, 5.0)
        self.assertEqual(driver.subagent_since, 7)

    def test_subagent_step_polls_until_the_current_call_completes(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_outcomes=[
                ("running", None),
                ("completed", {"content": "done", "details": {"status": "completed"}}),
            ],
        )
        note = pe.step_subagent(driver, capture, 5.0)
        self.assertIn("successfully", note)

    def test_subagent_step_times_out_while_still_running(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_result={
                "is_error": False,
                "content": "started",
                "details": {"subagent_id": "ses_child", "status": "running"},
            },
        )
        with self.assertRaises(TimeoutError):
            pe.step_subagent(driver, capture, 0.3)

    def test_ctrl_o_step_requires_real_tool_expansion(self) -> None:
        driver = FakeDriver("● Read 1 file\n  └ Read README.md", ctrl_o=False)
        with self.assertRaises(TimeoutError):
            pe.step_ctrl_o(driver, capture, 0.2)

    def test_ctrl_o_step_accepts_real_tool_expansion(self) -> None:
        note = pe.step_ctrl_o(FakeDriver("● Read 1 file\n  └ Read README.md"), capture, 5.0)
        self.assertIn("expanded", note)

    def test_subagent_step_requires_a_real_subagent_call(self) -> None:
        with self.assertRaises(TimeoutError):
            pe.step_subagent(FakeDriver("welcome", subagent=False), capture, 0.2)

    def test_subagent_step_accepts_a_real_subagent_call(self) -> None:
        note = pe.step_subagent(FakeDriver("welcome", subagent=True), capture, 5.0)
        self.assertIn("subagent", note)

    def test_subagent_step_accepts_agent_card_label(self) -> None:
        driver = FakeDriver("welcome", subagent=True)
        orig = driver.send_line

        def patched_send(line: str) -> None:
            orig(line)
            if line == pe.RESUME_HISTORY_MARKER:
                driver.visible_text = "✓ Agent summarize readme [general] · 154 tokens · 0s\n\n● Subagent completed cleanly."

        driver.send_line = patched_send  # type: ignore[method-assign]
        note = pe.step_subagent(driver, capture, 5.0)
        self.assertIn("subagent", note)

    def test_subagent_step_rejects_a_start_failure(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_result={"is_error": True, "content": "failed to start subagent: boom", "details": {}},
        )
        with self.assertRaises(RuntimeError):
            pe.step_subagent(driver, capture, 5.0)

    def test_subagent_step_rejects_an_execution_failure(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_result={"is_error": True, "content": "model error", "details": {"status": "failed"}},
        )
        with self.assertRaises(RuntimeError):
            pe.step_subagent(driver, capture, 5.0)

    def test_subagent_step_rejects_a_still_running_subagent(self) -> None:
        driver = FakeDriver(
            "welcome",
            subagent_result={
                "is_error": False,
                "content": "Subagent ses_child is still running (wait interrupted).",
                "details": {"status": "timeout"},
            },
        )
        with self.assertRaises(RuntimeError):
            pe.step_subagent(driver, capture, 5.0)

    def test_permission_step_requires_approval_and_writes_the_file(self) -> None:
        driver = FakeDriver("welcome")
        note = pe.step_permission_prompt(driver, capture, 5.0)
        self.assertIn("draft.txt", note)
        self.assertEqual((driver.work / "draft.txt").read_text(encoding="utf-8"), "hello\n")

    def test_permission_step_fails_without_a_write_approval(self) -> None:
        with self.assertRaises(TimeoutError):
            pe.step_permission_prompt(FakeDriver("welcome", approval=False), capture, 0.2)

    def test_permission_step_fails_when_the_approved_write_did_not_happen(self) -> None:
        with self.assertRaises(RuntimeError):
            pe.step_permission_prompt(FakeDriver("welcome", write_file=False), capture, 5.0)

    def test_new_step_requires_a_different_session(self) -> None:
        driver = FakeDriver(
            "conversation",
            full=f"old\n{pe.RESUME_HISTORY_MARKER}\n❯ ",
            session="ses_same",
            new_session="ses_same",
        )
        with self.assertRaises(RuntimeError):
            pe.step_new(driver, capture, 5.0)

    def test_resume_step_requires_the_original_session_identity(self) -> None:
        driver = FakeDriver("welcome", full="fresh session", restored_session="ses_wrong")
        with self.assertRaises(RuntimeError):
            pe.step_resume(driver, capture, 5.0)

    def test_parse_status_session_reads_the_overlay_id_prefix(self) -> None:
        screen = "╭─ Status ─╮\nsession     01a22b87-d76b-71f8-80e0-70faf7e11…\n╰─"
        self.assertEqual(pe.parse_status_session(screen), "01a22b87-d76b-71f8-80e0-70faf7e11")
        self.assertEqual(pe.parse_status_session("session     —"), "")

    def test_session_id_prefers_herdr_agent_session(self) -> None:
        driver = pe.HerdrDriver("w1:p1", Path("/tmp"), Path("/tmp"))
        info = {"agent_session": {"value": "ses_herdr"}}
        with mock.patch.object(pe.tui_e2e, "pane_info", return_value=info):
            self.assertEqual(driver.session_id(), "ses_herdr")

    def test_wait_until_idle_starts_settle_when_state_turns_idle_without_a_frame_change(self) -> None:
        class TimingDriver:
            def __init__(self) -> None:
                self.states = ["working", "idle", "idle", "idle"]
                self.text = "final frame"
                self.poll = 0

            def read_visible(self) -> str:
                return self.text

            def state(self) -> str:
                value = self.states[min(self.poll, len(self.states) - 1)]
                self.poll += 1
                return value

            def alive(self) -> bool:
                return True

        out = pe.HerdrDriver.wait_until_idle(TimingDriver(), 2.0, "idle after static frame", settle_s=0.05)
        self.assertEqual(out, "final frame")

    def test_wait_full_reads_history_even_before_the_agent_reports_idle(self) -> None:
        class BusyDriver:
            def read_full(self) -> str:
                return "restored marker"

            def state(self) -> str:
                return "working"

            def alive(self) -> bool:
                return True

        out = pe.HerdrDriver.wait_full(
            BusyDriver(), lambda s: "restored marker" in s, 1.0, "restored history"
        )
        self.assertEqual(out, "restored marker")

    def test_tool_result_reads_the_saved_session_transcript(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            entries = [
                {
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "tool_call", "id": "read-1", "name": "read", "arguments": {"path": "README.md"}}
                        ],
                    },
                },
                {
                    "type": "message",
                    "message": {
                        "role": "tool_result",
                        "tool_call_id": "read-1",
                        "is_error": False,
                        "content": "README.md",
                    },
                },
            ]
            self.write_session(home, entries)
            driver = pe.HerdrDriver("w1:p1", home, home)
            result = driver.tool_result("read", "README.md")
            self.assertIsNotNone(result)
            self.assertFalse(result["is_error"])

    def test_session_read_ignores_a_newer_child_transcript(self) -> None:
        def read_entries(content: str) -> list[dict]:
            return [
                {
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "tool_call", "id": "read-1", "name": "read", "arguments": {"path": "README.md"}}
                        ],
                    },
                },
                {
                    "type": "message",
                    "message": {
                        "role": "tool_result",
                        "tool_call_id": "read-1",
                        "is_error": False,
                        "content": content,
                    },
                },
            ]

        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            main = self.write_session(home, read_entries("main"), name="main.jsonl")
            child = self.write_session(
                home,
                read_entries("child"),
                name="child.jsonl",
                session_id="ses_child",
                parent="ses_main",
            )
            newer = main.stat().st_mtime + 10
            os.utime(child, (newer, newer))
            result = pe.HerdrDriver("w1:p1", home, home).tool_result("read", "README.md")
            self.assertIsNotNone(result)
            self.assertEqual(result["content"], "main")

    def test_subagent_outcome_supports_background_start_then_wait(self) -> None:
        entries = [
            {
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "tool_call", "id": "s1", "name": "subagent", "arguments": {}}],
                },
            },
            {
                "type": "message",
                "message": {
                    "role": "tool_result",
                    "tool_call_id": "s1",
                    "is_error": False,
                    "content": "started",
                    "details": {"subagent_id": "ses_child", "status": "running"},
                },
            },
            {
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_call", "id": "w1", "name": "subagent_wait", "arguments": {"id": "ses_child"}}
                    ],
                },
            },
            {
                "type": "message",
                "message": {
                    "role": "tool_result",
                    "tool_call_id": "w1",
                    "is_error": False,
                    "content": "done",
                    "details": {"subagent_id": "ses_child", "status": "completed"},
                },
            },
        ]
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            self.write_session(home, entries)
            state, result = pe.HerdrDriver("w1:p1", home, home).subagent_outcome()
            self.assertEqual(state, "completed")
            self.assertEqual(result["details"]["status"], "completed")

    def test_subagent_outcome_supports_direct_blocking_and_reports_running_or_failure(self) -> None:
        def subagent_entries(details: dict, *, is_error: bool = False) -> list[dict]:
            return [
                {
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "tool_call", "id": "s1", "name": "subagent", "arguments": {}}],
                    },
                },
                {
                    "type": "message",
                    "message": {
                        "role": "tool_result",
                        "tool_call_id": "s1",
                        "is_error": is_error,
                        "content": "result",
                        "details": details,
                    },
                },
            ]

        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            self.write_session(home, subagent_entries({"subagent_id": "ses_child", "status": "completed"}))
            state, _ = pe.HerdrDriver("w1:p1", home, home).subagent_outcome()
            self.assertEqual(state, "completed")

            self.write_session(home, subagent_entries({"subagent_id": "ses_child", "status": "running"}))
            state, _ = pe.HerdrDriver("w1:p1", home, home).subagent_outcome()
            self.assertEqual(state, "running")

            self.write_session(home, subagent_entries({"subagent_id": "ses_child", "status": "failed"}, is_error=True))
            state, _ = pe.HerdrDriver("w1:p1", home, home).subagent_outcome()
            self.assertEqual(state, "failed")

    def test_subagent_outcome_scopes_to_the_current_turn(self) -> None:
        def user(text: str) -> dict:
            return {"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}}

        def subagent_call(call_id: str) -> dict:
            return {
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "tool_call", "id": call_id, "name": "subagent", "arguments": {}}],
                },
            }

        def subagent_result(call_id: str, status: str) -> dict:
            return {
                "type": "message",
                "message": {
                    "role": "tool_result",
                    "tool_call_id": call_id,
                    "is_error": False,
                    "content": status,
                    "details": {"subagent_id": f"ses_{call_id}", "status": status},
                },
            }

        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            old_turn = [
                user("old"),
                subagent_call("old"),
                subagent_result("old", "completed"),
                user("current"),
            ]
            self.write_session(home, old_turn)
            driver = pe.HerdrDriver("w1:p1", home, home)
            self.assertEqual(driver.subagent_outcome(0)[0], "completed")
            self.assertIsNone(driver.subagent_outcome(len(old_turn)))

            self.write_session(
                home,
                old_turn + [subagent_call("new"), subagent_result("new", "running")],
            )
            driver = pe.HerdrDriver("w1:p1", home, home)
            self.assertEqual(driver.subagent_outcome(len(old_turn))[0], "running")
            self.assertEqual(driver.subagent_outcome(0)[0], "running", "the latest call wins without a boundary")

            self.write_session(
                home,
                old_turn + [subagent_call("new"), subagent_result("new", "failed")],
            )
            driver = pe.HerdrDriver("w1:p1", home, home)
            self.assertEqual(driver.subagent_outcome(len(old_turn))[0], "failed")
            self.assertEqual(driver.subagent_outcome(0)[0], "failed", "the latest call wins without a boundary")

    def test_new_step_captures_welcome_before_the_identity_query(self) -> None:
        events: list[tuple] = []

        def cap(label: str = "", *, full: bool = False) -> str:
            events.append(("cap", label, full))
            return label

        old = f"old turn\n{pe.RESUME_HISTORY_MARKER}\n❯ "
        driver = FakeDriver("conversation", full=old, session="ses_prior", new_session="ses_fresh")
        original = driver.session_id

        def session_id() -> str:
            events.append(("session_id",))
            return original()

        driver.session_id = session_id
        pe.step_new(driver, cap, 5.0)
        welcome = events.index(("cap", "welcome", False))
        queries = [i for i, event in enumerate(events) if event[0] == "session_id"]
        self.assertGreater(welcome, queries[0])
        self.assertLess(welcome, queries[1])

    def test_resume_step_captures_history_before_the_identity_query(self) -> None:
        events: list[tuple] = []

        def cap(label: str = "", *, full: bool = False) -> str:
            events.append(("cap", label, full))
            return label

        full = f"old turn\n{pe.RESUME_HISTORY_MARKER}\n❯ "
        driver = FakeDriver("welcome", full="fresh session", restored_full=full)
        original = driver.session_id

        def session_id() -> str:
            events.append(("session_id",))
            return original()

        driver.session_id = session_id
        pe.step_resume(driver, cap, 5.0)
        restored = events.index(("cap", "restored", False))
        history = events.index(("cap", "history", True))
        queries = [i for i, event in enumerate(events) if event[0] == "session_id"]
        self.assertLess(restored, queries[-1])
        self.assertLess(history, queries[-1])

    def test_read_full_reads_deep_scrollback_instead_of_the_default_window(self) -> None:
        with mock.patch.object(pe.tui_e2e, "read", return_value="history") as read:
            driver = pe.HerdrDriver("w1:p1", Path("/tmp"), Path("/tmp"))
            self.assertEqual(driver.read_full(), "history")
        read.assert_called_once_with("w1:p1", "recent-unwrapped", lines=pe.SCROLLBACK_LINES)

    def test_pane_size_uses_the_live_layout(self) -> None:
        snapshot = {
            "result": {
                "snapshot": {
                    "layouts": [
                        {"panes": [{"pane_id": "w1:p1", "rect": {"width": 60, "height": 24}}]},
                    ]
                }
            }
        }
        with mock.patch.object(pe.tui_e2e, "herdr_json", return_value=snapshot):
            self.assertEqual(pe.pane_size("w1:p1"), (60, 24))

    def test_screen_is_busy_detects_active_turn_markers(self) -> None:
        self.assertTrue(pe.screen_is_busy("● Responding… (2s · Esc to interrupt)"))
        self.assertTrue(pe.screen_is_busy("Thinking…"))
        self.assertFalse(pe.screen_is_busy("Read README.md\n● Summary sentence.\n❯ "))

    def test_write_review_prompt_lists_multi_capture_steps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            records = [
                pe.StepRecord(
                    10,
                    "permission_prompt",
                    "Permission modal",
                    "10_permission_prompt_after.txt",
                    True,
                    1.0,
                    "captured open and after",
                    ["10_permission_prompt_open.txt", "10_permission_prompt_after.txt"],
                ),
            ]
            meta = {
                "timestamp_utc": "2026-11-28T00:00:00+00:00",
                "mare_version": "mare 1.0.1-rc",
                "model": "opencode-go/glm-5.3-flash",
                "cols": 110,
                "rows": 30,
            }
            prompt = pe.write_review_prompt(out, meta, records)
            text = prompt.read_text(encoding="utf-8")
            self.assertIn("captures/10_permission_prompt_open.txt", text)
            self.assertIn("captures/10_permission_prompt_after.txt", text)

    def test_redact_masks_api_key(self) -> None:
        self.assertEqual(pe.redact("Bearer sk-secret-123 failed", "sk-secret-123"), "Bearer [REDACTED] failed")
        self.assertEqual(pe.redact("no secret", ""), "no secret")

    def test_wrapper_stores_key_in_0600_file_and_not_argv(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "home"
            home.mkdir()
            mare_bin = Path(tmp) / "mare"
            mare_bin.write_text("#!/bin/sh\n", encoding="utf-8")

            argv, env = pe.build_wrapper_and_env(
                home, mare_bin, "opencode-go/glm-5.3-flash", "secret-token-xyz", faux=False, extra_args=[]
            )
            self.assertNotIn("secret-token-xyz", " ".join(argv))
            self.assertNotIn("secret-token-xyz", json.dumps(env))
            keyfile = home / "api.key"
            self.assertTrue(keyfile.is_file())
            self.assertEqual(stat.S_IMODE(os.stat(keyfile).st_mode), 0o600)
            self.assertEqual(keyfile.read_text(encoding="utf-8"), "secret-token-xyz")

            # The isolated config must load the same herdr status/session hooks as tui_e2e,
            # otherwise herdr never reports the mare agent and the driver sees it as exited.
            init_text = (home / "config" / "init.lua").read_text(encoding="utf-8")
            self.assertIn(pe.HERDR_INIT.read_text(encoding="utf-8").rstrip("\n"), init_text)
            self.assertIn("report-agent-session", init_text)

    def test_write_review_prompt_includes_checklist_and_steps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            records = [
                pe.StepRecord(1, "startup", "Cold start", "01_startup.txt", True, 0.4, "started"),
                pe.StepRecord(2, "empty_side", "/side on empty", "02_empty_side.txt", False, 1.2, "timeout"),
            ]
            meta = {
                "timestamp_utc": "2026-11-28T00:00:00+00:00",
                "mare_version": "mare 1.0.1-rc",
                "model": "opencode-go/glm-5.3-flash",
                "cols": 110,
                "rows": 30,
            }
            prompt = pe.write_review_prompt(out, meta, records)
            text = prompt.read_text(encoding="utf-8")
            self.assertIn("docs/prerelease-exploratory-checklist.md", text)
            self.assertIn("standard terminal coding-agent conventions", text)
            self.assertIn("01_startup.txt", text)
            self.assertIn("FAIL", text)

    def test_side_has_reply_handles_live_markdown_without_bullet_marker(self) -> None:
        live_capture = (
            "SIDE · Esc / /side back to return and discard · /side close to discard\n"
            "Parent: finished\n"
            "You: Quick hello from an empty session\n\n"
            "Hello! I am here in this side conversation.\n"
            "╭──────────────────────────────────────────────────────────────────────╮\n"
            "│ ❯ Ask mare anything…                                                 │\n"
            "╰──────────────────────────────────────────────────────────────────────╯\n"
        )
        self.assertTrue(pe.side_has_reply(live_capture, "Quick hello from an empty session"))

        pending_only = (
            "SIDE · Esc / /side back to return and discard · /side close to discard\n"
            "Parent: finished\n"
            "You: Quick hello from an empty\n"
            "session\n"
            "Thinking…\n"
            "╭──────────────────────────────────────────────────────────────────────╮\n"
        )
        self.assertFalse(pe.side_has_reply(pending_only, "Quick hello from an empty session"))
        self.assertFalse(pe.side_has_reply("no side banner here\nHello!", "Quick hello"))

        main_history_above_side = (
            "● Read 1 file\n"
            "● Summary above side banner.\n"
            "SIDE · Esc / /side back to return and discard · /side close to discard\n"
            "Parent: finished\n"
            "Ready for a side question\n"
            "╭──────────────────────────────────────────────────────────────────────╮\n"
        )
        self.assertFalse(pe.side_has_reply(main_history_above_side, "What file did we just read?"))


if __name__ == "__main__":
    unittest.main()
