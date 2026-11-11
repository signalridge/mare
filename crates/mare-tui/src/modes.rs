//! Terminal modes the TUI turns on, and handing the terminal back (SPEC §8.1 part two).
//!
//! - **Kitty keyboard protocol** is pushed only after the startup probe saw the terminal answer
//!   `CSI ? u`, and an ownership flag makes sure mare pops exactly the one entry it pushed,
//!   once (jcode `jcode-tui/src/tui/mod.rs:127-160`): an editor or a parent program may have
//!   pushed its own.
//! - **Handoff** (Ctrl+G external editor, Ctrl+Z): every mode mare set is turned off and our
//!   kitty entry popped before the other program runs; while it runs, an exit signal writes no
//!   reset sequences (they would pop the editor's own entry); coming back re-enters every mode
//!   (jcode `app/commands.rs:3265-3300`, Codex `tui/job_control.rs`).
//! - **Exit** resets what mare may have changed (jcode `docs/TERMINAL_CAPABILITIES.md` §5/§7):
//!   SGR, cursor visibility, alternate screen (only if mare is in it), mouse and paste modes,
//!   focus reporting, our kitty entry. Startup never pops blindly.
//! - **Crash leftovers**: a marker file per push (`kitty_marker`) lets the next start pop the
//!   entry a dead mare left on this terminal, and only that.
//! - **Hangup**: a closed terminal that sent no SIGHUP shows up as EOF / EIO on stdin, which ends
//!   the TUI like SIGHUP (no polling).
//!
//! Byte builders are pure (tests read them); the bytes go through the single write exit.

use std::sync::atomic::{AtomicBool, Ordering};

static KITTY_SUPPORTED: AtomicBool = AtomicBool::new(false);
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static HANDED_OFF: AtomicBool = AtomicBool::new(false);
static IN_ALT: AtomicBool = AtomicBool::new(false);
static MOUSE: AtomicBool = AtomicBool::new(false);

/// Mouse reporting for the live-area selection (SPEC §6.5): button presses, drags, releases
/// (1002) with SGR coordinates (1006). Off by default — mare doesn't take the mouse from the
/// terminal's own selection unless asked.
pub const MOUSE_ON: &[u8] = b"\x1b[?1002h\x1b[?1006h";
pub const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1002l";

pub const KITTY_PUSH: &[u8] = b"\x1b[>1u"; // DISAMBIGUATE_ESCAPE_CODES
pub const KITTY_POP: &[u8] = b"\x1b[<1u";
const MODES_ON: &[u8] = b"\x1b[?2004h\x1b[?1004h"; // bracketed paste, focus reporting

/// Bytes that turn mare's modes on (`kitty`: also push our keyboard flags).
pub fn enter_bytes(kitty: bool) -> Vec<u8> {
    let mut b = MODES_ON.to_vec();
    if kitty {
        b.extend_from_slice(KITTY_PUSH);
    }
    b
}

