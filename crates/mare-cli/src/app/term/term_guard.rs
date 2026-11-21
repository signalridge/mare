//! Terminal modes: entering, handing over, taking back; Ctrl+Z.

use crate::app::*;

/// Ctrl+Z: restore the terminal, stop the process like any job (SIGTSTP), and re-enter the
/// TUI with a full redraw once the shell continues us (SIGCONT).
pub(in crate::app) fn suspend(app: &mut App, guard: &TermGuard) {
    app.renderer.erase();
    suspend_terminal(guard);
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

fn suspend_terminal(guard: &TermGuard) {
    guard.leave();
    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    // execution resumes here after SIGCONT
    guard.reenter();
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
    if mare_tui::modes::handed_off() {
        return;
    }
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
        // Dropping termina also restores termios; do not disturb a program that owns the tty.
        if !mare_tui::modes::handed_off() {
            self.leave();
            // the console modes and code pages as they were (Windows), the SIGWINCH handler off
            tty::close();
        }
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

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;

    // Run the real terminal mode calls in a separate process with its own pseudoterminal.
    fn in_pty(test: &str, expect_stop: bool) -> Option<Vec<u8>> {
        const CHILD: &str = "MARE_TERM_GUARD_PTY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return None;
        }
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes both descriptors on success.
        assert_eq!(
            unsafe {
                libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
            },
            0
        );
        // SAFETY: each successful openpty descriptor is owned exactly once.
        let mut master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: these descriptors belong to this fixture; stdio is duplicated on exec.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
        }
        let original = attrs_for(master.as_raw_fd());
        let state = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_STATE_HOME", state.path())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::piped());
        if expect_stop {
            // SAFETY: setpgid is async-signal-safe and keeps the test runner outside the job.
            unsafe {
                command
                    .pre_exec(|| if libc::setpgid(0, 0) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
            }
        }
        let mut child = command.spawn().unwrap();
        drop(command);
        drop(slave);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let pid = child.id() as libc::pid_t;
        let watchdog = std::thread::spawn(move || {
            if matches!(done_rx.recv_timeout(Duration::from_secs(10)), Err(std::sync::mpsc::RecvTimeoutError::Timeout))
            {
                // SAFETY: bound a stuck fixture without sending a signal to the test runner.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        });
        let mut stopped_result = None;
        if expect_stop {
            let mut status = 0;
            let waited = loop {
                // SAFETY: this waits only for the isolated child, including its stop notification.
                let result = unsafe { libc::waitpid(child.id() as libc::pid_t, &mut status, libc::WUNTRACED) };
                if result >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break result;
                }
            };
            let stopped = waited > 0 && libc::WIFSTOPPED(status);
            // Record the state before resuming; always resume or kill before asserting.
            let mut stopped_attrs = unsafe { std::mem::zeroed::<libc::termios>() };
            let attr_result =
                if stopped { unsafe { libc::tcgetattr(master.as_raw_fd(), &mut stopped_attrs) } } else { -1 };
            let mut continued = -1;
            if stopped {
                // SAFETY: SIGCONT targets only the stopped fixture child.
                continued = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGCONT) };
            }
            if waited < 0 || (stopped && continued != 0) {
                let _ = child.kill();
            }
            stopped_result = Some((waited, status, stopped, continued, attr_result, stopped_attrs.c_lflag));
        }
        let output = child.wait_with_output();
        let _ = done_tx.send(());
        watchdog.join().unwrap();
        if let Some((waited, status, stopped, continued, attr_result, lflag)) = stopped_result {
            assert!(stopped, "fixture did not stop on SIGTSTP: wait={waited} status={status}");
            assert_eq!(continued, 0);
            assert_eq!(libc::WSTOPSIG(status), libc::SIGTSTP);
            assert_eq!(attr_result, 0);
            assert_eq!(lflag, original.c_lflag, "terminal must be cooked while stopped");
        }
        let output = output.unwrap();
        assert!(output.status.success(), "PTY child failed: {}", String::from_utf8_lossy(&output.stderr));
        let mut terminal = Vec::new();
        // A PTY master can return EIO, rather than EOF, after its final slave closes.
        let _ = master.read_to_end(&mut terminal);
        Some(terminal)
    }

    fn attrs_for(fd: libc::c_int) -> libc::termios {
        // SAFETY: tcgetattr fills a valid termios structure for the child PTY.
        let mut value = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut value) }, 0);
        value
    }

    fn attrs() -> libc::termios {
        attrs_for(libc::STDOUT_FILENO)
    }

    fn set_attrs(value: &libc::termios) {
        // SAFETY: value is an initialized termios obtained from the child PTY.
        assert_eq!(unsafe { libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, value) }, 0);
    }

    fn signal_handler(signal: libc::c_int) -> libc::sighandler_t {
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        // SAFETY: querying the current disposition writes into an initialized structure.
        assert_eq!(unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) }, 0);
        action.sa_sigaction
    }

    #[test]
    fn handoff_resume_and_drop_restore_owned_terminal_modes() {
        if in_pty("app::term::term_guard::tests::handoff_resume_and_drop_restore_owned_terminal_modes", false).is_some()
        {
            return;
        }
        let _lock = mare_tui::out::test_lock();
        mare_tui::out::capture(true);
        let mut original = attrs();
        original.c_lflag |= libc::ECHO | libc::ICANON | libc::ISIG;
        set_attrs(&original);
        let guard = TermGuard::enter().unwrap();
        assert_eq!(attrs().c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG), 0);
        guard.enable_kitty();
        mare_tui::modes::set_mouse(true);
        let entered = String::from_utf8(mare_tui::out::capture(true)).unwrap();
        assert!(entered.contains("\x1b[?2004h\x1b[?1004h\x1b[>1u"), "{entered:?}");
        assert!(entered.contains("\x1b[?1002h\x1b[?1006h"), "{entered:?}");

        guard.leave();
        let left = String::from_utf8(mare_tui::out::capture(true)).unwrap();
        assert!(left.starts_with("\x1b[<1u\x1b[0m\x1b[?25h"), "{left:?}");
        assert!(left.contains("\x1b[?2004l\x1b[?1004l"), "{left:?}");
        assert_eq!(attrs().c_lflag, original.c_lflag);
        assert!(!crate::TUI_ACTIVE.load(Ordering::SeqCst));

        // An editor owns the PTY now; a second handoff must not reset its termios.
        let mut editor = attrs();
        editor.c_lflag &= !(libc::ECHO | libc::ICANON);
        set_attrs(&editor);
        guard.leave();
        assert_eq!(attrs().c_lflag, editor.c_lflag);
        assert!(mare_tui::out::capture(true).is_empty());

        guard.reenter();
        assert_eq!(attrs().c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG), 0);
        assert!(crate::TUI_ACTIVE.load(Ordering::SeqCst));
        let resumed = String::from_utf8(mare_tui::out::capture(true)).unwrap();
        assert!(resumed.contains("\x1b[?2004h\x1b[?1004h\x1b[>1u"), "{resumed:?}");
        assert!(resumed.contains("\x1b[?1002h\x1b[?1006h"), "{resumed:?}");
        drop(guard);
        assert!(!mare_tui::out::busy(), "exit must drain queued terminal resets before returning");
        let exit = String::from_utf8(mare_tui::out::capture(false)).unwrap();
        assert!(exit.starts_with("\x1b[<1u\x1b[0m\x1b[?25h"), "{exit:?}");
        assert!(exit.contains("\x1b[?2004l\x1b[?1004l"), "{exit:?}");
        assert_eq!(attrs().c_lflag, original.c_lflag);
        assert!(!crate::TUI_ACTIVE.load(Ordering::SeqCst));
    }

    #[test]
    fn dropping_handed_off_guard_does_not_restore_over_the_editor() {
        if in_pty("app::term::term_guard::tests::dropping_handed_off_guard_does_not_restore_over_the_editor", false)
            .is_some()
        {
            return;
        }
        let _lock = mare_tui::out::test_lock();
        mare_tui::out::capture(true);
        let guard = TermGuard::enter().unwrap();
        guard.leave();
        let mut editor = attrs();
        editor.c_lflag &= !(libc::ECHO | libc::ICANON);
        set_attrs(&editor);
        mare_tui::out::capture(true);
        drop(guard);
        assert_eq!(attrs().c_lflag, editor.c_lflag);
        assert!(mare_tui::out::capture(false).is_empty());
        tty::close(); // the simulated editor has now relinquished the terminal
    }

    #[test]
    fn sigtstp_handoff_restores_terminal_until_sigcont() {
        if in_pty("app::term::term_guard::tests::sigtstp_handoff_restores_terminal_until_sigcont", true).is_some() {
            return;
        }
        let _lock = mare_tui::out::test_lock();
        mare_tui::out::capture(true);
        // SAFETY: signal state is changed only in this isolated fixture process.
        unsafe {
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTSTP);
            assert_eq!(libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()), 0);
        }
        let handlers = [signal_handler(libc::SIGTSTP), signal_handler(libc::SIGCONT)];
        let guard = TermGuard::enter().unwrap();
        guard.enable_kitty();
        mare_tui::modes::set_mouse(true);
        mare_tui::out::capture(true);
        suspend_terminal(&guard);
        assert_eq!([signal_handler(libc::SIGTSTP), signal_handler(libc::SIGCONT)], handlers);
        assert_eq!(attrs().c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG), 0);
        assert!(crate::TUI_ACTIVE.load(Ordering::SeqCst));
        let output = String::from_utf8(mare_tui::out::capture(true)).unwrap();
        let stop = output.find("\x1b[<1u\x1b[0m\x1b[?25h").unwrap();
        let resume = output.find("\x1b[?2004h\x1b[?1004h\x1b[>1u").unwrap();
        assert!(stop < resume && output[resume..].contains("\x1b[?1002h\x1b[?1006h"), "{output:?}");
        drop(guard);
        assert!(!mare_tui::out::busy());
        mare_tui::out::capture(false);
    }

    #[test]
    fn guard_drop_flushes_terminal_resets_before_process_exit() {
        if let Some(output) =
            in_pty("app::term::term_guard::tests::guard_drop_flushes_terminal_resets_before_process_exit", false)
        {
            let output = String::from_utf8_lossy(&output);
            let pushed = output.find("\x1b[>1u").expect("kitty mode was enabled");
            let reset = output.find("\x1b[<1u\x1b[0m\x1b[?25h").expect("exit resets reached the PTY");
            assert!(pushed < reset && output[reset..].contains("\x1b[?2004l\x1b[?1004l"), "{output:?}");
            return;
        }
        let guard = TermGuard::enter().unwrap();
        guard.enable_kitty();
        drop(guard);
        // SAFETY: only the isolated fixture exits; this exposes queued output lost on immediate exit.
        unsafe { libc::_exit(0) }
    }
}
