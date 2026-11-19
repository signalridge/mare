//! Policy-constrained `process.*` RPC handlers (`process.spawn/write/kill/resize`) and
//! connection-scoped `process/outputDelta` + `process/exited` notifications.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mare_binding::fs::resolve_path;
use mare_binding::{platform, proc, pty, trees};
use mare_protocol as proto;
use tokio::io::AsyncReadExt as _;
use tokio::process::ChildStdin;
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use super::fs_rpc::{active_policy, check_policy};
use super::*;

pub(super) const MAX_PROCS_PER_CONN: usize = 32;
const IO_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

#[cfg(test)]
static ACTIVE_PROCS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static ACTIVE_LINGERING_TREES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static LAST_SPAWNED_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
pub(super) fn active_proc_count() -> usize {
    ACTIVE_PROCS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
pub(super) fn active_lingering_tree_count() -> usize {
    ACTIVE_LINGERING_TREES.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
pub(super) fn last_spawned_pid() -> u32 {
    LAST_SPAWNED_PID.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
struct ProcDropGuard;

#[cfg(test)]
impl ProcDropGuard {
    fn new() -> Self {
        ACTIVE_PROCS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for ProcDropGuard {
    fn drop(&mut self) {
        ACTIVE_PROCS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
struct LingeringDropGuard;

#[cfg(test)]
impl LingeringDropGuard {
    fn new() -> Self {
        ACTIVE_LINGERING_TREES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for LingeringDropGuard {
    fn drop(&mut self) {
        ACTIVE_LINGERING_TREES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(super) struct LingeringTreeEntry {
    inner: proc::LingeringProcess,
    #[cfg(test)]
    _guard: LingeringDropGuard,
}

impl LingeringTreeEntry {
    fn new(inner: proc::LingeringProcess) -> Self {
        Self {
            inner,
            #[cfg(test)]
            _guard: LingeringDropGuard::new(),
        }
    }

    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }
}

pub(super) enum ProcEntry {
    Piped {
        pid: Option<u32>,
        stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
        kill_tx: Option<oneshot::Sender<()>>,
        task: tokio::task::JoinHandle<()>,
    },
    Pty {
        pty: Arc<pty::Pty>,
        task: tokio::task::JoinHandle<()>,
    },
}

impl ProcEntry {
    fn kill(&mut self) {
        match self {
            Self::Piped { pid, kill_tx, .. } => {
                platform::signal_tree(*pid, platform::Signal::Kill);
                if let Some(tx) = kill_tx.take() {
                    let _ = tx.send(());
                }
            }
            Self::Pty { pty, .. } => {
                let _ = pty.kill();
            }
        }
    }
}

fn emit_delta_bytes(conn: &Conn, handle: &str, stream: proto::ProcessOutputStream, bytes: &[u8]) {
    if bytes.is_empty() || conn.closed.get() {
        return;
    }
    let note = proto::ProcessOutputDeltaNotification {
        process_handle: handle.to_string(),
        stream,
        data_base64: STANDARD.encode(bytes),
    };
    conn.notify(methods::PROCESS_OUTPUT_DELTA, serde_json::to_value(note).unwrap_or(J::Null));
}

struct StreamEmitter {
    conn: Rc<Conn>,
    handle: String,
    stream: proto::ProcessOutputStream,
    projector: mare_shared::wire_projection::WireByteStream,
}

impl StreamEmitter {
    fn new(conn: Rc<Conn>, handle: String, stream: proto::ProcessOutputStream) -> Self {
        let projector =
            mare_shared::wire_projection::WireByteStream::new(mare_shared::wire_projection::hook(conn.host.lua()));
        Self { conn, handle, stream, projector }
    }

    fn emit(&mut self, bytes: &[u8]) {
        let projected = self.projector.push(bytes);
        emit_delta_bytes(&self.conn, &self.handle, self.stream, &projected);
    }

    fn finish(&mut self) {
        let tail = self.projector.finish();
        emit_delta_bytes(&self.conn, &self.handle, self.stream, &tail);
    }
}

impl Drop for StreamEmitter {
    fn drop(&mut self) {
        self.finish();
    }
}

fn emit_exited(conn: &Conn, handle: &str, exit_code: Option<i32>, output_drain_timed_out: bool) {
    if conn.closed.get() {
        return;
    }
    let note = proto::ProcessExitedNotification {
        process_handle: handle.to_string(),
        exit_code,
        output_drain_timed_out: output_drain_timed_out.then_some(true),
    };
    conn.notify(methods::PROCESS_EXITED, serde_json::to_value(note).unwrap_or(J::Null));
}

async fn drain_pipe_tasks(
    out_task: Option<tokio::task::JoinHandle<()>>,
    err_task: Option<tokio::task::JoinHandle<()>>,
    timeout: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    async fn drain_one(task: Option<tokio::task::JoinHandle<()>>, deadline: tokio::time::Instant) -> bool {
        let Some(mut task) = task else {
            return false;
        };
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
            return true;
        }
        false
    }
    let (out_timed_out, err_timed_out) = tokio::join!(drain_one(out_task, deadline), drain_one(err_task, deadline));
    out_timed_out || err_timed_out
}

fn reap_lingering_trees(conn: &Conn) {
    conn.lingering_trees.borrow_mut().retain(LingeringTreeEntry::is_alive);
}

fn spawn_lingering_reaper(conn: &Rc<Conn>) {
    if conn.lingering_reaper_active.replace(true) {
        return;
    }
    let weak = Rc::downgrade(conn);
    tokio::task::spawn_local(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(conn) = weak.upgrade() else {
                break;
            };
            if conn.procs_cleaned_up.get() || conn.closed.get() {
                conn.lingering_reaper_active.set(false);
                break;
            }
            reap_lingering_trees(&conn);
            if conn.lingering_trees.borrow().is_empty() {
                conn.lingering_reaper_active.set(false);
                break;
            }
        }
    });
}

async fn pump_pipe(
    conn: Rc<Conn>,
    handle: String,
    stream: proto::ProcessOutputStream,
    mut reader: impl tokio::io::AsyncRead + Unpin,
) {
    let mut emitter = StreamEmitter::new(conn, handle, stream);
    let mut buf = vec![0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => emitter.emit(&buf[..n]),
        }
    }
    emitter.finish();
}

pub(super) async fn handle_spawn(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    if conn.procs_cleaned_up.get() || conn.closed.get() {
        return Err(("invalid_arguments", "connection is closing".into()));
    }
    reap_lingering_trees(conn);
    let req: proto::ProcessSpawnParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    if req.process_handle.is_empty() {
        return Err(("invalid_arguments", "processHandle must not be empty".into()));
    }
    if req.command.is_empty() {
        return Err(("invalid_arguments", "command must not be empty".into()));
    }
    if conn.procs.borrow().contains_key(&req.process_handle) {
        return Err(("invalid_arguments", format!("processHandle `{}` is already active", req.process_handle)));
    }
    if conn.procs.borrow().len() >= MAX_PROCS_PER_CONN {
        return Err((
            "busy",
            format!(
                "too many active processes ({MAX_PROCS_PER_CONN} max per connection); kill or wait for one to exit"
            ),
        ));
    }
    let cwd = req.cwd.as_deref().map(|c| resolve_path(&conn.host.cwd, c)).unwrap_or_else(|| conn.host.cwd.clone());
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &cwd, &conn.host.cwd)?;
    if !cwd.is_dir() {
        return Err(("invalid_arguments", format!("cwd `{}` is not a directory", cwd.display())));
    }
    let cwd_str = cwd.to_string_lossy().into_owned();
    let prog = &req.command[0];
    let args = &req.command[1..];
    let env: Vec<(String, String)> = req.env.unwrap_or_default().into_iter().collect();
    let owner = Some(trees::Owner::of(conn.host.lua()));
    let approver = mare_binding::netauth::approver(conn.host.lua());
    let handle = req.process_handle.clone();

    if req.tty {
        let size = req.size.unwrap_or(proto::ProcessTerminalSize { rows: 24, cols: 80 });
        let pty_proc = Arc::new(
            pty::Pty::spawn_confined(prog, args, &cwd_str, &env, size.cols, size.rows, policy, owner, approver)
                .map_err(|e| ("invalid_arguments", e.to_string()))?,
        );
        let pty_task = pty_proc.clone();
        let p_conn = conn.clone();
        let p_handle = handle.clone();
        let task = tokio::task::spawn_local(async move {
            #[cfg(test)]
            let _guard = ProcDropGuard::new();
            let mut emitter = StreamEmitter::new(p_conn.clone(), p_handle.clone(), proto::ProcessOutputStream::Pty);
            while let Some(chunk) = pty_task.read_chunk().await {
                emitter.emit(&chunk);
            }
            emitter.finish();
            let mut exit_code = pty_task.try_wait().ok().flatten().map(|c| c as i32);
            if exit_code.is_none() {
                for _ in 0..100 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    if let Some(code) = pty_task.try_wait().ok().flatten() {
                        exit_code = Some(code as i32);
                        break;
                    }
                }
            }
            p_conn.procs.borrow_mut().remove(&p_handle);
            emit_exited(&p_conn, &p_handle, exit_code, false);
        });
        conn.procs.borrow_mut().insert(handle.clone(), ProcEntry::Pty { pty: pty_proc, task });
    } else {
        let mut raw = proc::spawn_confined(prog, args, &cwd_str, &env, true, policy, owner, approver)
            .map_err(|e| ("invalid_arguments", e.to_string()))?;
        let pid = raw.pid;
        #[cfg(test)]
        if let Some(p) = pid {
            LAST_SPAWNED_PID.store(p, std::sync::atomic::Ordering::SeqCst);
        }
        let stdin = Arc::new(AsyncMutex::new(raw.stdin.take()));
        let stdout = raw.stdout.take();
        let stderr = raw.stderr.take();
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let p_conn = conn.clone();
        let p_handle = handle.clone();
        let task = tokio::task::spawn_local(async move {
            #[cfg(test)]
            let _guard = ProcDropGuard::new();
            let out_task = stdout.map(|out| {
                let c = p_conn.clone();
                let h = p_handle.clone();
                tokio::task::spawn_local(async move {
                    pump_pipe(c, h, proto::ProcessOutputStream::Stdout, out).await;
                })
            });
            let err_task = stderr.map(|err| {
                let c = p_conn.clone();
                let h = p_handle.clone();
                tokio::task::spawn_local(async move {
                    pump_pipe(c, h, proto::ProcessOutputStream::Stderr, err).await;
                })
            });
            let (exit_code, killed) = tokio::select! {
                status = raw.child.wait() => (status.ok().and_then(|s| s.code()), false),
                _ = kill_rx => {
                    let _ = raw.child.start_kill();
                    (raw.child.wait().await.ok().and_then(|s| s.code()), true)
                }
            };
            let drain_timed_out = drain_pipe_tasks(out_task, err_task, IO_DRAIN_TIMEOUT).await;
            let lingering = raw.finish_monitor_into_lingering().await;
            if !killed && !p_conn.procs_cleaned_up.get() && !p_conn.closed.get() {
                reap_lingering_trees(&p_conn);
                if lingering.is_alive() {
                    p_conn.lingering_trees.borrow_mut().push(LingeringTreeEntry::new(lingering));
                    spawn_lingering_reaper(&p_conn);
                } else {
                    drop(lingering);
                }
            } else {
                drop(lingering);
            }
            p_conn.procs.borrow_mut().remove(&p_handle);
            emit_exited(&p_conn, &p_handle, exit_code, drain_timed_out);
        });
        conn.procs.borrow_mut().insert(handle.clone(), ProcEntry::Piped { pid, stdin, kill_tx: Some(kill_tx), task });
    }
    Ok(serde_json::to_value(proto::ProcessSpawnResult { process_handle: handle }).unwrap_or(J::Null))
}

pub(super) async fn handle_write(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    reap_lingering_trees(conn);
    let req: proto::ProcessWriteParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let bytes = if req.data_base64.is_empty() {
        Vec::new()
    } else {
        STANDARD.decode(&req.data_base64).map_err(|e| ("invalid_arguments", format!("invalid dataBase64: {e}")))?
    };
    enum Target {
        Piped(Arc<AsyncMutex<Option<ChildStdin>>>),
        Pty(Arc<pty::Pty>),
    }
    let target = {
        let procs = conn.procs.borrow();
        let entry = procs
            .get(&req.process_handle)
            .ok_or_else(|| ("invalid_arguments", format!("unknown processHandle `{}`", req.process_handle)))?;
        match entry {
            ProcEntry::Piped { stdin, .. } => Target::Piped(stdin.clone()),
            ProcEntry::Pty { pty, .. } => Target::Pty(pty.clone()),
        }
    };
    match target {
        Target::Piped(stdin) => {
            let mut guard = stdin.lock().await;
            if !bytes.is_empty() {
                let Some(w) = guard.as_mut() else {
                    return Err(("invalid_arguments", "stdin is closed".into()));
                };
                w.write_all(&bytes).await.map_err(|e| ("invalid_arguments", e.to_string()))?;
                w.flush().await.map_err(|e| ("invalid_arguments", e.to_string()))?;
            }
            if req.close_stdin {
                guard.take();
            }
        }
        Target::Pty(pty) => {
            if req.close_stdin {
                return Err(("invalid_arguments", "cannot close stdin on a PTY process".into()));
            }
            if !bytes.is_empty() {
                pty.write(&bytes).map_err(|e| ("invalid_arguments", e.to_string()))?;
            }
        }
    }
    Ok(serde_json::to_value(proto::ProcessWriteResult {}).unwrap_or(J::Null))
}

pub(super) async fn handle_kill(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    reap_lingering_trees(conn);
    let req: proto::ProcessKillParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let mut procs = conn.procs.borrow_mut();
    let entry = procs
        .get_mut(&req.process_handle)
        .ok_or_else(|| ("invalid_arguments", format!("unknown processHandle `{}`", req.process_handle)))?;
    entry.kill();
    Ok(serde_json::to_value(proto::ProcessKillResult {}).unwrap_or(J::Null))
}

pub(super) async fn handle_resize(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    reap_lingering_trees(conn);
    let req: proto::ProcessResizeParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let pty = {
        let procs = conn.procs.borrow();
        let entry = procs
            .get(&req.process_handle)
            .ok_or_else(|| ("invalid_arguments", format!("unknown processHandle `{}`", req.process_handle)))?;
        match entry {
            ProcEntry::Pty { pty, .. } => pty.clone(),
            ProcEntry::Piped { .. } => {
                return Err(("invalid_arguments", "process was not started with tty=true".into()));
            }
        }
    };
    pty.resize(req.size.cols, req.size.rows).map_err(|e| ("invalid_arguments", e.to_string()))?;
    Ok(serde_json::to_value(proto::ProcessResizeResult {}).unwrap_or(J::Null))
}

pub(super) async fn cleanup_procs(conn: &Conn) {
    conn.procs_cleaned_up.set(true);
    let entries: Vec<_> = conn.procs.borrow_mut().drain().collect();
    for (_, mut entry) in entries {
        entry.kill();
        let task = match entry {
            ProcEntry::Piped { task, .. } | ProcEntry::Pty { task, .. } => task,
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
    }
    let lingering: Vec<_> = conn.lingering_trees.borrow_mut().drain(..).collect();
    drop(lingering);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_pipe_tasks_shares_single_deadline_when_one_pipe_closes_early() {
        let (mut r1, w1) = tokio::io::duplex(64);
        let (mut r2, w2) = tokio::io::duplex(64);
        // Keep pipe 1 open across more than half of the 250ms deadline (~160ms) before closing,
        // while pipe 2 stays open past the deadline. A single shared 250ms deadline finishes in
        // ~250ms, whereas two sequential 250ms deadlines would take ~410ms.
        tokio::spawn(async move {
            // sleep-ok: hold pipe 1 open past half of 250ms drain deadline
            tokio::time::sleep(std::time::Duration::from_millis(160)).await;
            drop(w1);
        });

        let t1 = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            while let Ok(n) = r1.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });
        let t2 = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            while let Ok(n) = r2.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });

        let started = tokio::time::Instant::now();
        let timed_out = drain_pipe_tasks(Some(t1), Some(t2), IO_DRAIN_TIMEOUT).await;
        let elapsed = started.elapsed();
        drop(w2);

        assert!(timed_out, "open second pipe must trigger timeout");
        assert!(
            elapsed < std::time::Duration::from_millis(330),
            "drain_pipe_tasks must share a single 250ms deadline across stdout and stderr, took {elapsed:?}"
        );
    }
}
