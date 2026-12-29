//! Logging and crash reports: the log file subscriber, the panic hook that prepares a redacted
//! report, and writing it when a panic actually ends mare.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

thread_local! {
    static IN_LOG_WRITE: Cell<bool> = const { Cell::new(false) };
    static IN_CRASH_HOOK: Cell<bool> = const { Cell::new(false) };
}

static ACTIVE_LOG_WRITES: AtomicUsize = AtomicUsize::new(0);

/// Returns true while the current thread holds the tracing log writer lock.
pub(crate) fn in_log_write() -> bool {
    IN_LOG_WRITE.get()
}

/// Returns true while any thread holds the tracing log writer lock.
pub(crate) fn is_log_writer_held() -> bool {
    ACTIVE_LOG_WRITES.load(Ordering::SeqCst) > 0
}

/// Mutex-backed `MakeWriter` that prevents re-entrant self-deadlock on the current thread and
/// never blocks during panics or forced exit (`try_lock` + poison recovery).
pub(crate) struct LogWriter<W>(Arc<Mutex<W>>);

impl<W> Clone for LogWriter<W> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<W> LogWriter<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self(Arc::new(Mutex::new(inner)))
    }

    fn enter_guard<'a>(&self, guard: MutexGuard<'a, W>) -> LogGuard<'a, W> {
        let prev = IN_LOG_WRITE.replace(true);
        ACTIVE_LOG_WRITES.fetch_add(1, Ordering::SeqCst);
        LogGuard::Active { guard, prev }
    }

    fn try_acquire(&self) -> Option<LogGuard<'_, W>> {
        match self.0.try_lock() {
            Ok(guard) => Some(self.enter_guard(guard)),
            Err(TryLockError::Poisoned(p)) => Some(self.enter_guard(p.into_inner())),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

pub(crate) enum LogGuard<'a, W> {
    Active { guard: MutexGuard<'a, W>, prev: bool },
    Noop,
}

impl<W> Drop for LogGuard<'_, W> {
    fn drop(&mut self) {
        if let Self::Active { prev, .. } = self {
            ACTIVE_LOG_WRITES.fetch_sub(1, Ordering::SeqCst);
            IN_LOG_WRITE.set(*prev);
        }
    }
}

impl<W: std::io::Write> std::io::Write for LogGuard<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Active { guard, .. } => guard.write(buf),
            Self::Noop => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Active { guard, .. } => guard.flush(),
            Self::Noop => Ok(()),
        }
    }
}

impl<'a, W: std::io::Write + Send + 'static> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter<W> {
    type Writer = LogGuard<'a, W>;

    fn make_writer(&'a self) -> Self::Writer {
        if IN_LOG_WRITE.get() {
            return LogGuard::Noop;
        }
        if std::thread::panicking() || crate::signals::is_force_exiting() {
            return self.try_acquire().unwrap_or(LogGuard::Noop);
        }
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        self.enter_guard(guard)
    }
}

fn resolve_log_filter(val: Option<&str>) -> tracing_subscriber::EnvFilter {
    val.map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| tracing_subscriber::EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| "info".into())
}

/// `MARE_LOG` sets the level / filter (`info` by default; e.g. `debug`, `mare_binding=trace`).
pub(crate) fn init_logging() {
    // opened on the first log line, not at startup
    let writer = LogWriter::new(mare_shared::logfile::Redacting(mare_shared::logfile::Lazy::new(
        &mare_shared::paths::log_dir(),
        mare_shared::logfile::MAX_BYTES,
        mare_shared::logfile::KEEP,
    )));
    let env_log = std::env::var("MARE_LOG").ok();
    let filter = resolve_log_filter(env_log.as_deref());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(writer).try_init();
}

/// Prepare a crash report on panic (version, platform, panic, backtrace, recent events), redacted.
/// It's only written when the panic actually ends mare ([`write_crash_report`], called by
/// [`CrashGuard`] / the TUI's TermGuard): a panic mlua turns into a Lua error is recovered and
/// leaves no report.
pub(crate) fn install_crash_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        struct HookGuard(bool);
        impl Drop for HookGuard {
            fn drop(&mut self) {
                IN_CRASH_HOOK.set(self.0);
            }
        }
        let prev_hook = IN_CRASH_HOOK.replace(true);
        let _guard = HookGuard(prev_hook);
        if prev_hook {
            if !TUI_ACTIVE.load(Ordering::SeqCst) {
                prev(info);
            }
            return;
        }

        let bt = std::backtrace::Backtrace::force_capture();
        let events = mare_kernel::recent_events().join("\n");
        let report = mare_shared::redact::redact_str(&format!(
            "mare {} crash\nos: {} {}\n\n{info}\n\nrecent events:\n{events}\n\nbacktrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        *PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
        // Never invoke tracing if the panicking thread already holds the log writer mutex (e.g.,
        // panic inside the log writer itself) — doing so would self-deadlock before reporting.
        if !in_log_write() {
            tracing::error!("panic: {}", mare_shared::redact::redact_str(&info.to_string()));
        }
        // never write to the terminal while the TUI owns it; if the panic ends mare, TermGuard
        // prints the report path after restoring the terminal
        if !TUI_ACTIVE.load(Ordering::SeqCst) {
            prev(info);
        }
    }));
}

