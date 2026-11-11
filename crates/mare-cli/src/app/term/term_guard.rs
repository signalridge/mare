//! Terminal modes: entering, handing over, taking back; Ctrl+Z.

use crate::app::*;

/// Ctrl+Z: restore the terminal, stop the process like any job (SIGTSTP), and re-enter the
/// TUI with a full redraw once the shell continues us (SIGCONT).
pub(in crate::app) fn suspend(app: &mut App, guard: &TermGuard) {
    app.renderer.erase();
    guard.leave();
    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    // execution resumes here after SIGCONT
    guard.reenter();
    if let Ok((w, h)) = tty::size() {
        let lw = app.layout_width(w);
        app.width = lw as usize;
        app.height = h as usize;
        app.ui.width.store(lw, std::sync::atomic::Ordering::Relaxed);
        app.ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
        app.renderer.resize(w as usize, h as usize);
    }
    app.renderer.invalidate();
    app.emit("ui/resume", serde_json::json!({}));
}

/// Terminal modes for the TUI (`mare_tui::modes`: kitty keyboard owned and popped exactly
/// once, handoff to editors and the shell, the exit reset list). Every byte goes through the
/// single write exit.
pub(in crate::app) struct TermGuard;

impl TermGuard {
    pub(in crate::app) fn enter() -> Result<Self> {
        tty::enter_raw()?;
        mare_tui::modes::enter();
        // no terminal teardown in a panic hook: panics unwind, and one caught inside a Lua
        // callback (a plugin error) must leave the TUI running; a fatal one unwinds through
        // `drop` below, which restores the terminal
        crate::TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(Self)
    }

    /// The probe found the kitty keyboard protocol: push the flags (once).
    pub(in crate::app) fn enable_kitty(&self) {
        mare_tui::modes::enable_kitty();
    }

    /// Hand the terminal back in its original state (exit, Ctrl+Z, external editor).
    fn leave(&self) {
        hand_off_terminal();
    }

    /// Back from a handoff: the same modes `enter` set up.
    fn reenter(&self) {
        take_back_terminal();
    }
}

/// Give the terminal to another program (or back to the shell): our modes off, raw mode off.
pub(crate) fn hand_off_terminal() {
    mare_tui::modes::leave();
    tty::leave_raw();
    crate::TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn take_back_terminal() {
    let _ = tty::enter_raw();
    crate::TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    mare_tui::modes::resume();
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        self.leave();
        // the console modes and code pages as they were (Windows), the SIGWINCH handler off
        tty::close();
        // a panic is unwinding out of the TUI: the hook stayed silent, report it now
        if std::thread::panicking()
            && let Some(p) = crate::write_crash_report()
        {
            eprintln!("mare crashed; report saved to {}", p.display());
            // Alacritty / WezTerm don't reset a leftover kitty keyboard mode on their own
            eprintln!("if the terminal behaves oddly (keys, cursor), run `reset`");
        }
    }
}
