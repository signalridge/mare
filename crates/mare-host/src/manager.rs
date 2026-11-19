//! Multi-session host manager and per-session runtime (`BD11a`, `SPEC §5.13.1`).
//!
//! Each live session owns an isolated [`SessionRuntime`] backed by its own `Arc<Host>` (Lua VM,
//! `Kernel`, `EventLog`, `AnswererSlot`, `InboundHeld`, `SessionPromptReceipts`), all running on
//! `HostManager`'s single-threaded Tokio `LocalSet`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use mlua::{MultiValue, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{Host, HostOptions, ShutdownReport, WorkspaceId, WorkspaceRegistry};

type ConfigTask = Box<dyn FnOnce(Arc<Host>) -> Pin<Box<dyn Future<Output = ()>>>>;

/// Upper bound on automatic `begin_close` confirmation retries once stop is unconfirmed.
pub const DEFAULT_CLOSE_MAX_RETRIES: usize = 16;
/// Delay between `begin_close` retry polls once stop is unconfirmed.
pub const DEFAULT_CLOSE_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// Errors returned by [`HostManager`] session lifecycle and lookup operations.
#[derive(Debug)]
pub enum SessionError {
    NotLoaded(String),
    Closing(String),
    Loading(String),
    AlreadyLoaded(String),
    ShuttingDown,
    MissingSessionId,
    SessionIdMismatch { expected: String, actual: Option<String> },
    ConfigWorkerClosed,
    HostFailed(anyhow::Error),
}

impl SessionError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotLoaded(_) => "session_not_loaded",
            Self::Closing(_) => "session_closing",
            Self::Loading(_) => "session_loading",
            Self::AlreadyLoaded(_) => "session_already_loaded",
            Self::ShuttingDown => "shutting_down",
            Self::MissingSessionId | Self::SessionIdMismatch { .. } | Self::ConfigWorkerClosed => "internal",
            Self::HostFailed(_) => "internal",
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLoaded(id) => write!(f, "session `{id}` is not loaded"),
            Self::Closing(id) => write!(f, "session is closing: {id}"),
            Self::Loading(id) => write!(f, "session is already loading: {id}"),
            Self::AlreadyLoaded(id) => write!(f, "session is already active: {id}"),
            Self::ShuttingDown => write!(f, "host manager is shutting down"),
            Self::MissingSessionId => write!(f, "session service did not return a session id"),
            Self::SessionIdMismatch { expected, actual } => {
                write!(f, "resumed session id mismatch: expected `{expected}`, got `{actual:?}`")
            }
            Self::ConfigWorkerClosed => write!(f, "session config worker closed"),
            Self::HostFailed(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Live runtime state for one loaded session inside [`HostManager`].
pub struct SessionRuntime {
    pub session_id: String,
    pub session_epoch: String,
    pub workspace: WorkspaceId,
    pub ephemeral: bool,
    pub host: Arc<Host>,
    pub cancel: CancellationToken,
    config_tx: mpsc::UnboundedSender<ConfigTask>,
}

impl SessionRuntime {
    fn new(session_id: String, ephemeral: bool, host: Arc<Host>) -> Self {
        let (_, session_epoch) = host.kernel.event_log().session_identity();
        let workspace = host.workspace.id().clone();
        let cancel = CancellationToken::new();
        let (config_tx, mut config_rx) = mpsc::unbounded_channel::<ConfigTask>();
        let weak_host = Arc::downgrade(&host);
        let worker_cancel = cancel.clone();
        // Serialize config mutations per session in receive order without blocking other sessions,
        // holding only Weak<Host> and stopping immediately when `cancel` fires.
        tokio::task::spawn_local(async move {
            loop {
                let task = tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => break,
                    next = config_rx.recv() => match next {
                        Some(t) => t,
                        None => break,
                    },
                };
                let Some(cfg_host) = weak_host.upgrade() else { break };
                let barrier_ok = tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => false,
                    _ = cfg_host.kernel.reload_barrier() => true,
                };
                if !barrier_ok {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => break,
                    () = task(cfg_host) => {}
                }
            }
        });
        Self { session_id, session_epoch, workspace, ephemeral, host, cancel, config_tx }
    }

    /// Enqueue a configuration mutation on this session's serialized FIFO config queue and return
    /// a receiver for its result.
    pub fn enqueue_config<F, Fut, T>(&self, f: F) -> Result<oneshot::Receiver<T>, SessionError>
    where
        F: FnOnce(Arc<Host>) -> Fut + 'static,
        Fut: Future<Output = T> + 'static,
        T: 'static,
    {
        if self.cancel.is_cancelled() {
            return Err(SessionError::ConfigWorkerClosed);
        }
        let (tx, rx) = oneshot::channel();
        let task: ConfigTask = Box::new(move |host| {
            Box::pin(async move {
                let res = f(host).await;
                let _ = tx.send(res);
            })
        });
        self.config_tx.send(task).map_err(|_| SessionError::ConfigWorkerClosed)?;
        Ok(rx)
    }

    /// Run a configuration mutation on this session's serialized FIFO config queue.
    pub async fn run_config<F, Fut, T>(&self, f: F) -> Result<T, SessionError>
    where
        F: FnOnce(Arc<Host>) -> Fut + 'static,
        Fut: Future<Output = T> + 'static,
        T: 'static,
    {
        self.enqueue_config(f)?.await.map_err(|_| SessionError::ConfigWorkerClosed)
    }
}

