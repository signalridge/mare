//! Suspending: SIGTSTP with its default action, then back to the TUI.

use super::term_guard::TermGuard;
use crate::app::*;

/// The `suspend` action and a SIGTSTP from outside: stop like any job. A worker has no shell that
/// could continue it, so it lets its terminal go instead.
pub(in crate::app) fn suspend_session(app: &mut App, guard: &TermGuard) -> std::io::Result<()> {
    if crate::detach::is_worker() {
        app.detach_terminal();
        return Ok(());
    }
    #[cfg(unix)]
    return suspend_with_default(app, guard);
    #[cfg(not(unix))]
    {
        super::term_guard::suspend(app, guard);
        Ok(())
    }
}

#[cfg(unix)]
fn suspend_with_default(app: &mut App, guard: &TermGuard) -> std::io::Result<()> {
    // Tokio keeps its process-level signal handler registered even after its stream is dropped.
    // Save the complete action, use the default for suspend's raise, then restore the handler.
    // SAFETY: zero is a valid initial value for sigaction and both pointers below are valid.
    let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    default.sa_sigaction = libc::SIG_DFL;
    // SAFETY: default.sa_mask is initialized before installing the action.
    if unsafe { libc::sigemptyset(&mut default.sa_mask) } != 0
        || unsafe { libc::sigaction(libc::SIGTSTP, &default, &mut previous) } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    super::term_guard::suspend(app, guard);
    // SAFETY: previous was populated by the successful sigaction call above.
    if unsafe { libc::sigaction(libc::SIGTSTP, &previous, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(in crate::app) fn suspend_while_handed_off(app: &mut App) -> std::io::Result<()> {
    if crate::detach::is_worker() {
        // the editor keeps running and is there again on the next terminal
        crate::detach::detach();
        return Ok(());
    }
    // External editor already owns the tty (cooked mode, TUI modes off, input paused).
    // Stop mare with default SIGTSTP so the whole foreground job suspends cleanly on Ctrl+Z,
    // and keep tty ownership with the editor when resumed via `fg`.
    let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    default.sa_sigaction = libc::SIG_DFL;
    // SAFETY: default.sa_mask is initialized before installing the action.
    if unsafe { libc::sigemptyset(&mut default.sa_mask) } != 0
        || unsafe { libc::sigaction(libc::SIGTSTP, &default, &mut previous) } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let resumed_fg = super::term_guard::suspend_until_foreground();
    // SAFETY: previous was populated by the successful sigaction call above.
    if unsafe { libc::sigaction(libc::SIGTSTP, &previous, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if !resumed_fg {
        app.quit = true;
    }
    Ok(())
}
