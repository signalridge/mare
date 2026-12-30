//! Starting a detachable session: this process starts the worker and either becomes its relay
//! (`fg`) or prints its name and attach command and exits (`bg`).

use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mare_binding::platform::self_pty;

use super::frame::{Info, Size};
use super::relay;

/// How long the worker may take from owning its terminal to accepting the first attach.
const SOCKET_WAIT: Duration = Duration::from_secs(10);
const SOCKET_POLL: Duration = Duration::from_millis(20);
const BG_DEFAULT_COLS: u16 = 120;
const BG_DEFAULT_ROWS: u16 = 40;

/// What the launcher tells the worker, in [`super::WORKER_ENV`]:
/// `<fg|bg>:<cols>x<rows>:<xpixel>x<ypixel>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerSpec {
    pub(super) background: bool,
    pub(super) size: Size,
}

impl WorkerSpec {
    fn encode(self) -> String {
        let mode = if self.background { "bg" } else { "fg" };
        let Size { cols, rows, xpixel, ypixel } = self.size;
        format!("{mode}:{cols}x{rows}:{xpixel}x{ypixel}")
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let pair = |s: &str| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        };
        let (background, rest) =
            if let Some(rest) = text.strip_prefix("bg:") { (true, rest) } else { (false, text.strip_prefix("fg:")?) };
        let (cells, pixels) = rest.split_once(':')?;
        let ((cols, rows), (xpixel, ypixel)) = (pair(cells)?, pair(pixels)?);
        Some(Self { background, size: Size { cols, rows, xpixel, ypixel } })
    }
}

fn spawn_worker(spec: WorkerSpec, args: Vec<std::ffi::OsString>) -> io::Result<Child> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(args)
        .env(super::WORKER_ENV, spec.encode())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // A `--bg` launcher may run from a script, cron or CI shell with `TERM=dumb`; the worker runs
    // the TUI on its own PTY for a later real terminal to attach to.
    if spec.background && crate::plain::is_dumb(&|k| std::env::var(k).ok()) {
        cmd.env("TERM", "xterm-256color");
    }
    self_pty::detach_child(&mut cmd);
    let mut worker = cmd.spawn()?;

    // The pipe closes when the worker takes its own terminal, or exits.
    let mut said = Vec::new();
    if let Some(mut stderr) = worker.stderr.take() {
        let _ = stderr.read_to_end(&mut said);
    }
    let _ = io::stderr().write_all(&said);
    Ok(worker)
}

/// Start the worker and stay attached to it; returns this process's exit code. An error means
/// that no worker was started.
pub(super) fn run() -> io::Result<i32> {
    let spec = WorkerSpec { background: false, size: relay::terminal_size() };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut worker = spawn_worker(spec, args)?;

    let deadline = Instant::now() + SOCKET_WAIT;
    loop {
        if let Some(status) = worker.try_wait()? {
            eprintln!("mare: the detachable session did not start ({status})");
            return Ok(1);
        }
        match relay::connect(worker.id()) {
            Ok(stream) => return Ok(relay::run(stream, worker.id())),
            Err(_) if Instant::now() < deadline => std::thread::sleep(SOCKET_POLL),
            Err(e) => {
                eprintln!("mare: cannot attach to the detachable session: {e}");
                return Ok(1);
            }
        }
    }
}

fn report_bg_exit(pid: u32, status: std::process::ExitStatus) {
    let log_path = super::bg_out_path(pid);
    if log_path.is_file() {
        eprintln!("mare: the background session did not start ({status}); output saved to {}", log_path.display());
    } else {
        eprintln!("mare: the background session did not start ({status})");
    }
}

fn print_bg_started(info: &Info) {
    let label = info.name.as_deref().map(str::to_string).unwrap_or_else(|| info.pid.to_string());
    println!("{label}");
    println!("mare bg attach {label}");
}

/// Start a detachable worker without attaching, wait until it is ready (or fails to start), print
/// its name and attach command, and exit.
pub(super) fn run_bg() -> io::Result<i32> {
    let spec = WorkerSpec { background: true, size: relay::terminal_size_or(BG_DEFAULT_COLS, BG_DEFAULT_ROWS) };
    let args = crate::cli::strip_bg_flag(std::env::args_os().skip(1));
    let mut worker = spawn_worker(spec, args)?;
    let pid = worker.id();
    let sock = super::socket_path(pid);

    let deadline = Instant::now() + SOCKET_WAIT;
    let mut last_info: Option<Info> = None;
    let mut last_err: Option<io::Error> = None;
    loop {
        if let Some(status) = worker.try_wait()? {
            report_bg_exit(pid, status);
            return Ok(1);
        }
        match relay::query_socket(&sock, pid) {
            Ok(Some(info)) => {
                if info.status != "starting" && info.name.is_some() {
                    print_bg_started(&info);
                    return Ok(0);
                }
                last_info = Some(info);
                last_err = None;
            }
            Ok(None) => {}
            Err(e) => last_err = Some(e),
        }
        if Instant::now() >= deadline {
            if let Some(info) = last_info {
                print_bg_started(&info);
                return Ok(0);
            }
            // The worker never answered on its attach socket, so nobody could find or stop it via
            // `mare bg`. End it before returning failure.
            let _ = worker.kill();
            let _ = worker.wait();
            let log_path = super::bg_out_path(pid);
            let reason = last_err.map_or_else(|| "attach socket did not appear in time".into(), |e| e.to_string());
            if log_path.is_file() {
                eprintln!(
                    "mare: cannot start the background session: {reason}; output saved to {}",
                    log_path.display()
                );
            } else {
                eprintln!("mare: cannot start the background session: {reason}");
            }
            return Ok(1);
        }
        // sleep-ok: polls the worker's attach socket until ready or exited
        std::thread::sleep(SOCKET_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_spec_round_trips_fg_and_bg() {
        let size = Size { cols: 120, rows: 40, xpixel: 960, ypixel: 640 };
        for background in [false, true] {
            let spec = WorkerSpec { background, size };
            let encoded = spec.encode();
            let prefix = if background { "bg:" } else { "fg:" };
            assert!(encoded.starts_with(prefix), "{encoded}");
            assert_eq!(WorkerSpec::parse(&encoded), Some(spec));
        }
        assert_eq!(WorkerSpec::parse("other:80x24:0x0"), None);
    }
}