struct ClosingEntry {
    done: watch::Sender<bool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct ClosingGuard {
    mgr: Weak<HostManager>,
    sid: String,
    done: watch::Sender<bool>,
}

impl Drop for ClosingGuard {
    fn drop(&mut self) {
        if let Some(mgr) = self.mgr.upgrade() {
            mgr.closing.borrow_mut().remove(&self.sid);
        }
        self.done.send_replace(true);
    }
}

fn take_cancelled_host(runtime: Rc<SessionRuntime>) -> Arc<Host> {
    let host = runtime.host.clone();
    runtime.cancel.cancel();
    drop(runtime);
    host
}

struct LoadingGuard {
    mgr: Weak<HostManager>,
    sid: Option<String>,
}

impl LoadingGuard {
    fn disarm(&mut self) {
        if let Some(sid) = self.sid.take()
            && let Some(mgr) = self.mgr.upgrade()
        {
            mgr.loading.borrow_mut().remove(&sid);
        }
    }
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Per-session shutdown result collected by [`HostManager::shutdown_all_report`] (`G24`).
#[derive(Debug)]
pub struct SessionShutdownEntry {
    pub session_id: String,
    pub report: ShutdownReport,
}

/// Aggregated quiescent drain report returned by [`HostManager::shutdown_all_report`] (`G24`).
#[derive(Debug, Default)]
pub struct ManagerShutdownReport {
    pub sessions: Vec<SessionShutdownEntry>,
}

impl ManagerShutdownReport {
    pub fn stop_unconfirmed(&self) -> bool {
        self.sessions.iter().any(|entry| entry.report.stop_unconfirmed())
    }
}

/// Process-level multi-session manager running on the single-threaded Tokio `LocalSet`.
pub struct HostManager {
    sessions: RefCell<HashMap<String, Rc<SessionRuntime>>>,
    closing: RefCell<HashMap<String, ClosingEntry>>,
    loading: RefCell<HashSet<String>>,
    shutting_down: Cell<bool>,
    shutdown_cancel: CancellationToken,
    workspaces: WorkspaceRegistry,
}

impl Default for HostManager {
    fn default() -> Self {
        Self::new_inner()
    }
}

impl HostManager {
    fn new_inner() -> Self {
        Self {
            sessions: RefCell::new(HashMap::new()),
            closing: RefCell::new(HashMap::new()),
            loading: RefCell::new(HashSet::new()),
            shutting_down: Cell::new(false),
            shutdown_cancel: CancellationToken::new(),
            workspaces: WorkspaceRegistry::new(),
        }
    }

    pub fn new() -> Rc<Self> {
        Rc::new(Self::new_inner())
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.get()
    }

    /// Registry indexing loaded sessions by canonical [`WorkspaceId`] (`BD12`).
    pub fn workspaces(&self) -> &WorkspaceRegistry {
        &self.workspaces
    }

    /// Look up an active session runtime, returning [`SessionError::NotLoaded`] or
    /// [`SessionError::Closing`] when absent.
    pub fn session(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        if let Some(rt) = self.sessions.borrow().get(session_id) {
            return Ok(Rc::clone(rt));
        }
        if self.closing.borrow().contains_key(session_id) {
            return Err(SessionError::Closing(session_id.to_string()));
        }
        Err(SessionError::NotLoaded(session_id.to_string()))
    }

    pub fn is_closing(&self, session_id: &str) -> bool {
        self.closing.borrow().contains_key(session_id)
    }

    pub fn is_loading(&self, session_id: &str) -> bool {
        self.loading.borrow().contains(session_id)
    }

    pub fn len(&self) -> usize {
        self.sessions.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.borrow().is_empty()
    }

    pub fn active_ids(&self) -> Vec<String> {
        self.sessions.borrow().keys().cloned().collect()
    }

    pub fn active_and_closing_ids(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.sessions.borrow().keys().cloned().collect();
        ids.extend(self.closing.borrow().keys().cloned());
        ids
    }

    /// Wait until any in-flight unload for `session_id` finishes (Codex `PendingThreadUnloads`).
    pub async fn wait_closing(&self, session_id: &str) {
        let mut rx = match self.closing.borrow().get(session_id) {
            Some(entry) => entry.done.subscribe(),
            None => return,
        };
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() || !self.closing.borrow().contains_key(session_id) {
                break;
            }
        }
    }

    fn ensure_session_available(&self, sid: &str, loading_reserved_for: Option<&str>) -> Result<(), SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        if self.sessions.borrow().contains_key(sid) {
            return Err(SessionError::AlreadyLoaded(sid.to_string()));
        }
        if self.closing.borrow().contains_key(sid) {
            return Err(SessionError::Closing(sid.to_string()));
        }
        if loading_reserved_for != Some(sid) && self.loading.borrow().contains(sid) {
            return Err(SessionError::Loading(sid.to_string()));
        }
        Ok(())
    }

    /// Register an already-started `Host` into `HostManager`.
    /// Every in-memory session receives a non-empty `session_id` (ephemeral `--no-session` hosts
    /// generate one if the session plugin did not assign one).
    pub async fn register_host(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.register_host_inner(host, expected_session_id, ephemeral, None).await
    }

    async fn register_host_inner(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
        loading_guard: Option<&mut LoadingGuard>,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            host.shutdown().await;
            return Err(SessionError::ShuttingDown);
        }
        let actual = host_session_id(&host).await;
        let session_id = match (expected_session_id, actual) {
            (Some(expected), Some(actual_id)) if actual_id != expected => {
                host.shutdown().await;
                return Err(SessionError::SessionIdMismatch {
                    expected: expected.to_string(),
                    actual: Some(actual_id),
                });
            }
            (Some(expected), None) => {
                host.shutdown().await;
                return Err(SessionError::SessionIdMismatch { expected: expected.to_string(), actual: None });
            }
            (_, Some(id)) => id,
            (None, None) if ephemeral => {
                let id = uuid::Uuid::new_v4().to_string();
                host.kernel.set_session_identity(Some(id.clone()));
                host.sync_net_origin();
                mare_binding::peers::session_cell(host.lua()).set(Some(id.clone()));
                id
            }
            (None, None) => {
                host.shutdown().await;
                return Err(SessionError::MissingSessionId);
            }
        };

