//! Termination requests → graceful exit: frontends race their main loop against this so plugins
//! still see `app/shutdown` and their ctx disposal (e.g. to release external state).
//! Unix: SIGTERM / SIGHUP. Windows: console close, Ctrl+Break, logoff and system shutdown.
//! Interrupts (SIGINT / Ctrl+C) that cancel a turn come through [`Interrupts`].

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// dsh's process-shutdown.ts: a signal gets five seconds for normal teardown, then the process
/// exits even if a synchronous write or a blocked runtime thread cannot make progress.
const FORCE_AFTER: Duration = Duration::from_secs(5);

static DRAINING: AtomicBool = AtomicBool::new(false);
static EXIT_CODE: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownAction {
    BeginDrain,
    ForceExit,
}

fn on_signal(draining: &AtomicBool) -> ShutdownAction {
    if draining.swap(true, Ordering::SeqCst) { ShutdownAction::ForceExit } else { ShutdownAction::BeginDrain }
}

#[derive(Clone, Copy)]
struct ShutdownDeadline(Instant);

impl ShutdownDeadline {
    fn from(now: Instant) -> Self {
        Self(now + FORCE_AFTER)
    }

    fn remaining(self, now: Instant) -> Duration {
        self.0.saturating_duration_since(now)
    }

    #[cfg(test)]
    fn expired(self, now: Instant) -> bool {
        now >= self.0
    }
}

/// Call after a frontend receives its first exit signal and before it starts cleanup. A second
/// Ctrl+C/SIGTERM or five seconds elapsing terminates the process outside the async runtime, so a
/// blocked terminal write cannot keep shutdown alive.
pub fn begin_forceable_shutdown(code: i32) {
    EXIT_CODE.store(code, Ordering::SeqCst);
    match on_signal(&DRAINING) {
        ShutdownAction::ForceExit => force_exit_now(code),
        ShutdownAction::BeginDrain => {}
    }

    if let Err(error) = install_force_exit_handlers() {
        tracing::warn!("could not install immediate shutdown escalation handler: {error}");
    }

    let deadline = ShutdownDeadline::from(Instant::now());
    let timer = std::thread::Builder::new().name("mare-shutdown-deadline".into()).spawn(move || {
        std::thread::sleep(deadline.remaining(Instant::now()));
        if DRAINING.load(Ordering::SeqCst) {
            force_exit_now(EXIT_CODE.load(Ordering::SeqCst));
        }
    });
    if let Err(error) = timer {
        tracing::warn!("could not start shutdown deadline thread; forcing exit: {error}");
        force_exit_now(code);
    }
}

/// Force exit without flushing stdio or waiting for Tokio's blocking pool.
pub fn force_exit_now(code: i32) -> ! {
    #[cfg(unix)]
    // SAFETY: _exit is async-signal-safe and deliberately skips destructors and stdio flushing.
    unsafe {
        libc::_exit(code)
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: GetCurrentProcess returns the current process pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: terminating the current process is the intended force-exit path.
        if unsafe { TerminateProcess(process, code as u32) } == 0 {
            std::process::exit(code);
        }
        // TerminateProcess initiates process-wide termination. Do not return to a blocked handler.
        loop {
            std::hint::spin_loop();
        }
    }

    #[cfg(not(any(unix, windows)))]
    std::process::exit(code)
}

#[cfg(unix)]
unsafe extern "C" fn force_exit_signal(signal: libc::c_int) {
    if DRAINING.load(Ordering::SeqCst) {
        let code = match signal {
            libc::SIGINT => 128 + libc::SIGINT,
            libc::SIGTERM => 128 + libc::SIGTERM,
            _ => EXIT_CODE.load(Ordering::SeqCst),
        };
        force_exit_now(code);
    }
}

#[cfg(unix)]
fn install_force_exit_handlers() -> std::io::Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: sigaction is initialized below, and the function pointer has the platform ABI.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = force_exit_signal as *const () as libc::sighandler_t;
        action.sa_flags = 0;
        // SAFETY: action is a valid sigaction and the empty mask is valid.
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn force_exit_console(ctrl_type: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    if DRAINING.load(Ordering::SeqCst) && matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        force_exit_now(EXIT_CODE.load(Ordering::SeqCst));
    }
    0
}