/// Bytes that hand the terminal back: our kitty entry (only if we pushed it), SGR, cursor,
/// alternate screen (only if we're in it), mouse, paste, focus.
pub fn leave_bytes(kitty_pushed: bool, in_alt: bool) -> Vec<u8> {
    let mut b = Vec::new();
    if kitty_pushed {
        b.extend_from_slice(KITTY_POP);
    }
    b.extend_from_slice(b"\x1b[0m\x1b[?25h");
    if in_alt {
        b.extend_from_slice(b"\x1b[?1049l");
    }
    b.extend_from_slice(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1004l");
    b
}

/// Startup: raw mode is the caller's; turn on paste + focus reporting.
pub fn enter() {
    HANDED_OFF.store(false, Ordering::SeqCst);
    crate::out::write_own(enter_bytes(false));
}

/// The probe found the kitty keyboard protocol: push our flags (once).
pub fn enable_kitty() {
    KITTY_SUPPORTED.store(true, Ordering::SeqCst);
    if !HANDED_OFF.load(Ordering::SeqCst) && !KITTY_PUSHED.swap(true, Ordering::SeqCst) {
        crate::out::write_own(crate::kitty_marker::push_bytes());
    }
}

pub fn kitty_active() -> bool {
    KITTY_PUSHED.load(Ordering::SeqCst)
}

/// The alternate screen was entered / left (Ctrl+T transcript), so exit knows whether to leave it.
pub fn set_alt_screen(on: bool) {
    IN_ALT.store(on, Ordering::SeqCst);
    crate::out::write_own(if on { b"\x1b[?1049h".to_vec() } else { b"\x1b[?1049l".to_vec() });
}

/// Hand the terminal to another program (editor, the shell on Ctrl+Z) or to the parent on exit.
/// While handed off, calling it again writes nothing.
pub fn leave() {
    if HANDED_OFF.swap(true, Ordering::SeqCst) {
        return;
    }
    let pushed = KITTY_PUSHED.swap(false, Ordering::SeqCst);
    let alt = IN_ALT.swap(false, Ordering::SeqCst);
    crate::out::write_own(leave_bytes(pushed, alt));
    if pushed {
        crate::kitty_marker::popped();
    }
    crate::out::wait_idle(std::time::Duration::from_secs(1));
    // the other program (or the parent shell) writes to the terminal again, not into the capture
    crate::capture::pause();
}

/// Back from a handoff: every mode as before (kitty re-pushed if the terminal supports it).
pub fn resume() {
    HANDED_OFF.store(false, Ordering::SeqCst);
    crate::capture::resume();
    let kitty = KITTY_SUPPORTED.load(Ordering::SeqCst) && !KITTY_PUSHED.swap(true, Ordering::SeqCst);
    let mut b = enter_bytes(false);
    if kitty {
        b.extend_from_slice(&crate::kitty_marker::push_bytes());
    }
    if MOUSE.load(Ordering::SeqCst) {
        b.extend_from_slice(MOUSE_ON);
    }
    crate::out::write_own(b);
}

/// Turn mouse reporting on or off (select mode); kept across a handoff.
pub fn set_mouse(on: bool) {
    if MOUSE.swap(on, Ordering::SeqCst) != on && !HANDED_OFF.load(Ordering::SeqCst) {
        crate::out::write_own(if on { MOUSE_ON.to_vec() } else { MOUSE_OFF.to_vec() });
    }
}

pub fn mouse_active() -> bool {
    MOUSE.load(Ordering::SeqCst)
}

pub fn handed_off() -> bool {
    HANDED_OFF.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_resets_modes_and_pops_only_our_kitty_entry() {
        let b = String::from_utf8(leave_bytes(true, false)).unwrap();
        assert!(b.starts_with("\x1b[<1u") && b.matches("\x1b[<").count() == 1, "{b:?}");
        assert!(b.contains("\x1b[0m") && b.contains("\x1b[?25h") && b.contains("\x1b[?2004l"), "{b:?}");
        assert!(!b.contains("1049"), "alternate screen left only when we're in it");
        let b = String::from_utf8(leave_bytes(false, true)).unwrap();
        assert!(!b.contains("\x1b[<") && b.contains("\x1b[?1049l"), "never pop an entry we didn't push");
        assert_eq!(enter_bytes(true), b"\x1b[?2004h\x1b[?1004h\x1b[>1u");
    }

    #[test]
    fn mouse_reporting_is_off_until_asked_and_survives_a_handoff() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        set_mouse(true);
        set_mouse(true); // already on: nothing more
        leave();
        resume();
        set_mouse(false);
        let s = String::from_utf8(crate::out::capture(false)).unwrap();
        assert_eq!(s.matches("\x1b[?1002h").count(), 2, "on, and again after the handoff: {s:?}");
        assert!(s.contains("\x1b[?1002l") && s.ends_with("\x1b[?1006l\x1b[?1002l"), "{s:?}");
        assert!(!s.starts_with("\x1b[?1002h"), "startup doesn't take the mouse: {s:?}");
        leave();
        crate::out::capture(false);
    }

    #[test]
    fn handoff_pops_once_and_writes_nothing_while_handed_off() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        enable_kitty();
        enable_kitty(); // a second answer doesn't push twice
        leave(); // editor starts
        leave(); // exit signal while the editor runs: nothing more
        resume(); // editor done
        let s = String::from_utf8(crate::out::capture(false)).unwrap();
        assert_eq!(s.matches("\x1b[>1u").count(), 2, "pushed at enable and at resume: {s:?}");
        assert_eq!(s.matches("\x1b[<1u").count(), 1, "popped exactly once: {s:?}");
        leave();
        crate::out::capture(false);
    }
}