        let reserved = loading_guard.as_ref().and_then(|g| g.sid.as_deref());
        if let Err(err) = self.ensure_session_available(&session_id, reserved) {
            host.shutdown().await;
            return Err(err);
        }

        if let Some(guard) = loading_guard {
            guard.disarm();
        }
        let runtime = Rc::new(SessionRuntime::new(session_id.clone(), ephemeral, host));
        self.workspaces.attach(&session_id, &runtime.host);
        self.sessions.borrow_mut().insert(session_id, Rc::clone(&runtime));
        Ok(runtime)
    }

    /// Create and register a new session without unloading any existing sessions.
    pub async fn create_session(&self, opts: HostOptions) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new(opts).await.map_err(SessionError::HostFailed)?;
        self.register_host(host, None, ephemeral).await
    }

    /// Load/resume a session without unloading any existing sessions, holding a concurrency
    /// reservation on `session_id` across `Host::new(opts).await`.
    pub async fn load_session(
        self: &Rc<Self>,
        session_id: Option<&str>,
        opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let mut guard = if let Some(sid) = session_id {
            self.ensure_session_available(sid, None)?;
            self.loading.borrow_mut().insert(sid.to_string());
            Some(LoadingGuard { mgr: Rc::downgrade(self), sid: Some(sid.to_string()) })
        } else {
            None
        };
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new(opts).await.map_err(SessionError::HostFailed)?;
        self.register_host_inner(host, session_id, ephemeral, guard.as_mut()).await
    }

    /// Fork an already-loaded session into a new independent [`SessionRuntime`] without unloading
    /// or mutating the source session.
    pub async fn fork_session(
        &self,
        source_session_id: &str,
        mut new_opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let source = self.session(source_session_id)?;
        let path = host_session_info_field(&source.host, "path").await.ok_or_else(|| {
            SessionError::HostFailed(anyhow::anyhow!("source session `{source_session_id}` has no persisted file"))
        })?;
        if let Some(obj) = new_opts.args.as_object_mut() {
            obj.insert("resume".into(), serde_json::Value::String(path));
            obj.insert("fork_session".into(), serde_json::Value::Bool(true));
        } else {
            new_opts.args = serde_json::json!({ "resume": path, "fork_session": true });
        }
        self.create_session(new_opts).await
    }

    /// Close only `session_id` synchronously (waits for `abort` + `shutdown_report`), keeping the
    /// session marked `closing` for the full `.await` duration.
    pub async fn close_session(self: &Rc<Self>, session_id: &str) -> Result<ShutdownReport, SessionError> {
        let runtime = self.remove_for_close(session_id)?;
        let (done_tx, _) = watch::channel(false);
        self.closing.borrow_mut().insert(session_id.to_string(), ClosingEntry { done: done_tx.clone(), handle: None });
        let _closing_guard = ClosingGuard { mgr: Rc::downgrade(self), sid: session_id.to_string(), done: done_tx };
        let host = take_cancelled_host(runtime);
        let _ = host.abort().await;
        Ok(host.shutdown_report().await)
    }

    /// Begin closing `session_id` in the background, keeping its id marked `closing` until
    /// shutdown finishes (or up to bounded retries when `retry_until_confirmed` is true, aborted on
    /// manager shutdown).
    pub fn begin_close<F>(
        self: &Rc<Self>,
        session_id: &str,
        retry_until_confirmed: bool,
        on_first_attempt: F,
    ) -> Result<(), SessionError>
    where
        F: FnOnce(Result<(), String>) + 'static,
    {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let runtime = self.remove_for_close(session_id)?;
        let host = take_cancelled_host(runtime);
        let (done_tx, _) = watch::channel(false);
        let guard_done = done_tx.clone();
        let weak = Rc::downgrade(self);
        let sid = session_id.to_string();
        let shutdown_cancel = self.shutdown_cancel.clone();
        let handle = tokio::task::spawn_local(async move {
            let _closing_guard = ClosingGuard { mgr: weak, sid: sid.clone(), done: guard_done };
            let _ = host.abort().await;
            let outcome = close_with_retry(
                retry_until_confirmed,
                DEFAULT_CLOSE_MAX_RETRIES,
                DEFAULT_CLOSE_RETRY_BACKOFF,
                shutdown_cancel,
                || {
                    let host = host.clone();
                    let sid = sid.clone();
                    async move {
                        let report = host.shutdown_report().await;
                        if report.stop_unconfirmed() {
                            Err(format!(
                                "stop_unconfirmed: session `{sid}` did not confirm stop (tasks: {:?}, trees: {:?})",
                                report.unconfirmed_tasks, report.unconfirmed_trees
                            ))
                        } else {
                            Ok(())
                        }
                    }
                },
                on_first_attempt,
                || {},
            )
            .await;
            if retry_until_confirmed && !outcome.confirmed {
                tracing::warn!(
                    session_id = %sid,
                    cancelled = outcome.cancelled,
                    retries = outcome.retries,
                    "session background close finished without stop confirmation"
                );
            }
        });
        self.closing.borrow_mut().insert(session_id.to_string(), ClosingEntry { done: done_tx, handle: Some(handle) });
        Ok(())
    }

    fn remove_for_close(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        if let Some(rt) = self.sessions.borrow_mut().remove(session_id) {
            self.workspaces.detach(&rt.workspace, session_id);
            return Ok(rt);
        }
        if self.closing.borrow().contains_key(session_id) {
            return Err(SessionError::Closing(session_id.to_string()));
        }
        Err(SessionError::NotLoaded(session_id.to_string()))
    }

    /// Cancel and concurrently drain every active session runtime, cancel background close
    /// retries, await all in-flight closes, and return the aggregated quiescent
    /// [`ManagerShutdownReport`] (`G24`).
    pub async fn shutdown_all_report(&self) -> ManagerShutdownReport {
        self.shutting_down.set(true);
        self.shutdown_cancel.cancel();
        let active: Vec<(String, Rc<SessionRuntime>)> = self.sessions.borrow_mut().drain().collect();
        let tasks: Vec<_> = active
            .into_iter()
            .map(|(session_id, runtime)| {
                self.workspaces.detach(&runtime.workspace, &session_id);
                let host = take_cancelled_host(runtime);
                tokio::task::spawn_local(async move {
                    let _ = host.abort().await;
                    let report = host.shutdown_report().await;
                    SessionShutdownEntry { session_id, report }
                })
            })
            .collect();
        let mut sessions = Vec::with_capacity(tasks.len());
        for task in tasks {
            if let Ok(entry) = task.await {
                sessions.push(entry);
            }
        }
        let closing: Vec<(String, ClosingEntry)> = self.closing.borrow_mut().drain().collect();
        for (_, entry) in closing {
            if let Some(handle) = entry.handle {
                let _ = handle.await;
            } else {
                let mut rx = entry.done.subscribe();
                if !*rx.borrow_and_update() {
                    while rx.changed().await.is_ok() {
                        if *rx.borrow() {
                            break;
                        }
                    }
                }
            }
            entry.done.send_replace(true);
        }
        ManagerShutdownReport { sessions }
    }

    /// Cancel and shut down every active session runtime concurrently and await all in-flight closes.
    pub async fn shutdown_all(&self) {
        let _ = self.shutdown_all_report().await;
    }
}

