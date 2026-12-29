//! `mare.clipboard.copy(text) -> {ok, method, error?, verified}`: one clipboard
//! back end for `/copy`, overlays and selection copy (Apache-2.0); the order:
//!
//! 1. **SSH session** (`SSH_TTY` / `SSH_CONNECTION`, or live tmux session environment on
//!    reattach): the native clipboard belongs to the remote machine, so use tmux's clipboard
//!    (`tmux load-buffer -w -t <client> -`) inside tmux, otherwise OSC 52.
//! 2. **Local WSL session**: bounded Windows clipboard (`powershell.exe Set-Clipboard`) first so
//!    an unresponsive WSLg X11 display cannot stall copy; then bounded native clipboard
//!    (`arboard`), finally the terminal path (tmux, then OSC 52).
//! 3. **Local non-WSL session**: native clipboard (`arboard`) first, then the terminal path
//!    (tmux, then OSC 52).
//!
//! Every copy detects afresh (a clipboard tool installed after startup is found). On Linux the
//! `arboard` handle is kept until mare exits (X11 / some Wayland compositors serve the contents
//! from the writing process). OSC 52 goes through the TUI's single write
//! exit (`UiShared::osc52`) or, without a TUI, straight to `/dev/tty` — never stdout,
//! which carries headless output. An OSC 52 copy can't be confirmed: `verified = false`.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mare_shared::ui::UiShared;
use mlua::{Lua, Table};

/// Maximum raw bytes put into an OSC 52 sequence.
pub const OSC52_MAX_RAW_BYTES: usize = 100_000;

/// Maximum time a clipboard helper subprocess (`powershell.exe`, `tmux`) may run before being
/// killed so copy can fall back to OSC 52 instead of hanging forever.
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(3);

/// Maximum time for bounded tmux environment/client metadata queries.
const TMUX_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Fallback PowerShell path on WSL when `powershell.exe` is not on `PATH` (for example under `sudo`
/// or stripped PATH in minimal shells).
#[cfg(any(target_os = "linux", test))]
pub(crate) const WSL_POWERSHELL_FALLBACK_EXE: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";

/// Maximum time for native clipboard initialization and copy (`arboard::Clipboard::new` +
/// `set_text`) on WSL before timing out so an unresponsive WSLg X11 display cannot prevent
/// fallback.
#[cfg(target_os = "linux")]
pub(crate) const WSL_NATIVE_INIT_TIMEOUT: Duration = Duration::from_secs(1);

/// Which path put the text on a clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Native,
    Tmux,
    Osc52,
    Wsl,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Tmux => "tmux",
            Self::Osc52 => "osc52",
            Self::Wsl => "wsl",
        }
    }
}

/// The environment the choice depends on (detected on every copy).
#[derive(Clone, Copy, Debug, Default)]
pub struct CopyEnvironment {
    pub ssh: bool,
    pub wsl: bool,
    pub tmux: bool,
}

impl CopyEnvironment {
    pub fn detect() -> Self {
        let var = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let pane_ssh = var("SSH_TTY") || var("SSH_CONNECTION");
        let tmux = mare_shared::ansi::has_tmux_session(|k| std::env::var(k).ok());
        let ssh = if tmux { detect_tmux_ssh(pane_ssh, TMUX_LOOKUP_TIMEOUT) } else { pane_ssh };
        Self { ssh, wsl: is_wsl(), tmux }
    }
}

pub use mare_shared::ui::ClipboardBackend as BackendPreference;

/// The copy back ends, injectable so the choice is tested without touching a real clipboard.
pub struct Backends<'a> {
    pub native: &'a dyn Fn(&str) -> Result<(), String>,
    pub wsl: &'a dyn Fn(&str) -> Result<(), String>,
    pub tmux: &'a dyn Fn(&str) -> Result<(), String>,
    pub osc52: &'a dyn Fn(&str) -> Result<(), String>,
}

/// Pick and run the clipboard copy path for `env` using automatic backend selection; the error
/// lists every attempt.
#[cfg(test)]
pub fn copy_with(text: &str, env: CopyEnvironment, b: &Backends) -> Result<Method, String> {
    copy_with_preference(text, env, BackendPreference::Auto, b)
}

/// Pick and run the clipboard copy path for `env` and `pref`; when `pref` is
/// [`BackendPreference::Terminal`], copy directly through the terminal (tmux or OSC 52) without
/// calling local `native` or `wsl` backends.
pub fn copy_with_preference(
    text: &str,
    env: CopyEnvironment,
    pref: BackendPreference,
    b: &Backends,
) -> Result<Method, String> {
    if pref == BackendPreference::Terminal {
        return terminal_copy(text, env.tmux, b).map_err(|e| {
            if env.tmux {
                format!("terminal clipboard copy failed: {e}")
            } else {
                format!("OSC 52 clipboard copy failed: {e}")
            }
        });
    }
    if env.ssh {
        // the native clipboard would write to the remote machine
        return terminal_copy(text, env.tmux, b).map_err(|e| {
            if env.tmux {
                format!("terminal clipboard copy failed over SSH: {e}")
            } else {
                format!("OSC 52 clipboard copy failed over SSH: {e}")
            }
        });
    }
    let local_result = if env.wsl {
        // Windows-first on WSL: avoid stalling on an unresponsive WSLg X11 display when
        // the bounded Windows clipboard helper works.
        match (b.wsl)(text) {
            Ok(()) => Ok(Method::Wsl),
            Err(wsl_err) => match (b.native)(text) {
                Ok(()) => Ok(Method::Native),
                Err(native_err) => Err(format!("WSL clipboard: {wsl_err}; native clipboard: {native_err}")),
            },
        }
    } else {
        match (b.native)(text) {
            Ok(()) => Ok(Method::Native),
            Err(native_err) => Err(format!("native clipboard: {native_err}")),
        }
    };
    // Copy locally first so an X11 SelectionClear from a terminal write cannot race with
    // arboard reusing its ownership window. In persistent tmux sessions, still forward to the
    // active tmux client even when local copying succeeded (a local client may have reattached
    // after SSH and cleared session-level SSH_CONNECTION while the SSH client remains attached).
    let terminal_result = env.tmux.then(|| terminal_copy(text, true, b));
    match local_result {
        Ok(method) => Ok(method),
        Err(local_err) => terminal_result.unwrap_or_else(|| terminal_copy(text, env.tmux, b)).map_err(|e| {
            let term = if env.tmux { "terminal" } else { "OSC 52" };
            format!("{local_err}; {term} fallback: {e}")
        }),
    }
}

/// Through the terminal, preferring tmux's own clipboard (no DCS passthrough needed).
fn terminal_copy(text: &str, tmux: bool, b: &Backends) -> Result<Method, String> {
    if tmux {
        match (b.tmux)(text) {
            Ok(()) => return Ok(Method::Tmux),
            Err(tmux_err) => {
                return (b.osc52)(text)
                    .map(|()| Method::Osc52)
                    .map_err(|e| format!("tmux clipboard: {tmux_err}; OSC 52 fallback: {e}"));
            }
        }
    }
    (b.osc52)(text).map(|()| Method::Osc52)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn is_wsl_env(
    wsl_distro_name: Option<&str>,
    wsl_interop: Option<&str>,
    osrelease: Option<&str>,
    proc_version: Option<&str>,
) -> bool {
    let non_empty = |v: Option<&str>| v.is_some_and(|s| !s.is_empty());
    let has_marker = |s: Option<&str>| {
        s.is_some_and(|r| {
            let lower = r.to_ascii_lowercase();
            lower.contains("microsoft") || lower.contains("wsl")
        })
    };
    non_empty(wsl_distro_name) || non_empty(wsl_interop) || has_marker(osrelease) || has_marker(proc_version)
}

#[cfg(target_os = "linux")]
pub(crate) fn is_wsl() -> bool {
    let distro = std::env::var("WSL_DISTRO_NAME").ok();
    let interop = std::env::var("WSL_INTEROP").ok();
    if is_wsl_env(distro.as_deref(), interop.as_deref(), None, None) {
        return true;
    }
    let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    if is_wsl_env(None, None, osrelease.as_deref(), None) {
        return true;
    }
    let proc_version = std::fs::read_to_string("/proc/version").ok();
    is_wsl_env(None, None, None, proc_version.as_deref())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_wsl() -> bool {
    false
}

// ---- back ends ----------------------------------------------------------------------------------

/// Linux: the handle that serves the clipboard contents, kept until mare exits.
#[cfg(target_os = "linux")]
static LEASE: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

/// Single-caller bounded native clipboard gate. Prevents hung WSLg X11 displays from stalling
/// callers or leaking parallel threads, avoids holding the mutex across blocking I/O, and
/// discards timed-out receivers so a late result from an earlier attempt is never returned to a
/// subsequent caller.
#[cfg(any(target_os = "linux", test))]
pub(crate) struct BoundedNativeSlot {
    busy: std::sync::Mutex<bool>,
    ready: std::sync::Condvar,
    op_label: &'static str,
    thread_name: &'static str,
}

#[cfg(any(target_os = "linux", test))]
impl BoundedNativeSlot {
    pub(crate) const fn new(op_label: &'static str, thread_name: &'static str) -> Self {
        Self { busy: std::sync::Mutex::new(false), ready: std::sync::Condvar::new(), op_label, thread_name }
    }

    pub(crate) fn run_with_timeout<T: Send + 'static>(
        &'static self,
        timeout: Duration,
        op: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let deadline = Instant::now() + timeout;
        {
            let mut busy = self.busy.lock().unwrap_or_else(|p| p.into_inner());
            while *busy {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(format!("{} timed out after {}ms", self.op_label, timeout.as_millis()));
                }
                let (guard, wait_res) = self.ready.wait_timeout(busy, remaining).unwrap_or_else(|p| p.into_inner());
                busy = guard;
                if wait_res.timed_out() && *busy {
                    return Err(format!("{} timed out after {}ms", self.op_label, timeout.as_millis()));
                }
            }
            *busy = true;
        }

        struct SlotGuard(&'static BoundedNativeSlot);
        impl Drop for SlotGuard {
            fn drop(&mut self) {
                let mut busy = self.0.busy.lock().unwrap_or_else(|p| p.into_inner());
                *busy = false;
                self.0.ready.notify_all();
            }
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let guard = SlotGuard(self);
        if let Err(err) = std::thread::Builder::new().name(self.thread_name.into()).spawn(move || {
            let _guard = guard;
            let _ = tx.send(op());
        }) {
            return Err(format!("failed to start {}: {err}", self.op_label));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(inner) => inner,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("{} timed out after {}ms", self.op_label, timeout.as_millis()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{} exited unexpectedly", self.op_label))
            }
        }
    }
}

#[cfg(target_os = "linux")]
static WSL_NATIVE_COPY: BoundedNativeSlot = BoundedNativeSlot::new("native clipboard copy", "mare-wsl-clipboard-copy");

/// Convert an internal `arboard::Error` into a concise user-facing message.
pub(crate) fn format_arboard_error(err: &arboard::Error, initializing: bool) -> anyhow::Error {
    if initializing {
        return anyhow::anyhow!("no clipboard backend or display available");
    }
    let msg = match err {
        arboard::Error::ClipboardNotSupported => "no clipboard backend available",
        arboard::Error::ClipboardOccupied => "clipboard is occupied by another application",
        arboard::Error::ConversionFailure => "clipboard contents could not be decoded",
        _ => "no clipboard backend or display available",
    };
    anyhow::anyhow!(msg)
}

/// Read text when present; an incompatible or empty clipboard is not an error.
pub fn read_text() -> anyhow::Result<Option<String>> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format_arboard_error(&e, true))?;
    match clipboard.get_text() {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(err) => Err(format_arboard_error(&err, false)),
    }
}

#[cfg(target_os = "linux")]
fn store_linux_lease(cb: arboard::Clipboard) {
    *LEASE.lock().unwrap_or_else(|p| p.into_inner()) = Some(cb);
}

#[cfg(not(target_os = "linux"))]
fn store_linux_lease(_cb: arboard::Clipboard) {}

fn finish_native_copy(mut cb: arboard::Clipboard, text: &str) -> Result<(), String> {
    cb.set_text(text).map_err(|e| format!("failed to set clipboard text: {e}"))?;
    store_linux_lease(cb);
    Ok(())
}

pub fn native_copy(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let _quiet = SuppressStderr::new();
    let cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
    finish_native_copy(cb, text)
}

#[cfg(any(target_os = "linux", test))]
fn wsl_native_copy_with<C: Send + 'static>(
    slot: &'static BoundedNativeSlot,
    timeout: Duration,
    text: &str,
    open_and_set: impl FnOnce(String) -> Result<C, String> + Send + 'static,
) -> Result<C, String> {
    let owned = text.to_owned();
    slot.run_with_timeout(timeout, move || open_and_set(owned))
}

