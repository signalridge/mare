//! The launcher process: the local command whose stdin and stdout reach the executor.

use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::launch::Launch;

/// An executor whose stdin ended stops its processes first, politely and then not (about 7 s at
/// worst); only then is the launcher given up on.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a launcher that closed its stdout gets to report its exit code.
const EXIT_WAIT: Duration = Duration::from_secs(2);
/// How long to wait for the last of an exited launcher's stderr. A process it left behind (an ssh
/// connection master) may hold the pipe open for good.
const STDERR_DRAIN: Duration = Duration::from_millis(250);
/// How much of one launcher's stderr goes to the log, and how much of its end into an error.
const LOGGED_BYTES: usize = 64 * 1024;
const TAIL_BYTES: usize = 2 * 1024;

pub(super) struct Launcher {
    program: String,
    child: Child,
    stderr: JoinHandle<()>,
    tail: Arc<Mutex<Vec<u8>>>,
}

impl Launcher {
    /// Must run on the runtime that will own the process.
    pub(super) fn spawn(id: &str, launch: &Launch) -> Result<(Self, ChildStdin, ChildStdout), String> {
        let (program, args) = launch.argv.split_first().ok_or("the launcher command is empty")?;
        let mut command = Command::new(program);
        command.args(args).env_clear().envs(launch.base_env.iter().cloned()).envs(&launch.env);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        isolate(&mut command);
        let mut child = command.spawn().map_err(|e| format!("cannot start {program}: {e}"))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let tail = Arc::new(Mutex::new(Vec::new()));
        let stderr = tokio::spawn(log_stderr(id.to_owned(), stderr, tail.clone()));
        Ok((Self { program: program.clone(), child, stderr, tail }, stdin, stdout))
    }

    /// Why the launcher ended before the handshake: its exit code, and a sentence with the last
    /// thing it said.
    pub(super) async fn failure(&mut self) -> (Option<i32>, String) {
        let status = timeout(EXIT_WAIT, self.child.wait()).await.ok().and_then(Result::ok);
        let _ = timeout(STDERR_DRAIN, &mut self.stderr).await;
        let program = &self.program;
        let ended = match status {
            Some(status) => format!("{program} ended ({status})"),
            None => format!("{program} closed its output"),
        };
        (status.as_ref().and_then(ExitStatus::code), self.with_stderr(ended))
    }

    pub(super) fn with_stderr(&self, what: String) -> String {
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        let said = String::from_utf8_lossy(&tail);
        let said = said.trim();
        if said.is_empty() { what } else { format!("{what}: {said}") }
    }

    /// Wait for the launcher to end after its stdin was closed, then end it.
    pub(super) async fn stop(mut self) {
        let _ = timeout(STOP_GRACE, self.child.wait()).await;
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        // The pid is this child's until it is reaped, and then `id` is `None`.
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            // SAFETY: a plain system call; `isolate` made the child its own group's leader.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Its own session: a Ctrl+C in mare's terminal does not reach the launcher, and a launcher that
/// wants a password fails instead of prompting over mare's screen.
#[cfg(unix)]
fn isolate(command: &mut Command) {
    // SAFETY: `setsid` is async-signal-safe and touches nothing of the parent.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
}

#[cfg(windows)]
fn isolate(command: &mut Command) {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

async fn log_stderr(id: String, stderr: ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    let mut stderr = BufReader::new(stderr);
    let mut logged = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        // A line longer than the tail is taken in pieces, so memory stays bounded.
        match (&mut stderr).take(TAIL_BYTES as u64).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if logged < LOGGED_BYTES {
            logged += line.len();
            tracing::info!(environment = %id, "launcher: {}", String::from_utf8_lossy(&line).trim_end());
        }
        let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.extend_from_slice(&line);
        let over = tail.len().saturating_sub(TAIL_BYTES);
        tail.drain(..over);
    }
}