/// Completion metadata returned by [`close_with_retry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseRetryOutcome {
    pub confirmed: bool,
    pub cancelled: bool,
    pub retries: usize,
}

/// Close a session until its stop is confirmed (within default retry bounds), answering once after
/// the first attempt and firing `done` when finished.
pub async fn close_until_confirmed<F, Fut>(attempt: F, answer: impl FnOnce(Result<(), String>), done: impl FnOnce())
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let _ = close_with_retry(
        true,
        DEFAULT_CLOSE_MAX_RETRIES,
        Duration::ZERO,
        CancellationToken::new(),
        attempt,
        answer,
        done,
    )
    .await;
}

/// Close a session with optional bounded retries and cancellation support until `attempt`
/// confirms (`Ok(())`), invoking `answer` after the first attempt and `done` after completion.
pub async fn close_with_retry<F, Fut>(
    retry_until_confirmed: bool,
    max_retries: usize,
    backoff: Duration,
    cancel: CancellationToken,
    mut attempt: F,
    answer: impl FnOnce(Result<(), String>),
    done: impl FnOnce(),
) -> CloseRetryOutcome
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let first = attempt().await;
    let mut confirmed = first.is_ok();
    answer(first);
    let mut retries = 0usize;
    let mut cancelled = false;
    if retry_until_confirmed && !confirmed {
        while retries < max_retries {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if !backoff.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancelled = true;
                        break;
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
            } else {
                tokio::task::yield_now().await;
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
            }
            retries += 1;
            let retry_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                res = attempt() => res,
            };
            if retry_res.is_ok() {
                confirmed = true;
                break;
            }
        }
    }
    done();
    CloseRetryOutcome { confirmed, cancelled, retries }
}

async fn host_session_info_field(host: &Host, key: &str) -> Option<String> {
    let mv = host.call_service("session", "info", MultiValue::new()).await.ok()?;
    let Value::Table(t) = mv.into_iter().next()? else { return None };
    t.get::<Option<String>>(key).ok().flatten().filter(|s| !s.is_empty())
}

