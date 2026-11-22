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

use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{Host, HostOptions, ShutdownReport, WebRegistry, WorkspaceId, WorkspaceRegistry};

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
    ResumeFailed(String),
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
            Self::ResumeFailed(_) => "resume_failed",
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
            Self::MissingSessionId => write!(f, "session service did not return a session id"),
            Self::SessionIdMismatch { expected, actual } => {
                write!(f, "resumed session id mismatch: expected `{expected}`, got `{actual:?}`")
            }
            Self::ResumeFailed(msg) => write!(f, "{msg}"),
            Self::WorkspaceMismatch { session_id, workspace } => {
                write!(f, "session `{session_id}` is not attached to workspace `{workspace}`")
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

    fn with_rekeyed_identity(&self, session_id: String, session_epoch: String) -> Self {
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
    latest_report: Rc<RefCell<Option<ShutdownReport>>>,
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

#[derive(Default)]
struct LoadTracker {
    count: Cell<usize>,
    done: Notify,
}

struct LoadGuard {
    tracker: Rc<LoadTracker>,
}

impl LoadGuard {
    fn acquire(tracker: &Rc<LoadTracker>) -> Self {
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

fn unconfirmed_shutdown_report(task: &'static str) -> ShutdownReport {
    ShutdownReport { unconfirmed_tasks: vec![task], ..ShutdownReport::default() }
}

fn detach_runtime_host(runtime: Rc<SessionRuntime>) -> Arc<Host> {
    let host = runtime.host.clone();
    runtime.cancel.cancel();
    drop(runtime);
    host
}

async fn abort_and_shutdown(host: &Host) -> ShutdownReport {
    let abort_timed_out = tokio::time::timeout(host.shutdown_grace(), host.abort()).await.is_err();
    let mut report = host.shutdown_report().await;
    if abort_timed_out && !report.unconfirmed_tasks.contains(&"abort") {
        report.unconfirmed_tasks.push("abort");
    }
    report
}

/// Per-session shutdown result collected by [`HostManager::shutdown_all_report`] (`G24`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionShutdownEntry {
    pub session_id: String,
    pub report: ShutdownReport,
}

/// Aggregated quiescent drain report returned by [`HostManager::shutdown_all_report`] (`G24`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ManagerShutdownReport {
    pub sessions: Vec<SessionShutdownEntry>,
}

impl ManagerShutdownReport {
    pub fn stop_unconfirmed(&self) -> bool {
        self.sessions.iter().any(|entry| entry.report.stop_unconfirmed())
    }
}

type RekeyHook = Box<dyn Fn(&str, &str, &Rc<SessionRuntime>)>;

/// Process-level multi-session manager running on the single-threaded Tokio `LocalSet`.
pub struct HostManager {
    self_weak: Weak<Self>,
    sessions: RefCell<HashMap<String, Rc<SessionRuntime>>>,
    closing: RefCell<HashMap<String, ClosingEntry>>,
    loading: RefCell<HashSet<String>>,
    shutting_down: Cell<bool>,
    shutdown_cancel: CancellationToken,
    in_flight_shutdown: RefCell<Option<watch::Receiver<Option<ManagerShutdownReport>>>>,
    load_tracker: Rc<LoadTracker>,
    workspaces: WorkspaceRegistry,
    web: Rc<WebRegistry>,
    rekey_hooks: RefCell<Vec<RekeyHook>>,
}

impl Default for HostManager {
    fn default() -> Self {
        Self::new_inner(Weak::new())
    }
}

impl HostManager {
    fn new_inner(self_weak: Weak<Self>) -> Self {
        Self {
            self_weak,
            sessions: RefCell::new(HashMap::new()),
            closing: RefCell::new(HashMap::new()),
            loading: RefCell::new(HashSet::new()),
            shutting_down: Cell::new(false),
            shutdown_cancel: CancellationToken::new(),
            in_flight_shutdown: RefCell::new(None),
            load_tracker: Rc::new(LoadTracker::default()),
            workspaces: WorkspaceRegistry::new(),
            web: Rc::new(WebRegistry::new()),
            rekey_hooks: RefCell::new(Vec::new()),
        }
    }

    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|weak| Self::new_inner(weak.clone()))
    }

    /// Register a callback invoked synchronously whenever an active [`Host`] transitions in-place
    /// (`session/changed`) to a new `session_id`.
    pub fn on_session_rekey(&self, hook: impl Fn(&str, &str, &Rc<SessionRuntime>) + 'static) {
        self.rekey_hooks.borrow_mut().push(Box::new(hook));
    }

    /// Host-wide HTTP/WebSocket route and asset registry (`WEB2`, `WEB3`).
    pub fn web(&self) -> &Rc<WebRegistry> {
        &self.web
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
        if expected_session_id.is_some()
            && let Some(err) = host_session_info_field(&host, "resume_error").await
        {
            host.shutdown().await;
            return Err(SessionError::ResumeFailed(err));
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
            let _ = abort_and_shutdown(&host).await;
            return Err(err);
        }

        let runtime = Rc::new(SessionRuntime::new(session_id.clone(), ephemeral, host));
        runtime.host.set_web_session_id(Some(session_id.clone()));
        if let Some(expected_trust) = self.workspaces.attach(&session_id, &runtime.host) {
            let lua_trusted = runtime
                .host
                .lua()
                .globals()
                .get::<mlua::Table>("mare")
                .and_then(|t| t.get::<Option<bool>>("trusted"))
                .ok()
                .flatten();
            let needs_sync =
                runtime.host.workspace.is_trusted() != expected_trust || lua_trusted != Some(expected_trust);
            if needs_sync && let Err(err) = runtime.host.apply_trust(expected_trust, "workspace").await {
                self.workspaces.detach(&runtime.workspace, &session_id);
                let host = detach_runtime_host(runtime);
                let _ = abort_and_shutdown(&host).await;
                return Err(SessionError::HostFailed(err));
            }
        }
        if self.shutting_down.get() {
            self.workspaces.detach(&runtime.workspace, &session_id);
            let host = detach_runtime_host(runtime);
            let _ = abort_and_shutdown(&host).await;
            return Err(SessionError::ShuttingDown);
        }
        if let Some(guard) = loading_guard {
            guard.disarm();
        }
        self.sessions.borrow_mut().insert(session_id, Rc::clone(&runtime));
        self.install_host_rekey_hook(&runtime.host);
        Ok(runtime)
    }

    fn install_host_rekey_hook(&self, host: &Arc<Host>) {
        if self.self_weak.strong_count() == 0 {
            return;
        }
        let mgr_weak = self.self_weak.clone();
        let host_weak = Arc::downgrade(host);
        let Ok(cb) = host.lua().create_function(move |_, event: mlua::Table| {
            let (Some(mgr), Some(host)) = (mgr_weak.upgrade(), host_weak.upgrade()) else {
                return Ok(());
            };
            let new_sid: Option<String> = event
                .get::<Option<String>>("id")?
                .filter(|s| !s.is_empty())
                .or_else(|| host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty()));
            let Some(new_sid) = new_sid else {
                return Ok(());
            };
            mgr.rekey_host_session(&host, &new_sid);
            Ok(())
        }) else {
            return;
        };
        if let (Ok(ctx), Ok(owner)) = (host.kernel.host_ctx(), host.kernel.host_owner()) {
            let _ = host.kernel.host_on(&ctx, owner, "session/changed", cb, mare_kernel::HostOn { prepend: true });
        }
    }

    fn rekey_host_session(&self, host: &Arc<Host>, new_sid: &str) {
        let rekeyed = {
            let mut sessions = self.sessions.borrow_mut();
            let Some(old_sid) = sessions.iter().find_map(|(sid, rt)| Arc::ptr_eq(&rt.host, host).then(|| sid.clone()))
            else {
                return;
            };
            if old_sid == new_sid {
                return;
            }
            if sessions.contains_key(new_sid) || self.closing.borrow().contains_key(new_sid) {
                tracing::warn!(
                    old_sid = %old_sid,
                    new_sid = %new_sid,
                    "refusing in-place session rekey into already occupied session id"
                );
                return;
            }
            let Some(old_rt) = sessions.remove(&old_sid) else { return };
            let (_, new_epoch) = host.kernel.event_log().session_identity();
            let new_rt = Rc::new(old_rt.with_rekeyed_identity(new_sid.to_owned(), new_epoch));
            sessions.insert(new_sid.to_owned(), Rc::clone(&new_rt));
            self.workspaces.detach(&old_rt.workspace, &old_sid);
            let _ = self.workspaces.attach(new_sid, &new_rt.host);
            Some((old_sid, new_rt))
        };
        if let Some((old_sid, new_rt)) = rekeyed {
            let hooks = self.rekey_hooks.borrow();
            for hook in hooks.iter() {
                hook(&old_sid, new_sid, &new_rt);
            }
        }
    }

    fn prepare_opts(&self, mut opts: HostOptions) -> HostOptions {
        let Ok(ws_id) = WorkspaceId::local(&opts.cwd) else {
            opts.project_trusted = false;
            if let Some(obj) = opts.args.as_object_mut() {
                obj.insert("trust".into(), serde_json::Value::String("untrusted".into()));
            }
            return opts;
        };
        if let Some(trusted) = self.workspaces.trusted_override(&ws_id) {
            opts.project_trusted = trusted;
            if let Some(obj) = opts.args.as_object_mut() {
                obj.insert(
                    "trust".into(),
                    serde_json::Value::String(if trusted { "trusted" } else { "untrusted" }.to_string()),
                );
            }
        }
        opts
    }

    /// Create and register a new session without unloading any existing sessions.
    pub async fn create_session(&self, opts: HostOptions) -> Result<Rc<SessionRuntime>, SessionError> {
        self.create_session_inner(opts, None).await
    }

    async fn create_session_inner(
        &self,
        opts: HostOptions,
        fork_images: Option<std::collections::HashMap<String, String>>,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let _load_guard = LoadGuard::acquire(&self.load_tracker);
        let opts = self.prepare_opts(opts);
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new_with_fork_images_and_web(opts, fork_images, self.web.clone())
            .await
            .map_err(SessionError::HostFailed)?;
        self.register_host(host, None, ephemeral).await
    }

    /// Load/resume a session without unloading any existing sessions, holding a concurrency
    /// reservation on `session_id` across `Host::new(opts).await`.
    pub async fn load_session(
        self: &Rc<Self>,
        session_id: Option<&str>,
        opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.load_session_with_before_ready(session_id, opts, |_| async {}).await
    }

    /// Load/resume a session with a hook invoked on the newly constructed [`Host`] right before
    /// `app/ready` runs, so RPC callers can wire UI/capability handlers before `ui.select` or
    /// `session/loaded` listeners inspect `mare.ui.connected()`.
    pub async fn load_session_with_before_ready<F, Fut>(
        self: &Rc<Self>,
        session_id: Option<&str>,
        opts: HostOptions,
        before_ready: F,
    ) -> Result<Rc<SessionRuntime>, SessionError>
    where
        F: FnOnce(Arc<Host>) -> Fut,
        Fut: Future<Output = ()>,
    {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let _load_guard = LoadGuard::acquire(&self.load_tracker);
        let mut guard = if let Some(sid) = session_id {
            self.ensure_session_available(sid, None)?;
            self.loading.borrow_mut().insert(sid.to_string());
            Some(LoadingGuard { mgr: Rc::downgrade(self), sid: Some(sid.to_string()) })
        } else {
            None
        };
        let opts = self.prepare_opts(opts);
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new_with_web_deferred(opts, self.web.clone()).await.map_err(SessionError::HostFailed)?;
        before_ready(Arc::clone(&host)).await;
        host.emit_app_ready().await;
        if let Some(err) = host_session_info_field(&host, "resume_error").await {
            host.shutdown().await;
            return Err(SessionError::ResumeFailed(err));
        }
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
        let _load_guard = LoadGuard::acquire(&self.load_tracker);
        let source = self.session(source_session_id)?;
        let (path, fork_images) =
            if let Ok(prep) = source.host.lua().named_registry_value::<mlua::Function>("mare.session_fork_prep") {
                let (path, imgs) = prep
                    .call_async::<(Option<String>, Option<mlua::Table>)>(())
                    .await
                    .map_err(|e| SessionError::HostFailed(anyhow::anyhow!("{e}")))?;
                let mut images = std::collections::HashMap::new();
                if let Some(imgs) = imgs {
                    for (k, v) in imgs.pairs::<String, String>().flatten() {
                        images.insert(k, v);
                    }
                }
                (path, Some(images).filter(|m| !m.is_empty()))
            } else {
                (host_session_info_field(&source.host, "path").await, None)
            };
        let path = path.ok_or_else(|| {
            SessionError::HostFailed(anyhow::anyhow!("source session `{source_session_id}` has no persisted file"))
        })?;
        if let Some(obj) = new_opts.args.as_object_mut() {
            obj.insert("resume".into(), serde_json::Value::String(path));
            obj.insert("fork_session".into(), serde_json::Value::Bool(true));
        } else {
            new_opts.args = serde_json::json!({ "resume": path, "fork_session": true });
        }
        self.create_session_inner(new_opts, fork_images).await
    }

    /// Update trust on canonical `workspace_id`, propagating runtime policy to all active sessions
    /// attached to it and optionally persisting the decision to disk.
    pub async fn set_workspace_trust(
        &self,
        workspace_id: &WorkspaceId,
        trusted: bool,
        persist: bool,
    ) -> Result<bool, SessionError> {
        self.workspaces.set_trust(workspace_id, trusted, persist).await.map_err(SessionError::HostFailed)
    }

    /// Update trust on canonical `workspace_id` on behalf of `session_id`, verifying that
    /// `session_id` is currently loaded and attached to `workspace_id`.
    pub async fn set_workspace_trust_for_session(
        &self,
        session_id: &str,
        workspace_id: &WorkspaceId,
        trusted: bool,
        persist: bool,
    ) -> Result<bool, SessionError> {
        let rt = self.session(session_id)?;
        if &rt.workspace != workspace_id || !self.workspaces.contains_session(workspace_id, session_id) {
            return Err(SessionError::WorkspaceMismatch {
                session_id: session_id.to_string(),
                workspace: workspace_id.cwd.display().to_string(),
            });
        }
        self.set_workspace_trust(workspace_id, trusted, persist).await
    }

    /// Close only `session_id` synchronously (waits for `abort` + `shutdown_report`), keeping the
    /// session marked `closing` for the full `.await` duration.
    pub async fn close_session(self: &Rc<Self>, session_id: &str) -> Result<ShutdownReport, SessionError> {
        let runtime = self.remove_for_close(session_id)?;
        let (done_tx, _) = watch::channel(false);
        let latest_report = Rc::new(RefCell::new(None));
        self.closing.borrow_mut().insert(
            session_id.to_string(),
            ClosingEntry { done: done_tx.clone(), handle: None, latest_report: Rc::clone(&latest_report) },
        );
        let _closing_guard = ClosingGuard { mgr: Rc::downgrade(self), sid: session_id.to_string(), done: done_tx };
        let host = detach_runtime_host(runtime);
        let report = abort_and_shutdown(&host).await;
        *latest_report.borrow_mut() = Some(report.clone());
        Ok(report)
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
        let host = detach_runtime_host(runtime);
        let (done_tx, _) = watch::channel(false);
        let guard_done = done_tx.clone();
        let latest_report = Rc::new(RefCell::new(None));
        let report_slot = Rc::clone(&latest_report);
        let weak = Rc::downgrade(self);
        let sid = session_id.to_string();
        let shutdown_cancel = self.shutdown_cancel.clone();
        let handle = tokio::task::spawn_local(async move {
            let _closing_guard = ClosingGuard { mgr: weak, sid: sid.clone(), done: guard_done };
            let abort_timed_out = tokio::time::timeout(host.shutdown_grace(), host.abort()).await.is_err();
            let outcome = close_with_retry(
                retry_until_confirmed,
                DEFAULT_CLOSE_MAX_RETRIES,
                DEFAULT_CLOSE_RETRY_BACKOFF,
                shutdown_cancel,
                || {
                    let host = host.clone();
                    let sid = sid.clone();
                    let report_slot = Rc::clone(&report_slot);
                    async move {
                        let mut report = host.shutdown_report().await;
                        if abort_timed_out && !report.unconfirmed_tasks.contains(&"abort") {
                            report.unconfirmed_tasks.push("abort");
                        }
                        *report_slot.borrow_mut() = Some(report.clone());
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
        self.closing
            .borrow_mut()
            .insert(session_id.to_string(), ClosingEntry { done: done_tx, handle: Some(handle), latest_report });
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

    /// Cancel and concurrently drain every active and in-flight closing session runtime, wait for
    /// any in-flight `Host::new` loads to roll back, and return the aggregated quiescent
    /// [`ManagerShutdownReport`] (`G24`). Concurrent callers share the in-flight shutdown report.
    pub async fn shutdown_all_report(&self) -> ManagerShutdownReport {
        self.shutdown_all_report_inner(true).await
    }

    /// Shut down every active session runtime without calling `host.abort()` (preserving queued
    /// durable inputs across clean EOF/disconnect).
    pub async fn shutdown_all_no_abort(&self) -> ManagerShutdownReport {
        self.shutdown_all_report_inner(false).await
    }

    async fn shutdown_all_report_inner(&self, abort_first: bool) -> ManagerShutdownReport {
        let in_flight = self.in_flight_shutdown.borrow().clone();
        if let Some(mut rx) = in_flight {
            if let Some(report) = rx.borrow_and_update().clone() {
                return report;
            }
            while rx.changed().await.is_ok() {
                if let Some(report) = rx.borrow().clone() {
                    return report;
                }
            }
            return ManagerShutdownReport::default();
        }
        struct InFlightReset<'a>(&'a RefCell<Option<watch::Receiver<Option<ManagerShutdownReport>>>>);
        impl Drop for InFlightReset<'_> {
            fn drop(&mut self) {
                *self.0.borrow_mut() = None;
            }
        }
        let (tx, rx) = watch::channel(None);
        *self.in_flight_shutdown.borrow_mut() = Some(rx);
        let _reset_in_flight = InFlightReset(&self.in_flight_shutdown);

        self.shutting_down.set(true);
        self.shutdown_cancel.cancel();

        let active: Vec<(String, Rc<SessionRuntime>)> = self.sessions.borrow_mut().drain().collect();
        let closing: Vec<(String, ClosingEntry)> = self.closing.borrow_mut().drain().collect();
        let mut tasks: Vec<(String, tokio::task::JoinHandle<ShutdownReport>)> =
            Vec::with_capacity(active.len() + closing.len());

        for (session_id, runtime) in active {
            self.workspaces.detach(&runtime.workspace, &session_id);
            let host = detach_runtime_host(runtime);
            let handle = tokio::task::spawn_local(async move {
                if abort_first { abort_and_shutdown(&host).await } else { host.shutdown_report().await }
            });
            tasks.push((session_id, handle));
        }

        for (session_id, entry) in closing {
            let ClosingEntry { done, handle, latest_report } = entry;
            let task = tokio::task::spawn_local(async move {
                let mut failed = false;
                if let Some(join) = handle {
                    if join.await.is_err() {
                        failed = true;
                    }
                } else {
                    let mut done_rx = done.subscribe();
                    if !*done_rx.borrow_and_update() {
                        while done_rx.changed().await.is_ok() {
                            if *done_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
                done.send_replace(true);
                let mut report =
                    latest_report.borrow().clone().unwrap_or_else(|| unconfirmed_shutdown_report("close_unconfirmed"));
                if failed && !report.unconfirmed_tasks.contains(&"shutdown_task_failed") {
                    report.unconfirmed_tasks.push("shutdown_task_failed");
                }
                report
            });
            tasks.push((session_id, task));
        }

        let mut sessions = Vec::with_capacity(tasks.len());
        for (session_id, task) in tasks {
            let report = match task.await {
                Ok(report) => report,
                Err(_) => unconfirmed_shutdown_report("shutdown_task_failed"),
            };
            sessions.push(SessionShutdownEntry { session_id, report });
        }

        while self.load_tracker.count.get() > 0 {
            self.load_tracker.done.notified().await;
        }

        let report = ManagerShutdownReport { sessions };
        tx.send_replace(Some(report.clone()));
        report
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
    let info = host.session_info().ok().flatten()?;
    info.get::<Option<String>>(key).ok().flatten().filter(|s| !s.is_empty())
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
        fn path(&self) -> &std::path::Path {
            self._dir.path()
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

    #[test]
    fn unit_process_restores_nextest_home_after_homeguard() {
        let home = std::env::var_os("MARE_HOME").expect("private MARE_HOME");
        assert_eq!(std::env::var("MARE_NEXTEST_HOME_DEPTH").as_deref(), Ok("1"));
        {
            let inner = HomeGuard::enter();
            assert_ne!(inner.path(), std::path::Path::new(&home));
        }
        assert_eq!(std::env::var_os("MARE_HOME"), Some(home));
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
        let _home = HomeGuard::enter();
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

                let ws_opts = |cwd: PathBuf| {
                    let mut o = opts(cwd, true);
                    o.no_user_plugins = false;
                    o
                };
                let mgr = HostManager::new();
                let s1 = mgr.create_session(ws_opts(d1.clone())).await.unwrap();
                let s2 = mgr.create_session(ws_opts(d1_alias.clone())).await.unwrap();
                let s3 = mgr.create_session(ws_opts(d2)).await.unwrap();

                assert_eq!(s1.workspace, s2.workspace);
                assert_ne!(s1.workspace, s3.workspace);
                assert_eq!(mgr.workspaces().len(), 2);

                // Updating trust on ws-a updates all active sessions in ws-a without touching ws-b.
                assert!(mgr.set_workspace_trust(&s1.workspace, true, false).await.unwrap());
                assert!(s1.host.workspace.is_trusted());
                assert!(s2.host.workspace.is_trusted());
                assert!(!s3.host.workspace.is_trusted());

                // Newly attached session in ws-a inherits the active trust override.
                let s4 = mgr.create_session(ws_opts(d1_alias)).await.unwrap();
                assert!(s4.host.workspace.is_trusted());
                assert_eq!(mgr.workspaces().get(&s1.workspace).unwrap().session_ids.len(), 3);

                // Partial detach retains workspace trust and remaining session until last detaches.
                let _ = mgr.close_session(&s1.session_id).await.unwrap();
                assert_eq!(mgr.workspaces().trusted_override(&s2.workspace), Some(true));
                assert_eq!(mgr.workspaces().get(&s2.workspace).unwrap().session_ids.len(), 2);

                // Detaching remaining ws-a sessions prunes only ws-a.
                for sid in [&s2.session_id, &s4.session_id] {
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
    async fn workspace_trust_revocation_synchronizes_runtime_plugins_and_sandbox() {
        let _home = HomeGuard::enter();
        tokio::task::LocalSet::new()
            .run_until(async {
                let base = TempDir::new();
                let d1 = base.path().join("ws-a");
                let d2 = base.path().join("ws-b");
                std::fs::create_dir_all(d1.join(".mare/plugins")).unwrap();
                std::fs::create_dir_all(&d2).unwrap();
                std::fs::write(
                    d1.join(".mare/plugins/proj-probe.lua"),
                    "return { name = 'proj-probe', apply = function() end }\n",
                )
                .unwrap();

                #[cfg(unix)]
                let d1_alias = {
                    let link = base.path().join("ws-a-link");
                    std::os::unix::fs::symlink(&d1, &link).unwrap();
                    link
                };
                #[cfg(not(unix))]
                let d1_alias = d1.clone();

                let runtime_opts = |cwd: PathBuf, trusted: bool| HostOptions {
                    cwd,
                    mode: Mode::Print,
                    config: serde_json::json!({
                        "shutdown_grace_ms": 50,
                        "plugins": { "permissions": { "preset": "auto" } }
                    }),
                    load_init: true,
                    project_trusted: trusted,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                };

                let sandbox_level = |host: &Host| -> String {
                    host.lua().load("return mare.proc.sandbox.current().level").eval().unwrap()
                };
                let lua_trusted =
                    |host: &Host| -> bool { host.lua().load("return mare.trusted == true").eval().unwrap() };
                let proj_plugin_active = |host: &Host| -> bool {
                    host.kernel
                        .plugin_status()
                        .into_iter()
                        .any(|(n, origin, active)| n == "proj-probe" && origin == "project" && active)
                };

                let mgr = HostManager::new();
                let s1 = mgr.create_session(runtime_opts(d1.clone(), true)).await.unwrap();
                let s2 = mgr.create_session(runtime_opts(d1_alias.clone(), true)).await.unwrap();
                let s3 = mgr.create_session(runtime_opts(d2, true)).await.unwrap();

                for s in [&s1, &s2] {
                    assert!(s.host.workspace.is_trusted());
                    assert!(lua_trusted(&s.host));
                    assert!(proj_plugin_active(&s.host));
                    assert_eq!(sandbox_level(&s.host), "workspace-write");
                }

                // Cross-workspace authorization check rejects session belonging to ws-b.
                let mismatch = mgr
                    .set_workspace_trust_for_session(&s3.session_id, &s1.workspace, false, false)
                    .await
                    .err()
                    .unwrap();
                assert_eq!(mismatch.code(), "permission_denied");
                assert!(lua_trusted(&s1.host));

                // Revoking trust on ws-a synchronously downgrades ALL attached sessions' Lua state,
                // project plugins, and sandbox policy while leaving ws-b untouched.
                assert!(
                    mgr.set_workspace_trust_for_session(&s1.session_id, &s1.workspace, false, false).await.unwrap()
                );
                for s in [&s1, &s2] {
                    assert!(!s.host.workspace.is_trusted());
                    assert!(!lua_trusted(&s.host));
                    assert!(!proj_plugin_active(&s.host), "project plugin must unload when trust is revoked");
                    assert_eq!(sandbox_level(&s.host), "read-only", "sandbox must downgrade on revocation");
                }
                assert!(lua_trusted(&s3.host));
                assert_eq!(sandbox_level(&s3.host), "workspace-write");

                // A newly created session in ws-a with project_trusted=true in opts still inherits
                // the active untrusted override and never loads project plugins or writable sandbox.
                let s4 = mgr.create_session(runtime_opts(d1_alias, true)).await.unwrap();
                assert!(!s4.host.workspace.is_trusted());
                assert!(!lua_trusted(&s4.host));
                assert!(!proj_plugin_active(&s4.host));
                assert_eq!(sandbox_level(&s4.host), "read-only");

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn host_answer_trust_syncs_siblings_and_persist_failure_is_atomic() {
        let home = HomeGuard::enter();
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let ws_opts = |cwd: PathBuf| {
                    let mut o = opts(cwd, true);
                    o.no_user_plugins = false;
                    o
                };
                let mgr = HostManager::new();
                let s1 = mgr.create_session(ws_opts(d1.path().to_path_buf())).await.unwrap();
                let s2 = mgr.create_session(ws_opts(d1.path().to_path_buf())).await.unwrap();
                assert!(!s1.host.workspace.is_trusted() && !s2.host.workspace.is_trusted());

                // Host::answer_trust on one session synchronizes sibling sessions + workspace override.
                s1.host.answer_trust(crate::TrustChoice::Trust).await.unwrap();
                assert!(s1.host.workspace.is_trusted());
                assert!(s2.host.workspace.is_trusted());
                assert_eq!(mgr.workspaces().trusted_override(&s1.workspace), Some(true));

                // Persistence failure leaves trusted_override and live sessions unmodified.
                let state_dir = home.path().join("state");
                std::fs::create_dir_all(&state_dir).unwrap();
                let _ = std::fs::remove_file(state_dir.join("trust.json"));
                std::fs::write(state_dir.join("trust.json"), "{corrupt").unwrap();
                let err = mgr.set_workspace_trust(&s1.workspace, false, true).await;
                assert!(err.is_err());
                assert_eq!(mgr.workspaces().trusted_override(&s1.workspace), Some(true));
                assert!(s1.host.workspace.is_trusted());
                assert!(s2.host.workspace.is_trusted());

                mgr.shutdown_all().await;
            })
            .await;
    }

    #[tokio::test]
    async fn shutdown_all_report_drains_closing_queue_concurrently_and_shares_in_flight_report() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let d2 = TempDir::new();
                let d3 = TempDir::new();
                let mgr = HostManager::new();
                let s1 = mgr.create_session(opts(d1.path().to_path_buf(), true)).await.unwrap();
                let s2 = mgr.create_session(opts(d2.path().to_path_buf(), true)).await.unwrap();
                let s3 = mgr.create_session(opts(d3.path().to_path_buf(), true)).await.unwrap();

                // Block s1 inside begin_close retry loop AND block active s2 simultaneously.
                let (e1_tx, e1_rx) = tokio::sync::oneshot::channel();
                let (r1_tx, r1_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s1.host.lua(), move || {
                    let _ = e1_tx.send(());
                    let _ = r1_rx.blocking_recv();
                })
                .unwrap();
                e1_rx.await.unwrap();

                let (e2_tx, e2_rx) = tokio::sync::oneshot::channel();
                let (r2_tx, r2_rx) = tokio::sync::oneshot::channel();
                mare_binding::blocking::spawn(s2.host.lua(), move || {
                    let _ = e2_tx.send(());
                    let _ = r2_rx.blocking_recv();
                })
                .unwrap();
                e2_rx.await.unwrap();

                let s1_id = s1.session_id.clone();
                let s2_id = s2.session_id.clone();
                let s3_id = s3.session_id.clone();
                drop(s1);
                drop(s2);
                drop(s3);

                let (first_tx, first_rx) = tokio::sync::oneshot::channel();
                mgr.begin_close(&s1_id, true, move |res| {
                    let _ = first_tx.send(res);
                })
                .unwrap();
                assert!(first_rx.await.unwrap().is_err());
                assert!(mgr.is_closing(&s1_id));

                // Concurrent shutdown_all_report callers both receive the identical aggregated report
                // covering active (s2, s3) AND closing-queue (s1) sessions.
                let (rep_a, rep_b) = tokio::join!(mgr.shutdown_all_report(), mgr.shutdown_all_report());
                assert_eq!(rep_a, rep_b);
                assert_eq!(rep_a.sessions.len(), 3);
                assert!(rep_a.stop_unconfirmed());
                let e1 =
                    rep_a.sessions.iter().find(|e| e.session_id == s1_id).expect("closing session s1 must be reported");
                let e2 =
                    rep_a.sessions.iter().find(|e| e.session_id == s2_id).expect("active session s2 must be reported");
                let e3 =
                    rep_a.sessions.iter().find(|e| e.session_id == s3_id).expect("idle session s3 must be reported");
                assert!(e1.report.stop_unconfirmed());
                assert!(e1.report.unconfirmed_tasks.contains(&"blocking_scope"));
                assert!(e2.report.stop_unconfirmed());
                assert!(!e3.report.stop_unconfirmed());
                assert!(mgr.is_empty());
                assert!(!mgr.is_closing(&s1_id));
                assert!(mgr.workspaces().is_empty());

                let _ = r1_tx.send(());
                let _ = r2_tx.send(());
            })
            .await;
    }

    #[tokio::test]
    async fn persisted_session_with_sandbox_mode_downgrades_when_resumed_after_trust_revocation() {
        let _home = HomeGuard::enter();
        tokio::task::LocalSet::new()
            .run_until(async {
                let d1 = TempDir::new();
                let write_target = d1.path().join("probe.txt");
                let persisted_opts = |trusted: bool, resume_path: Option<&str>| {
                    let mut args = serde_json::json!({ "no_session": false });
                    if let Some(path) = resume_path {
                        args["resume"] = serde_json::Value::String(path.to_string());
                    }
                    HostOptions {
                        cwd: d1.path().to_path_buf(),
                        mode: Mode::Print,
                        config: serde_json::json!({
                            "model": "faux/echo",
                            "shutdown_grace_ms": 50,
                            "plugins": {
                                "permissions": { "preset": "auto" },
                                "provider-faux": { "script_json": r#"[{"text":"saved"}]"# }
                            }
                        }),
                        load_init: true,
                        project_trusted: trusted,
                        args,
                        no_user_plugins: false,
                    }
                };

                let sandbox_level = |host: &Host| -> String {
                    host.lua().load("return mare.proc.sandbox.current().level").eval().unwrap()
                };
                let can_write = |host: &Host| -> bool {
                    host.lua()
                        .load(format!("return mare.proc.sandbox.check('write', {:?})", write_target.to_string_lossy()))
                        .eval()
                        .unwrap()
                };

                let mgr = HostManager::new();
                let s1 = mgr.create_session(persisted_opts(true, None)).await.unwrap();
                let sid1 = s1.session_id.clone();
                let ws_id = s1.workspace.clone();
                assert_eq!(sandbox_level(&s1.host), "workspace-write");
                assert!(can_write(&s1.host));

                // Persist the session, explicitly write a `sandbox/mode: workspace-write` record
                // via the session service, and confirm it landed on disk before revoking trust.
                s1.host.prompt("persist-sandbox", serde_json::json!({})).await.unwrap();
                {
                    let lua = s1.host.lua();
                    let sess_tbl = s1.host.service_table("session").unwrap();
                    lua.globals().set("S_TRUST_TEST", sess_tbl).unwrap();
                    lua.load("assert(S_TRUST_TEST:set_sandbox_mode('workspace-write'))").exec().unwrap();
                }
                let path1 = host_session_info_field(&s1.host, "path").await.expect("persisted path1");
                let contents = std::fs::read_to_string(&path1).unwrap();
                assert!(contents.contains("sandbox/mode"), "persisted session must record sandbox/mode");

                // Close s1, keep an active anchor session on the same workspace to revoke trust
                // runtime-wide, then resume the persisted session even if caller opts pass trusted=true.
                drop(s1);
                let _ = mgr.close_session(&sid1).await.unwrap();
                let _s_anchor = mgr.create_session(persisted_opts(true, None)).await.unwrap();
                assert!(mgr.set_workspace_trust(&ws_id, false, true).await.unwrap());

                let resumed = mgr.load_session(Some(&sid1), persisted_opts(true, Some(&path1))).await.unwrap();
                assert!(!resumed.host.workspace.is_trusted());
                assert_eq!(
                    sandbox_level(&resumed.host),
                    "read-only",
                    "untrusted resume must override persisted sandbox/mode down to read-only"
                );
                assert!(!can_write(&resumed.host), "untrusted resumed sandbox must deny workspace writes");

                // Verify workspace trust lookup also reflects false.
                assert!(!mgr.workspaces().get(&ws_id).unwrap().trusted);

                mgr.shutdown_all().await;
            })
            .await;
    }
}