/// The newest panic's report, not yet written (recovered panics never get written).
static PENDING_REPORT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Write the pending crash report to `<state>/crashes/<time>/report.txt` (once); returns its path.
pub(crate) fn write_crash_report() -> Option<std::path::PathBuf> {
    let mut last = LAST_PANIC_REPORT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(report) = PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()).take()
        && let Some(path) = write_crash_report_in(&mare_shared::paths::crash_dir(), &report)
    {
        *last = Some(path);
    }
    last.clone()
}

fn write_crash_report_in(crash_root: &std::path::Path, report: &str) -> Option<std::path::PathBuf> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dir = crash_root.join(stamp.to_string());
    let path = dir.join("report.txt");
    if mare_shared::private::create_dir_all(&dir).is_ok()
        && mare_shared::paths::write_atomic(&path, report.as_bytes(), mare_shared::paths::WriteMode::Private).is_ok()
    {
        return Some(path);
    }
    None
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
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr().lock(), "mare: crashed; report saved to {}", p.display());
        }
    }
}

/// Set while the TUI owns the terminal (raw mode): the panic hook stays silent then.
pub(crate) static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The written crash report (the TUI prints it after restoring the terminal on a fatal panic).
pub(crate) static LAST_PANIC_REPORT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn diagnostics_crash_report_creates_private_file_and_directories() {
        let root = tempfile::tempdir().unwrap();
        let crashes = root.path().join("crashes");
        let path = write_crash_report_in(&crashes, "private backtrace").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&crashes).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "private backtrace");
    }
}

#[cfg(test)]
mod deadlock_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use tracing_subscriber::fmt::MakeWriter;

    struct PanicOnWrite(bool);
    impl std::io::Write for PanicOnWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0 {
                panic!("simulated panic inside log writer");
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn panic_inside_log_writer_does_not_deadlock_crash_hook_or_poison_future_writes() {
        const CHILD: &str = "MARE_LOG_WRITER_PANIC_CHILD";
        if std::env::var_os(CHILD).is_some() {
            install_crash_hook();
            let writer = LogWriter::new(PanicOnWrite(true));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(writer)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
            let _crash = CrashGuard;
            tracing::info!("trigger writer panic");
            unreachable!("writer panic must unwind");
        }
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::deadlock_tests::panic_inside_log_writer_does_not_deadlock_crash_hook_or_poison_future_writes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("MARE_HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            // A deadlocked child never exits. The limit leaves time to start the test binary and
            // resolve the backtrace's symbols on a loaded machine.
            if start.elapsed() > std::time::Duration::from_secs(60) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("crash hook self-deadlocked when panic happened inside LogWriter");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(!status.success(), "panicking child must exit non-zero");
        let mut stderr = String::new();
        use std::io::Read as _;
        child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert!(stderr.contains("simulated panic inside log writer"), "stderr={stderr}");
        assert!(stderr.contains("mare: crashed; report saved to"), "stderr={stderr}");
    }

    #[test]
    fn caught_panic_inside_log_writer_does_not_poison_subsequent_writes() {
        let writer = LogWriter::new(PanicOnWrite(true));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            use std::io::Write as _;
            let mut g = writer.make_writer();
            // Re-entrant call while lock is held yields Noop instead of deadlocking.
            let mut nested = writer.make_writer();
            assert!(matches!(nested, LogGuard::Noop));
            nested.write_all(b"noop").unwrap();
            let _ = g.write_all(b"boom");
        }));
        assert!(res.is_err());
        assert!(!in_log_write());
        assert!(!is_log_writer_held());
        // Mutex is recovered cleanly even after unwind.
        use std::io::Write as _;
        let mut next = writer.make_writer();
        if let LogGuard::Active { ref mut guard, .. } = next {
            guard.0 = false;
        }
        next.write_all(b"ok").unwrap();
    }

    #[test]
    fn resolve_log_filter_accepts_bare_target_and_falls_back_on_invalid_syntax() {
        let bare = super::resolve_log_filter(Some("tokio"));
        assert_eq!(bare.to_string(), "tokio=trace");
        let empty = super::resolve_log_filter(Some("   "));
        assert_eq!(empty.to_string(), "info");
        let bad = super::resolve_log_filter(Some("mare_host[invalid"));
        assert_eq!(bad.to_string(), "info");
    }
}