#[cfg(windows)]
fn install_force_exit_handlers() -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: the callback has the required system ABI and process lifetime.
    if unsafe { SetConsoleCtrlHandler(Some(force_exit_console), 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn install_force_exit_handlers() -> std::io::Result<()> {
    Ok(())
}

/// Resolves when the process is asked to terminate; never resolves otherwise.
pub async fn terminate() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_logoff, ctrl_shutdown};
        let (Ok(mut close), Ok(mut brk), Ok(mut logoff), Ok(mut shutdown)) =
            (ctrl_close(), ctrl_break(), ctrl_logoff(), ctrl_shutdown())
        else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = close.recv() => {}
            _ = brk.recv() => {}
            _ = logoff.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    std::future::pending::<()>().await
}

/// A process-level Ctrl+C/SIGINT, distinct from the Ctrl+C byte delivered by a raw terminal.
pub async fn interrupt() {
    #[cfg(unix)]
    {
        let Ok(mut sigint) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) else {
            return std::future::pending().await;
        };
        let _ = sigint.recv().await;
    }
    #[cfg(windows)]
    {
        if tokio::signal::ctrl_c().await.is_err() {
            return std::future::pending().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    std::future::pending::<()>().await
}

/// SIGINT / Ctrl+C as a listener that lives as long as the frontend's loop. A fresh
/// `tokio::signal::ctrl_c()` per `select!` iteration loses interrupts: tokio delivers a signal
/// only to the listeners that exist when it arrives, and the iteration that receives one can
/// still be won by another ready branch (a tap event, a timer tick) — its listener is then
/// dropped with the interrupt in it, and the next iteration's new one never sees it. One
/// listener for the whole loop keeps an interrupt until it is taken.
pub struct Interrupts {
    #[cfg(unix)]
    sig: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    sig: Option<tokio::signal::windows::CtrlC>,
}

impl Interrupts {
    /// Start listening (and install the handler: from now on SIGINT no longer kills mare).
    pub fn new() -> Self {
        Self::listen(true)
    }

    /// `listen = false`: a listener that never fires and installs nothing (SIGINT keeps its
    /// default action).
    pub fn listen(listen: bool) -> Self {
        #[cfg(unix)]
        let sig =
            listen.then(|| tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok()).flatten();
        #[cfg(windows)]
        let sig = listen.then(|| tokio::signal::windows::ctrl_c().ok()).flatten();
        #[cfg(any(unix, windows))]
        return Self { sig };
        #[cfg(not(any(unix, windows)))]
        {
            let _ = listen;
            Self {}
        }
    }

    /// The next interrupt (cancel safe: one that arrives while nobody waits is kept). Never
    /// resolves when the handler couldn't be installed.
    pub async fn recv(&mut self) {
        #[cfg(any(unix, windows))]
        if let Some(sig) = self.sig.as_mut()
            && sig.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// An interrupt that arrives while nobody awaits it (the loop is busy with another branch)
    /// is kept for the next `recv` — `tokio::signal::ctrl_c()` made fresh each time loses it.
    #[test]
    fn an_interrupt_between_receives_is_kept() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut sigint = Interrupts::new();
            unsafe { libc::raise(libc::SIGINT) };
            // let the runtime's signal driver take the signal while nothing awaits `recv`
            tokio::time::sleep(Duration::from_millis(100)).await;
            // the old way, for contrast: a listener made after the signal was taken misses it
            assert!(
                tokio::time::timeout(Duration::from_millis(200), tokio::signal::ctrl_c()).await.is_err(),
                "a listener made after the signal never sees it"
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(5), sigint.recv()).await.is_ok(),
                "the interrupt was lost"
            );
        });
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[test]
    fn first_forceable_signal_begins_drain_and_second_escalates() {
        let draining = AtomicBool::new(false);
        assert_eq!(on_signal(&draining), ShutdownAction::BeginDrain);
        assert_eq!(on_signal(&draining), ShutdownAction::ForceExit);
    }

    #[test]
    fn force_exit_deadline_is_five_seconds_from_drain_start() {
        let start = Instant::now();
        let deadline = ShutdownDeadline::from(start);
        assert_eq!(deadline.remaining(start), Duration::from_secs(5));
        assert!(!deadline.expired(start + Duration::from_millis(4_999)));
        assert!(deadline.expired(start + Duration::from_secs(5)));
    }
}
