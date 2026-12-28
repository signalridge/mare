//! Multi-session host manager facade over [`SessionOrchestrator`].
//!
//! Each live session owns an isolated [`SessionRuntime`] backed by its own `Arc<Host>` (Lua VM,
//! `Kernel`, `EventLog`, `AnswererSlot`, `InboundHeld`, `SessionPromptReceipts`), all running on
//! `HostManager`'s single-threaded Tokio `LocalSet`.

use std::collections::HashSet;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use crate::session_orchestrator::SessionOrchestrator;
pub use crate::session_orchestrator::{
    CloseRetryOutcome, DEFAULT_CLOSE_MAX_RETRIES, DEFAULT_CLOSE_RETRY_BACKOFF, ManagerShutdownReport, SessionError,
    SessionRuntime, SessionShutdownEntry, close_until_confirmed, close_with_retry,
};
use crate::{Host, HostOptions, ShutdownReport, WebRegistry, WorkspaceId, WorkspaceRegistry};

/// Process-level session manager running on the single-threaded Tokio `LocalSet`.
pub struct HostManager {
    orchestrator: Rc<SessionOrchestrator>,
}

impl Default for HostManager {
    fn default() -> Self {
        Self { orchestrator: SessionOrchestrator::new_multi() }
    }
}

impl HostManager {
    /// Create a multi-runtime [`HostManager`] backed by a [`crate::Capacity::Multi`] orchestrator.
    pub fn new() -> Rc<Self> {
        Rc::new(Self { orchestrator: SessionOrchestrator::new_multi() })
    }

    /// Create a single-host [`HostManager`] with its own [`crate::Capacity::Single`]
    /// orchestrator (used by attached single-host RPC so multiple `from_host` runtimes sharing one
    /// `Host` never collide while keeping the host itself `Single`).
    pub fn new_single(host: &Arc<Host>) -> Rc<Self> {
        let orchestrator =
            host.orchestrator().filter(|o| !o.is_multi()).unwrap_or_else(|| SessionOrchestrator::new_single(host));
        host.set_orchestrator(orchestrator.clone());
        Rc::new(Self { orchestrator })
    }

    /// Underlying [`SessionOrchestrator`] owning runtime set, receipts, and lifecycle orchestration.
    pub fn orchestrator(&self) -> &Rc<SessionOrchestrator> {
        &self.orchestrator
    }

    /// Register a callback invoked synchronously whenever an active [`Host`] transitions in-place
    /// (`session/changed`) to a new `session_id`. Returns a handle for [`Self::remove_session_rekey`].
    pub fn on_session_rekey(&self, hook: impl Fn(&str, &str, &Rc<SessionRuntime>) + 'static) -> u64 {
        self.orchestrator.on_session_rekey(hook)
    }

    /// Remove a previously registered session rekey callback by handle id.
    pub fn remove_session_rekey(&self, id: u64) {
        self.orchestrator.remove_session_rekey(id);
    }

    /// Number of currently registered session rekey callbacks.
    pub fn rekey_hook_count(&self) -> usize {
        self.orchestrator.rekey_hook_count()
    }

    /// Host-wide HTTP/WebSocket route and asset registry.
    pub fn web(&self) -> &Rc<WebRegistry> {
        self.orchestrator.web()
    }

    pub fn is_shutting_down(&self) -> bool {
        self.orchestrator.is_shutting_down()
    }

    /// Registry indexing loaded sessions by canonical [`WorkspaceId`].
    pub fn workspaces(&self) -> &WorkspaceRegistry {
        self.orchestrator.workspaces()
    }

    /// Look up an active session runtime, returning [`SessionError::NotLoaded`] or
    /// [`SessionError::Closing`] when absent.
    pub fn session(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        self.orchestrator.session(session_id)
    }

    pub fn is_closing(&self, session_id: &str) -> bool {
        self.orchestrator.is_closing(session_id)
    }

    pub fn is_loading(&self, session_id: &str) -> bool {
        self.orchestrator.is_loading(session_id)
    }

    pub fn len(&self) -> usize {
        self.orchestrator.len()
    }

    pub fn is_empty(&self) -> bool {
        self.orchestrator.is_empty()
    }

    pub fn active_ids(&self) -> Vec<String> {
        self.orchestrator.active_ids()
    }

