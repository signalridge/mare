//! Logging and crash reports: the log file subscriber, the panic hook that prepares a redacted
//! report, and writing it when a panic actually ends mare.

/// `MARE_LOG` sets the level / filter (`info` by default; e.g. `debug`, `mare_binding=trace`).
pub(crate) fn init_logging() {
    // opened on the first log line, not at startup
    let writer = std::sync::Mutex::new(mare_shared::logfile::Redacting(mare_shared::logfile::Lazy::new(
        &mare_shared::paths::log_dir(),
        mare_shared::logfile::MAX_BYTES,
        mare_shared::logfile::KEEP,
    )));
    let filter = tracing_subscriber::EnvFilter::try_from_env("MARE_LOG").unwrap_or_else(|_| "info".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(writer).try_init();
}

/// Prepare a crash report on panic (version, platform, panic, backtrace, recent events), redacted.
/// It's only written when the panic actually ends mare ([`write_crash_report`], called by
/// [`CrashGuard`] / the TUI's TermGuard): a panic mlua turns into a Lua error is recovered and
/// leaves no report (SPEC §5.1 "日志和崩溃记录").
pub(crate) fn install_crash_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let events = mare_kernel::recent_events().join("\n");
        let report = mare_shared::redact::redact_str(&format!(
            "mare {} crash\nos: {} {}\n\n{info}\n\nrecent events:\n{events}\n\nbacktrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        tracing::error!("panic: {}", mare_shared::redact::redact_str(&info.to_string()));
        *PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
        // never write to the terminal while the TUI owns it; if the panic ends mare, TermGuard
        // prints the report path after restoring the terminal
        if !TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
            prev(info);
        }
    }));
}

/// The newest panic's report, not yet written (recovered panics never get written).
static PENDING_REPORT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Write the pending crash report to `<state>/crashes/<time>/report.txt` (once); returns its path.
pub(crate) fn write_crash_report() -> Option<std::path::PathBuf> {
    let mut last = LAST_PANIC_REPORT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(report) = PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let stamp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let dir = mare_shared::paths::state_dir().join("crashes").join(stamp.to_string());
        if std::fs::create_dir_all(&dir).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            let path = dir.join("report.txt");
            if std::fs::write(&path, report).is_ok() {
                *last = Some(path);
            }
        }
    }
    last.clone()
}

/// Dropped while the main thread unwinds out of `main` (a fatal panic outside the TUI): writes
/// the crash report and says where it is.
pub(crate) struct CrashGuard;

impl Drop for CrashGuard {
    fn drop(&mut self) {
        if std::thread::panicking()
            && !TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
            && let Some(p) = write_crash_report()
        {
            eprintln!("mare: crashed; report saved to {}", p.display());
        }
    }
}

/// Set while the TUI owns the terminal (raw mode): the panic hook stays silent then.
pub(crate) static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The written crash report (the TUI prints it after restoring the terminal on a fatal panic).
pub(crate) static LAST_PANIC_REPORT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