/// Bounded native clipboard path used exclusively on WSL so a stalled WSLg X11 display (either
/// during initialization or during `set_text`) cannot prevent fallback to terminal / OSC 52.
fn wsl_native_copy(text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let cb = wsl_native_copy_with(&WSL_NATIVE_COPY, WSL_NATIVE_INIT_TIMEOUT, text, |owned| {
            let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
            cb.set_text(&owned).map_err(|e| format!("failed to set clipboard text: {e}"))?;
            Ok(cb)
        })?;
        store_linux_lease(cb);
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        native_copy(text)
    }
}

fn kill_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: `child.id()` is the process group leader created by `process_group(0)`.
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for `child` up to `timeout`, draining pipes on helper threads so a full pipe cannot
/// deadlock and killing + reaping the process (and its Unix process group) on timeout.
fn wait_child_with_timeout(
    mut child: std::process::Child,
    cmd: &str,
    stdin_bytes: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let stdin_handle = if let Some(bytes) = stdin_bytes {
        let Some(mut stdin) = child.stdin.take() else {
            kill_child(&mut child);
            return Err(format!("failed to open {cmd} stdin"));
        };
        Some(std::thread::spawn(move || stdin.write_all(&bytes)))
    } else {
        None
    };
    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            buf
        })
    });

    const CHILD_POLL_INITIAL: Duration = Duration::from_millis(2);
    const CHILD_POLL_MAX: Duration = Duration::from_millis(20);
    let deadline = Instant::now() + timeout;
    let mut poll = CHILD_POLL_INITIAL;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_child(&mut child);
                    // Do not block joining pipe threads if a surviving descendant still holds FDs.
                    drop((stdin_handle, stdout_handle, stderr_handle));
                    return Err(format!("{cmd} timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
                poll = (poll * 2).min(CHILD_POLL_MAX);
            }
            Err(e) => {
                kill_child(&mut child);
                drop((stdin_handle, stdout_handle, stderr_handle));
                return Err(format!("failed to wait for {cmd}: {e}"));
            }
        }
    };

    let write_err = stdin_handle.and_then(|h| h.join().ok()).and_then(Result::err);
    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if let Some(e) = write_err
        && !status.success()
    {
        return Err(format!("failed to write to {cmd}: {e}"));
    }
    Ok(std::process::Output { status, stdout, stderr })
}

