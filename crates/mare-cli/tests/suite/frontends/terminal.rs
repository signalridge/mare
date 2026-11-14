//! Real process regressions for terminal.
use super::*;

#[cfg(unix)]
#[test]
fn theme_pty_preview_cancel_and_persistence() {
    python_helper("themes_pty.py");
}

/// Kitty keyboard query-first with one pop, zero bytes while idle, hostile tool output filtered
/// (real PTY; SPEC §6.4.1, §6.5, §8.1).
#[cfg(unix)]
#[test]
fn terminal_kitty_idle_and_hostile_output_under_a_pty() {
    python_helper("pty_terminal.py");
}
