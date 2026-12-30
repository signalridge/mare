//! Starting a detachable session: this process starts the worker and becomes its relay.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mare_binding::platform::self_pty;

use super::frame::Size;
use super::relay;

/// How long the worker may take from owning its terminal to accepting the first attach.
const SOCKET_WAIT: Duration = Duration::from_secs(10);
const SOCKET_POLL: Duration = Duration::from_millis(20);

/// What the launcher tells the worker, in [`super::WORKER_ENV`]:
/// `fg:<cols>x<rows>:<xpixel>x<ypixel>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerSpec {
    pub(super) size: Size,
}

impl WorkerSpec {
    fn encode(self) -> String {
        let Size { cols, rows, xpixel, ypixel } = self.size;
        format!("fg:{cols}x{rows}:{xpixel}x{ypixel}")
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let pair = |s: &str| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        };
        let (cells, pixels) = text.strip_prefix("fg:")?.split_once(':')?;
        let ((cols, rows), (xpixel, ypixel)) = (pair(cells)?, pair(pixels)?);
        Some(Self { size: Size { cols, rows, xpixel, ypixel } })
    }
}

/// Start the worker and stay attached to it; returns this process's exit code. An error means
/// that no worker was started.
pub(super) fn run() -> io::Result<i32> {
    let spec = WorkerSpec { size: relay::terminal_size() };
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(std::env::args_os().skip(1))
        .env(super::WORKER_ENV, spec.encode())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    self_pty::detach_child(&mut cmd);
    let mut worker = cmd.spawn()?;

    // The pipe closes when the worker takes its own terminal, or exits.
    let mut said = Vec::new();
    if let Some(mut stderr) = worker.stderr.take() {
        let _ = stderr.read_to_end(&mut said);
    }
    let _ = io::stderr().write_all(&said);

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
