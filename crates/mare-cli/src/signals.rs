//! Termination requests → graceful exit: frontends race their main loop against this so plugins
//! still see `app/shutdown` and their ctx disposal (e.g. to release external state).
//! Unix: SIGTERM / SIGHUP. Windows: console close, Ctrl+Break, logoff and system shutdown.
//! Interrupts (SIGINT / Ctrl+C) that cancel a turn come through [`Interrupts`].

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
