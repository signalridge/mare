//! Inner session operations: create, load, fork, close and shutdown of runtimes, without receipts.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use mlua::Value;
use serde_json::Value as J;
use tokio::sync::watch;

use super::close_retry::close_with_retry;
use super::host_methods::{host_call_service_json, host_session_info_field};
use super::runtime::{
    ClosingEntry, ClosingGuard, LoadGuard, LoadTracker, LoadingGuard, ManagerShutdownReport, SessionError,
    SessionRuntime, SessionShutdownEntry, abort_and_shutdown, abort_and_shutdown_inner, detach_runtime_host,
    teardown_closed_host_lua, unconfirmed_shutdown_report,
};
use super::{DEFAULT_CLOSE_MAX_RETRIES, DEFAULT_CLOSE_RETRY_BACKOFF, SessionOrchestrator};
use crate::frontend::SESSION_SERVICE;
use crate::{Host, HostOptions, ShutdownReport, WorkspaceId};

impl SessionOrchestrator {
    /// Create and register a new session without unloading any existing sessions.
    pub async fn create_session(&self, opts: HostOptions) -> Result<Rc<SessionRuntime>, SessionError> {
        self.create_session_inner(opts, None).await
    }

    async fn create_session_inner(
        &self,
        opts: HostOptions,
        fork_images: Option<HashMap<String, String>>,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        let _load_guard = LoadGuard::acquire(&self.load_tracker);
        let opts = self.prepare_opts(opts);
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let target_orch = self.is_multi().then(|| self.self_weak.upgrade()).flatten();
        let host = Host::new_with_fork_images_and_web(opts, fork_images, self.web.clone(), target_orch)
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
            Some(LoadingGuard { orch: Rc::downgrade(self), sid: Some(sid.to_string()) })
        } else {
            None
        };
        let opts = self.prepare_opts(opts);
        let ephemeral = opts.args.get("no_session").and_then(|v| v.as_bool()) == Some(true);
        let target_orch = self.is_multi().then(|| self.self_weak.upgrade()).flatten();
        let host = Host::new_with_web_deferred_and_orchestrator(opts, self.web.clone(), target_orch)
            .await
            .map_err(SessionError::HostFailed)?;
        before_ready(Arc::clone(&host)).await;
        host.emit_app_ready().await;
        if let Some(err) = host_session_info_field(&host, "resume_error").await {
            let code = host_session_info_field(&host, "resume_error_code").await;
            host.shutdown().await;
            return Err(SessionError::ResumeFailed { code, message: err });
        }
        self.register_host_inner(host, session_id, ephemeral, guard.as_mut(), self.is_multi()).await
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
        let has_prepare_fork = source
            .host
            .service_table(SESSION_SERVICE)
            .and_then(|svc| svc.get::<Value>("prepare_fork").ok())
            .is_some_and(|v| !v.is_nil());
        if !has_prepare_fork {
            return Err(SessionError::Unavailable("session provider does not implement prepare_fork".into()));
        }
        #[derive(serde::Deserialize)]
        struct PrepareForkResult {
            path: Option<String>,
            images: Option<HashMap<String, String>>,
        }
        let prep = host_call_service_json(&source.host, SESSION_SERVICE, "prepare_fork", vec![])
            .await
            .map_err(|e| SessionError::HostFailed(anyhow::anyhow!("{e}")))?;
        let (path, fork_images) = match prep {
            J::Null => (None, None),
            other => {
                let parsed: PrepareForkResult = serde_json::from_value(other).map_err(|e| {
                    SessionError::HostFailed(anyhow::anyhow!("session.prepare_fork returned unexpected value: {e}"))
                })?;
                let path = parsed.path.filter(|s| !s.is_empty());
                let images = parsed.images.filter(|m| !m.is_empty());
                (path, images)
            }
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
        self.close_session_inner(session_id, false).await
    }

