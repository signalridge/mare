use std::sync::Arc;
use std::time::Duration;

use super::ensure_test_offline;

/// Own a child started in its own process group (Unix) or Job Object (Windows).
/// Descendants remain owned even when the direct child has already exited or been reaped.
pub struct ChildGroup(pub std::process::Child);

impl ChildGroup {
    pub fn spawn(cmd: &mut std::process::Command) -> std::io::Result<Self> {
        mare_binding::platform::isolate_std(cmd);
        let child = cmd.spawn()?;
        if let Err(error) = mare_binding::platform::adopt_std(&child) {
            mare_binding::platform::signal_tree(Some(child.id()), mare_binding::platform::Signal::Kill);
            return Err(error);
        }
        Ok(Self(child))
    }
}

const CHILD_GROUP_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll `is_alive` until it reports the process tree is empty or `timeout` elapses.
pub fn confirm_tree_exited(mut is_alive: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !is_alive() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        // sleep-ok: polls another process tree for exit until the deadline; there is no event for it
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        use mare_binding::platform::{Process, ProcessBackend, Signal};

        let pid = self.0.id();
        if let Err(error) = <Process as ProcessBackend>::signal_tree(pid, Signal::Kill) {
            #[cfg(unix)]
            let ignorable = error.raw_os_error() == Some(libc::ESRCH);
            #[cfg(not(unix))]
            let ignorable = false;
            if !ignorable {
                eprintln!("test child group termination: {error}");
            }
        }
        if let Err(error) = self.0.wait() {
            eprintln!("test child reap: {error}");
        }
        if !confirm_tree_exited(|| mare_binding::platform::tree_alive(Some(pid)), CHILD_GROUP_REAP_TIMEOUT) {
            let msg = format!("test child group (pid {pid}) still alive after bounded kill wait");
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

/// Single-connection TCP listener barrier whose background `accept()` thread is woken and joined on drop.
pub struct AcceptBarrier {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AcceptBarrier {
    pub fn spawn(listener: std::net::TcpListener) -> Self {
        Self::spawn_with_done(listener, None)
    }

    pub fn spawn_with_done(listener: std::net::TcpListener, done: Option<Arc<std::sync::atomic::AtomicBool>>) -> Self {
        listener.set_nonblocking(true).expect("set_nonblocking");
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_thread = Arc::clone(&cancelled);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            loop {
                if cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, addr)) => {
                        let _ = stream.set_nonblocking(false);
                        if !cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tx.send(Ok((stream, addr)));
                        }
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(10));
                    }
                    Err(e) => {
                        if !cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tx.send(Err(e));
                        }
                        break;
                    }
                }
            }
            if let Some(done) = done {
                done.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        Self { cancelled, rx, thread: Some(thread) }
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for AcceptBarrier {
    fn drop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Whether a process with this pid runs (Unix: a zombie or exiting process counts as gone).
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some((_, rest)) = stat.rsplit_once(')')
                && let Some(state) = rest.trim_start().chars().next()
            {
                return !matches!(state, 'Z' | 'X' | 'x');
            }
            rc == 0
        }
        #[cfg(not(target_os = "linux"))]
        {
            if let Ok(out) = std::process::Command::new("ps").args(["-o", "state=", "-p", &pid.to_string()]).output() {
                if !out.status.success() {
                    return unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
                }
                return !String::from_utf8_lossy(&out.stdout).trim_start().starts_with('Z');
            }
            rc == 0
        }
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
}

/// The `mare` binary under test. Private on purpose (Fable batch 4 #3 / R10-c): every child
/// `mare` starts through one of the named entry points below, which carry the offline guard, so
/// a direct `Command::new(<binary>)` outside this module doesn't compile.
pub fn mare_bin() -> &'static str {
    ensure_test_offline();
    env!("CARGO_BIN_EXE_mare")
}

/// For a PTY child whose environment the test builds by hand (nothing inherited): sets the
/// offline guard in `env` (unless `MARE_TEST_ALLOW_LIVE=1`) and returns the program to start.
pub fn mare_pty_program(env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>) -> &'static str {
    if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
        env.retain(|(name, _)| name != "MARE_TEST_OFFLINE");
        env.push(("MARE_TEST_OFFLINE".into(), "1".into()));
    }
    mare_bin()
}

/// The `mare` binary as the sandbox helper (`MARE_SANDBOX_HELPER`): it re-executes itself only
/// as the sandbox wrapper, never as an agent, so it carries no network guard of its own.
pub fn sandbox_helper_bin() -> &'static str {
    mare_bin()
}

/// The scripted MCP servers (`tests/fake_mcp`): `scripted <config>`, `simple`, `tiered …`, `http …`.
pub fn fake_mcp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mare-test-mcp")
}

struct KillChildOnDrop(Option<std::process::Child>);

impl KillChildOnDrop {
    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take()
            && !matches!(child.try_wait(), Ok(Some(_)))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for KillChildOnDrop {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Owned `mare-test-mcp http` mock server; kills and reaps the child in [`Drop`] (even on panic).
pub struct FakeHttpMcp {
    child: KillChildOnDrop,
    port: u16,
    headers_file: std::path::PathBuf,
}

impl FakeHttpMcp {
    /// Start `mare-test-mcp http` using unique state files under `dir` and wait until its port is ready.
    pub fn spawn(dir: &std::path::Path) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let port_file = dir.join(format!("fake-mcp-http-{id}.port"));
        let headers_file = dir.join(format!("fake-mcp-http-{id}.headers"));
        let _ = std::fs::remove_file(&port_file);
        let _ = std::fs::remove_file(&headers_file);

        let child = std::process::Command::new(fake_mcp_bin())
            .arg("http")
            .arg(&headers_file)
            .arg(&port_file)
            .spawn()
            .expect("spawn mare-test-mcp http");
        let mut child = KillChildOnDrop(Some(child));

        let t0 = std::time::Instant::now();
        let port = loop {
            if let Ok(raw) = std::fs::read_to_string(&port_file)
                && !raw.trim().is_empty()
            {
                break raw.trim().parse::<u16>().expect("fake-mcp http port must be u16");
            }
            if let Some(proc_child) = child.0.as_mut()
                && let Ok(Some(status)) = proc_child.try_wait()
            {
                panic!("mare-test-mcp http exited before writing port: {status}");
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "mock MCP server didn't start");
            // sleep-ok: polls mock HTTP MCP server port file until bound or deadline
            std::thread::sleep(Duration::from_millis(50));
        };

        Self { child, port, headers_file }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    pub fn headers_file(&self) -> &std::path::Path {
        &self.headers_file
    }

    /// Terminate and reap the mock server immediately (also performed automatically on drop).
    pub fn shutdown(mut self) {
        self.child.kill_and_reap();
    }
}
