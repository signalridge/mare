//! Terminal modes the TUI turns on, and handing the terminal back.
//!
//! - **Kitty keyboard protocol** is pushed only after the startup probe saw the terminal answer
//!   `CSI ? u`, and an ownership flag makes sure mare pops exactly the one entry it pushed,
//!   once: an editor or a parent program may have
//!   pushed its own.
//! - **Handoff** (Ctrl+G external editor, Ctrl+Z): every mode mare set is turned off and our
//!   kitty entry popped before the other program runs; while it runs, an exit signal writes no
//!   reset sequences (they would pop the editor's own entry); coming back re-enters every mode
//!   .
//! - **Exit** resets what mare may have changed:
//!   SGR, cursor visibility, alternate screen (only if mare is in it), mouse and paste modes,
//!   focus reporting, our kitty entry. Startup never pops blindly.
//! - **Crash leftovers**: a marker file per push (`kitty_marker`) lets the next start pop the
//!   entry a dead mare left on this terminal, and only that.
//! - **Hangup**: a closed terminal that sent no SIGHUP shows up as EOF / EIO on stdin, which ends
//!   the TUI like SIGHUP (no polling).
//!
//! Byte builders are pure (tests read them); the bytes go through the single write exit.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const HANDOFF_OWNED: u8 = 0;
const HANDOFF_LEAVING: u8 = 1;
const HANDOFF_COMPLETE: u8 = 2;

static KITTY_SUPPORTED: AtomicBool = AtomicBool::new(false);
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static ALT_KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static MODIFY_OTHER_KEYS_SUPPORTED: AtomicBool = AtomicBool::new(false);
static MODIFY_OTHER_KEYS_PUSHED: AtomicBool = AtomicBool::new(false);
static HANDOFF_STATE: AtomicU8 = AtomicU8::new(HANDOFF_OWNED);
static IN_ALT: AtomicBool = AtomicBool::new(false);
static WAS_IN_ALT: AtomicBool = AtomicBool::new(false);
const MOUSE_OFF_MODE: u8 = 0;
const MOUSE_DRAG_MODE: u8 = 1;
const MOUSE_WHEEL_MODE: u8 = 2;
static MOUSE_MODE: AtomicU8 = AtomicU8::new(MOUSE_OFF_MODE);

/// Mouse reporting for the live-area selection: button presses, drags, releases
/// (1002) with SGR coordinates (1006). Off by default — mare doesn't take the mouse from the
/// terminal's own selection unless asked.
pub const MOUSE_ON: &[u8] = b"\x1b[?1002h\x1b[?1006h";
pub const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1002l";
/// Wheel-only mouse reporting for the Ctrl+T transcript overlay: normal press/wheel tracking
/// (1000) with SGR coordinates (1006), without drag-motion spam.
pub const WHEEL_MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1006h";
pub const WHEEL_MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1000l";

/// DISAMBIGUATE_ESCAPE_CODES (1) | REPORT_ALTERNATE_KEYS (4)
pub const KITTY_PUSH: &[u8] = b"\x1b[>5u";
pub const KITTY_POP: &[u8] = b"\x1b[<1u";
/// xterm `modifyOtherKeys` mode 2 enable/reset (used inside tmux when Kitty keyboard mode is unavailable).
pub const MODIFY_OTHER_KEYS_ON: &[u8] = b"\x1b[>4;2m";
pub const MODIFY_OTHER_KEYS_OFF: &[u8] = b"\x1b[>4;0m";
const MODES_ON: &[u8] = b"\x1b[?2031h\x1b[?2004h\x1b[?1004h"; // theme change notifications, bracketed paste, focus reporting
const LEAVE_IDLE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Bytes that turn mare's modes on (`kitty`: push Kitty flags; `modify_other_keys`: enable xterm mode 2 when Kitty is off).
pub fn enter_bytes_with(kitty: bool, modify_other_keys: bool) -> Vec<u8> {
    let mut b = MODES_ON.to_vec();
    if kitty {
        b.extend_from_slice(KITTY_PUSH);
    } else if modify_other_keys {
        b.extend_from_slice(MODIFY_OTHER_KEYS_ON);
    }
    b
}

/// Bytes that turn mare's modes on (`kitty`: also push our keyboard flags).
pub fn enter_bytes(kitty: bool) -> Vec<u8> {
    enter_bytes_with(kitty, false)
}