    pub(super) async fn close_session_inner(
        self: &Rc<Self>,
        session_id: &str,
        defer_lua_teardown: bool,
    ) -> Result<ShutdownReport, SessionError> {
        let runtime = self.remove_for_close(session_id)?;
        let (done_tx, _) = watch::channel(false);
        let latest_report = Rc::new(RefCell::new(None));
        self.closing.borrow_mut().insert(
            session_id.to_string(),
            ClosingEntry { done: done_tx.clone(), handle: None, latest_report: Rc::clone(&latest_report) },
        );
        let _closing_guard = ClosingGuard { orch: Rc::downgrade(self), sid: session_id.to_string(), done: done_tx };
        let host = detach_runtime_host(runtime);
        let report = abort_and_shutdown_inner(&host, !defer_lua_teardown).await;
        if defer_lua_teardown {
            let teardown_host = Arc::clone(&host);
            tokio::task::spawn_local(async move {
                teardown_closed_host_lua(&teardown_host);
            });
        }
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
            let _closing_guard = ClosingGuard { orch: weak, sid: sid.clone(), done: guard_done };
            let abort_timed_out = tokio::time::timeout(host.shutdown_grace(), host.abort()).await.is_err();
            let retry_sid = sid.clone();
            let outcome = close_with_retry(
                retry_until_confirmed,
                DEFAULT_CLOSE_MAX_RETRIES,
                DEFAULT_CLOSE_RETRY_BACKOFF,
                shutdown_cancel,
                || {
                    let host = host.clone();
                    let sid = retry_sid.clone();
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
            teardown_closed_host_lua(&host);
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
            self.reserved.borrow_mut().retain(|_, owner| *owner != rt.host.instance_id);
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
    /// [`ManagerShutdownReport`]. Concurrent callers share the in-flight shutdown report.
    pub async fn shutdown_all_report(&self) -> ManagerShutdownReport {
        self.shutdown_all_report_inner(true).await
    }

    /// Shut down every active session runtime without calling `host.abort()` (preserving queued
    /// durable inputs across clean EOF/disconnect).
    pub async fn shutdown_all_no_abort(&self) -> ManagerShutdownReport {
        self.shutdown_all_report_inner(false).await
    }

    async fn shutdown_all_report_inner(&self, abort_first: bool) -> ManagerShutdownReport {
        async fn await_report(mut rx: watch::Receiver<Option<ManagerShutdownReport>>) -> ManagerShutdownReport {
            if let Some(report) = rx.borrow_and_update().clone() {
                return report;
            }
            while rx.changed().await.is_ok() {
                if let Some(report) = rx.borrow().clone() {
                    return report;
                }
            }
            ManagerShutdownReport {
                sessions: vec![SessionShutdownEntry {
                    session_id: String::new(),
                    report: unconfirmed_shutdown_report("shutdown_aggregator_dropped"),
                }],
            }
        }

        let in_flight = self.in_flight_shutdown.borrow().clone();
        if let Some(rx) = in_flight {
            return await_report(rx).await;
        }
        let (tx, rx) = watch::channel(None);
        *self.in_flight_shutdown.borrow_mut() = Some(rx.clone());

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
                if abort_first {
                    abort_and_shutdown(&host).await
                } else {
                    let report = host.shutdown_report().await;
                    teardown_closed_host_lua(&host);
                    report
                }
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

        struct AggregatorGuard {
            tx: Option<watch::Sender<Option<ManagerShutdownReport>>>,
            session_ids: Vec<String>,
            load_tracker: Rc<LoadTracker>,
        }
        impl Drop for AggregatorGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.tx.take() {
                    let mut sessions: Vec<SessionShutdownEntry> = self
                        .session_ids
                        .drain(..)
                        .map(|session_id| SessionShutdownEntry {
                            session_id,
                            report: unconfirmed_shutdown_report("shutdown_aggregator_dropped"),
                        })
                        .collect();
                    if sessions.is_empty() && self.load_tracker.count.get() > 0 {
                        sessions.push(SessionShutdownEntry {
                            session_id: String::new(),
                            report: unconfirmed_shutdown_report("shutdown_aggregator_dropped"),
                        });
                    }
                    tx.send_replace(Some(ManagerShutdownReport { sessions }));
                }
            }
        }

        let session_ids = tasks.iter().map(|(id, _)| id.clone()).collect();
        let load_tracker = Rc::clone(&self.load_tracker);
        let mut guard = AggregatorGuard { tx: Some(tx), session_ids, load_tracker: Rc::clone(&load_tracker) };
        tokio::task::spawn_local(async move {
            let mut sessions = Vec::with_capacity(tasks.len());
            for (session_id, task) in tasks {
                let report = match task.await {
                    Ok(report) => report,
                    Err(_) => unconfirmed_shutdown_report("shutdown_task_failed"),
                };
                sessions.push(SessionShutdownEntry { session_id, report });
            }

            while load_tracker.count.get() > 0 {
                load_tracker.done.notified().await;
            }

            let report = ManagerShutdownReport { sessions };
            if let Some(tx) = guard.tx.take() {
                tx.send_replace(Some(report));
            }
        });

        await_report(rx).await
    }

    /// Cancel and shut down every active session runtime concurrently and await all in-flight closes.
    pub async fn shutdown_all(&self) {
        let _ = self.shutdown_all_report().await;
    }
}