    pub fn for_each_session(&self, f: impl FnMut(&Rc<SessionRuntime>)) {
        self.orchestrator.for_each_session(f);
    }

    pub fn active_and_closing_ids(&self) -> HashSet<String> {
        self.orchestrator.active_and_closing_ids()
    }

    /// Wait until any in-flight unload for `session_id` finishes.
    pub async fn wait_closing(&self, session_id: &str) {
        self.orchestrator.wait_closing(session_id).await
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
        self.orchestrator.register_host(host, expected_session_id, ephemeral).await
    }

    /// Register an already-started `Host` while explicitly preserving its existing orchestrator
    /// capacity (`Single` for attached RPC).
    pub async fn register_host_keeping_capacity(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.orchestrator.register_host_keeping_capacity(host, expected_session_id, ephemeral).await
    }

    /// Create and register a new session without unloading any existing sessions.
    pub async fn create_session(&self, opts: HostOptions) -> Result<Rc<SessionRuntime>, SessionError> {
        self.orchestrator.create_session(opts).await
    }

    /// Load/resume a session without unloading any existing sessions, holding a concurrency
    /// reservation on `session_id` across `Host::new(opts).await`.
    pub async fn load_session(
        self: &Rc<Self>,
        session_id: Option<&str>,
        opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.orchestrator.load_session(session_id, opts).await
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
        self.orchestrator.load_session_with_before_ready(session_id, opts, before_ready).await
    }

    /// Fork an already-loaded session into a new independent [`SessionRuntime`] without unloading
    /// or mutating the source session.
    pub async fn fork_session(
        &self,
        source_session_id: &str,
        new_opts: HostOptions,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.orchestrator.fork_session(source_session_id, new_opts).await
    }

    /// Update trust on canonical `workspace_id`, propagating runtime policy to all active sessions
    /// attached to it and optionally persisting the decision to disk.
    pub async fn set_workspace_trust(
        &self,
        workspace_id: &WorkspaceId,
        trusted: bool,
        persist: bool,
    ) -> Result<bool, SessionError> {
        self.orchestrator.set_workspace_trust(workspace_id, trusted, persist).await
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
        self.orchestrator.set_workspace_trust_for_session(session_id, workspace_id, trusted, persist).await
    }

    /// Close only `session_id` synchronously (waits for `abort` + `shutdown_report`), keeping the
    /// session marked `closing` for the full `.await` duration.
    pub async fn close_session(self: &Rc<Self>, session_id: &str) -> Result<ShutdownReport, SessionError> {
        self.orchestrator.close_session(session_id).await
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
        self.orchestrator.begin_close(session_id, retry_until_confirmed, on_first_attempt)
    }

    /// Cancel and concurrently drain every active and in-flight closing session runtime, wait for
    /// any in-flight `Host::new` loads to roll back, and return the aggregated quiescent
    /// [`ManagerShutdownReport`]. Concurrent callers share the in-flight shutdown report.
    pub async fn shutdown_all_report(&self) -> ManagerShutdownReport {
        self.orchestrator.shutdown_all_report().await
    }

    /// Shut down every active session runtime without calling `host.abort()` (preserving queued
    /// durable inputs across clean EOF/disconnect).
    pub async fn shutdown_all_no_abort(&self) -> ManagerShutdownReport {
        self.orchestrator.shutdown_all_no_abort().await
    }

    /// Cancel and shut down every active session runtime concurrently and await all in-flight closes.
    pub async fn shutdown_all(&self) {
        self.orchestrator.shutdown_all().await
    }
}

impl crate::RuntimeSet for HostManager {
    fn reserve(&self, host: &Arc<Host>, session_id: &str) -> Result<(), SessionError> {
        self.orchestrator.reserve(host, session_id)
    }

    fn rekey(&self, host: &Arc<Host>, new_sid: &str) -> Result<(), SessionError> {
        self.orchestrator.rekey(host, new_sid)
    }

    fn release(&self, host: &Arc<Host>, session_id: &str) {
        self.orchestrator.release(host, session_id)
    }

    fn list(&self, local_session_id: Option<&str>) -> Vec<crate::LoadedSessionEntry> {
        self.orchestrator.list(local_session_id)
    }
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