/// Bytes that hand the terminal back: pop alternate Kitty before leaving alt screen (if in it),
/// reset SGR and cursor, leave alt screen, pop main Kitty (only if we pushed it), reset
/// `modifyOtherKeys` (only if we enabled it), mouse, paste, focus.
pub fn leave_bytes_with(main_kitty: bool, alt_kitty: bool, in_alt: bool, modify_other_keys: bool) -> Vec<u8> {
    let mut b = Vec::new();
    if in_alt {
        if alt_kitty {
            b.extend_from_slice(KITTY_POP);
        }
        b.extend_from_slice(b"\x1b[0m\x1b[?25h\x1b[?1049l");
    } else {
        b.extend_from_slice(b"\x1b[0m\x1b[?25h");
    }
    if main_kitty {
        b.extend_from_slice(KITTY_POP);
    }
    if modify_other_keys {
        b.extend_from_slice(MODIFY_OTHER_KEYS_OFF);
    }
    b.extend_from_slice(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1004l\x1b[?2031l");
    b
}

/// Bytes that hand the terminal back (`kitty_pushed` applies to the active screen stacks).
pub fn leave_bytes_full(main_kitty: bool, alt_kitty: bool, in_alt: bool) -> Vec<u8> {
    leave_bytes_with(main_kitty, alt_kitty, in_alt, false)
}

/// Bytes that hand the terminal back (`kitty_pushed` applies to the active screen stacks).
#[cfg(test)]
pub fn leave_bytes(kitty_pushed: bool, in_alt: bool) -> Vec<u8> {
    leave_bytes_full(kitty_pushed, kitty_pushed && in_alt, in_alt)
}

/// Startup: raw mode is the caller's; turn on paste + focus reporting.
pub fn enter() {
    HANDOFF_STATE.store(HANDOFF_OWNED, Ordering::SeqCst);
    IN_ALT.store(false, Ordering::SeqCst);
    WAS_IN_ALT.store(false, Ordering::SeqCst);
    MOUSE_MODE.store(MOUSE_OFF_MODE, Ordering::SeqCst);
    KITTY_SUPPORTED.store(false, Ordering::SeqCst);
    KITTY_PUSHED.store(false, Ordering::SeqCst);
    ALT_KITTY_PUSHED.store(false, Ordering::SeqCst);
    MODIFY_OTHER_KEYS_SUPPORTED.store(false, Ordering::SeqCst);
    MODIFY_OTHER_KEYS_PUSHED.store(false, Ordering::SeqCst);
    crate::out::write_own(enter_bytes(false));
}

/// The probe found the kitty keyboard protocol: push our flags (once), and clear any fallback
/// `modifyOtherKeys` negotiation if it was active.
pub fn enable_kitty() {
    KITTY_SUPPORTED.store(true, Ordering::SeqCst);
    MODIFY_OTHER_KEYS_SUPPORTED.store(false, Ordering::SeqCst);
    if HANDOFF_STATE.load(Ordering::SeqCst) == HANDOFF_OWNED {
        let mut b = Vec::new();
        if MODIFY_OTHER_KEYS_PUSHED.swap(false, Ordering::SeqCst) {
            b.extend_from_slice(MODIFY_OTHER_KEYS_OFF);
        }
        if IN_ALT.load(Ordering::SeqCst) {
            if !ALT_KITTY_PUSHED.swap(true, Ordering::SeqCst) {
                b.extend_from_slice(KITTY_PUSH);
            }
        } else if !KITTY_PUSHED.swap(true, Ordering::SeqCst) {
            b.extend_from_slice(&crate::kitty_marker::push_bytes());
        }
        if !b.is_empty() {
            crate::out::write_own(b);
        }
    }
}

/// Enable xterm `modifyOtherKeys` mode 2 (used in tmux when Kitty keyboard mode is unavailable)
/// so modified Enter keys are forwarded instead of collapsed to plain CR. No-op when Kitty is active.
pub fn enable_modify_other_keys() {
    if KITTY_SUPPORTED.load(Ordering::SeqCst) {
        return;
    }
    MODIFY_OTHER_KEYS_SUPPORTED.store(true, Ordering::SeqCst);
    if HANDOFF_STATE.load(Ordering::SeqCst) == HANDOFF_OWNED && !MODIFY_OTHER_KEYS_PUSHED.swap(true, Ordering::SeqCst) {
        crate::out::write_own(MODIFY_OTHER_KEYS_ON.to_vec());
    }
}

/// The alternate screen was entered / left (Ctrl+T transcript), so exit knows whether to leave it.
/// Manages the alternate screen's own Kitty keyboard stack independently from the main screen.
pub fn set_alt_screen(on: bool) {
    if HANDOFF_STATE.load(Ordering::SeqCst) != HANDOFF_OWNED {
        WAS_IN_ALT.store(on, Ordering::SeqCst);
        return;
    }
    if IN_ALT.swap(on, Ordering::SeqCst) == on {
        return;
    }
    let mut b = Vec::new();
    if on {
        b.extend_from_slice(b"\x1b[?1049h");
        if KITTY_SUPPORTED.load(Ordering::SeqCst) && !ALT_KITTY_PUSHED.swap(true, Ordering::SeqCst) {
            b.extend_from_slice(KITTY_PUSH);
        }
    } else {
        if ALT_KITTY_PUSHED.swap(false, Ordering::SeqCst) {
            b.extend_from_slice(KITTY_POP);
        }
        b.extend_from_slice(b"\x1b[?1049l");
        if KITTY_SUPPORTED.load(Ordering::SeqCst) && !KITTY_PUSHED.swap(true, Ordering::SeqCst) {
            b.extend_from_slice(&crate::kitty_marker::push_bytes());
        }
    }
    crate::out::write_own(b);
}

/// Begin handing the terminal to another program (editor, the shell on Ctrl+Z) or to the parent on
/// exit. Transitions to `LEAVING` (not `HANDED_OFF`) so a forced-exit signal arriving before the
/// caller finishes `tty::leave_raw()` still restores cooked mode and emits safe mode resets; the
/// caller must call [`mark_handed_off`] immediately after `tty::leave_raw()` completes.
pub fn leave() {
    if HANDOFF_STATE.compare_exchange(HANDOFF_OWNED, HANDOFF_LEAVING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let main_kitty = KITTY_PUSHED.swap(false, Ordering::SeqCst);
    let alt_kitty = ALT_KITTY_PUSHED.swap(false, Ordering::SeqCst);
    let alt = IN_ALT.swap(false, Ordering::SeqCst);
    let mok = MODIFY_OTHER_KEYS_PUSHED.swap(false, Ordering::SeqCst);
    WAS_IN_ALT.store(alt, Ordering::SeqCst);
    crate::out::write_own(leave_bytes_with(main_kitty, alt_kitty, alt, mok));
    if main_kitty {
        crate::kitty_marker::popped();
    }
    crate::out::wait_idle(LEAVE_IDLE_WAIT);
    // the other program (or the parent shell) writes to the terminal again, not into the capture
    crate::capture::pause();
}

/// Mark handoff complete once `leave()` and `tty::leave_raw()` have finished and an external
/// program (or parent shell) now owns the terminal.
pub fn mark_handed_off() {
    let _ = HANDOFF_STATE.compare_exchange(HANDOFF_LEAVING, HANDOFF_COMPLETE, Ordering::SeqCst, Ordering::SeqCst);
}

/// Bounded forced-exit cleanup: restore only Mare-owned terminal modes without blocking on the
/// writer thread. Removes the Kitty ownership marker only when the reset bytes were written,
/// preserving startup stale-entry recovery if the terminal fd was blocked. Skips only when
/// handoff is fully complete (`mark_handed_off` after `leave_raw`), never during the `LEAVING`
/// window before raw mode has been left.
pub fn force_leave(timeout: std::time::Duration) {
    let prev = HANDOFF_STATE.swap(HANDOFF_COMPLETE, Ordering::SeqCst);
    if prev == HANDOFF_COMPLETE {
        return;
    }
    if prev == HANDOFF_LEAVING {
        // `leave()` already queued Kitty pops on the writer thread; emit idempotent non-Kitty
        // mode resets directly so a stalled writer cannot leave paste/mouse/focus/alt active
        // while never risk double-popping a parent Kitty stack.
        let _ = crate::out::write_direct_bounded(
            &leave_bytes_with(
                false,
                false,
                WAS_IN_ALT.load(Ordering::SeqCst),
                MODIFY_OTHER_KEYS_SUPPORTED.load(Ordering::SeqCst),
            ),
            timeout,
        );
        return;
    }
    let main_kitty = KITTY_PUSHED.swap(false, Ordering::SeqCst);
    let alt_kitty = ALT_KITTY_PUSHED.swap(false, Ordering::SeqCst);
    let alt = IN_ALT.swap(false, Ordering::SeqCst);
    let mok = MODIFY_OTHER_KEYS_PUSHED.swap(false, Ordering::SeqCst);
    WAS_IN_ALT.store(alt, Ordering::SeqCst);
    let wrote = crate::out::write_direct_bounded(&leave_bytes_with(main_kitty, alt_kitty, alt, mok), timeout);
    if main_kitty && wrote {
        crate::kitty_marker::popped();
    }
}

/// Another terminal took the place of the one mare turned its modes on in: nothing mare pushed
/// exists there, and whether it knows the kitty protocol is not known yet. Nothing is written, so
/// what the new terminal's own programs set stays as it is; [`resume`] turns the modes on again.
pub fn terminal_replaced() {
    KITTY_SUPPORTED.store(false, Ordering::SeqCst);
    if handed_off() {
        // `leave` already took our modes off the old terminal
        return;
    }
    if KITTY_PUSHED.swap(false, Ordering::SeqCst) {
        crate::kitty_marker::popped();
    }
    ALT_KITTY_PUSHED.store(false, Ordering::SeqCst);
    MODIFY_OTHER_KEYS_PUSHED.store(false, Ordering::SeqCst);
    WAS_IN_ALT.store(IN_ALT.swap(false, Ordering::SeqCst), Ordering::SeqCst);
}

/// Back from a handoff: every mode as before (kitty re-pushed if the terminal supports it,
/// or `modifyOtherKeys` re-enabled in tmux fallback, plus alternate screen if active).
pub fn resume() {
    HANDOFF_STATE.store(HANDOFF_OWNED, Ordering::SeqCst);
    crate::capture::resume();
    let kitty = KITTY_SUPPORTED.load(Ordering::SeqCst);
    let was_in_alt = WAS_IN_ALT.swap(false, Ordering::SeqCst);
    let push_main = !was_in_alt && kitty && !KITTY_PUSHED.swap(true, Ordering::SeqCst);
    let push_mok = !kitty
        && MODIFY_OTHER_KEYS_SUPPORTED.load(Ordering::SeqCst)
        && !MODIFY_OTHER_KEYS_PUSHED.swap(true, Ordering::SeqCst);
    let mut b = enter_bytes(false);
    if push_main {
        b.extend_from_slice(&crate::kitty_marker::push_bytes());
    }
    if push_mok {
        b.extend_from_slice(MODIFY_OTHER_KEYS_ON);
    }
    if was_in_alt {
        IN_ALT.store(true, Ordering::SeqCst);
        b.extend_from_slice(b"\x1b[?1049h");
        if kitty && !ALT_KITTY_PUSHED.swap(true, Ordering::SeqCst) {
            b.extend_from_slice(KITTY_PUSH);
        }
    }
    match MOUSE_MODE.load(Ordering::SeqCst) {
        MOUSE_DRAG_MODE => b.extend_from_slice(MOUSE_ON),
        MOUSE_WHEEL_MODE => b.extend_from_slice(WHEEL_MOUSE_ON),
        _ => {}
    }
    crate::out::write_own(b);
}

fn set_mouse_mode(mode: u8) {
    let prev = MOUSE_MODE.swap(mode, Ordering::SeqCst);
    if prev != mode && HANDOFF_STATE.load(Ordering::SeqCst) == HANDOFF_OWNED {
        let mut b = Vec::new();
        match prev {
            MOUSE_DRAG_MODE => b.extend_from_slice(MOUSE_OFF),
            MOUSE_WHEEL_MODE => b.extend_from_slice(WHEEL_MOUSE_OFF),
            _ => {}
        }
        match mode {
            MOUSE_DRAG_MODE => b.extend_from_slice(MOUSE_ON),
            MOUSE_WHEEL_MODE => b.extend_from_slice(WHEEL_MOUSE_ON),
            _ => {}
        }
        crate::out::write_own(b);
    }
}

/// Turn mouse reporting on or off (select mode); kept across a handoff.
pub fn set_mouse(on: bool) {
    set_mouse_mode(if on { MOUSE_DRAG_MODE } else { MOUSE_OFF_MODE });
}

/// Turn wheel mouse reporting on or off (transcript overlay); kept across a handoff.
pub fn set_wheel_mouse(on: bool) {
    set_mouse_mode(if on { MOUSE_WHEEL_MODE } else { MOUSE_OFF_MODE });
}

/// True once handoff has begun (`leave()`) or completed (`mark_handed_off()`), suppressing
/// asynchronous terminal output such as OSC 52 while the terminal is not owned by the TUI.
pub fn handed_off() -> bool {
    HANDOFF_STATE.load(Ordering::SeqCst) != HANDOFF_OWNED
}

/// True only after handoff (`leave()` + `leave_raw()` + `mark_handed_off()`) has fully completed
/// and an external program owns the terminal. False while handoff is still in progress (`LEAVING`),
/// so forced exit still restores raw mode and idempotent non-Kitty terminal modes if interrupted
/// mid-handoff.
pub fn handoff_complete() -> bool {
    HANDOFF_STATE.load(Ordering::SeqCst) == HANDOFF_COMPLETE
}

/// Reclaim mode ownership during process shutdown after an external program has already exited.
/// When `leave_alt` is true (e.g. an editor exited abnormally or was force-killed and may have left
/// the alternate screen active), emit safe resets without popping Kitty flags (our own Kitty entry
/// was already popped on `leave()`).
pub fn end_handoff_for_exit(leave_alt: bool) {
    if leave_alt {
        crate::out::write_own(leave_bytes_full(false, false, true));
        crate::out::wait_idle(LEAVE_IDLE_WAIT);
    }
    KITTY_PUSHED.store(false, Ordering::SeqCst);
    ALT_KITTY_PUSHED.store(false, Ordering::SeqCst);
    MODIFY_OTHER_KEYS_PUSHED.store(false, Ordering::SeqCst);
    IN_ALT.store(false, Ordering::SeqCst);
    WAS_IN_ALT.store(false, Ordering::SeqCst);
    HANDOFF_STATE.store(HANDOFF_OWNED, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_resets_modes_and_pops_only_our_kitty_entry() {
        let b = String::from_utf8(leave_bytes(true, false)).unwrap();
        assert!(b.starts_with("\x1b[0m\x1b[?25h\x1b[<1u") && b.matches("\x1b[<").count() == 1, "{b:?}");
        assert!(b.contains("\x1b[0m") && b.contains("\x1b[?25h") && b.contains("\x1b[?2004l"), "{b:?}");
        assert!(!b.contains("1049"), "alternate screen left only when we're in it");
        let b = String::from_utf8(leave_bytes(false, true)).unwrap();
        assert!(!b.contains("\x1b[<") && b.contains("\x1b[?1049l"), "never pop an entry we didn't push");
        let b_alt = String::from_utf8(leave_bytes_full(true, true, true)).unwrap();
        let alt_pop = b_alt.find("\x1b[<1u").unwrap();
        let alt_leave = b_alt.find("\x1b[?1049l").unwrap();
        let main_pop = b_alt.rfind("\x1b[<1u").unwrap();
        assert!(alt_pop < alt_leave && alt_leave < main_pop, "{b_alt:?}");
        assert_eq!(enter_bytes(true), b"\x1b[?2031h\x1b[?2004h\x1b[?1004h\x1b[>5u");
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
    fn wheel_mouse_reporting_scopes_to_overlay_and_survives_handoff() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        set_wheel_mouse(true);
        set_wheel_mouse(true);
        leave();
        resume();
        set_wheel_mouse(false);
        let s = String::from_utf8(crate::out::capture(false)).unwrap();
        assert_eq!(s.matches("\x1b[?1000h").count(), 2, "on, and again after handoff: {s:?}");
        assert!(s.ends_with("\x1b[?1006l\x1b[?1000l"), "{s:?}");
        assert!(!s.contains("\x1b[?1002h"), "wheel mode must not enable drag reporting: {s:?}");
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
        assert_eq!(s.matches("\x1b[>5u").count(), 2, "pushed at enable and at resume: {s:?}");
        assert_eq!(s.matches("\x1b[<1u").count(), 1, "popped exactly once: {s:?}");
        leave();
        crate::out::capture(false);
    }

    #[test]
    fn alt_screen_kitty_stack_and_handoff_restore_independently() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        enable_kitty();
        set_alt_screen(true);
        leave();
        resume();
        set_alt_screen(false);
        let s = String::from_utf8(crate::out::capture(false)).unwrap();
        assert_eq!(s.matches("\x1b[?1049h").count(), 2, "entered + restored on resume: {s:?}");
        assert_eq!(s.matches("\x1b[?1049l").count(), 2, "left on handoff + closed: {s:?}");
        assert_eq!(s.matches("\x1b[>5u").count(), 4, "main + alt + resume main + resume alt: {s:?}");
        assert_eq!(s.matches("\x1b[<1u").count(), 3, "handoff alt + handoff main + close alt: {s:?}");
        leave();
        crate::out::capture(false);
    }

    #[test]
    fn fullscreen_startup_enable_kitty_after_alt_screen_keeps_push_pop_symmetric() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        set_alt_screen(true);
        enable_kitty();
        enable_kitty(); // idempotent while on alt screen
        let startup = String::from_utf8(crate::out::capture(true)).unwrap();
        assert_eq!(startup.matches("\x1b[?1049h").count(), 1, "alt screen entered once: {startup:?}");
        assert_eq!(startup.matches("\x1b[>5u").count(), 1, "only alt kitty pushed once: {startup:?}");
        assert!(
            startup.find("\x1b[?1049h").unwrap() < startup.find("\x1b[>5u").unwrap(),
            "kitty push must happen on alt screen: {startup:?}"
        );
        assert!(!startup.contains("\x1b[<1u"), "no pops on startup: {startup:?}");

        leave();
        let first_leave = String::from_utf8(crate::out::capture(true)).unwrap();
        assert_eq!(first_leave.matches("\x1b[<1u").count(), 1, "pop only alt kitty once: {first_leave:?}");
        assert_eq!(first_leave.matches("\x1b[?1049l").count(), 1, "leave alt screen once: {first_leave:?}");
        assert!(
            first_leave.find("\x1b[<1u").unwrap() < first_leave.find("\x1b[?1049l").unwrap(),
            "alt kitty pop must precede ?1049l with 0 pops after: {first_leave:?}"
        );

        resume();
        let resumed = String::from_utf8(crate::out::capture(true)).unwrap();
        assert_eq!(resumed.matches("\x1b[?1049h").count(), 1, "re-enter alt screen once: {resumed:?}");
        assert_eq!(resumed.matches("\x1b[>5u").count(), 1, "re-push only alt kitty once: {resumed:?}");
        assert!(
            resumed.find("\x1b[?1049h").unwrap() < resumed.find("\x1b[>5u").unwrap(),
            "resumed kitty push must happen after ?1049h: {resumed:?}"
        );

        leave();
        let second_leave = String::from_utf8(crate::out::capture(true)).unwrap();
        assert_eq!(second_leave.matches("\x1b[<1u").count(), 1, "pop only alt kitty once: {second_leave:?}");
        assert_eq!(second_leave.matches("\x1b[?1049l").count(), 1, "leave alt screen once: {second_leave:?}");
        assert!(
            second_leave.find("\x1b[<1u").unwrap() < second_leave.find("\x1b[?1049l").unwrap(),
            "alt kitty pop must precede ?1049l with 0 pops after: {second_leave:?}"
        );

        // Leaving alt screen back to owned main screen pushes main kitty once, then leave pops it once.
        resume();
        let _ = crate::out::capture(true);
        set_alt_screen(false);
        let to_main = String::from_utf8(crate::out::capture(true)).unwrap();
        let alt_pop = to_main.find("\x1b[<1u").expect("alt kitty popped");
        let alt_leave = to_main.find("\x1b[?1049l").expect("left alt screen");
        let main_push = to_main.find("\x1b[>5u").expect("main kitty pushed on returning to main screen");
        assert!(alt_pop < alt_leave && alt_leave < main_push, "{to_main:?}");
        leave();
        let final_leave = String::from_utf8(crate::out::capture(false)).unwrap();
        assert_eq!(final_leave.matches("\x1b[<1u").count(), 1, "main kitty popped once: {final_leave:?}");
        assert!(!final_leave.contains("\x1b[?1049l"), "already on main screen: {final_leave:?}");
    }

    #[test]
    fn set_alt_screen_while_handed_off_updates_resume_target_without_desync() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        enable_kitty();
        // Hand off while on main screen, then a background UI command requests alt screen.
        leave();
        let _ = crate::out::capture(true);
        set_alt_screen(true);
        let during_handoff = String::from_utf8(crate::out::capture(true)).unwrap();
        assert!(during_handoff.is_empty(), "must write nothing while handed off: {during_handoff:?}");

        // Resuming must enter alt screen and push only alt Kitty; later leaving alt must emit ?1049l.
        resume();
        let on_resume = String::from_utf8(crate::out::capture(true)).unwrap();
        let alt_enter = on_resume.find("\x1b[?1049h").expect("resume must enter deferred alt screen");
        let kitty_push = on_resume.find("\x1b[>5u").expect("alt kitty pushed on resume");
        assert!(alt_enter < kitty_push, "alt kitty must be pushed after entering alt screen: {on_resume:?}");
        assert_eq!(on_resume.matches("\x1b[>5u").count(), 1, "only alt kitty pushed on resume: {on_resume:?}");

        // Now hand off from alt screen, close alt screen while handed off, then resume:
        // resume must NOT re-enter alt screen.
        leave();
        let _ = crate::out::capture(true);
        set_alt_screen(false);
        let during_handoff_close = String::from_utf8(crate::out::capture(true)).unwrap();
        assert!(during_handoff_close.is_empty(), "must write nothing while handed off: {during_handoff_close:?}");
        resume();
        let on_resume_main = String::from_utf8(crate::out::capture(false)).unwrap();
        assert!(
            !on_resume_main.contains("\x1b[?1049h"),
            "closed alt screen must not reopen on resume: {on_resume_main:?}"
        );
        assert_eq!(
            on_resume_main.matches("\x1b[>5u").count(),
            1,
            "only main kitty pushed on resume: {on_resume_main:?}"
        );
        leave();
        crate::out::capture(false);
    }

    #[test]
    fn repro_214_modes_subscribe_and_unsubscribe_theme_change_notifications() {
        // Confirm the parser already accepts DEC 2031 theme reports (CSI ? 997 ; 2 n -> Light).
        let mut parser = termina::Parser::default();
        parser.parse(b"\x1b[?997;2n", false);
        let ev = crate::tty::Event::from(parser.pop().expect("parsed ReportTheme"));
        let parsed = crate::term_input::parse_escape_event(&ev).expect("term_input parses ReportTheme");
        assert_eq!(parsed.rgb, Some([255, 255, 255]));

        // Yet terminal enter/leave sequences never enable or disable DEC mode 2031 (`?2031h`/`?2031l`).
        let enter = String::from_utf8(enter_bytes(false)).unwrap();
        let leave = String::from_utf8(leave_bytes_full(false, false, false)).unwrap();
        assert!(
            enter.contains("\x1b[?2031h"),
            "enter_bytes must enable DEC 2031 theme-change notifications (`?2031h`); got {enter:?}"
        );
        assert!(
            leave.contains("\x1b[?2031l"),
            "leave_bytes_full must disable DEC 2031 theme-change notifications (`?2031l`); got {leave:?}"
        );
    }

    #[test]
    fn force_leave_writes_owned_resets_and_skips_when_handed_off() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        enable_kitty();
        let _ = crate::out::capture(true);
        force_leave(std::time::Duration::from_millis(50));
        let forced = String::from_utf8(crate::out::capture(true)).unwrap();
        assert!(forced.starts_with("\x1b[0m\x1b[?25h\x1b[<1u"), "{forced:?}");
        assert!(forced.contains("\x1b[?2004l\x1b[?1004l"), "{forced:?}");
        // Already handed off: a second force_leave must write nothing.
        force_leave(std::time::Duration::from_millis(50));
        assert!(crate::out::capture(false).is_empty());
    }

    #[test]
    fn handoff_in_progress_keeps_handed_off_false_until_mark_handed_off() {
        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        enable_kitty();
        let _ = crate::out::capture(true);

        // Starting `leave()` enters LEAVING: `handed_off()` becomes true immediately to suppress
        // async output (e.g. OSC 52), while `handoff_complete()` remains false until
        // `tty::leave_raw()` + `mark_handed_off()`, so a forced-exit signal mid-handoff still
        // restores raw mode and idempotent non-Kitty terminal modes.
        leave();
        assert!(handed_off(), "handed_off must suppress async output as soon as leave() begins");
        assert!(!handoff_complete(), "handoff_complete must remain false until leave_raw + mark_handed_off complete");
        let _ = crate::out::capture(true);
        force_leave(std::time::Duration::from_millis(50));
        let forced_during_leave = String::from_utf8(crate::out::capture(true)).unwrap();
        assert!(
            forced_during_leave.contains("\x1b[?2004l\x1b[?1004l\x1b[?2031l"),
            "force_leave during LEAVING window must emit safe resets: {forced_during_leave:?}"
        );
        assert!(
            !forced_during_leave.contains("\x1b[<"),
            "force_leave during LEAVING window must not double-pop Kitty: {forced_during_leave:?}"
        );
        assert!(handoff_complete(), "force_leave completes handoff state");

        // Normal handoff path: mark_handed_off() transitions to COMPLETE so external child is undisturbed.
        resume();
        let _ = crate::out::capture(true);
        leave();
        mark_handed_off();
        assert!(handoff_complete(), "mark_handed_off must mark external ownership complete");
        let _ = crate::out::capture(true);
        force_leave(std::time::Duration::from_millis(50));
        assert!(
            crate::out::capture(false).is_empty(),
            "force_leave must write nothing once external program owns terminal"
        );
    }

    #[test]
    fn repro_281_tmux_modify_other_keys_negotiates_when_kitty_unavailable() {
        assert_eq!(enter_bytes_with(false, true), b"\x1b[?2031h\x1b[?2004h\x1b[?1004h\x1b[>4;2m");
        assert_eq!(enter_bytes_with(true, true), b"\x1b[?2031h\x1b[?2004h\x1b[?1004h\x1b[>5u");
        let leave_mok = String::from_utf8(leave_bytes_with(false, false, false, true)).unwrap();
        assert!(leave_mok.contains("\x1b[>4;0m"), "leave_bytes_with must reset modifyOtherKeys: {leave_mok:?}");

        let _g = crate::out::test_lock();
        crate::out::capture(true);
        enter();
        // Outside tmux / before negotiation: no modifyOtherKeys emitted.
        assert!(!String::from_utf8(crate::out::capture(true)).unwrap().contains("\x1b[>4;"));

        // Kitty unavailable in tmux: enable modifyOtherKeys, survive handoff/resume, and reset on leave/force_leave.
        enable_modify_other_keys();
        enable_modify_other_keys(); // idempotent
        leave();
        resume();
        let cycle = String::from_utf8(crate::out::capture(true)).unwrap();
        assert_eq!(cycle.matches("\x1b[>4;2m").count(), 2, "enabled + resumed once each: {cycle:?}");
        assert_eq!(cycle.matches("\x1b[>4;0m").count(), 1, "reset once on leave: {cycle:?}");
        assert!(!cycle.contains("\x1b[<1u"), "must not pop unpushed kitty flags: {cycle:?}");

        // force_leave resets active modifyOtherKeys.
        force_leave(std::time::Duration::from_millis(50));
        let forced = String::from_utf8(crate::out::capture(true)).unwrap();
        assert!(forced.contains("\x1b[>4;0m"), "force_leave must reset modifyOtherKeys: {forced:?}");

        // Late Kitty reply disables modifyOtherKeys before pushing Kitty flags; subsequent enable_modify_other_keys is a no-op.
        enter();
        enable_modify_other_keys();
        enable_kitty();
        enable_modify_other_keys();
        leave();
        let upgraded = String::from_utf8(crate::out::capture(false)).unwrap();
        let mok_on = upgraded.find("\x1b[>4;2m").unwrap();
        let mok_off = upgraded.find("\x1b[>4;0m").unwrap();
        let kitty_on = upgraded.find("\x1b[>5u").unwrap();
        assert!(
            mok_on < mok_off && mok_off < kitty_on,
            "Kitty upgrade must disable modifyOtherKeys first: {upgraded:?}"
        );
        assert_eq!(upgraded.matches("\x1b[>4;2m").count(), 1);
        assert_eq!(upgraded.matches("\x1b[>4;0m").count(), 1);
    }
}
