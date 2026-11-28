#!/usr/bin/env python3
"""Unit tests for scripts/prerelease_explore.py."""

import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import prerelease_explore as pe  # noqa: E402


class TestPrereleaseExplore(unittest.TestCase):
    def test_simple_screen_handles_cursor_clear_and_alt_screen(self) -> None:
        scr = pe.SimpleScreen(40, 6)
        scr.feed(b"hello world\r\nsecond line")
        self.assertIn("hello world", scr.render())
        self.assertIn("second line", scr.render())

        # Enter alternate screen, draw overlay, then leave alternate screen.
        scr.feed(b"\x1b[?1049hTranscript overlay\x1b[?1049l")
        rendered = scr.render()
        self.assertIn("hello world", rendered)
        self.assertNotIn("Transcript overlay", rendered)

        # Erase display clears prior content.
        scr.feed(b"\x1b[2J\x1b[Hfresh welcome")
        self.assertEqual(scr.render().strip(), "fresh welcome")

    def test_simple_screen_handles_split_utf8_and_wide_chars(self) -> None:
        scr = pe.SimpleScreen(40, 4)
        # Split a 3-byte UTF-8 box-drawing character across two feed() chunks.
        box = "╭".encode("utf-8")
        self.assertEqual(len(box), 3)
        scr.feed(box[:2])
        scr.feed(box[2:])
        self.assertEqual(scr.render().strip(), "╭")
        self.assertNotIn("\ufffd", scr.render())
        self.assertEqual(scr.col, 1)

        # Wide CJK characters advance the cursor by 2 columns each (3*2 + 3*1 = 9).
        scr2 = pe.SimpleScreen(40, 4)
        scr2.feed("日本語abc".encode("utf-8"))
        self.assertEqual(scr2.col, 9)
        self.assertEqual(scr2.render().strip(), "日本語abc")

        # Overwriting the trailing cell of a wide character clears its pair cleanly.
        scr2.feed(b"\x1b[1;2HX")
        self.assertEqual(scr2.render().rstrip("\n"), " X本語abc")

        # Combining mark does not advance the cursor column.
        scr3 = pe.SimpleScreen(40, 4)
        scr3.feed("e\u0301a".encode("utf-8"))
        self.assertEqual(scr3.col, 2)
        self.assertEqual(scr3.render().strip(), "e\u0301a")

    def test_simple_screen_handles_insert_lines_and_scroll_region_commit(self) -> None:
        scr = pe.SimpleScreen(20, 8)
        scr.feed(b"one\r\ntwo\r\nanswer\r\nPROMPT\r\nSTATUS")

        # Mare moves the live area down before committing transcript rows, then constrains
        # scrolling to the commit region so the prompt and status stay visible below it.
        scr.feed(b"\x1b[4;1H\x1b[2L\x1b[1;5r\x1b[5;1H\r\n")

        rows = scr.render().splitlines()
        self.assertEqual(rows[:5], ["two", "answer", "", "", ""])
        self.assertEqual(rows[5:7], ["PROMPT", "STATUS"])

    def test_wait_exit_checks_real_process_status(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok_drv = pe.PtyDriver([sys.executable, "-c", "print('bye')"], Path(tmp), dict(os.environ), 40, 10)
            try:
                self.assertEqual(ok_drv.wait_exit(5.0), 0)
            finally:
                ok_drv.close()

            fail_drv = pe.PtyDriver([sys.executable, "-c", "import sys; sys.exit(3)"], Path(tmp), dict(os.environ), 40, 10)
            try:
                self.assertEqual(fail_drv.wait_exit(5.0), 3)
            finally:
                fail_drv.close()

    def test_screen_is_busy_detects_active_turn_markers(self) -> None:
        self.assertTrue(pe.screen_is_busy("● Responding… (2s · Esc to interrupt)"))
        self.assertTrue(pe.screen_is_busy("Thinking…"))
        self.assertFalse(pe.screen_is_busy("Read README.md\n● Summary sentence.\n❯ "))

    def test_checklist_predicates_require_model_picker_and_restored_history(self) -> None:
        marker = "Start a general subagent to reply with one sentence and wait for it."
        self.assertTrue(pe.has_model_picker("╭ Select model (current: none) ╮"))
        self.assertFalse(pe.has_model_picker("Model changed to faux/model"))
        self.assertTrue(pe.has_resume_picker("╭ Resume session ╮"))
        self.assertFalse(pe.has_resume_picker("Screen changed after /resume"))
        self.assertTrue(pe.has_resumed_session_history(f"{marker}\n❯ ", marker))
        self.assertFalse(pe.has_resumed_session_history(f"Resume session\n{marker}", marker))
        self.assertFalse(pe.has_resumed_session_history("Welcome to Mare", marker))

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
            self.assertIn("Claude Code, Codex, and Kimi Code", text)
            self.assertIn("01_startup.txt", text)
            self.assertIn("FAIL", text)


if __name__ == "__main__":
    unittest.main()
