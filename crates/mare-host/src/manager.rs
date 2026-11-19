//! Multi-session host manager and per-session runtime (`BD11a`, `SPEC §5.13.1`).
//!
//! Each live session owns an isolated [`SessionRuntime`] backed by its own `Arc<Host>` (Lua VM,
//! `Kernel`, `EventLog`, `AnswererSlot`, `InboundHeld`, `SessionPromptReceipts`), all running on
//! `HostManager`'s single-threaded Tokio `LocalSet`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{MultiValue, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{Host, HostOptions, ShutdownReport, WorkspaceId};

type ConfigTask = Box<dyn FnOnce(Arc<Host>) -> Pin<Box<dyn Future<Output = ()>>>>;

/// Errors returned by [`HostManager`] session lifecycle and lookup operations.
#[derive(Debug)]
pub enum SessionError {
    NotLoaded(String),
    Closing(String),
    AlreadyLoaded(String),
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
            Self::AlreadyLoaded(_) => "session_already_loaded",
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
            Self::AlreadyLoaded(id) => write!(f, "session is already active: {id}"),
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
        let cfg_host = host.clone();
        // Serialize config mutations per session in receive order without blocking other sessions.
        tokio::task::spawn_local(async move {
            while let Some(task) = config_rx.recv().await {
                cfg_host.kernel.reload_barrier().await;
                task(cfg_host.clone()).await;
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
    done: watch::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

/// Process-level multi-session manager running on the single-threaded Tokio `LocalSet`.
pub struct HostManager {
    sessions: RefCell<HashMap<String, Rc<SessionRuntime>>>,
    closing: RefCell<HashMap<String, ClosingEntry>>,
}

impl Default for HostManager {
    fn default() -> Self {
        Self::new_inner()
    }
}

impl HostManager {
    fn new_inner() -> Self {
        Self { sessions: RefCell::new(HashMap::new()), closing: RefCell::new(HashMap::new()) }
    }

    pub fn new() -> Rc<Self> {
        Rc::new(Self::new_inner())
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
        let rx = self.closing.borrow().get(session_id).map(|entry| entry.done.subscribe());
        if let Some(mut rx) = rx {
            let _ = rx.changed().await;
        }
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
                id
            }
            (None, None) => {
                host.shutdown().await;
                return Err(SessionError::MissingSessionId);
            }
        };

        if self.sessions.borrow().contains_key(&session_id) {
            host.shutdown().await;
            return Err(SessionError::AlreadyLoaded(session_id));
        }
        if self.closing.borrow().contains_key(&session_id) {
            host.shutdown().await;
            return Err(SessionError::Closing(session_id));
        }

        let runtime = Rc::new(SessionRuntime::new(session_id.clone(), ephemeral, host));
        self.sessions.borrow_mut().insert(session_id, Rc::clone(&runtime));
        Ok(runtime)
    }

    /// Create and register a new session without unloading any existing sessions.
    pub async fn create_session(&self, opts: HostOptions) -> Result<Rc<SessionRuntime>, SessionError> {
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new(opts).await.map_err(SessionError::HostFailed)?;
        self.register_host(host, None, ephemeral).await
    }

    /// Load/resume a session without unloading any existing sessions.
    pub async fn load_session(
        &self,
        session_id: Option<&str>,
        opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if let Some(sid) = session_id {
            if self.sessions.borrow().contains_key(sid) {
                return Err(SessionError::AlreadyLoaded(sid.to_string()));
            }
            if self.closing.borrow().contains_key(sid) {
                return Err(SessionError::Closing(sid.to_string()));
            }
        }
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let host = Host::new(opts).await.map_err(SessionError::HostFailed)?;
        self.register_host(host, session_id, ephemeral).await
    }

    /// Fork an already-loaded session into a new independent [`SessionRuntime`] without unloading
    /// or mutating the source session.
    pub async fn fork_session(
        &self,
        source_session_id: &str,
        mut new_opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        let source = self.session(source_session_id)?;
        let path = host_session_path(&source.host).await.ok_or_else(|| {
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

    /// Close only `session_id` synchronously (waits for `abort` + `shutdown_report`).
    pub async fn close_session(&self, session_id: &str) -> Result<ShutdownReport, SessionError> {
        let runtime = self.remove_for_close(session_id)?;
        runtime.cancel.cancel();
        let _ = runtime.host.abort().await;
        Ok(runtime.host.shutdown_report().await)
    }

    /// Begin closing `session_id` in the background, keeping its id marked `closing` until
    /// shutdown finishes (or confirms stop when `retry_until_confirmed` is true).
    pub fn begin_close<F>(
        self: &Rc<Self>,
        session_id: &str,
        retry_until_confirmed: bool,
        on_first_attempt: F,
    ) -> Result<(), SessionError>
    where
        F: FnOnce(Result<(), String>) + 'static,
    {
        let runtime = self.remove_for_close(session_id)?;
        runtime.cancel.cancel();
        let (done_tx, _) = watch::channel(());
        let done_tx_task = done_tx.clone();
        let weak = Rc::downgrade(self);
        let sid = session_id.to_string();
        let handle = tokio::task::spawn_local(async move {
            let _ = runtime.host.abort().await;
            close_with_retry(
                retry_until_confirmed,
                || {
                    let host = runtime.host.clone();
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
                || {
                    if let Some(mgr) = weak.upgrade() {
                        mgr.closing.borrow_mut().remove(&sid);
                    }
                    let _ = done_tx_task.send(());
                },
            )
            .await;
        });
        self.closing.borrow_mut().insert(session_id.to_string(), ClosingEntry { done: done_tx, handle });
        Ok(())
    }

    fn remove_for_close(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        if let Some(rt) = self.sessions.borrow_mut().remove(session_id) {
            return Ok(rt);
        }
        if self.closing.borrow().contains_key(session_id) {
            return Err(SessionError::Closing(session_id.to_string()));
        }
        Err(SessionError::NotLoaded(session_id.to_string()))
    }

    /// Cancel and shut down every active session runtime and await all in-flight closes.
    pub async fn shutdown_all(&self) {
        let active: Vec<(String, Rc<SessionRuntime>)> = self.sessions.borrow_mut().drain().collect();
        for (_, runtime) in active {
            runtime.cancel.cancel();
            let _ = runtime.host.abort().await;
            runtime.host.shutdown().await;
        }
        let closing: Vec<(String, ClosingEntry)> = self.closing.borrow_mut().drain().collect();
        for (_, entry) in closing {
            let _ = entry.handle.await;
            let _ = entry.done.send(());
        }
    }
}

/// Close a session until its stop is confirmed, answering once after the first attempt and
/// firing `done` only when done retrying.
pub async fn close_until_confirmed<F, Fut>(attempt: F, answer: impl FnOnce(Result<(), String>), done: impl FnOnce())
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    close_with_retry(true, attempt, answer, done).await;
}

/// Close a session with optional retry until `attempt` confirms (`Ok(())`), invoking `answer`
/// after the first attempt and `done` after completion.
pub async fn close_with_retry<F, Fut>(
    retry_until_confirmed: bool,
    mut attempt: F,
    answer: impl FnOnce(Result<(), String>),
    done: impl FnOnce(),
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let first = attempt().await;
    let confirmed = first.is_ok();
    answer(first);
    if retry_until_confirmed && !confirmed {
        while attempt().await.is_err() {}
    }
    done();
}

async fn host_session_id(host: &Host) -> Option<String> {
    if let Ok(mv) = host.call_service("session", "info", MultiValue::new()).await
        && let Some(Value::Table(t)) = mv.into_iter().next()
        && let Ok(Some(id)) = t.get::<Option<String>>("id")
        && !id.is_empty()
    {
        return Some(id);
    }
    host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty())
}

async fn host_session_path(host: &Host) -> Option<String> {
    let mv = host.call_service("session", "info", MultiValue::new()).await.ok()?;
    let Value::Table(t) = mv.into_iter().next()? else { return None };
    t.get::<Option<String>>("path").ok().flatten().filter(|s| !s.is_empty())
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

                let _ = release_tx.send(());
                let first_res = done_rx.await.unwrap();
                // Even if first attempt hit unconfirmed or confirmed, wait_closing settles once closing clears.
                let _ = first_res;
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
}
