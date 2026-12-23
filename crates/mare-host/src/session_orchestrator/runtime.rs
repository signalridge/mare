//! Per-session runtime ([`SessionRuntime`]), session errors, the close/load guards and host teardown.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{ConfigTask, SessionOrchestrator};
use crate::{Host, ShutdownReport, WorkspaceId};

/// Errors returned by [`SessionOrchestrator`] / [`crate::HostManager`] session lifecycle and lookup operations.
#[derive(Debug)]
pub enum SessionError {
    NotLoaded(String),
    Closing(String),
    Loading(String),
    AlreadyLoaded(String),
    ShuttingDown,
    Unavailable(String),
    MissingSessionId,
    SessionIdMismatch { expected: String, actual: Option<String> },
    ResumeFailed { code: Option<String>, message: String },
    WorkspaceMismatch { session_id: String, workspace: String },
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
            Self::Unavailable(_) => "unavailable",
            Self::ResumeFailed { .. } => "resume_failed",
            Self::WorkspaceMismatch { .. } => "permission_denied",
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
            Self::Unavailable(msg) => write!(f, "{msg}"),
            Self::MissingSessionId => write!(f, "session service did not return a session id"),
            Self::SessionIdMismatch { expected, actual } => {
                write!(f, "resumed session id mismatch: expected `{expected}`, got `{actual:?}`")
            }
            Self::ResumeFailed { message, .. } => write!(f, "{message}"),
            Self::WorkspaceMismatch { session_id, workspace } => {
                write!(f, "session `{session_id}` is not attached to workspace `{workspace}`")
            }
            Self::ConfigWorkerClosed => write!(f, "session config worker closed"),
            Self::HostFailed(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Live runtime state for one loaded session inside [`SessionOrchestrator`].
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
    pub(super) fn new(session_id: String, ephemeral: bool, host: Arc<Host>) -> Self {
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

    pub(super) fn with_rekeyed_identity(&self, session_id: String, session_epoch: String) -> Self {
        Self {
            session_id,
            session_epoch,
            workspace: self.workspace.clone(),
            ephemeral: self.ephemeral,
            host: Arc::clone(&self.host),
            cancel: self.cancel.clone(),
            config_tx: self.config_tx.clone(),
        }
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
    #[cfg(any(test, feature = "test-support"))]
    pub async fn run_config<F, Fut, T>(&self, f: F) -> Result<T, SessionError>
    where
        F: FnOnce(Arc<Host>) -> Fut + 'static,
        Fut: Future<Output = T> + 'static,
        T: 'static,
    {
        self.enqueue_config(f)?.await.map_err(|_| SessionError::ConfigWorkerClosed)
    }
}

pub(super) struct ClosingEntry {
    pub(super) done: watch::Sender<bool>,
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
    pub(super) latest_report: Rc<RefCell<Option<ShutdownReport>>>,
}

pub(super) struct ClosingGuard {
    pub(super) orch: Weak<SessionOrchestrator>,
    pub(super) sid: String,
    pub(super) done: watch::Sender<bool>,
}

impl Drop for ClosingGuard {
    fn drop(&mut self) {
        if let Some(orch) = self.orch.upgrade() {
            orch.closing.borrow_mut().remove(&self.sid);
        }
        self.done.send_replace(true);
    }
}

#[derive(Default)]
pub(super) struct LoadTracker {
    pub(super) count: Cell<usize>,
    pub(super) done: Notify,
}

pub(super) struct LoadGuard {
    tracker: Rc<LoadTracker>,
}

impl LoadGuard {
    pub(super) fn acquire(tracker: &Rc<LoadTracker>) -> Self {
        tracker.count.set(tracker.count.get() + 1);
        Self { tracker: Rc::clone(tracker) }
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        let prev = self.tracker.count.get();
        self.tracker.count.set(prev.saturating_sub(1));
        if prev <= 1 {
            self.tracker.done.notify_waiters();
        }
    }
}

pub(super) struct LoadingGuard {
    pub(super) orch: Weak<SessionOrchestrator>,
    pub(super) sid: Option<String>,
}

impl LoadingGuard {
    pub(super) fn disarm(&mut self) {
        if let Some(sid) = self.sid.take()
            && let Some(orch) = self.orch.upgrade()
        {
            orch.loading.borrow_mut().remove(&sid);
        }
    }
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub(super) fn unconfirmed_shutdown_report(task: &'static str) -> ShutdownReport {
    ShutdownReport { unconfirmed_tasks: vec![task], ..ShutdownReport::default() }
}

pub(super) fn detach_runtime_host(runtime: Rc<SessionRuntime>) -> Arc<Host> {
    let host = runtime.host.clone();
    runtime.cancel.cancel();
    drop(runtime);
    host
}

fn clear_lua_table(tbl: &mlua::Table) {
    let _ = tbl.clear();
}

/// Break strong reference cycles between [`mare_kernel::Kernel`] (`Arc<KernelInner>`) and its
/// owned `mlua::Lua` VM once [`Host::shutdown_report`] has completed and no further Lua code will
/// execute on this host. Without this, closures captured in `_G.mare`, `package.loaded`,
/// `mare.core_handle`, and Cordis registry tables retain `Arc<KernelInner>` indefinitely,
/// keeping the entire per-session Lua VM and plugin graph (~33 MB) allocated after `session.close`.
pub fn teardown_closed_host_lua(host: &Host) {
    let lua = host.lua();
    let globals = lua.globals();
    if let Ok(Some(package)) = globals.get::<Option<mlua::Table>>("package")
        && let Ok(Some(loaded)) = package.get::<Option<mlua::Table>>("loaded")
    {
        clear_lua_table(&loaded);
    }
    if let Ok(Some(mare)) = globals.get::<Option<mlua::Table>>("mare") {
        for pair in mare.pairs::<mlua::Value, mlua::Value>() {
            if let Ok((_, mlua::Value::Table(sub))) = pair {
                clear_lua_table(&sub);
            }
        }
        clear_lua_table(&mare);
    }
    // Preserve pure Lua stdlib globals (`error`, `pcall`, `table`, etc.) so any coroutine already
    // unwinding across a Host close boundary does not hit nil-global crashes (e.g. `boot.lua:70`),
    // while removing `mare`, `package`, and all plugin/test globals that retain VM state.
    const STDLIB_GLOBALS: &[&str] = &[
        "_VERSION",
        "assert",
        "collectgarbage",
        "coroutine",
        "error",
        "getmetatable",
        "ipairs",
        "math",
        "next",
        "pairs",
        "pcall",
        "print",
        "rawequal",
        "rawget",
        "rawlen",
        "rawset",
        "select",
        "setmetatable",
        "string",
        "table",
        "tonumber",
        "tostring",
        "type",
        "utf8",
        "warn",
        "xpcall",
    ];
    let non_stdlib_keys: Vec<mlua::Value> = globals
        .pairs::<mlua::Value, mlua::Value>()
        .flatten()
        .filter_map(|(k, _)| match &k {
            mlua::Value::String(s) if s.to_str().is_ok_and(|name| STDLIB_GLOBALS.contains(&&*name)) => None,
            _ => Some(k),
        })
        .collect();
    for k in non_stdlib_keys {
        let _ = globals.raw_set(k, mlua::Value::Nil);
    }

    if let Ok(Some(core)) = mare_shared::lua::core::get(lua) {
        for ns in ["config", "keymap", "ui"] {
            if let Ok(Some(sub)) = core.raw_get::<Option<mlua::Table>>(ns) {
                clear_lua_table(&sub);
            }
        }
        clear_lua_table(&core);
    }

    const NAMED_KEYS: &[&str] = &[
        "mare.core_handle",
        "mare.cordis_boot",
        "mare.subagent_table",
        "mare.host_methods",
        "mare.top_level_guard",
        "mare.purge_cancelled_leases",
        "mare.after_builtins_started",
        "mare.after_kernel_reload",
        "mare.rpc_registration_ctx",
        "mare.service_export_receiver",
        "mare.forward_callable",
        "mare.policy.points",
        "mare.policy.rewrite_points",
        "mare.policy.lists",
        "mare.lua_cov_target",
        "mare.cov_call_wrapper",
        "mare.lua_api.manifest",
        "mare.tool_schema_markers",
        "mare.config_fns",
        "mare.rows",
        "mare.empty_row_config",
        "mare.service_base",
        "mare.EventEnvelope.mt",
        "mare.exec_ctx",
        "mare.exec_ctx.yield_dispatch",
        "mare.exec_ctx.await_yield",
        "mare.completion_callbacks",
        "mare_test_runner",
    ];
    for key in NAMED_KEYS {
        if let Ok(mlua::Value::Table(tbl)) = lua.named_registry_value::<mlua::Value>(key) {
            clear_lua_table(&tbl);
        }
        let _ = lua.unset_named_registry_value(key);
    }
    lua.expire_registry_values();
    let _ = lua.gc_collect();
    lua.expire_registry_values();
    let _ = lua.gc_collect();
}

pub(super) async fn abort_and_shutdown_inner(host: &Host, teardown_lua: bool) -> ShutdownReport {
    let abort_timed_out = tokio::time::timeout(host.shutdown_grace(), host.abort()).await.is_err();
    let mut report = host.shutdown_report().await;
    if abort_timed_out && !report.unconfirmed_tasks.contains(&"abort") {
        report.unconfirmed_tasks.push("abort");
    }
    if teardown_lua {
        teardown_closed_host_lua(host);
    }
    report
}

pub(super) async fn abort_and_shutdown(host: &Host) -> ShutdownReport {
    abort_and_shutdown_inner(host, true).await
}

/// Per-session shutdown result collected by [`SessionOrchestrator::shutdown_all_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionShutdownEntry {
    pub session_id: String,
    pub report: ShutdownReport,
}

/// Aggregated quiescent drain report returned by [`SessionOrchestrator::shutdown_all_report`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ManagerShutdownReport {
    pub sessions: Vec<SessionShutdownEntry>,
}

impl ManagerShutdownReport {
    pub fn stop_unconfirmed(&self) -> bool {
        self.sessions.iter().any(|entry| entry.report.stop_unconfirmed())
    }
}