async fn host_session_id(host: &Host) -> Option<String> {
    if let Some(id) = host_session_info_field(host, "id").await {
        return Some(id);
    }
    host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mare_shared::ui::Mode;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "mare-mgr-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opts(cwd: PathBuf, no_session: bool) -> HostOptions {
        HostOptions {
            cwd,
            mode: Mode::Print,
            config: serde_json::json!({
                "shutdown_grace_ms": 50,
                "plugins": { "permissions": { "enabled": false } }
            }),
            load_init: false,
            project_trusted: false,
            args: serde_json::json!({ "no_session": no_session }),
            no_user_plugins: true,
        }
    }

    #[tokio::test]
    async fn create_keeps_multiple_sessions_loaded_and_isolated() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let d2 = TempDir::new();
                let mgr = HostManager::new();

                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let s2 = mgr.create_session(opts(d2.path().to_path_buf(), true)).await.unwrap();

                assert!(!s1.session_id.is_empty() && !s2.session_id.is_empty());
                assert_ne!(s1.session_id, s2.session_id);
                assert!(s1.ephemeral && s2.ephemeral);
                assert_ne!(s1.workspace, s2.workspace);
                assert_eq!(mgr.len(), 2);
                assert!(mgr.session(&s1.session_id).is_ok());
                assert!(mgr.session(&s2.session_id).is_ok());

                // Missing session returns session_not_loaded.
                let err = mgr.session("nonexistent-session").err().unwrap();
                assert_eq!(err.code(), "session_not_loaded");

                // Closing s1 leaves s2 active.
                let report = mgr.close_session(&s1.session_id).await.unwrap();
                assert!(!report.stop_unconfirmed());
                assert_eq!(mgr.len(), 1);
                assert_eq!(mgr.session(&s1.session_id).err().unwrap().code(), "session_not_loaded");
                assert!(mgr.session(&s2.session_id).is_ok());

                mgr.shutdown_all().await;
                assert!(mgr.is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn register_host_rejects_duplicate_and_closing_sessions() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();
                let no_sess_opts = || {
                    let mut o = opts(d1.path().to_path_buf(), true);
                    o.config["plugins"]["session"] = serde_json::json!({ "enabled": false });
                    o
                };

                let h1 = Host::new(no_sess_opts()).await.unwrap();
                h1.kernel.set_session_identity(Some("dup-sid".into()));
                let rt1 = mgr.register_host(h1, Some("dup-sid"), true).await.unwrap();
                assert_eq!(rt1.session_id, "dup-sid");

                // Duplicate id is refused.
                let h_dup = Host::new(no_sess_opts()).await.unwrap();
                h_dup.kernel.set_session_identity(Some("dup-sid".into()));
                let dup_err = mgr.register_host(h_dup, Some("dup-sid"), true).await.err().unwrap();
                assert_eq!(dup_err.code(), "session_already_loaded");

                // Hold a blocking scope task on rt1 so begin_close stays in `closing`.
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(rt1.host.lua(), move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.blocking_recv();
                })
                .unwrap();
                entered_rx.await.unwrap();

                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                mgr.begin_close("dup-sid", true, move |res| {
                    let _ = done_tx.send(res);
                })
                .unwrap();
                assert!(mgr.is_closing("dup-sid"));
                assert_eq!(mgr.session("dup-sid").err().unwrap().code(), "session_closing");
                assert_eq!(mgr.begin_close("dup-sid", false, |_| {}).err().unwrap().code(), "session_closing");
                assert_eq!(
                    mgr.load_session(Some("dup-sid"), opts(d1.path().to_path_buf(), true)).await.err().unwrap().code(),
                    "session_closing"
                );
                let h_closing = Host::new(no_sess_opts()).await.unwrap();
                h_closing.kernel.set_session_identity(Some("dup-sid".into()));
                assert_eq!(
                    mgr.register_host(h_closing, Some("dup-sid"), true).await.err().unwrap().code(),
                    "session_closing"
                );

                let first_res = done_rx.await.unwrap();
                assert!(
                    first_res.as_ref().is_err_and(|e| e.contains("stop_unconfirmed")),
                    "first attempt while task is still blocked must report stop_unconfirmed: {first_res:?}"
                );
                let _ = release_tx.send(());
                mgr.wait_closing("dup-sid").await;
                assert!(!mgr.is_closing("dup-sid"));
                assert_eq!(mgr.session("dup-sid").err().unwrap().code(), "session_not_loaded");

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn serialized_config_queue_preserves_fifo_per_session_without_blocking_other_session() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let d2 = TempDir::new();
                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let s2 = mgr.create_session(opts(d2.path().to_path_buf(), true)).await.unwrap();

                let (s1_entered_tx, s1_entered_rx) = tokio::sync::oneshot::channel();
                let (s1_release_tx, s1_release_rx) = tokio::sync::oneshot::channel();
                let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

                let l1 = log.clone();
                let rx1 = s1
                    .enqueue_config(move |_| async move {
                        l1.lock().unwrap().push("s1-first-start");
                        let _ = s1_entered_tx.send(());
                        let _ = s1_release_rx.await;
                        l1.lock().unwrap().push("s1-first-end");
                    })
                    .unwrap();
                let l2 = log.clone();
                let rx2 = s1
                    .enqueue_config(move |_| async move {
                        l2.lock().unwrap().push("s1-second");
                    })
                    .unwrap();
                s1_entered_rx.await.unwrap();

                // s2 completes immediately even while s1's first config mutation is paused.
                let l_other = log.clone();
                s2.run_config(move |_| async move {
                    l_other.lock().unwrap().push("s2-done");
                })
                .await
                .unwrap();

                assert_eq!(*log.lock().unwrap(), vec!["s1-first-start", "s2-done"]);
                let _ = s1_release_tx.send(());
                rx1.await.unwrap();
                rx2.await.unwrap();
                assert_eq!(*log.lock().unwrap(), vec!["s1-first-start", "s2-done", "s1-first-end", "s1-second"]);

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn fork_session_rejects_missing_or_ephemeral_source_without_mutating_source() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();

                let missing = mgr.fork_session("missing-sid", opts(d1.path().to_path_buf(), true)).await;
                assert_eq!(missing.err().unwrap().code(), "session_not_loaded");

                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let err = mgr.fork_session(&s1.session_id, opts(d1.path().to_path_buf(), true)).await.err().unwrap();
                assert!(matches!(err, SessionError::HostFailed(_)));
                assert!(mgr.session(&s1.session_id).is_ok());

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn close_with_retry_is_bounded_and_cancellable() {
        let calls = Rc::new(Cell::new(0usize));
        let done = Rc::new(Cell::new(false));
        let outcome = close_with_retry(
            true,
            3,
            Duration::ZERO,
            CancellationToken::new(),
            {
                let calls = calls.clone();
                move || {
                    calls.set(calls.get() + 1);
                    async { Err("stop_unconfirmed".to_string()) }
                }
            },
            |first| assert!(first.is_err()),
            {
                let done = done.clone();
                move || done.set(true)
            },
        )
        .await;
        assert_eq!(calls.get(), 4);
        assert_eq!(outcome, CloseRetryOutcome { confirmed: false, cancelled: false, retries: 3 });
        assert!(done.get());

        // Cancellation interrupts retries immediately before hitting max_retries.
        let cancel = CancellationToken::new();
        let cancel_on_first = cancel.clone();
        let cancel_calls = Rc::new(Cell::new(0usize));
        let cancelled = close_with_retry(
            true,
            10,
            Duration::from_secs(30),
            cancel,
            {
                let cancel_calls = cancel_calls.clone();
                move || {
                    cancel_calls.set(cancel_calls.get() + 1);
                    async { Err("stop_unconfirmed".to_string()) }
                }
            },
            move |_| cancel_on_first.cancel(),
            || {},
        )
        .await;
        assert_eq!(cancel_calls.get(), 1);
        assert!(cancelled.cancelled && !cancelled.confirmed && cancelled.retries == 0);
    }

    #[tokio::test]
    async fn begin_close_unconfirmed_releases_closing_when_shutdown_all_cancels() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let sid = s1.session_id.clone();

                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s1.host.lua(), move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.blocking_recv();
                })
                .unwrap();
                entered_rx.await.unwrap();
                drop(s1);

                let (first_tx, first_rx) = tokio::sync::oneshot::channel();
                mgr.begin_close(&sid, true, move |res| {
                    let _ = first_tx.send(res);
                })
                .unwrap();
                assert!(first_rx.await.unwrap().is_err());
                assert!(mgr.is_closing(&sid));

                // shutdown_all cancels retry loop and completes promptly despite stuck blocking task.
                tokio::time::timeout(Duration::from_secs(2), mgr.shutdown_all())
                    .await
                    .expect("shutdown_all must converge even with unconfirmed background close");
                assert!(!mgr.is_closing(&sid));
                let _ = release_tx.send(());
            })
            .await;
    }

    #[tokio::test]
    async fn close_cancels_config_worker_drops_queued_tasks_and_releases_host() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let sid = s1.session_id.clone();
                let weak_host = Arc::downgrade(&s1.host);

                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                let rx1 = s1
                    .enqueue_config(move |_| async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                    })
                    .unwrap();
                let ran_second = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let ran_second_c = ran_second.clone();
                let rx2 = s1
                    .enqueue_config(move |_| async move {
                        ran_second_c.store(true, std::sync::atomic::Ordering::SeqCst);
                    })
                    .unwrap();
                entered_rx.await.unwrap();

                let s1_ref = Rc::clone(&s1);
                drop(s1);
                let report = mgr.close_session(&sid).await.unwrap();
                assert!(!report.stop_unconfirmed());

                // In-flight and queued tasks must be dropped without succeeding and new enqueues must be refused.
                assert!(rx1.await.is_err());
                assert!(rx2.await.is_err());
                assert!(!ran_second.load(std::sync::atomic::Ordering::SeqCst));
                assert_eq!(s1_ref.enqueue_config(|_| async {}).err().unwrap().code(), "internal");
                drop(s1_ref);
                let _ = release_tx.send(());
                tokio::task::yield_now().await;
                assert!(weak_host.upgrade().is_none(), "HostManager and config worker must not leak Host");

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn close_session_marks_closing_across_shutdown_await() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();
                let mut o = opts(d1.path().to_path_buf(), true);
                o.config["shutdown_grace_ms"] = serde_json::json!(200);
                let s1 = mgr.create_session(o).await.unwrap();
                let sid = s1.session_id.clone();

                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s1.host.lua(), move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.blocking_recv();
                })
                .unwrap();
                entered_rx.await.unwrap();
                drop(s1);

                let close_task = tokio::task::spawn_local({
                    let mgr = Rc::clone(&mgr);
                    let sid = sid.clone();
                    async move { mgr.close_session(&sid).await }
                });
                // Yield once so close_session enters abort()/shutdown_report().await.
                tokio::task::yield_now().await;

                assert!(mgr.is_closing(&sid), "close_session must keep sid in closing across .await");
                assert_eq!(mgr.session(&sid).err().unwrap().code(), "session_closing");
                assert_eq!(
                    mgr.load_session(Some(&sid), opts(d1.path().to_path_buf(), true)).await.err().unwrap().code(),
                    "session_closing"
                );

                let _ = release_tx.send(());
                let wait_task = tokio::task::spawn_local({
                    let mgr = Rc::clone(&mgr);
                    let sid = sid.clone();
                    async move { mgr.wait_closing(&sid).await }
                });
                let report = close_task.await.unwrap().unwrap();
                let _ = report;
                wait_task.await.unwrap();
                assert!(!mgr.is_closing(&sid));
                assert_eq!(mgr.session(&sid).err().unwrap().code(), "session_not_loaded");

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn load_session_reserves_loading_slot_cleans_on_failure_and_shutdown_rejects_new_sessions() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();

                // Concurrent load_session calls reserve `loading` deterministically and clean up on failure.
                let t1 = tokio::task::spawn_local({
                    let mgr = Rc::clone(&mgr);
                    let o1 = opts(d1.path().to_path_buf(), true);
                    async move { mgr.load_session(Some("race-sid"), o1).await }
                });
                // t1 fails with SessionIdMismatch (random UUID != "race-sid") and cleans up `loading`.
                let first_res = t1.await.unwrap();
                assert!(matches!(first_res, Err(SessionError::SessionIdMismatch { .. })));
                assert!(!mgr.is_loading("race-sid"), "LoadingGuard must clean up after load_session error");

                // Also deterministically verify loading reservation by pinning load_session across its first yield.
                {
                    let mut f1 =
                        std::pin::pin!(mgr.load_session(Some("pinned-sid"), opts(d1.path().to_path_buf(), true)));
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    assert!(f1.as_mut().poll(&mut cx).is_pending());
                    assert!(mgr.is_loading("pinned-sid"));
                    let dup_loading = mgr.load_session(Some("pinned-sid"), opts(d1.path().to_path_buf(), true)).await;
                    assert_eq!(dup_loading.err().unwrap().code(), "session_loading");
                }
                assert!(!mgr.is_loading("pinned-sid"), "dropping in-flight load_session must release LoadingGuard");

                // Once shutdown_all begins, create/load/register are all refused with shutting_down.
                mgr.shutdown_all().await;
                assert!(mgr.is_shutting_down());
                assert_eq!(
                    mgr.create_session(opts(d1.path().to_path_buf(), true)).await.err().unwrap().code(),
                    "shutting_down"
                );
                assert_eq!(
                    mgr.load_session(Some("after-shutdown"), opts(d1.path().to_path_buf(), true))
                        .await
                        .err()
                        .unwrap()
                        .code(),
                    "shutting_down"
                );
                let h = Host::new(opts(d1.path().to_path_buf(), true)).await.unwrap();
                assert_eq!(mgr.register_host(h, None, true).await.err().unwrap().code(), "shutting_down");
            })
            .await;
    }

    #[tokio::test]
    async fn persistent_close_releases_lock_for_reload_and_fork_and_vms_stay_isolated() {
        static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct HomeGuard {
            _lock: std::sync::MutexGuard<'static, ()>,
            _dir: TempDir,
            prev: Option<std::ffi::OsString>,
        }
        impl HomeGuard {
            fn enter() -> Self {
                let lock = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let dir = TempDir::new();
                let prev = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", dir.path()) };
                Self { _lock: lock, _dir: dir, prev }
            }
        }
        impl Drop for HomeGuard {
            fn drop(&mut self) {
                match &self.prev {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            }
        }

        let _home = HomeGuard::enter();
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let d2 = TempDir::new();
                let mgr = HostManager::new();

                // Create two persisted sessions in distinct directories.
                let faux_opts = || {
                    let mut o = opts(d1.path().to_path_buf(), false);
                    o.config = serde_json::json!({
                        "model": "faux/echo",
                        "shutdown_grace_ms": 50,
                        "plugins": {
                            "permissions": { "enabled": false },
                            "provider-faux": { "script_json": r#"[{"text":"saved"},{"text":"forked"}]"# }
                        }
                    });
                    o
                };
                let s1 = mgr.create_session(faux_opts()).await.unwrap();
                s1.host.prompt("persist-me", serde_json::json!({})).await.unwrap();
                let s2 = mgr.create_session(opts(d2.path().to_path_buf(), false)).await.unwrap();
                let sid1 = s1.session_id.clone();
                let path1 = host_session_info_field(&s1.host, "path").await.expect("persisted path1");

                // Multi-session Lua VM + EventLog isolation check.
                s1.host.lua().globals().set("ISOLATION_MARKER", "only-s1").unwrap();
                assert_eq!(s2.host.lua().globals().get::<Option<String>>("ISOLATION_MARKER").unwrap(), None);
                s1.host
                    .kernel
                    .event_log()
                    .admit_json("session/note", serde_json::json!({"text": "s1-only"}))
                    .await
                    .unwrap();
                assert_eq!(s1.host.kernel.event_log().session_identity().0.as_deref(), Some(sid1.as_str()));
                assert_ne!(s2.host.kernel.event_log().session_identity().0.as_deref(), Some(sid1.as_str()));

                // Positive fork_session path keeps source active with its own persisted file and state.
                let forked = mgr.fork_session(&sid1, faux_opts()).await.unwrap();
                forked.host.prompt("forked-only", serde_json::json!({})).await.unwrap();
                let forked_id = forked.session_id.clone();
                let forked_path = host_session_info_field(&forked.host, "path").await.expect("forked path");
                assert_ne!(forked_id, sid1);
                assert_ne!(forked_path, path1);
                assert!(mgr.session(&sid1).is_ok());
                assert_eq!(
                    s1.host.lua().globals().get::<Option<String>>("ISOLATION_MARKER").unwrap().as_deref(),
                    Some("only-s1")
                );
                assert_eq!(forked.host.lua().globals().get::<Option<String>>("ISOLATION_MARKER").unwrap(), None);
                drop(forked);
                drop(s1);
                drop(s2);

                // Close s1 so its SessionFile OS lock is released, then reload the exact same id.
                let report = mgr.close_session(&sid1).await.unwrap();
                assert!(!report.stop_unconfirmed());
                let mut reload_opts = opts(d1.path().to_path_buf(), false);
                reload_opts.args = serde_json::json!({ "resume": path1 });
                let reloaded = mgr.load_session(Some(&sid1), reload_opts).await.unwrap();
                assert_eq!(reloaded.session_id, sid1);
                assert!(mgr.session(&forked_id).is_ok());

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn close_session_cancellation_releases_closing_and_wakes_waiter() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let mgr = HostManager::new();
                let mut o = opts(d1.path().to_path_buf(), true);
                o.config["shutdown_grace_ms"] = serde_json::json!(200);
                let s1 = mgr.create_session(o).await.unwrap();
                let sid = s1.session_id.clone();

                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s1.host.lua(), move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.blocking_recv();
                })
                .unwrap();
                entered_rx.await.unwrap();
                drop(s1);

                let close_task = tokio::task::spawn_local({
                    let mgr = Rc::clone(&mgr);
                    let sid = sid.clone();
                    async move { mgr.close_session(&sid).await }
                });
                tokio::task::yield_now().await;
                assert!(mgr.is_closing(&sid));

                let wait_task = tokio::task::spawn_local({
                    let mgr = Rc::clone(&mgr);
                    let sid = sid.clone();
                    async move { mgr.wait_closing(&sid).await }
                });
                tokio::task::yield_now().await;

                // Cancelling the in-flight close_session future drops ClosingGuard, clears `closing`,
                // and wakes wait_closing instead of leaking the slot.
                close_task.abort();
                let _ = close_task.await;
                tokio::time::timeout(Duration::from_secs(2), wait_task)
                    .await
                    .expect("wait_closing must wake when close_session is cancelled")
                    .unwrap();
                assert!(!mgr.is_closing(&sid));

                let _ = release_tx.send(());
                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn shutdown_all_terminates_when_in_flight_close_session_completes_before_prior_closing_entry() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = HostManager::new();

                // Slow background begin_close entry holding closing[s0] across shutdown_grace_ms.
                let d0 = TempDir::new();
                let mut o0 = opts(d0.path().to_path_buf(), true);
                o0.config["shutdown_grace_ms"] = serde_json::json!(200);
                let s0 = mgr.create_session(o0).await.unwrap();
                let s0_id = s0.session_id.clone();
                let (e0_tx, e0_rx) = tokio::sync::oneshot::channel();
                let (r0_tx, r0_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s0.host.lua(), move || {
                    let _ = e0_tx.send(());
                    let _ = r0_rx.blocking_recv();
                })
                .unwrap();
                e0_rx.await.unwrap();
                drop(s0);

                // Fast in-flight close_session entries (multiple ids so HashMap order visits s0 before
                // at least one fast entry, triggering the watch<()> edge-loss deadlock before the fix).
                let mut fast_sessions = Vec::new();
                let mut fast_dirs = Vec::new();
                for _ in 0..4 {
                    let df = TempDir::new();
                    let mut of = opts(df.path().to_path_buf(), true);
                    of.config["shutdown_grace_ms"] = serde_json::json!(10);
                    let sf = mgr.create_session(of).await.unwrap();
                    let sf_id = sf.session_id.clone();
                    let (ef_tx, ef_rx) = tokio::sync::oneshot::channel();
                    let (rf_tx, rf_rx) = tokio::sync::oneshot::channel();
                    mare_binding::blocking::spawn(sf.host.lua(), move || {
                        let _ = ef_tx.send(());
                        let _ = rf_rx.blocking_recv();
                    })
                    .unwrap();
                    ef_rx.await.unwrap();
                    drop(sf);
                    fast_sessions.push((sf_id, rf_tx));
                    fast_dirs.push(df);
                }

                let (first_tx, first_rx) = tokio::sync::oneshot::channel();
                mgr.begin_close(&s0_id, true, move |res| {
                    let _ = first_tx.send(res);
                })
                .unwrap();
                assert!(first_rx.await.unwrap().is_err());

                // Start the 4 fast close_session tasks after s0 is in its retry loop so all 5 are
                // concurrently in `self.closing` when shutdown_all drains them.
                let mut fast_releases = Vec::new();
                let mut fast_tasks = Vec::new();
                for (sf_id, rf_tx) in fast_sessions {
                    let close_task = tokio::task::spawn_local({
                        let mgr = Rc::clone(&mgr);
                        async move { mgr.close_session(&sf_id).await }
                    });
                    fast_releases.push(rf_tx);
                    fast_tasks.push(close_task);
                }

                // Ensure every fast close_session task has registered in `self.closing`.
                tokio::task::yield_now().await;
                assert_eq!(mgr.closing.borrow().len(), 5);

                // Unblock all fast closes so they finish while shutdown_all awaits s0's grace window.
                for rf_tx in fast_releases {
                    let _ = rf_tx.send(());
                }
                let shutdown_res = tokio::time::timeout(Duration::from_secs(3), mgr.shutdown_all()).await;
                assert!(shutdown_res.is_ok(), "shutdown_all deadlocked waiting on completed close_session");
                assert!(mgr.closing.borrow().is_empty());

                for task in fast_tasks {
                    let _ = task.await;
                }
                drop(fast_dirs);
                let _ = r0_tx.send(());
            })
            .await;
    }

    #[tokio::test]
    async fn workspace_registry_shares_trust_across_canonical_workspace_and_isolates_others() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let base = TempDir::new();
                let d1 = base.path().join("ws-a");
                let d2 = base.path().join("ws-b");
                std::fs::create_dir_all(&d1).unwrap();
                std::fs::create_dir_all(&d2).unwrap();
                #[cfg(unix)]
                let d1_alias = {
                    let link = base.path().join("ws-a-link");
                    std::os::unix::fs::symlink(&d1, &link).unwrap();
                    link
                };
                #[cfg(not(unix))]
                let d1_alias = d1.clone();

                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.clone(), true)).await.unwrap();
                let s2 = mgr.create_session(opts(d1_alias.clone(), true)).await.unwrap();
                let s3 = mgr.create_session(opts(d2, true)).await.unwrap();

                assert_eq!(s1.workspace, s2.workspace);
                assert_ne!(s1.workspace, s3.workspace);
                assert_eq!(mgr.workspaces().len(), 2);

                // Updating trust on ws-a updates all active sessions in ws-a without touching ws-b.
                assert!(mgr.workspaces().set_trust(&s1.workspace, true, false).unwrap());
                assert!(s1.host.workspace.is_trusted());
                assert!(s2.host.workspace.is_trusted());
                assert!(!s3.host.workspace.is_trusted());

                // Newly attached session in ws-a inherits the active trust override.
                let s4 = mgr.create_session(opts(d1_alias, true)).await.unwrap();
                assert!(s4.host.workspace.is_trusted());
                assert_eq!(mgr.workspaces().get(&s1.workspace).unwrap().session_ids.len(), 3);

                // Detaching all ws-a sessions prunes only ws-a.
                for sid in [&s1.session_id, &s2.session_id, &s4.session_id] {
                    let _ = mgr.close_session(sid).await.unwrap();
                }
                assert!(mgr.workspaces().get(&s1.workspace).is_none());
                assert_eq!(mgr.workspaces().len(), 1);
                assert!(mgr.workspaces().get(&s3.workspace).is_some());

                let report = mgr.shutdown_all_report().await;
                assert_eq!(report.sessions.len(), 1);
                assert!(!report.stop_unconfirmed());
                assert!(mgr.workspaces().is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn shutdown_all_report_drains_concurrently_and_aggregates_stop_unconfirmed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let d2 = TempDir::new();
                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let s2 = mgr.create_session(opts(d2.path().to_path_buf(), true)).await.unwrap();

                // Hold a blocking scope task on s1 beyond shutdown_grace_ms=50 while s2 stays idle.
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s1.host.lua(), move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.blocking_recv();
                })
                .unwrap();
                entered_rx.await.unwrap();

                let report = mgr.shutdown_all_report().await;
                assert_eq!(report.sessions.len(), 2);
                assert!(report.stop_unconfirmed());
                let s1_entry = report.sessions.iter().find(|e| e.session_id == s1.session_id).unwrap();
                let s2_entry = report.sessions.iter().find(|e| e.session_id == s2.session_id).unwrap();
                assert!(s1_entry.report.stop_unconfirmed());
                assert!(!s2_entry.report.stop_unconfirmed());
                assert!(mgr.is_empty());
                assert!(mgr.workspaces().is_empty());

                let _ = release_tx.send(());
            })
            .await;
    }
}