fn spawn_helper(
    cmd: &str,
    args: &[&str],
    pipe_stdin: bool,
    pipe_stdout: bool,
) -> Result<std::process::Child, BoundedCommandError> {
    let mut command = std::process::Command::new(cmd);
    command
        .args(args)
        .stdin(if pipe_stdin { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(if pipe_stdout { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BoundedCommandError::NotFound(format!("{cmd} not found: {e}"))
        } else {
            BoundedCommandError::Spawn(format!("failed to spawn {cmd}: {e}"))
        }
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundedCommandError {
    NotFound(String),
    Spawn(String),
    TimedOut(String),
    OutputTooLarge { cmd: String, limit: usize },
    NonZero { cmd: String, code: Option<i32>, stderr: String },
}

impl std::fmt::Display for BoundedCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(msg) | Self::Spawn(msg) | Self::TimedOut(msg) => f.write_str(msg),
            Self::OutputTooLarge { cmd, limit } => write!(f, "{cmd} output exceeds {limit} byte limit"),
            Self::NonZero { cmd, code, stderr } => {
                if !stderr.is_empty() {
                    write!(f, "{cmd} failed: {stderr}")
                } else if let Some(code) = code {
                    write!(f, "{cmd} exited with status {code}")
                } else {
                    write!(f, "{cmd} terminated by signal")
                }
            }
        }
    }
}

impl std::error::Error for BoundedCommandError {}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn run_with_wsl_powershell_fallback<T, F>(
    fallback_exe_exists: bool,
    mut run_cmd: F,
) -> Result<T, BoundedCommandError>
where
    F: FnMut(&str) -> Result<T, BoundedCommandError>,
{
    match run_cmd("powershell.exe") {
        Err(BoundedCommandError::NotFound(_)) if fallback_exe_exists => run_cmd(WSL_POWERSHELL_FALLBACK_EXE),
        other => other,
    }
}

/// Run `cmd args` with bounded wall-clock timeout and bounded stdout/stderr reads, killing the
/// child (and its Unix process group) promptly on timeout or stdout cap overflow — including if a
/// surviving descendant keeps stdout/stderr open after the direct child exits.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) fn run_command_bytes_bounded(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Result<Vec<u8>, BoundedCommandError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    const MAX_STDERR_BYTES: u64 = 64 * 1024;
    const CHILD_POLL_INITIAL: Duration = Duration::from_millis(2);
    const CHILD_POLL_MAX: Duration = Duration::from_millis(20);

    let mut command = std::process::Command::new(cmd);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BoundedCommandError::NotFound(format!("{cmd} not found: {e}"))
        } else {
            BoundedCommandError::Spawn(format!("failed to spawn {cmd}: {e}"))
        }
    })?;

    #[cfg(unix)]
    let child_pid = child.id() as libc::pid_t;
    let terminate = |child: &mut std::process::Child, status_observed: bool| {
        if !status_observed {
            kill_child(child);
        } else {
            #[cfg(unix)]
            if child_pid > 0 {
                // SAFETY: `child_pid` is the process group created by `process_group(0)` and
                // remains active while any descendant holds stdout/stderr open.
                unsafe {
                    let _ = libc::kill(-child_pid, libc::SIGKILL);
                }
            }
        }
    };

    let overflow = Arc::new(AtomicBool::new(false));
    let overflow_reader = overflow.clone();
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_handle = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut limited = out.take(max_stdout_bytes as u64 + 1);
            let read_res = limited.read_to_end(&mut buf);
            if buf.len() > max_stdout_bytes {
                overflow_reader.store(true, Ordering::Release);
            }
            let _ = stdout_tx.send(read_res.map(|_| buf));
        })
    });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.by_ref().take(MAX_STDERR_BYTES).read_to_end(&mut buf);
            // Drain excess stderr instead of closing the pipe early so verbose helpers don't SIGPIPE.
            let _ = std::io::copy(&mut err, &mut std::io::sink());
            let _ = stderr_tx.send(buf);
        })
    });

    let deadline = Instant::now() + timeout;
    let mut poll = CHILD_POLL_INITIAL;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut stdout_res: Option<Result<Vec<u8>, String>> = stdout_handle.is_none().then(|| Ok(Vec::new()));
    let mut stderr_buf: Option<Vec<u8>> = stderr_handle.is_none().then(Vec::new);

    loop {
        if stdout_res.is_none() {
            match stdout_rx.try_recv() {
                Ok(res) => stdout_res = Some(res.map_err(|e| e.to_string())),
                Err(mpsc::TryRecvError::Disconnected) => {
                    stdout_res = Some(Err("stdout reader thread exited unexpectedly".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr_buf.is_none() {
            match stderr_rx.try_recv() {
                Ok(buf) => stderr_buf = Some(buf),
                Err(mpsc::TryRecvError::Disconnected) => stderr_buf = Some(Vec::new()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if overflow.load(Ordering::Acquire) {
            terminate(&mut child, status.is_some());
            drop((stdout_handle, stderr_handle));
            return Err(BoundedCommandError::OutputTooLarge { cmd: cmd.to_string(), limit: max_stdout_bytes });
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => status = Some(st),
                Ok(None) => {}
                Err(e) => {
                    kill_child(&mut child);
                    drop((stdout_handle, stderr_handle));
                    return Err(BoundedCommandError::Spawn(format!("failed to wait for {cmd}: {e}")));
                }
            }
        }
        if status.is_some() && stdout_res.is_some() && stderr_buf.is_some() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            terminate(&mut child, status.is_some());
            drop((stdout_handle, stderr_handle));
            return Err(BoundedCommandError::TimedOut(format!("{cmd} timed out after {}ms", timeout.as_millis())));
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
        poll = (poll * 2).min(CHILD_POLL_MAX);
    }

    if let Some(h) = stdout_handle
        && h.join().is_err()
        && stdout_res.as_ref().is_none_or(Result::is_ok)
    {
        stdout_res = Some(Err("stdout reader thread panicked".into()));
    }
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }

    let status = status.expect("loop exited only after observing child status");
    let stderr = stderr_buf.unwrap_or_default();
    if overflow.load(Ordering::Acquire) {
        return Err(BoundedCommandError::OutputTooLarge { cmd: cmd.to_string(), limit: max_stdout_bytes });
    }
    let stdout = match stdout_res.expect("loop exited only after receiving stdout result") {
        Ok(bytes) => bytes,
        Err(err) => return Err(BoundedCommandError::Spawn(format!("failed to read {cmd} stdout: {err}"))),
    };
    if stdout.len() > max_stdout_bytes {
        return Err(BoundedCommandError::OutputTooLarge { cmd: cmd.to_string(), limit: max_stdout_bytes });
    }
    if !status.success() {
        return Err(BoundedCommandError::NonZero {
            cmd: cmd.to_string(),
            code: status.code(),
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        });
    }
    Ok(stdout)
}

fn pipe_to_checked_with_timeout(
    cmd: &str,
    args: &[&str],
    text: &str,
    timeout: Duration,
) -> Result<(), BoundedCommandError> {
    let child = spawn_helper(cmd, args, true, false)?;
    let out = wait_child_with_timeout(child, cmd, Some(text.as_bytes().to_vec()), timeout)
        .map_err(BoundedCommandError::Spawn)?;
    if out.status.success() {
        return Ok(());
    }
    Err(BoundedCommandError::NonZero {
        cmd: cmd.to_string(),
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn pipe_to_with_timeout(cmd: &str, args: &[&str], text: &str, timeout: Duration) -> Result<(), String> {
    pipe_to_checked_with_timeout(cmd, args, text, timeout).map_err(|e| e.to_string())
}

/// Run `cmd args` with `text` on stdin; the error carries its stderr.
fn pipe_to(cmd: &str, args: &[&str], text: &str) -> Result<(), String> {
    pipe_to_with_timeout(cmd, args, text, SUBPROCESS_TIMEOUT)
}

#[cfg(any(target_os = "linux", test))]
const WSL_COPY_POWERSHELL_SCRIPT: &str = "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; $ErrorActionPreference = 'Stop'; $text = [Console]::In.ReadToEnd(); Set-Clipboard -Value $text";

#[cfg(any(target_os = "linux", test))]
fn wsl_copy_with<F>(text: &str, fallback_exe_exists: bool, mut run_pipe: F) -> Result<(), String>
where
    F: FnMut(&str, &[&str], &str) -> Result<(), BoundedCommandError>,
{
    let args = ["-NoProfile", "-NonInteractive", "-Command", WSL_COPY_POWERSHELL_SCRIPT];
    run_with_wsl_powershell_fallback(fallback_exe_exists, |exe| run_pipe(exe, &args, text)).map_err(|e| e.to_string())
}

/// The Windows clipboard from a WSL process.
pub fn wsl_copy(text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        wsl_copy_with(text, std::path::Path::new(WSL_POWERSHELL_FALLBACK_EXE).is_file(), |exe, args, text| {
            pipe_to_checked_with_timeout(exe, args, text, SUBPROCESS_TIMEOUT)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = text;
        Err("WSL clipboard fallback unavailable on this platform".into())
    }
}

fn command_output_with_timeout(cmd: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let child = spawn_helper(cmd, args, false, true).map_err(|e| e.to_string())?;
    let out = wait_child_with_timeout(child, cmd, None, timeout)?;
    if out.status.success() {
        return String::from_utf8(out.stdout).map_err(|e| format!("{cmd} output was not UTF-8: {e}"));
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.is_empty() { format!("{cmd} exited with {}", out.status) } else { format!("{cmd} failed: {err}") })
}

fn tmux_output(args: &[&str]) -> Result<String, String> {
    command_output_with_timeout("tmux", args, SUBPROCESS_TIMEOUT)
}

/// Resolve the tmux session ID for the current pane (bounded).
fn current_tmux_session(timeout: Duration) -> Result<String, String> {
    let pane = std::env::var("TMUX_PANE").ok().filter(|v| !v.is_empty());
    let out = match pane.as_deref() {
        Some(pane) => {
            command_output_with_timeout("tmux", &["display-message", "-p", "-t", pane, "#{session_id}"], timeout)?
        }
        None => command_output_with_timeout("tmux", &["display-message", "-p", "#{session_id}"], timeout)?,
    };
    let session = out.trim();
    if session.is_empty() {
        return Err("tmux returned empty session id".into());
    }
    Ok(session.to_string())
}

/// Interpret `tmux show-environment` output for SSH attachment state.
///
/// Tmux updates its session environment (`update-environment`) when a client attaches or
/// reattaches, whereas the pane process's own environment stays frozen from spawn time.
/// - Any non-empty `SSH_CONNECTION`, `SSH_TTY`, or `SSH_CLIENT` entry means an SSH client attached.
/// - Explicit removal (`-SSH_CONNECTION`, `-SSH_TTY`, `-SSH_CLIENT`, or empty value) with no active
///   SSH entry means a non-SSH client attached.
/// - When tmux does not report any SSH keys, fall back to the pane's environment.
fn parse_tmux_ssh_env(output: &str, pane_ssh: bool) -> bool {
    const SSH_KEYS: &[&str] = &["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"];
    let mut saw_cleared = false;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(removed) = line.strip_prefix('-') {
            if SSH_KEYS.contains(&removed) {
                saw_cleared = true;
            }
            continue;
        }
        if let Some((key, val)) = line.split_once('=')
            && SSH_KEYS.contains(&key)
        {
            if !val.is_empty() {
                return true;
            }
            saw_cleared = true;
        }
    }
    if saw_cleared { false } else { pane_ssh }
}

/// Bounded lookup of live SSH attachment state in the current tmux session.
fn detect_tmux_ssh(pane_ssh: bool, timeout: Duration) -> bool {
    let env_out = match current_tmux_session(timeout) {
        Ok(session) => command_output_with_timeout("tmux", &["show-environment", "-t", &session], timeout),
        Err(_) => command_output_with_timeout("tmux", &["show-environment"], timeout),
    };
    match env_out {
        Ok(out) => parse_tmux_ssh_env(&out, pane_ssh),
        Err(_) => pane_ssh,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TmuxClient {
    activity: u64,
    focused: bool,
    name: String,
}

/// Parse `tmux list-clients -t <session> -F "#{client_activity}\t#{client_flags}\t#{client_name}"`
/// and deterministically select the target client:
/// 1. Single attached client → target that client.
/// 2. Multiple clients with a uniquely focused client → target that focused client.
/// 3. Multiple clients with a strictly most recently active candidate → target that client.
/// 4. Tie among multiple candidates → return a deterministic ambiguity error so callers fall back
///    to OSC 52 rather than guessing an arbitrary client.
fn select_tmux_client(list_clients_output: &str) -> Result<String, String> {
    let clients: Vec<TmuxClient> = list_clients_output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let activity = parts.next()?.trim().parse::<u64>().ok()?;
            let flags = parts.next()?.trim();
            let name = parts.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let focused = flags.split(',').any(|flag| flag.trim() == "focused");
            Some(TmuxClient { activity, focused, name: name.to_string() })
        })
        .collect();

    if clients.is_empty() {
        return Err("tmux clipboard forwarding is unavailable: no attached client".into());
    }
    if clients.len() == 1 {
        return Ok(clients[0].name.clone());
    }

    let focused: Vec<&TmuxClient> = clients.iter().filter(|c| c.focused).collect();
    if focused.len() == 1 {
        return Ok(focused[0].name.clone());
    }

    let candidates: Vec<&TmuxClient> = if focused.len() > 1 { focused } else { clients.iter().collect() };
    let max_activity = candidates.iter().map(|c| c.activity).max().unwrap_or(0);
    let mut top: Vec<&str> =
        candidates.iter().filter(|c| c.activity == max_activity).map(|c| c.name.as_str()).collect();
    if top.len() == 1 {
        return Ok(top[0].to_string());
    }
    top.sort_unstable();
    Err(format!("tmux clipboard target is ambiguous across multiple attached clients ({})", top.join(", ")))
}

fn tmux_client_has_ms(show_messages_output: &str) -> bool {
    show_messages_output.lines().any(|line| {
        !line.contains("Ms: [missing]")
            && line.split_once("Ms: (string) ").is_some_and(|(_, seq)| !seq.trim().is_empty())
    })
}

/// Resolve and verify the target tmux client for clipboard forwarding (`set-clipboard` enabled,
/// unambiguous attached client in the current session, and `Ms` capability present).
pub fn tmux_clipboard_target(
    set_clipboard: Result<String, String>,
    list_clients: impl FnOnce() -> Result<String, String>,
    client_info: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    if set_clipboard?.trim() == "off" {
        return Err("tmux clipboard forwarding is disabled (set -g set-clipboard on)".into());
    }
    let client = select_tmux_client(&list_clients()?)?;
    let info = client_info(&client)?;
    if !tmux_client_has_ms(&info) {
        return Err("tmux clipboard forwarding is unavailable: missing Ms capability".into());
    }
    Ok(client)
}

fn parse_tmux_allow_passthrough(output: Result<String, String>) -> Result<(), String> {
    match output {
        Ok(val) => match val.trim() {
            "on" | "all" => Ok(()),
            "off" => Err("tmux allow-passthrough is disabled (set -g allow-passthrough on)".into()),
            "" => Err("tmux allow-passthrough check returned empty output".into()),
            other => Err(format!("tmux allow-passthrough is {other:?} (set -g allow-passthrough on)")),
        },
        // Pre-3.3 tmux has no `allow-passthrough` option and forwards `DCS tmux;` unconditionally.
        Err(err)
            if (err.contains("invalid option:") || err.contains("unknown option:"))
                && err.contains("allow-passthrough") =>
        {
            Ok(())
        }
        Err(err) => Err(format!("tmux allow-passthrough check failed ({err})")),
    }
}

/// Check whether tmux allows `DCS tmux;` passthrough for the current pane (`on` or `all`).
fn tmux_passthrough_ready() -> Result<(), String> {
    let pane = std::env::var("TMUX_PANE").ok().filter(|v| !v.is_empty());
    let out = match pane.as_deref() {
        Some(pane) => command_output_with_timeout(
            "tmux",
            &["show-options", "-Apv", "-t", pane, "allow-passthrough"],
            TMUX_LOOKUP_TIMEOUT,
        ),
        None => {
            command_output_with_timeout("tmux", &["show-options", "-Apv", "allow-passthrough"], TMUX_LOOKUP_TIMEOUT)
        }
    };
    parse_tmux_allow_passthrough(out)
}

/// `tmux load-buffer -w -t <client> -`: a tmux paste buffer plus the resolved attached client's
/// outer terminal clipboard.
pub fn tmux_copy(text: &str) -> Result<(), String> {
    let client = tmux_clipboard_target(
        tmux_output(&["show-options", "-gv", "set-clipboard"]),
        || {
            let session = current_tmux_session(TMUX_LOOKUP_TIMEOUT)?;
            command_output_with_timeout(
                "tmux",
                &["list-clients", "-t", &session, "-F", "#{client_activity}\t#{client_flags}\t#{client_name}"],
                TMUX_LOOKUP_TIMEOUT,
            )
        },
        |client| command_output_with_timeout("tmux", &["show-messages", "-T", "-t", client], TMUX_LOOKUP_TIMEOUT),
    )?;
    pipe_to("tmux", &["load-buffer", "-w", "-t", &client, "-"], text)
}

/// OSC 52 sequence wrapped for `target`; over the cap → error.
pub fn osc52_sequence_for(text: &str, target: mare_shared::ansi::MultiplexerPassthrough) -> Result<String, String> {
    use base64::Engine;
    if text.len() > OSC52_MAX_RAW_BYTES {
        return Err(format!(
            "OSC 52 payload too large ({} bytes; max {OSC52_MAX_RAW_BYTES}) — write it to a file instead",
            text.len()
        ));
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    Ok(mare_shared::ansi::passthrough_for(&format!("\x1b]52;c;{b64}\x07"), target))
}

/// OSC 52 sequence, tmux-wrapped when asked; over the cap → error.
pub fn osc52_sequence(text: &str, tmux: bool) -> Result<String, String> {
    osc52_sequence_for(
        text,
        if tmux {
            mare_shared::ansi::MultiplexerPassthrough::Tmux
        } else {
            mare_shared::ansi::MultiplexerPassthrough::Direct
        },
    )
}

fn osc52_tty_sequence(text: &str) -> Result<String, String> {
    osc52_sequence_for(text, mare_shared::ansi::MultiplexerPassthrough::detect())
}

/// OSC 52 without a TUI: to the controlling terminal only (never stdout).
fn osc52_tty(text: &str) -> Result<(), String> {
    let seq = osc52_tty_sequence(text)?;
    #[cfg(unix)]
    {
        let mut tty = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .map_err(|e| format!("no terminal for OSC 52: {e}"))?;
        tty.write_all(seq.as_bytes()).and_then(|()| tty.flush()).map_err(|e| format!("failed to write OSC 52: {e}"))
    }
    #[cfg(not(unix))]
    {
        let _ = seq;
        Err("OSC 52 needs the TUI on this platform".into())
    }
}

/// macOS: `NSPasteboard` logs to stderr on first use, which would corrupt the screen.
///
/// Serialized with a process-wide refcount and single saved fd so concurrent `spawn_blocking`
/// clipboard calls cannot capture `/dev/null` as their saved fd and permanently lose stderr.
#[cfg(any(target_os = "macos", all(unix, test)))]
struct StderrSuppressState {
    depth: usize,
    saved_fd: Option<libc::c_int>,
}

#[cfg(any(target_os = "macos", all(unix, test)))]
static STDERR_SUPPRESS: std::sync::Mutex<StderrSuppressState> =
    std::sync::Mutex::new(StderrSuppressState { depth: 0, saved_fd: None });

#[cfg(any(target_os = "macos", all(unix, test)))]
pub(crate) struct SuppressStderr {
    active: bool,
}

#[cfg(any(target_os = "macos", all(unix, test)))]
impl SuppressStderr {
    pub(crate) fn new() -> Self {
        let mut state = STDERR_SUPPRESS.lock().unwrap_or_else(|e| e.into_inner());
        if state.depth == 0 {
            // SAFETY: plain fd juggling on fd 2 while holding `STDERR_SUPPRESS`.
            unsafe {
                let saved = libc::dup(2);
                if saved < 0 {
                    return Self { active: false };
                }
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
                if null < 0 || libc::dup2(null, 2) < 0 {
                    if null >= 0 {
                        libc::close(null);
                    }
                    libc::close(saved);
                    return Self { active: false };
                }
                libc::close(null);
                state.saved_fd = Some(saved);
            }
        }
        state.depth += 1;
        Self { active: true }
    }
}

#[cfg(any(target_os = "macos", all(unix, test)))]
impl Drop for SuppressStderr {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = STDERR_SUPPRESS.lock().unwrap_or_else(|e| e.into_inner());
        state.depth -= 1;
        if state.depth == 0
            && let Some(saved) = state.saved_fd.take()
        {
            // SAFETY: restore the original fd saved when `depth` transitioned 0 -> 1.
            unsafe {
                libc::dup2(saved, 2);
                libc::close(saved);
            }
        }
    }
}

// ---- Lua ----------------------------------------------------------------------------------------

/// Test seam (debug builds only): `MARE_TEST_CLIPBOARD=osc52` skips the native, WSL and tmux paths
/// so the terminal path can be exercised on any machine; `slow:<ms>` sleeps for `<ms>` before
/// falling back to OSC 52 so tests can verify the UI loop stays responsive while a slow backend runs.
fn test_clipboard_mode() -> Option<String> {
    if cfg!(debug_assertions) { std::env::var("MARE_TEST_CLIPBOARD").ok() } else { None }
}

fn osc52_with_tmux_gate(
    text: &str,
    tmux: bool,
    passthrough_check: impl FnOnce() -> Result<(), String>,
    emit_osc52: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    if text.len() > OSC52_MAX_RAW_BYTES {
        return osc52_sequence(text, false).map(|_| ());
    }
    if tmux {
        passthrough_check()?;
    }
    emit_osc52(text)
}

/// Copy with the real back ends using the configured preference on `ui`; OSC 52 goes through
/// `ui`'s write exit while the TUI is attached.
pub fn copy(text: &str, ui: &UiShared) -> Result<Method, String> {
    copy_with_backend(text, ui, ui.clipboard_backend())
}

/// Copy with the real back ends using an explicit `pref` override.
pub fn copy_with_backend(text: &str, ui: &UiShared, pref: BackendPreference) -> Result<Method, String> {
    let ui_osc = |t: &str| -> Result<(), String> {
        if ui.connected()
            && let Some(status) = ui.osc52(t)
        {
            return match status {
                mare_shared::ui::Osc52Status::Written => Ok(()),
                mare_shared::ui::Osc52Status::TooLarge => Err(format!(
                    "OSC 52 payload too large ({} bytes; max {OSC52_MAX_RAW_BYTES}) — write it to a file instead",
                    t.len()
                )),
                mare_shared::ui::Osc52Status::HandedOff => {
                    Err("terminal is handed off to an external program (OSC 52 skipped)".into())
                }
            };
        }
        osc52_tty(t)
    };
    // the write exit's own cap is 100 KiB's 100 000 bytes applies first
    let osc = |t: &str, tmux: bool| osc52_with_tmux_gate(t, tmux, tmux_passthrough_ready, ui_osc);
    let off = |_: &str| -> Result<(), String> { Err("skipped (MARE_TEST_CLIPBOARD)".into()) };
    if let Some(mode) = test_clipboard_mode() {
        if mode == "osc52" {
            let env = CopyEnvironment { ssh: true, wsl: false, tmux: false };
            let osc_direct = |t: &str| osc(t, false);
            return copy_with_preference(
                text,
                env,
                pref,
                &Backends { native: &off, wsl: &off, tmux: &off, osc52: &osc_direct },
            );
        }
        if let Some(ms) = mode.strip_prefix("slow:").and_then(|v| v.parse::<u64>().ok()) {
            const TEST_SLOW_UNIT: Duration = Duration::from_millis(1);
            let slow_wsl = |_: &str| -> Result<(), String> {
                std::thread::sleep(TEST_SLOW_UNIT.saturating_mul(ms.min(u32::MAX as u64) as u32));
                Err(format!("slow clipboard backend timed out after {ms}ms"))
            };
            let env = CopyEnvironment { ssh: false, wsl: true, tmux: false };
            let osc_direct = |t: &str| osc(t, false);
            return copy_with_preference(
                text,
                env,
                pref,
                &Backends { native: &off, wsl: &slow_wsl, tmux: &off, osc52: &osc_direct },
            );
        }
    }
    let env = CopyEnvironment::detect();
    let native: &dyn Fn(&str) -> Result<(), String> = if env.wsl { &wsl_native_copy } else { &native_copy };
    let osc_env = |t: &str| osc(t, env.tmux);
    copy_with_preference(text, env, pref, &Backends { native, wsl: &wsl_copy, tmux: &tmux_copy, osc52: &osc_env })
}

fn parse_copy_backend_opt(
    opts: Option<mlua::Table>,
    default_pref: BackendPreference,
) -> mlua::Result<BackendPreference> {
    let Some(tbl) = opts else {
        return Ok(default_pref);
    };
    let mut pref = default_pref;
    for pair in tbl.pairs::<mlua::Value, mlua::Value>() {
        let (k, v) = pair?;
        let mlua::Value::String(key) = k else {
            return Err(mlua::Error::external(format!(
                "unexpected clipboard copy option key of type {}: expected \"backend\"",
                k.type_name()
            )));
        };
        let key_str = key.to_str()?;
        if &*key_str != "backend" {
            return Err(mlua::Error::external(format!(
                "unknown clipboard copy option {:?}: expected \"backend\"",
                &*key_str
            )));
        }
        match v {
            mlua::Value::Nil => {}
            mlua::Value::String(s) => {
                let b = s.to_str()?;
                pref = BackendPreference::parse(&b).map_err(mlua::Error::external)?;
            }
            other => {
                return Err(mlua::Error::external(format!(
                    "invalid clipboard backend {}: expected \"auto\" or \"terminal\"",
                    other.type_name()
                )));
            }
        }
    }
    Ok(pref)
}

pub fn install(lua: &Lua, mare: &Table, ui: Arc<UiShared>) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // copy(text, opts?) -> { ok, method = "native"|"tmux"|"osc52"|"wsl", verified, error? } (async:
    // clipboard tools are separate processes). `verified = false` for OSC 52: the terminal may
    // ignore it, so callers never claim "copied" for that path.
    t.set(
        "copy",
        mare_shared::lua::reg::async_fn(
            lua,
            "mare.clipboard.copy",
            move |lua, (text, opts): (mlua::LuaString, Option<mlua::Table>)| {
                let ui = ui.clone();
                async move {
                    let pref = parse_copy_backend_opt(opts, ui.clipboard_backend())?;
                    let text = text.to_string_lossy();
                    let bytes = text.len();
                    // clipboard tools are separate processes: off the Lua thread; OSC 52 still goes
                    // through the write exit (a channel send) while the TUI is attached
                    let r = tokio::task::spawn_blocking(move || copy_with_backend(&text, &ui, pref))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                    let out = lua.create_table()?;
                    out.set("bytes", bytes)?;
                    match r {
                        Ok(m) => {
                            out.set("ok", true)?;
                            out.set("method", m.name())?;
                            out.set("verified", m != Method::Osc52)?;
                        }
                        Err(e) => {
                            out.set("ok", false)?;
                            out.set("error", e)?;
                        }
                    }
                    Ok(out)
                }
            },
        )?,
    )?;
    t.set("max_osc52_bytes", OSC52_MAX_RAW_BYTES)?;
    mare.set("clipboard", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Re-exec the test binary in an isolated child process with explicit env overrides so tests
    /// never mutate process-global environment variables in parallel `cargo test` runs.
    fn run_in_isolated_child(test_name: &str, child_marker: &str, set: &[(&str, &str)], remove: &[&str]) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--nocapture"])
            .env(child_marker, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        for &k in remove {
            cmd.env_remove(k);
        }
        for &(k, v) in set {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        let output = wait_child_with_timeout(child, test_name, None, Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("isolated child test {test_name} did not finish: {e}"));
        assert!(
            output.status.success(),
            "isolated child test {test_name} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated child test {test_name} did not execute"
        );
    }

    #[cfg(unix)]
    struct TmuxServerGuard(String);

    #[cfg(unix)]
    impl Drop for TmuxServerGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux").args(["-L", &self.0, "kill-server"]).status();
        }
    }

    #[cfg(target_os = "linux")]
    struct ChildGuard(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "linux")]
    struct StalledX11Server {
        display_num: u16,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(target_os = "linux")]
    impl StalledX11Server {
        fn start() -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            let mut bound = None;
            for display_num in 200u16..400u16 {
                if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", 6000 + display_num)) {
                    bound = Some((display_num, listener));
                    break;
                }
            }
            let (display_num, listener) = bound.expect("bind free X11 display TCP port");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handle = std::thread::spawn(move || {
                let mut held = Vec::new();
                while !stop_flag.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else { break };
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    held.push(stream);
                }
                drop(held);
            });
            Self { display_num, stop, handle: Some(handle) }
        }

        fn display(&self) -> String {
            format!("127.0.0.1:{}", self.display_num)
        }

        fn shutdown(mut self) {
            self.stop_and_join();
        }

        fn stop_and_join(&mut self) {
            use std::sync::atomic::Ordering;
            self.stop.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect(("127.0.0.1", 6000 + self.display_num));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for StalledX11Server {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    #[cfg(target_os = "linux")]
    fn open_nonblocking_pty() -> (std::fs::File, std::fs::File) {
        use std::os::fd::AsRawFd;
        let (master, slave) = crate::platform::open_pty(80, 24).expect("open_pty failed");
        // SAFETY: `master` is a valid owned FD returned by `crate::platform::open_pty`.
        unsafe {
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            assert!(flags >= 0 && libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == 0);
        }
        (master, slave)
    }

    #[cfg(target_os = "linux")]
    fn drain_pty(file: &mut std::fs::File, wait_ms: u64) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }
        out
    }

    struct Fake {
        calls: RefCell<Vec<&'static str>>,
    }

    fn run_pref(
        env: CopyEnvironment,
        pref: BackendPreference,
        ok: &[&'static str],
    ) -> (Result<Method, String>, Vec<&'static str>) {
        let f = Fake { calls: RefCell::new(vec![]) };
        let mk = |name: &'static str| {
            let f = &f;
            let ok = ok.contains(&name);
            move |_: &str| -> Result<(), String> {
                f.calls.borrow_mut().push(name);
                if ok { Ok(()) } else { Err(format!("{name} failed")) }
            }
        };
        let (n, w, t, o) = (mk("native"), mk("wsl"), mk("tmux"), mk("osc52"));
        let r = copy_with_preference("x", env, pref, &Backends { native: &n, wsl: &w, tmux: &t, osc52: &o });
        let calls = f.calls.borrow().clone();
        (r, calls)
    }

    fn run(env: CopyEnvironment, ok: &[&'static str]) -> (Result<Method, String>, Vec<&'static str>) {
        run_pref(env, BackendPreference::Auto, ok)
    }

    #[test]
    fn explicit_terminal_preference_skips_native_and_wsl_and_routes_to_terminal() {
        let local = CopyEnvironment::default();
        assert_eq!(
            run_pref(local, BackendPreference::Terminal, &["native", "wsl", "osc52"]),
            (Ok(Method::Osc52), vec!["osc52"])
        );
        let wsl = CopyEnvironment { wsl: true, ..local };
        assert_eq!(
            run_pref(wsl, BackendPreference::Terminal, &["native", "wsl", "osc52"]),
            (Ok(Method::Osc52), vec!["osc52"])
        );
        let local_tmux = CopyEnvironment { tmux: true, ..local };
        assert_eq!(
            run_pref(local_tmux, BackendPreference::Terminal, &["native", "tmux", "osc52"]),
            (Ok(Method::Tmux), vec!["tmux"])
        );
        assert_eq!(
            run_pref(local_tmux, BackendPreference::Terminal, &["native", "osc52"]),
            (Ok(Method::Osc52), vec!["tmux", "osc52"])
        );
    }

    #[test]
    fn ssh_never_touches_the_native_clipboard() {
        let ssh = CopyEnvironment { ssh: true, wsl: false, tmux: false };
        assert_eq!(run(ssh, &["native", "osc52"]), (Ok(Method::Osc52), vec!["osc52"]));
        let ssh_tmux = CopyEnvironment { tmux: true, ..ssh };
        assert_eq!(run(ssh_tmux, &["tmux", "osc52"]), (Ok(Method::Tmux), vec!["tmux"]));
        // tmux refused (set-clipboard off) → OSC 52
        assert_eq!(run(ssh_tmux, &["osc52"]), (Ok(Method::Osc52), vec!["tmux", "osc52"]));
    }

    #[test]
    fn local_prefers_windows_first_on_wsl_and_native_otherwise() {
        let local = CopyEnvironment::default();
        assert_eq!(run(local, &["native", "osc52"]), (Ok(Method::Native), vec!["native"]));
        assert_eq!(run(local, &["osc52"]), (Ok(Method::Osc52), vec!["native", "osc52"]));
        // Persistent tmux session forwards to tmux even when local native succeeds
        let local_tmux = CopyEnvironment { tmux: true, ..local };
        assert_eq!(run(local_tmux, &["native", "tmux", "osc52"]), (Ok(Method::Native), vec!["native", "tmux"]));
        let wsl = CopyEnvironment { wsl: true, ..local };
        assert_eq!(run(wsl, &["wsl", "native", "osc52"]), (Ok(Method::Wsl), vec!["wsl"]));
        assert_eq!(run(wsl, &["native", "osc52"]), (Ok(Method::Native), vec!["wsl", "native"]));
        let (r, calls) = run(CopyEnvironment { tmux: true, ..wsl }, &[]);
        assert_eq!(calls, vec!["wsl", "native", "tmux", "osc52"]);
        let e = r.unwrap_err();
        assert!(
            e.contains("WSL clipboard") && e.contains("native clipboard") && e.contains("terminal fallback"),
            "{e}"
        );
    }

    #[test]
    fn osc52_sequence_is_capped_and_tmux_wrapped() {
        assert_eq!(osc52_sequence("hi", false).unwrap(), "\x1b]52;c;aGk=\x07");
        assert_eq!(osc52_sequence("hi", true).unwrap(), "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");
        let e = osc52_sequence(&"x".repeat(OSC52_MAX_RAW_BYTES + 1), false).unwrap_err();
        assert!(e.contains("too large") && e.contains("file"), "{e}");
    }

    #[test]
    fn tmux_readiness_needs_set_clipboard_and_ms() {
        let single_client = || Ok("100\tattached\t/dev/pts/1\n".into());
        assert_eq!(
            tmux_clipboard_target(Ok("on\n".into()), single_client, |_| Ok(
                " 192: Ms: (string) \\033]52;%p1%s;%p2%s\\a\n".into()
            ),)
            .as_deref(),
            Ok("/dev/pts/1")
        );
        assert!(
            tmux_clipboard_target(Ok("off\n".into()), single_client, |_| Ok(String::new()))
                .unwrap_err()
                .contains("set-clipboard")
        );
        assert!(
            tmux_clipboard_target(Ok("external".into()), single_client, |_| Ok("  Ms: [missing]".into()))
                .unwrap_err()
                .contains("Ms")
        );
    }

    #[cfg(unix)]
    #[test]
    fn hung_subprocess_times_out_and_falls_back_to_osc52() {
        let started = Instant::now();
        let wsl_err = RefCell::new(None);
        let native = |_: &str| -> Result<(), String> { Err("no native".into()) };
        let wsl = |text: &str| -> Result<(), String> {
            let res = pipe_to_with_timeout("sh", &["-c", "sleep 30"], text, Duration::from_millis(80));
            if let Err(ref e) = res {
                *wsl_err.borrow_mut() = Some(e.clone());
            }
            res
        };
        let tmux = |_: &str| -> Result<(), String> { Err("no tmux".into()) };
        let osc52 = |_: &str| -> Result<(), String> { Ok(()) };
        let env = CopyEnvironment { ssh: false, wsl: true, tmux: false };
        let method = copy_with("hello", env, &Backends { native: &native, wsl: &wsl, tmux: &tmux, osc52: &osc52 });
        assert_eq!(method, Ok(Method::Osc52));
        assert!(started.elapsed() < Duration::from_secs(2), "timeout should kill hung helper promptly");
        assert!(wsl_err.borrow().as_deref().unwrap_or("").contains("timed out"), "{:?}", wsl_err.borrow());

        let out_err = command_output_with_timeout("sh", &["-c", "sleep 30"], Duration::from_millis(80)).unwrap_err();
        assert!(out_err.contains("timed out"), "{out_err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_copy_reaches_windows_backend_when_x11_display_stalls() {
        const CHILD: &str = "MARE_TEST_CLIP_WSL_X11_STALL";
        if std::env::var_os(CHILD).is_some() {
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let wsl = |_: &str| -> Result<(), String> { Ok(()) };
                let tmux = |_: &str| -> Result<(), String> { Err("no tmux".into()) };
                let osc52 = |_: &str| -> Result<(), String> { Err("no osc52".into()) };
                let env = CopyEnvironment { ssh: false, wsl: true, tmux: false };
                let res = copy_with(
                    "hello",
                    env,
                    &Backends { native: &wsl_native_copy, wsl: &wsl, tmux: &tmux, osc52: &osc52 },
                );
                let _ = tx.send(res);
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            assert_eq!(result, Ok(Ok(Method::Wsl)), "WSL copy stalled on unresponsive X11 DISPLAY");
            worker.join().unwrap();
            return;
        }
        let server = StalledX11Server::start();
        let display = server.display();
        run_in_isolated_child(
            "clipboard::tests::wsl_copy_reaches_windows_backend_when_x11_display_stalls",
            CHILD,
            &[("DISPLAY", &display)],
            &["WAYLAND_DISPLAY"],
        );
        server.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn ssh_reattach_to_tmux_routes_clipboard_away_from_host_native() {
        const CHILD: &str = "MARE_TEST_CLIP_SSH_REATTACH";
        if std::env::var_os(CHILD).is_some() {
            let detected = CopyEnvironment::detect();
            let (method, calls) = run(detected, &["native", "tmux", "osc52"]);
            assert!(detected.tmux, "should detect tmux: {detected:?}");
            assert!(detected.ssh, "should detect SSH from live tmux session env: {detected:?}");
            assert_eq!(method, Ok(Method::Tmux), "should route to tmux instead of host native: calls={calls:?}");
            assert!(!calls.contains(&"native"), "must not touch host native clipboard: calls={calls:?}");
            return;
        }
        if which::which("tmux").is_err() {
            return;
        }
        let sock = format!("mare-clip-repro-{}", std::process::id());
        let _server = TmuxServerGuard(sock.clone());
        let status = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("SSH_TTY")
            .env_remove("SSH_CONNECTION")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 30"])
            .status()
            .unwrap();
        assert!(status.success(), "failed to start isolated tmux server");

        let info_out = std::process::Command::new("tmux")
            .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id}"])
            .output()
            .unwrap();
        assert!(info_out.status.success());
        let info = String::from_utf8(info_out.stdout).unwrap();
        let (tmux_env, pane_id) = info.trim().split_once(' ').expect("socket and pane id");

        // Simulate SSH reattach updating tmux's session environment while pane env remains stale.
        let upd = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-environment", "-t", "s", "SSH_CONNECTION", "10.0.0.1 12345 10.0.0.2 22"])
            .status()
            .unwrap();
        assert!(upd.success());

        run_in_isolated_child(
            "clipboard::tests::ssh_reattach_to_tmux_routes_clipboard_away_from_host_native",
            CHILD,
            &[("TMUX", tmux_env), ("TMUX_PANE", pane_id)],
            &["SSH_TTY", "SSH_CONNECTION"],
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_copy_falls_back_to_terminal_when_wsl_fails_and_x11_stalls() {
        const CHILD: &str = "MARE_TEST_CLIP_WSL_FALLBACK_X11_STALL";
        if std::env::var_os(CHILD).is_some() {
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let wsl = |_: &str| -> Result<(), String> { Err("powershell unavailable".into()) };
                let tmux = |_: &str| -> Result<(), String> { Err("no tmux".into()) };
                let osc52 = |_: &str| -> Result<(), String> { Ok(()) };
                let env = CopyEnvironment { ssh: false, wsl: true, tmux: false };
                let res = copy_with(
                    "hello",
                    env,
                    &Backends { native: &wsl_native_copy, wsl: &wsl, tmux: &tmux, osc52: &osc52 },
                );
                let _ = tx.send(res);
            });
            let result = rx.recv_timeout(Duration::from_secs(3));
            assert_eq!(result, Ok(Ok(Method::Osc52)), "WSL native init timeout should allow OSC 52 fallback");
            worker.join().unwrap();
            return;
        }
        let server = StalledX11Server::start();
        let display = server.display();
        run_in_isolated_child(
            "clipboard::tests::wsl_copy_falls_back_to_terminal_when_wsl_fails_and_x11_stalls",
            CHILD,
            &[("DISPLAY", &display)],
            &["WAYLAND_DISPLAY"],
        );
        server.shutdown();
    }

    #[test]
    fn parse_tmux_ssh_env_tracks_reattach_and_local_return() {
        // Local pane, SSH client attached -> true
        assert!(parse_tmux_ssh_env("-DISPLAY\nSSH_CONNECTION=10.0.0.1 1 10.0.0.2 22\n", false));
        assert!(parse_tmux_ssh_env("SSH_TTY=/dev/pts/3\n", false));
        // SSH pane, local client reattached -> false
        assert!(!parse_tmux_ssh_env("-SSH_CONNECTION\nDISPLAY=:0\n", true));
        // Unrelated env preserves pane state
        assert!(parse_tmux_ssh_env("DISPLAY=:0\n", true));
        assert!(!parse_tmux_ssh_env("DISPLAY=:0\n", false));
    }

    #[test]
    fn tmux_client_selection_is_deterministic_and_falls_back_when_ambiguous() {
        // No attached clients
        assert!(select_tmux_client("").unwrap_err().contains("no attached client"));

        // Single attached client
        assert_eq!(select_tmux_client("100\tattached,UTF-8\t/dev/pts/1\n").unwrap(), "/dev/pts/1");

        // Uniquely focused client wins even if another client has newer activity
        let focused_wins = "200\tattached\t/dev/pts/1\n100\tattached,focused\t/dev/pts/2\n";
        assert_eq!(select_tmux_client(focused_wins).unwrap(), "/dev/pts/2");

        // No focused client: strictly most recently active wins
        let recent_wins = "100\tattached\t/dev/pts/1\n250\tattached\t/dev/pts/9\n";
        assert_eq!(select_tmux_client(recent_wins).unwrap(), "/dev/pts/9");

        // Tied focus + tied activity: deterministic ambiguity error regardless of input order
        let tied_a = "200\tattached\t/dev/pts/9\n200\tattached\t/dev/pts/2\n";
        let tied_b = "200\tattached\t/dev/pts/2\n200\tattached\t/dev/pts/9\n";
        let err_a = select_tmux_client(tied_a).unwrap_err();
        let err_b = select_tmux_client(tied_b).unwrap_err();
        assert_eq!(err_a, err_b);
        assert!(err_a.contains("ambiguous") && err_a.contains("/dev/pts/2, /dev/pts/9"), "{err_a}");

        // End-to-end target resolution checks set-clipboard, client selection, and Ms capability
        let target = tmux_clipboard_target(
            Ok("on\n".into()),
            || Ok(recent_wins.into()),
            |client| {
                assert_eq!(client, "/dev/pts/9");
                Ok(" 192: Ms: (string) \\033]52;%p1%s;%p2%s\\a\n".into())
            },
        );
        assert_eq!(target.as_deref(), Ok("/dev/pts/9"));

        let missing_ms = tmux_clipboard_target(
            Ok("external\n".into()),
            || Ok("100\tattached\t/dev/pts/1\n".into()),
            |_| Ok(" 192: Ms: [missing]\n".into()),
        );
        assert!(missing_ms.unwrap_err().contains("Ms"));

        // Ambiguous tmux target falls back deterministically to OSC 52 via copy_with
        let env = CopyEnvironment { ssh: true, wsl: false, tmux: true };
        let native = |_: &str| -> Result<(), String> { panic!("SSH copy must not call native") };
        let wsl = |_: &str| -> Result<(), String> { panic!("SSH copy must not call wsl") };
        let tmux = |_: &str| -> Result<(), String> {
            tmux_clipboard_target(Ok("on".into()), || Ok(tied_a.into()), |_| Ok(String::new())).map(|_| ())
        };
        let osc52 = |_: &str| -> Result<(), String> { Ok(()) };
        assert_eq!(
            copy_with("hello", env, &Backends { native: &native, wsl: &wsl, tmux: &tmux, osc52: &osc52 }),
            Ok(Method::Osc52)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tmux_copy_targets_attached_client_in_current_session() {
        use base64::Engine;

        const CHILD: &str = "MARE_TEST_CLIP_TMUX_SINGLE_CLIENT";
        const PAYLOAD: &str = "copied-via-ssh";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(tmux_copy(PAYLOAD), Ok(()), "tmux_copy should succeed targeting the attached client");
            return;
        }
        if which::which("tmux").is_err() {
            return;
        }
        let sock = format!("mare-clip-client-{}", std::process::id());
        let _server = TmuxServerGuard(sock.clone());

        let (mut master_file, slave_file) = open_nonblocking_pty();

        let status = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 30"])
            .status()
            .unwrap();
        assert!(status.success(), "failed to start isolated tmux server");

        let _client_proc = ChildGuard(
            std::process::Command::new("tmux")
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env("TERM", "xterm-256color")
                .args(["-L", &sock, "attach-session", "-t", "s"])
                .stdin(slave_file.try_clone().unwrap())
                .stdout(slave_file.try_clone().unwrap())
                .stderr(slave_file)
                .spawn()
                .unwrap(),
        );

        let mut attached = false;
        for _ in 0..30 {
            let out =
                std::process::Command::new("tmux").args(["-L", &sock, "list-clients", "-t", "s"]).output().unwrap();
            if !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                attached = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(attached, "tmux client did not attach in time");
        let _ = drain_pty(&mut master_file, 150);

        let info_out = std::process::Command::new("tmux")
            .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id}"])
            .output()
            .unwrap();
        assert!(info_out.status.success());
        let info = String::from_utf8(info_out.stdout).unwrap();
        let (tmux_env, pane_id) = info.trim().split_once(' ').expect("socket and pane id");

        run_in_isolated_child(
            "clipboard::tests::tmux_copy_targets_attached_client_in_current_session",
            CHILD,
            &[("TMUX", tmux_env), ("TMUX_PANE", pane_id)],
            &[],
        );

        let pty_bytes = drain_pty(&mut master_file, 250);
        let buf_out = std::process::Command::new("tmux").args(["-L", &sock, "show-buffer"]).output().unwrap();

        assert_eq!(String::from_utf8_lossy(&buf_out.stdout), PAYLOAD);
        let want_b64 = base64::engine::general_purpose::STANDARD.encode(PAYLOAD.as_bytes());
        let want_seq = format!("\x1b]52;;{want_b64}\x07");
        let pty_text = String::from_utf8_lossy(&pty_bytes);
        assert!(
            pty_text.contains(&want_seq),
            "attached client PTY did not receive forwarded OSC 52 ({want_seq:?}); got {pty_text:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn multi_client_tmux_forwards_to_active_ssh_client_even_after_local_reattach() {
        use base64::Engine;

        const CHILD: &str = "MARE_TEST_CLIP_TMUX_MULTI_CLIENT";
        const PAYLOAD: &str = "multi-client-copy";
        if std::env::var_os(CHILD).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(detected.tmux && !detected.ssh, "local reattach cleared session SSH env: {detected:?}");
            let ok_native = |_: &str| -> Result<(), String> { Ok(()) };
            let fail_wsl = |_: &str| -> Result<(), String> { Err("no wsl".into()) };
            let fail_osc = |_: &str| -> Result<(), String> { Err("no osc52".into()) };
            let res = copy_with(
                PAYLOAD,
                detected,
                &Backends { native: &ok_native, wsl: &fail_wsl, tmux: &tmux_copy, osc52: &fail_osc },
            );
            assert_eq!(res, Ok(Method::Native));
            return;
        }
        if which::which("tmux").is_err() {
            return;
        }
        let sock = format!("mare-clip-multi-{}", std::process::id());
        let _server = TmuxServerGuard(sock.clone());

        let status = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("SSH_TTY")
            .env_remove("SSH_CONNECTION")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 30"])
            .status()
            .unwrap();
        assert!(status.success(), "failed to start isolated tmux server");

        let list_clients = || -> String {
            let out = std::process::Command::new("tmux")
                .args([
                    "-L",
                    &sock,
                    "list-clients",
                    "-t",
                    "s",
                    "-F",
                    "#{client_activity}\t#{client_flags}\t#{client_name}",
                ])
                .output()
                .unwrap();
            assert!(out.status.success(), "list-clients failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };

        let (mut ssh_master, ssh_slave) = open_nonblocking_pty();
        let _ssh_client = ChildGuard(
            std::process::Command::new("tmux")
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env("TERM", "xterm-256color")
                .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
                .args(["-L", &sock, "attach-session", "-t", "s"])
                .stdin(ssh_slave.try_clone().unwrap())
                .stdout(ssh_slave.try_clone().unwrap())
                .stderr(ssh_slave)
                .spawn()
                .unwrap(),
        );

        let mut ssh_client_name = None;
        for _ in 0..40 {
            let clients = list_clients();
            if let Ok(name) = select_tmux_client(&clients) {
                ssh_client_name = Some(name);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let ssh_client_name = ssh_client_name.expect("SSH tmux client did not attach in time");

        let (mut local_master, local_slave) = open_nonblocking_pty();
        let _local_client = ChildGuard(
            std::process::Command::new("tmux")
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env_remove("SSH_TTY")
                .env_remove("SSH_CONNECTION")
                .env("TERM", "xterm-256color")
                .args(["-L", &sock, "attach-session", "-t", "s"])
                .stdin(local_slave.try_clone().unwrap())
                .stdout(local_slave.try_clone().unwrap())
                .stderr(local_slave)
                .spawn()
                .unwrap(),
        );

        let mut both_attached = false;
        for _ in 0..40 {
            let clients = list_clients();
            if clients.lines().count() == 2 {
                both_attached = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(both_attached, "both SSH and local tmux clients must be attached: {}", list_clients());

        // Simulate local reattach clearing session SSH_CONNECTION while SSH client stays attached
        // and becomes the active target client (verified explicitly via `select_tmux_client`).
        let clear = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-environment", "-t", "s", "-r", "SSH_CONNECTION"])
            .status()
            .unwrap();
        assert!(clear.success());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut active_selected = Err("not yet checked".to_string());
        while Instant::now() < deadline {
            let _ = ssh_master.write_all(b"\x1b[I");
            let _ = ssh_master.flush();
            let clients = list_clients();
            let selected = select_tmux_client(&clients);
            if selected.as_deref() == Ok(ssh_client_name.as_str()) {
                active_selected = selected;
                break;
            }
            active_selected = selected;
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            active_selected.as_deref(),
            Ok(ssh_client_name.as_str()),
            "SSH client ({ssh_client_name}) must be selected as active target before copying; clients={}",
            list_clients()
        );
        let _ = drain_pty(&mut ssh_master, 150);
        let _ = drain_pty(&mut local_master, 150);

        let info_out = std::process::Command::new("tmux")
            .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id}"])
            .output()
            .unwrap();
        assert!(info_out.status.success());
        let info = String::from_utf8(info_out.stdout).unwrap();
        let (tmux_env, pane_id) = info.trim().split_once(' ').expect("socket and pane id");

        run_in_isolated_child(
            "clipboard::tests::multi_client_tmux_forwards_to_active_ssh_client_even_after_local_reattach",
            CHILD,
            &[("TMUX", tmux_env), ("TMUX_PANE", pane_id)],
            &["SSH_TTY", "SSH_CONNECTION"],
        );

        let ssh_bytes = drain_pty(&mut ssh_master, 250);
        let local_bytes = drain_pty(&mut local_master, 150);

        let want_b64 = base64::engine::general_purpose::STANDARD.encode(PAYLOAD.as_bytes());
        let want_seq = format!("\x1b]52;;{want_b64}\x07");
        let ssh_text = String::from_utf8_lossy(&ssh_bytes);
        let local_text = String::from_utf8_lossy(&local_bytes);
        assert!(
            ssh_text.contains(&want_seq),
            "active SSH client PTY did not receive forwarded OSC 52 ({want_seq:?}); got {ssh_text:?}"
        );
        assert!(
            !local_text.contains(&want_seq),
            "inactive local client PTY should not receive the SSH client's OSC 52: {local_text:?}"
        );
    }

    #[cfg(unix)]
    fn write_tmux_shim(dir: &std::path::Path, allow_passthrough: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("tmux");
        let script = format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"#{{session_id}}\"*) printf '$0\\n'; exit 0 ;;\n\
               *\"show-environment\"*) exit 0 ;;\n\
               *\"set-clipboard\"*) printf 'off\\n'; exit 0 ;;\n\
               *\"allow-passthrough\"*) printf '%s\\n' '{allow_passthrough}'; exit 0 ;;\n\
               *) exit 1 ;;\n\
             esac\n"
        );
        std::fs::write(&path, script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    fn install_recording_osc52_hook(called: &'static std::sync::atomic::AtomicBool) -> Arc<UiShared> {
        use std::sync::atomic::Ordering;
        static HOOK_TARGET: std::sync::OnceLock<&'static std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();
        let _ = HOOK_TARGET.set(called);
        fn fake_render(
            _: &mare_shared::ui::Node,
            _: usize,
            _: &mare_shared::style::Theme,
        ) -> Vec<mare_shared::style::Line> {
            vec![]
        }
        fn fake_render_with_expand(
            _: &mare_shared::ui::Node,
            _: usize,
            _: &mare_shared::style::Theme,
            _: Option<&str>,
        ) -> Vec<mare_shared::style::Line> {
            vec![]
        }
        fn fake_norm(k: &str) -> String {
            k.to_lowercase()
        }
        fn fake_osc52(_: &str) -> mare_shared::ui::Osc52Status {
            if let Some(flag) = HOOK_TARGET.get() {
                flag.store(true, Ordering::SeqCst);
            }
            mare_shared::ui::Osc52Status::Written
        }
        mare_shared::ui::install_hooks(mare_shared::ui::UiHooks {
            render: fake_render,
            render_with_expand_key: fake_render_with_expand,
            normalize_key: fake_norm,
            osc52: fake_osc52,
        });
        let ui = UiShared::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        ui
    }

    #[cfg(unix)]
    #[test]
    fn repro_216_tmux_clipboard_fallback_errors_when_passthrough_unavailable() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static OSC52_HOOK_CALLED: AtomicBool = AtomicBool::new(false);

        const CHILD_OFF: &str = "MARE_TEST_CLIP_216_REPRO_OFF";
        const CHILD_ON: &str = "MARE_TEST_CLIP_216_REPRO_ON";
        if std::env::var_os(CHILD_OFF).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(detected.tmux && detected.ssh, "expected isolated tmux+ssh env: {detected:?}");
            let ui = install_recording_osc52_hook(&OSC52_HOOK_CALLED);
            let err = copy("secret-clip", &ui)
                .expect_err("when tmux clipboard fails and allow-passthrough is off, copy must return Err");
            assert!(
                err.contains("set-clipboard") && err.contains("allow-passthrough is disabled"),
                "error should explain why tmux clipboard and OSC 52 fallback were unavailable: {err}"
            );
            assert!(
                !OSC52_HOOK_CALLED.load(Ordering::SeqCst),
                "copy must not emit OSC 52 passthrough when allow-passthrough is off"
            );
            return;
        }
        if std::env::var_os(CHILD_ON).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(detected.tmux && detected.ssh, "expected isolated tmux+ssh env: {detected:?}");
            let ui = install_recording_osc52_hook(&OSC52_HOOK_CALLED);
            let method = copy("secret-clip", &ui)
                .expect("when tmux clipboard fails and allow-passthrough is on, copy must fall back to OSC 52");
            assert_eq!(method, Method::Osc52);
            assert!(OSC52_HOOK_CALLED.load(Ordering::SeqCst));
            return;
        }

        // Exercise modern tmux `allow-passthrough off` and `on` end-to-end via PATH tmux subprocesses.
        let shim_off_dir = tempfile::tempdir().unwrap();
        write_tmux_shim(shim_off_dir.path(), "off");
        let path_off = format!("{}:{}", shim_off_dir.path().display(), std::env::var("PATH").unwrap_or_default());
        run_in_isolated_child(
            "clipboard::tests::repro_216_tmux_clipboard_fallback_errors_when_passthrough_unavailable",
            CHILD_OFF,
            &[
                ("PATH", &path_off),
                ("TMUX", "/tmp/shim,1,0"),
                ("TMUX_PANE", "%0"),
                ("SSH_TTY", "/dev/pts/0"),
                ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
            ],
            &["MARE_TEST_CLIPBOARD", "DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"],
        );

        let shim_on_dir = tempfile::tempdir().unwrap();
        write_tmux_shim(shim_on_dir.path(), "on");
        let path_on = format!("{}:{}", shim_on_dir.path().display(), std::env::var("PATH").unwrap_or_default());
        run_in_isolated_child(
            "clipboard::tests::repro_216_tmux_clipboard_fallback_errors_when_passthrough_unavailable",
            CHILD_ON,
            &[
                ("PATH", &path_on),
                ("TMUX", "/tmp/shim,1,0"),
                ("TMUX_PANE", "%0"),
                ("SSH_TTY", "/dev/pts/0"),
                ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
            ],
            &["MARE_TEST_CLIPBOARD", "DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"],
        );

        // When the host tmux supports `allow-passthrough` (>= 3.3), also verify against real tmux.
        if which::which("tmux").is_err() {
            return;
        }
        let sock = format!("mare-clip-216-{}", std::process::id());
        let _server = TmuxServerGuard(sock.clone());
        let status = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env("SSH_TTY", "/dev/pts/0")
            .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 30"])
            .status()
            .unwrap();
        assert!(status.success(), "failed to start isolated tmux server");
        let supports_passthrough = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-option", "-g", "allow-passthrough", "off"])
            .status()
            .is_ok_and(|s| s.success());
        if !supports_passthrough {
            return;
        }
        let off = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-option", "-g", "set-clipboard", "off"])
            .status()
            .unwrap();
        assert!(off.success());
        let set_ssh = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-environment", "-t", "s", "SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"])
            .status()
            .unwrap();
        assert!(set_ssh.success());

        let info_out = std::process::Command::new("tmux")
            .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id}"])
            .output()
            .unwrap();
        assert!(info_out.status.success());
        let info = String::from_utf8(info_out.stdout).unwrap();
        let (tmux_env, pane_id) = info.trim().split_once(' ').expect("socket and pane id");

        run_in_isolated_child(
            "clipboard::tests::repro_216_tmux_clipboard_fallback_errors_when_passthrough_unavailable",
            CHILD_OFF,
            &[
                ("TMUX", tmux_env),
                ("TMUX_PANE", pane_id),
                ("SSH_TTY", "/dev/pts/0"),
                ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
            ],
            &["MARE_TEST_CLIPBOARD", "DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"],
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_tmux_without_allow_passthrough_forwards_osc52_when_set_clipboard_off() {
        use base64::Engine;

        const CHILD: &str = "MARE_TEST_CLIP_216_LEGACY_TMUX";
        const PAYLOAD: &str = "legacy-tmux-clip";
        if std::env::var_os(CHILD).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(detected.tmux && detected.ssh, "expected isolated tmux+ssh env: {detected:?}");
            fn fake_render(
                _: &mare_shared::ui::Node,
                _: usize,
                _: &mare_shared::style::Theme,
            ) -> Vec<mare_shared::style::Line> {
                vec![]
            }
            fn fake_render_with_expand(
                _: &mare_shared::ui::Node,
                _: usize,
                _: &mare_shared::style::Theme,
                _: Option<&str>,
            ) -> Vec<mare_shared::style::Line> {
                vec![]
            }
            fn fake_norm(k: &str) -> String {
                k.to_lowercase()
            }
            fn pane_osc52(text: &str) -> mare_shared::ui::Osc52Status {
                let pane_tty = std::env::var("MARE_TEST_PANE_TTY").unwrap();
                let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
                let seq = mare_shared::ansi::passthrough(&format!("\x1b]52;c;{b64}\x07"));
                std::fs::OpenOptions::new().write(true).open(pane_tty).unwrap().write_all(seq.as_bytes()).unwrap();
                mare_shared::ui::Osc52Status::Written
            }
            mare_shared::ui::install_hooks(mare_shared::ui::UiHooks {
                render: fake_render,
                render_with_expand_key: fake_render_with_expand,
                normalize_key: fake_norm,
                osc52: pane_osc52,
            });
            let ui = UiShared::new();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx);

            assert_eq!(copy(PAYLOAD, &ui), Ok(Method::Osc52));
            return;
        }
        if which::which("tmux").is_err() {
            return;
        }
        let sock = format!("mare-clip-legacy-{}", std::process::id());
        let _server = TmuxServerGuard(sock.clone());
        let (mut master_file, slave_file) = open_nonblocking_pty();
        let status = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env("SSH_TTY", "/dev/pts/0")
            .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 30"])
            .status()
            .unwrap();
        assert!(status.success(), "failed to start isolated tmux server");
        let off = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-option", "-g", "set-clipboard", "off"])
            .status()
            .unwrap();
        assert!(off.success());
        // If tmux >= 3.3 is installed, enable allow-passthrough so the forwarding check also passes there;
        // on pre-3.3 tmux (`invalid option: allow-passthrough`), copy must allow passthrough automatically.
        let _ = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-option", "-g", "allow-passthrough", "on"])
            .status();

        let _client_proc = ChildGuard(
            std::process::Command::new("tmux")
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("XDG_SESSION_TYPE")
                .env("SSH_TTY", "/dev/pts/0")
                .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
                .env("TERM", "xterm-256color")
                .args(["-L", &sock, "attach-session", "-t", "s"])
                .stdin(slave_file.try_clone().unwrap())
                .stdout(slave_file.try_clone().unwrap())
                .stderr(slave_file)
                .spawn()
                .unwrap(),
        );
        let mut attached = false;
        for _ in 0..30 {
            let out =
                std::process::Command::new("tmux").args(["-L", &sock, "list-clients", "-t", "s"]).output().unwrap();
            if !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                attached = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(attached, "tmux client did not attach in time");
        let _ = drain_pty(&mut master_file, 150);

        // Pin SSH_CONNECTION on the tmux session explicitly so tmux update-environment never clears it.
        let set_ssh = std::process::Command::new("tmux")
            .args(["-L", &sock, "set-environment", "-t", "s", "SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"])
            .status()
            .unwrap();
        assert!(set_ssh.success());

        let info_out = std::process::Command::new("tmux")
            .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id} #{pane_tty}"])
            .output()
            .unwrap();
        assert!(info_out.status.success());
        let info = String::from_utf8(info_out.stdout).unwrap();
        let mut parts = info.trim().splitn(3, ' ');
        let tmux_env = parts.next().unwrap();
        let pane_id = parts.next().unwrap();
        let pane_tty = parts.next().unwrap();

        run_in_isolated_child(
            "clipboard::tests::legacy_tmux_without_allow_passthrough_forwards_osc52_when_set_clipboard_off",
            CHILD,
            &[
                ("TMUX", tmux_env),
                ("TMUX_PANE", pane_id),
                ("SSH_TTY", "/dev/pts/0"),
                ("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"),
                ("MARE_TEST_PANE_TTY", pane_tty),
            ],
            &["MARE_TEST_CLIPBOARD", "DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"],
        );

        let pty_bytes = drain_pty(&mut master_file, 250);
        let want_b64 = base64::engine::general_purpose::STANDARD.encode(PAYLOAD.as_bytes());
        let want_seq = format!("\x1b]52;c;{want_b64}\x07");
        let pty_text = String::from_utf8_lossy(&pty_bytes);
        assert!(
            pty_text.contains(&want_seq),
            "attached client PTY did not receive forwarded OSC 52 ({want_seq:?}); got {pty_text:?}"
        );
    }

    #[test]
    fn parse_tmux_allow_passthrough_gates_off_and_allows_on_all_and_legacy_tmux() {
        assert_eq!(parse_tmux_allow_passthrough(Ok("on\n".into())), Ok(()));
        assert_eq!(parse_tmux_allow_passthrough(Ok("all\n".into())), Ok(()));
        assert!(parse_tmux_allow_passthrough(Ok("off\n".into())).unwrap_err().contains("disabled"));
        assert_eq!(
            parse_tmux_allow_passthrough(Err("tmux failed: invalid option: allow-passthrough".into())),
            Ok(()),
            "pre-3.3 tmux without allow-passthrough option must remain allowed"
        );
        assert_eq!(parse_tmux_allow_passthrough(Err("tmux failed: unknown option: allow-passthrough".into())), Ok(()));
        assert!(parse_tmux_allow_passthrough(Ok(String::new())).unwrap_err().contains("empty"));
        assert!(
            parse_tmux_allow_passthrough(Err("tmux failed: no server running".into())).unwrap_err().contains("failed")
        );
        assert!(
            parse_tmux_allow_passthrough(Err("tmux timed out after 1000ms".into())).unwrap_err().contains("failed")
        );

        let env = CopyEnvironment { ssh: true, wsl: false, tmux: true };
        let no_native = |_: &str| -> Result<(), String> { unreachable!() };
        let tmux_off = |_: &str| -> Result<(), String> { Err("set-clipboard off".into()) };

        // allow-passthrough off -> fallback fails without emitting OSC 52
        let emitted = std::cell::Cell::new(false);
        let osc_off = |t: &str| {
            osc52_with_tmux_gate(
                t,
                true,
                || parse_tmux_allow_passthrough(Ok("off\n".into())),
                |_| {
                    emitted.set(true);
                    Ok(())
                },
            )
        };
        let err =
            copy_with("hi", env, &Backends { native: &no_native, wsl: &no_native, tmux: &tmux_off, osc52: &osc_off })
                .unwrap_err();
        assert!(!emitted.get());
        assert!(err.contains("set-clipboard off") && err.contains("allow-passthrough is disabled"), "{err}");

        // query failure (e.g. dead server / timeout) -> fallback fails without emitting OSC 52
        let emitted = std::cell::Cell::new(false);
        let osc_err = |t: &str| {
            osc52_with_tmux_gate(
                t,
                true,
                || parse_tmux_allow_passthrough(Err("tmux failed: no server running".into())),
                |_| {
                    emitted.set(true);
                    Ok(())
                },
            )
        };
        assert!(
            copy_with("hi", env, &Backends { native: &no_native, wsl: &no_native, tmux: &tmux_off, osc52: &osc_err })
                .is_err()
        );
        assert!(!emitted.get());

        // allow-passthrough on -> fallback emits OSC 52 and returns Method::Osc52
        let emitted = std::cell::Cell::new(false);
        let osc_on = |t: &str| {
            osc52_with_tmux_gate(
                t,
                true,
                || parse_tmux_allow_passthrough(Ok("on\n".into())),
                |_| {
                    emitted.set(true);
                    Ok(())
                },
            )
        };
        assert_eq!(
            copy_with("hi", env, &Backends { native: &no_native, wsl: &no_native, tmux: &tmux_off, osc52: &osc_on }),
            Ok(Method::Osc52)
        );
        assert!(emitted.get());

        // legacy pre-3.3 tmux (invalid option: allow-passthrough) -> fallback emits OSC 52
        let emitted = std::cell::Cell::new(false);
        let osc_legacy = |t: &str| {
            osc52_with_tmux_gate(
                t,
                true,
                || parse_tmux_allow_passthrough(Err("tmux failed: invalid option: allow-passthrough".into())),
                |_| {
                    emitted.set(true);
                    Ok(())
                },
            )
        };
        assert_eq!(
            copy_with(
                "hi",
                env,
                &Backends { native: &no_native, wsl: &no_native, tmux: &tmux_off, osc52: &osc_legacy }
            ),
            Ok(Method::Osc52)
        );
        assert!(emitted.get());
    }

    #[cfg(unix)]
    #[test]
    fn osc52_tty_preserves_raw_sequence_when_only_term_tmux_is_set() {
        const CHILD: &str = "MARE_TEST_CLIP_TERM_TMUX_ONLY";
        if std::env::var_os(CHILD).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(!detected.tmux, "bare TERM=tmux-256color without TMUX/TMUX_PANE must not set env.tmux");
            let seq = osc52_tty_sequence("hi").unwrap();
            assert_eq!(
                seq, "\x1b]52;c;aGk=\x07",
                "bare TERM=tmux-256color over SSH must emit raw OSC 52 without tmux DCS, got {seq:?}"
            );
            return;
        }
        run_in_isolated_child(
            "clipboard::tests::osc52_tty_preserves_raw_sequence_when_only_term_tmux_is_set",
            CHILD,
            &[("TERM", "tmux-256color"), ("SSH_TTY", "/dev/pts/0")],
            &["TMUX", "TMUX_PANE", "STY"],
        );
    }

    #[cfg(unix)]
    #[test]
    fn osc52_tty_prefers_sty_over_term_tmux() {
        const CHILD: &str = "MARE_TEST_CLIP_STY_OVER_TERM_TMUX";
        if std::env::var_os(CHILD).is_some() {
            let seq = osc52_tty_sequence("hi").unwrap();
            assert_eq!(
                seq, "\x1bP\x1b]52;c;aGk=\x07\x1b\\",
                "active STY session marker must take precedence over TERM=tmux-256color, got {seq:?}"
            );
            return;
        }
        run_in_isolated_child(
            "clipboard::tests::osc52_tty_prefers_sty_over_term_tmux",
            CHILD,
            &[("STY", "12345.pts-0.host"), ("TERM", "tmux-256color")],
            &["TMUX", "TMUX_PANE"],
        );
    }

    #[cfg(unix)]
    #[test]
    fn osc52_tty_preserves_raw_sequence_when_only_term_screen_is_set() {
        const CHILD: &str = "MARE_TEST_CLIP_TERM_SCREEN_ONLY";
        if std::env::var_os(CHILD).is_some() {
            let detected = CopyEnvironment::detect();
            assert!(!detected.tmux);
            let seq = osc52_tty_sequence("hi").unwrap();
            assert_eq!(
                seq, "\x1b]52;c;aGk=\x07",
                "bare TERM=screen-256color without STY (e.g. SSH from local tmux) must emit raw OSC 52, got {seq:?}"
            );
            return;
        }
        run_in_isolated_child(
            "clipboard::tests::osc52_tty_preserves_raw_sequence_when_only_term_screen_is_set",
            CHILD,
            &[("TERM", "screen-256color"), ("SSH_TTY", "/dev/pts/0")],
            &["TMUX", "TMUX_PANE", "STY"],
        );
    }

    #[cfg(unix)]
    #[test]
    fn repro_296_osc52_tty_wraps_for_gnu_screen() {
        const CHILD: &str = "MARE_TEST_CLIP_296_SCREEN";
        if std::env::var_os(CHILD).is_some() {
            let seq = osc52_tty_sequence("hi").unwrap();
            assert_eq!(
                seq, "\x1bP\x1b]52;c;aGk=\x07\x1b\\",
                "expected GNU screen DCS passthrough sequence, got {seq:?}"
            );
            let long = osc52_tty_sequence(&"a".repeat(300)).unwrap();
            let chunks: Vec<&str> = long
                .split("\x1b\\")
                .filter(|p| !p.is_empty())
                .map(|p| p.strip_prefix("\x1bP").expect("screen DCS prefix"))
                .collect();
            assert!(chunks.len() >= 2, "expected chunked screen DCS blocks: {long:?}");
            assert!(chunks.iter().all(|c| c.len() <= mare_shared::ansi::SCREEN_DCS_CHUNK));
            return;
        }
        run_in_isolated_child(
            "clipboard::tests::repro_296_osc52_tty_wraps_for_gnu_screen",
            CHILD,
            &[("STY", "12345.pts-0.host"), ("TERM", "xterm-256color")],
            &["TMUX", "TMUX_PANE"],
        );
    }

    #[test]
    fn osc52_sequence_for_wraps_screen_chunks() {
        let long = "a".repeat(300);
        let wrapped = osc52_sequence_for(&long, mare_shared::ansi::MultiplexerPassthrough::Screen).unwrap();
        let mut reassembled = String::new();
        let mut chunks = 0usize;
        for part in wrapped.split("\x1b\\") {
            if part.is_empty() {
                continue;
            }
            let body = part.strip_prefix("\x1bP").expect("screen DCS prefix");
            assert!(body.len() <= mare_shared::ansi::SCREEN_DCS_CHUNK, "chunk len {}", body.len());
            reassembled.push_str(body);
            chunks += 1;
        }
        assert!(chunks >= 2);
        assert_eq!(reassembled, osc52_sequence(&long, false).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn overlapping_suppress_stderr_restores_original_stderr_fd() {
        let exe = std::env::current_exe().expect("test binary path");
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "clipboard::tests::overlapping_suppress_stderr_restores_original_stderr_fd_child",
                "--nocapture",
            ])
            .env("MARE_TEST_FD2_CHILD", "1")
            .output()
            .expect("spawn fd2 child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "fd2 child test did not run/pass ({}): stdout={stdout:?}, stderr={:?}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[cfg(unix)]
    #[test]
    fn overlapping_suppress_stderr_restores_original_stderr_fd_child() {
        use std::io::Read as _;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::sync::{Arc, Barrier};

        // Run fd 2 redirection only in the isolated subprocess spawned by the parent test.
        if std::env::var_os("MARE_TEST_FD2_CHILD").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return;
        }

        let mut pipe_fds = [-1; 2];
        // SAFETY: pipe creates two valid file descriptors.
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        // SAFETY: both fds are newly created and uniquely owned here.
        let (mut read_end, write_end) =
            unsafe { (std::fs::File::from_raw_fd(pipe_fds[0]), OwnedFd::from_raw_fd(pipe_fds[1])) };
        // SAFETY: save original fd 2 and point fd 2 to our pipe write end.
        let orig_fd2 = unsafe {
            let saved = libc::dup(2);
            assert!(saved >= 0);
            assert!(libc::dup2(write_end.as_raw_fd(), 2) >= 0);
            saved
        };
        drop(write_end);
        struct RestoreFd2(libc::c_int);
        impl Drop for RestoreFd2 {
            fn drop(&mut self) {
                unsafe {
                    libc::dup2(self.0, 2);
                    libc::close(self.0);
                }
            }
        }
        let _restore = RestoreFd2(orig_fd2);

        // Interleave two SuppressStderr guards in LIFO-violating drop order (A drops before B).
        let guard_a = SuppressStderr::new();
        let guard_b = SuppressStderr::new();
        drop(guard_a);
        // While B is still alive, fd 2 must still be suppressed to /dev/null.
        // SAFETY: writing to fd 2.
        unsafe { libc::write(2, b"suppressed".as_ptr().cast(), 10) };
        drop(guard_b);

        // Concurrent storm across threads must also leave fd 2 restored to our pipe.
        let barrier = Arc::new(Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    for _ in 0..50 {
                        let _g = SuppressStderr::new();
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        // Write sentinel to fd 2 and close our dup on fd 2 (by restoring orig_fd2) so read_to_end completes.
        // SAFETY: writing sentinel to fd 2.
        assert_eq!(unsafe { libc::write(2, b"restored".as_ptr().cast(), 8) }, 8);
        drop(_restore);
        let mut captured = String::new();
        read_end.read_to_string(&mut captured).unwrap();
        assert_eq!(captured, "restored", "overlapping SuppressStderr corrupted fd 2: {captured:?}");
    }

    #[test]
    fn lua_clipboard_copy_accepts_backend_option_and_rejects_invalid_values() {
        const CHILD: &str = "MARE_TEST_CLIP_255_LUA";
        if std::env::var_os(CHILD).is_some() {
            static CAPTURED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            fn noop_render(
                _: &mare_shared::ui::Node,
                _: usize,
                _: &mare_shared::style::Theme,
            ) -> Vec<mare_shared::style::Line> {
                vec![]
            }
            fn noop_render_expand(
                _: &mare_shared::ui::Node,
                _: usize,
                _: &mare_shared::style::Theme,
                _: Option<&str>,
            ) -> Vec<mare_shared::style::Line> {
                vec![]
            }
            fn noop_key(k: &str) -> String {
                k.to_ascii_lowercase()
            }
            fn capture_osc52(text: &str) -> mare_shared::ui::Osc52Status {
                CAPTURED.lock().unwrap().push(text.to_owned());
                mare_shared::ui::Osc52Status::Written
            }
            mare_shared::ui::install_hooks(mare_shared::ui::UiHooks {
                render: noop_render,
                render_with_expand_key: noop_render_expand,
                normalize_key: noop_key,
                osc52: capture_osc52,
            });

            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let ui = UiShared::new();
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(tx);
                install(&lua, &mare, ui.clone()).unwrap();
                lua.globals().set("mare", mare).unwrap();

                let err = lua
                    .load(r#"return mare.clipboard.copy("hello", { backend = "bogus" })"#)
                    .eval_async::<mlua::Value>()
                    .await
                    .expect_err("invalid clipboard backend option must be rejected");
                let msg = err.to_string();
                assert!(msg.contains("invalid clipboard backend"), "unexpected error: {msg}");

                let err_type = lua
                    .load(r#"return mare.clipboard.copy("hello", { backend = 42 })"#)
                    .eval_async::<mlua::Value>()
                    .await
                    .expect_err("non-string clipboard backend option must be rejected");
                assert!(err_type.to_string().contains("invalid clipboard backend"), "{err_type}");

                let err_typo = lua
                    .load(r#"return mare.clipboard.copy("hello", { backnd = "terminal" })"#)
                    .eval_async::<mlua::Value>()
                    .await
                    .expect_err("unknown string key in clipboard opts must be rejected");
                assert!(err_typo.to_string().contains("unknown clipboard copy option"), "{err_typo}");

                let err_extra = lua
                    .load(r#"return mare.clipboard.copy("hello", { backend = nil, extra = true })"#)
                    .eval_async::<mlua::Value>()
                    .await
                    .expect_err("extra unknown key alongside nil backend must be rejected");
                assert!(err_extra.to_string().contains("unknown clipboard copy option"), "{err_extra}");

                let err_positional = lua
                    .load(r#"return mare.clipboard.copy("hello", { "terminal" })"#)
                    .eval_async::<mlua::Value>()
                    .await
                    .expect_err("positional key in clipboard opts must be rejected");
                assert!(
                    err_positional.to_string().contains("unexpected clipboard copy option key"),
                    "{err_positional}"
                );

                // Explicit `{ backend = "terminal" }` skips `slow:5000` WSL helper and routes to OSC 52.
                let t0 = Instant::now();
                let (ok1, method1, verified1): (bool, String, bool) = lua
                    .load(
                        r#"
                        local r = mare.clipboard.copy("explicit-term", { backend = "terminal" })
                        return r.ok, r.method, r.verified
                        "#,
                    )
                    .eval_async()
                    .await
                    .unwrap();
                assert!((ok1, method1.as_str(), verified1) == (true, "osc52", false));
                assert!(t0.elapsed() < Duration::from_secs(2), "explicit terminal backend must skip slow wsl");

                // Host preference `ClipboardBackend::Terminal` applies when opts omit `backend`.
                ui.set_clipboard_backend(BackendPreference::Terminal);
                let t1 = Instant::now();
                let (ok2, method2, verified2): (bool, String, bool) = lua
                    .load(
                        r#"
                        local r = mare.clipboard.copy("config-term")
                        return r.ok, r.method, r.verified
                        "#,
                    )
                    .eval_async()
                    .await
                    .unwrap();
                assert!((ok2, method2.as_str(), verified2) == (true, "osc52", false));
                assert!(t1.elapsed() < Duration::from_secs(2), "UiShared Terminal preference must skip slow wsl");

                assert_eq!(*CAPTURED.lock().unwrap(), vec!["explicit-term".to_string(), "config-term".to_string()]);
            });
            return;
        }
        run_in_isolated_child(
            "clipboard::tests::lua_clipboard_copy_accepts_backend_option_and_rejects_invalid_values",
            CHILD,
            &[("MARE_TEST_CLIPBOARD", "slow:5000")],
            &[],
        );
    }

    #[test]
    fn is_wsl_env_detects_distro_interop_and_kernel_markers() {
        assert!(is_wsl_env(Some("Ubuntu"), None, None, None));
        assert!(is_wsl_env(None, Some("/run/WSL/123_interop"), None, None));
        assert!(is_wsl_env(None, None, Some("5.15.167.4-microsoft-standard-WSL2"), None));
        assert!(is_wsl_env(None, None, Some("6.6.0-generic"), Some("Linux version 6.6.0-WSL2")));
        assert!(!is_wsl_env(None, None, Some("6.8.0-generic"), Some("Linux version 6.8.0-generic")));
        assert!(!is_wsl_env(Some(""), Some(""), None, None));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_bytes_bounded_enforces_size_cap_timeout_and_exit_status() {
        let ok = run_command_bytes_bounded("sh", &["-c", "printf 'hello'"], Duration::from_secs(2), 16).unwrap();
        assert_eq!(ok, b"hello");

        let exact = run_command_bytes_bounded("sh", &["-c", "printf '12345'"], Duration::from_secs(2), 5).unwrap();
        assert_eq!(exact, b"12345");

        let too_large = run_command_bytes_bounded(
            "sh",
            &["-c", "dd if=/dev/zero bs=1024 count=64 2>/dev/null"],
            Duration::from_secs(2),
            1024,
        )
        .unwrap_err();
        assert!(
            matches!(too_large, BoundedCommandError::OutputTooLarge { limit: 1024, .. }),
            "expected OutputTooLarge, got {too_large:?}"
        );

        let t0 = Instant::now();
        let timed_out =
            run_command_bytes_bounded("sh", &["-c", "sleep 30"], Duration::from_millis(80), 1024).unwrap_err();
        assert!(matches!(timed_out, BoundedCommandError::TimedOut(_)), "expected TimedOut, got {timed_out:?}");
        assert!(t0.elapsed() < Duration::from_secs(2), "timeout should kill hung helper promptly");

        let non_zero = run_command_bytes_bounded(
            "sh",
            &["-c", "echo 'Nothing is copied' >&2; exit 1"],
            Duration::from_secs(2),
            1024,
        )
        .unwrap_err();
        assert!(
            matches!(non_zero, BoundedCommandError::NonZero { code: Some(1), ref stderr, .. } if stderr == "Nothing is copied"),
            "expected NonZero with stderr, got {non_zero:?}"
        );

        let missing =
            run_command_bytes_bounded("mare-nonexistent-clipboard-helper-207", &[], Duration::from_secs(2), 1024)
                .unwrap_err();
        assert!(matches!(missing, BoundedCommandError::NotFound(_)), "expected NotFound, got {missing:?}");

        // Direct child exiting immediately while a descendant keeps stdout/stderr open must still
        // time out promptly under the shared wall-clock deadline and kill the process group.
        let t1 = Instant::now();
        let leaked_pipe =
            run_command_bytes_bounded("sh", &["-c", "sleep 30 & exit 0"], Duration::from_millis(120), 1024)
                .unwrap_err();
        assert!(matches!(leaked_pipe, BoundedCommandError::TimedOut(_)), "expected TimedOut, got {leaked_pipe:?}");
        assert!(t1.elapsed() < Duration::from_secs(2), "descendant holding pipe open must not bypass deadline");

        // Writing >64 KiB to stderr must be drained cleanly without breaking stdout via SIGPIPE.
        let verbose_stderr = run_command_bytes_bounded(
            "sh",
            &["-c", "dd if=/dev/zero bs=1024 count=128 >&2 2>/dev/null && printf 'ok-after-stderr'"],
            Duration::from_secs(2),
            1024,
        )
        .unwrap();
        assert_eq!(verbose_stderr, b"ok-after-stderr");
    }

    #[test]
    fn wsl_native_copy_bounds_slow_set_text_and_discards_late_completion() {
        use std::sync::atomic::{AtomicBool, Ordering};

        static TEST_COPY_SLOT: BoundedNativeSlot =
            BoundedNativeSlot::new("native clipboard copy", "mare-test-wsl-clip-copy");
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_bg = Arc::clone(&worker_done);
        let started = Instant::now();
        let err = wsl_native_copy_with(&TEST_COPY_SLOT, Duration::from_millis(60), "hello", move |_| {
            std::thread::sleep(Duration::from_millis(500));
            worker_done_bg.store(true, Ordering::Release);
            Ok::<_, String>(99usize)
        })
        .unwrap_err();
        assert!(err.contains("timed out"), "unexpected timeout err: {err}");
        assert!(!worker_done.load(Ordering::Acquire), "timed-out call returned after slow worker finished");
        assert!(started.elapsed() < Duration::from_millis(450), "stalled set_text must time out promptly");

        // Second caller starts immediately within a short timeout: must bound cleanly and not hang
        // behind a held mutex, then once the slow worker exits the slot recovers cleanly.
        let busy_err =
            wsl_native_copy_with(&TEST_COPY_SLOT, Duration::from_millis(30), "second", |_| Ok(1usize)).unwrap_err();
        assert!(busy_err.contains("timed out"), "second caller must bound cleanly: {busy_err}");

        let wait_started = Instant::now();
        while !worker_done.load(Ordering::Acquire) {
            assert!(wait_started.elapsed() < Duration::from_secs(2), "slow worker did not exit in time");
            std::thread::sleep(Duration::from_millis(10));
        }
        // recovery, not speed: a loaded machine may take a while to start the worker thread
        let ok = wsl_native_copy_with(&TEST_COPY_SLOT, Duration::from_secs(5), "recovered", |_| Ok(42usize)).unwrap();
        assert_eq!(ok, 42, "late 99 result must be discarded and recovered call must return 42");
    }

    #[test]
    fn wsl_copy_uses_noninteractive_and_falls_back_to_system_powershell_on_not_found() {
        let mut seen = Vec::new();
        wsl_copy_with("hello", true, |exe, args, text| {
            seen.push((exe.to_string(), args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), text.to_string()));
            if exe == "powershell.exe" {
                Err(BoundedCommandError::NotFound("powershell.exe not found".into()))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, "powershell.exe");
        assert_eq!(seen[1].0, WSL_POWERSHELL_FALLBACK_EXE);
        assert!(seen[0].1.contains(&"-NoProfile".to_string()));
        assert!(seen[0].1.contains(&"-NonInteractive".to_string()));
        assert_eq!(seen[0].1, seen[1].1);
        assert_eq!(seen[1].2, "hello");

        let mut no_retry_calls = 0usize;
        let err = wsl_copy_with("hello", false, |exe, _, _| {
            no_retry_calls += 1;
            assert_eq!(exe, "powershell.exe");
            Err(BoundedCommandError::NotFound("powershell.exe not found".into()))
        })
        .unwrap_err();
        assert_eq!(no_retry_calls, 1);
        assert!(err.contains("not found"), "{err}");

        let mut err_calls = 0usize;
        let err2 = wsl_copy_with("hello", true, |exe, _, _| {
            err_calls += 1;
            assert_eq!(exe, "powershell.exe");
            Err(BoundedCommandError::Spawn("permission denied".into()))
        })
        .unwrap_err();
        assert_eq!(err_calls, 1);
        assert!(err2.contains("permission denied"), "{err2}");
    }

    #[test]
    fn format_arboard_error_hides_raw_arboard_text() {
        let init_err = format_arboard_error(
            &arboard::Error::Unknown {
                description: "X11 server connection timed out because it was unreachable".into(),
            },
            true,
        )
        .to_string();
        assert_eq!(init_err, "no clipboard backend or display available");
        assert!(!init_err.contains("Unknown error while interacting with the clipboard"));

        let busy_err = format_arboard_error(&arboard::Error::ClipboardOccupied, false).to_string();
        assert_eq!(busy_err, "clipboard is occupied by another application");
    }
}
