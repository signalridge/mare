//! Caller identity, orchestrator errors and the frontend extension hooks ([`OrchestratorExt`]).

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use super::host_methods::resolve_selector_via_list;
use super::runtime::{SessionError, SessionRuntime};
use crate::frontend::SESSION_SERVICE;
use crate::{Host, HostOptions};

/// Caller metadata passed to [`SessionOrchestrator`](super::SessionOrchestrator) operations.
///
/// The orchestrator never inspects connection ownership (`is_owner`) or plugin [`mare_kernel::Origin`];
/// permission predicates are evaluated at dispatch time and supplied here.
#[derive(Clone, Debug)]
pub struct OrchestratorCaller {
    /// Scope key isolating `request_id` receipts between callers (e.g. `"primary"` or `"peer:<id>"`).
    pub(super) receipt_scope: String,
    /// Optional kernel export ctx id for mapping back to an RPC connection in [`OrchestratorExt`].
    pub(super) ctx_id: Option<u64>,
    /// Optional direct connection id fallback when a wire connection has not allocated a ctx on
    /// `anchor` yet; `None` for in-process Lua callers.
    pub(super) conn_id: Option<crate::ConnId>,
    /// Whether the caller is permitted unrestricted cross-project session operations
    /// (derived strictly from owner identity via [`OrchestratorCaller::from_access`]).
    pub(super) unrestricted: bool,
    /// Whether selector ambiguity / archived error messages may include session details.
    pub(super) may_list: bool,
    /// Whether the caller may resolve or load sessions by direct filesystem path.
    pub(super) allow_path: bool,
}

/// Structured transport-level caller identity resolved by an [`OrchestratorExt`] for an active
/// kernel export caller context id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerIdentity {
    pub conn_id: Option<crate::ConnId>,
    pub is_owner: bool,
    pub receipt_scope: String,
}

impl OrchestratorCaller {
    /// Host-internal / in-process caller with full local access and no RPC connection.
    pub fn host() -> Self {
        Self {
            receipt_scope: "primary".to_owned(),
            ctx_id: None,
            conn_id: None,
            unrestricted: true,
            may_list: true,
            allow_path: true,
        }
    }

    /// Single constructor for caller capabilities. Only owner callers (`is_owner == true`) are
    /// unrestricted across projects, permitted to load sessions by direct filesystem path, or
    /// allowed to restore presets/sandboxes above the current host ceiling; granting
    /// `session.update` to a peer never escalates confinement or path access.
    pub fn from_access(
        host: &Host,
        ctx_id: Option<u64>,
        conn_id: Option<crate::ConnId>,
        is_owner: bool,
        receipt_scope: String,
    ) -> Self {
        let may_list = is_owner || host.kernel.permitted_for_caller(ctx_id, SESSION_SERVICE, "list");
        Self { receipt_scope, ctx_id, conn_id, unrestricted: is_owner, may_list, allow_path: is_owner }
    }

    pub fn receipt_scope(&self) -> &str {
        &self.receipt_scope
    }

    pub fn ctx_id(&self) -> Option<u64> {
        self.ctx_id
    }

    pub fn conn_id(&self) -> Option<crate::ConnId> {
        self.conn_id
    }

    pub fn may_list(&self) -> bool {
        self.may_list
    }

    pub fn allow_path(&self) -> bool {
        self.allow_path
    }
}

/// Coded error returned by [`SessionOrchestrator`](super::SessionOrchestrator) lifecycle operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrchestratorError {
    pub code: String,
    pub message: String,
}

impl OrchestratorError {
    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }

    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::coded("invalid_arguments", message)
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self::coded("denied", message)
    }

    pub fn unknown_session(message: impl Into<String>) -> Self {
        Self::coded("unknown_session", message)
    }

    pub fn stale_session(message: impl Into<String>) -> Self {
        Self::coded("stale_session", message)
    }

    pub fn request_id_conflict(message: impl Into<String>) -> Self {
        Self::coded("request_id_conflict", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::coded("internal", message)
    }

    pub fn from_session_error(err: SessionError) -> Self {
        match err {
            SessionError::NotLoaded(sid) => Self::unknown_session(format!("unknown session: {sid}")),
            SessionError::Closing(sid) => Self::coded("busy", format!("session is closing: {sid}")),
            SessionError::Loading(sid) => Self::coded("busy", format!("session is already loading: {sid}")),
            SessionError::AlreadyLoaded(sid) => {
                Self::coded("session_already_loaded", format!("session is already active: {sid}"))
            }
            SessionError::ShuttingDown => Self::coded("unavailable", "host manager is shutting down"),
            SessionError::Unavailable(msg) => Self::coded("unavailable", msg),
            SessionError::ResumeFailed { code, message } => {
                let code = match code.as_deref() {
                    Some("cancelled") => "cancelled",
                    Some("session.unknown_item") => "session.unknown_item",
                    _ => "invalid_arguments",
                };
                Self::coded(code, message)
            }
            SessionError::WorkspaceMismatch { session_id, workspace } => {
                Self::denied(format!("session `{session_id}` is not attached to workspace `{workspace}`"))
            }
            other => Self::internal(other.to_string()),
        }
    }
}

impl std::fmt::Display for OrchestratorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for OrchestratorError {}

/// Frontend / transport extension hooks for [`SessionOrchestrator`](super::SessionOrchestrator).
///
/// Implemented in `mare-cli` (`rpc/session_ext.rs`) so connection state, capability bindings,
/// runtime defaults, and `session.list` selector resolution stay out of `mare-host`.
pub trait OrchestratorExt {
    /// Clone clean [`HostOptions`] for a newly created, loaded, or forked session.
    fn clean_opts(
        &self,
        cwd_override: Option<&str>,
        no_session_override: Option<bool>,
    ) -> Result<HostOptions, OrchestratorError>;

    /// Hook invoked on a newly loaded [`Host`] immediately before `app/ready` so UI/capability
    /// bridges are wired before startup restore listeners inspect `mare.ui.connected()`.
    fn before_ready(
        &self,
        _caller: &OrchestratorCaller,
        _pre_sid: Option<String>,
        _host: Arc<Host>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(async {})
    }

    /// Clean up any per-connection context bound in [`Self::before_ready`] if loading fails.
    fn rollback_before_ready(&self, _caller: &OrchestratorCaller, _sid: &str, _host: &Arc<Host>) {}

    /// Apply process-wide runtime defaults (e.g. default model / effort) to a newly created session.
    fn apply_defaults(&self, _rt: &Rc<SessionRuntime>) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(async {})
    }

    /// Notify frontend/transport that a session was opened or switched to.
    ///
    /// In-process Lua callers have no connection (`caller.ctx_id == None`); implementations must
    /// not perform per-connection subscription side-effects for them.
    fn opened(
        &self,
        _caller: &OrchestratorCaller,
        _rt: &Rc<SessionRuntime>,
        _make_default: bool,
        _subscribe: Option<bool>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(async {})
    }

    /// Notify frontend/transport that a session was closed.
    fn closed(&self, _session_id: &str) {}

    /// Return `true` when another active transport connection (excluding `caller.conn_id()`)
    /// holds an attachment, answerer lease, subscription, or pending approval on `session_id`/`host`.
    fn session_in_use_by_other_conn(&self, _caller: &OrchestratorCaller, _session_id: &str, _host: &Arc<Host>) -> bool {
        false
    }

    /// Map an active export caller context id on `host` back to its structured transport identity
    /// (`conn_id`, `is_owner`, and structured `receipt_scope`).
    fn caller_identity(&self, _host: &Arc<Host>, _ctx_id: u64) -> Option<CallerIdentity> {
        None
    }

    /// Map an active export caller context id on `host` back to its transport connection id.
    fn conn_id_for_ctx(&self, host: &Arc<Host>, ctx_id: u64) -> Option<crate::ConnId> {
        self.caller_identity(host, ctx_id).and_then(|id| id.conn_id)
    }

    /// Resolve a session selector (`session_id`, prefix, name, or path) to its `.jsonl` path.
    fn resolve_selector(
        &self,
        anchor: &Arc<Host>,
        _caller: &OrchestratorCaller,
        selector: &str,
        include_archived: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, OrchestratorError>>>> {
        let anchor = Arc::clone(anchor);
        let sel = selector.to_owned();
        Box::pin(async move { resolve_selector_via_list(&anchor, &sel, include_archived).await })
    }
}

/// Default no-op [`OrchestratorExt`] for standalone hosts without an attached RPC runtime.
pub struct NoopOrchestratorExt;

impl OrchestratorExt for NoopOrchestratorExt {
    fn clean_opts(
        &self,
        _cwd_override: Option<&str>,
        _no_session_override: Option<bool>,
    ) -> Result<HostOptions, OrchestratorError> {
        Err(OrchestratorError::coded("unavailable", "session options builder is not configured"))
    }
}

/// Composite [`OrchestratorExt`] dispatching across temporarily attached layers (newest first)
/// before falling back to the base extension.
pub(super) struct LayeredOrchestratorExt {
    pub(super) layers: Vec<Rc<dyn OrchestratorExt>>,
    pub(super) base: Rc<dyn OrchestratorExt>,
}

impl OrchestratorExt for LayeredOrchestratorExt {
    fn caller_identity(&self, host: &Arc<Host>, ctx_id: u64) -> Option<CallerIdentity> {
        for layer in &self.layers {
            if let Some(id) = layer.caller_identity(host, ctx_id) {
                return Some(id);
            }
        }
        self.base.caller_identity(host, ctx_id)
    }

    fn conn_id_for_ctx(&self, host: &Arc<Host>, ctx_id: u64) -> Option<crate::ConnId> {
        for layer in &self.layers {
            if let Some(id) = layer.conn_id_for_ctx(host, ctx_id) {
                return Some(id);
            }
        }
        self.base.conn_id_for_ctx(host, ctx_id)
    }

    fn clean_opts(
        &self,
        cwd_override: Option<&str>,
        no_session_override: Option<bool>,
    ) -> Result<HostOptions, OrchestratorError> {
        for layer in &self.layers {
            match layer.clean_opts(cwd_override, no_session_override) {
                Ok(opts) => return Ok(opts),
                Err(err) if err.code == "unavailable" => continue,
                Err(err) => return Err(err),
            }
        }
        self.base.clean_opts(cwd_override, no_session_override)
    }

    fn before_ready(
        &self,
        caller: &OrchestratorCaller,
        pre_sid: Option<String>,
        host: Arc<Host>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        let layers = self.layers.clone();
        let base = Rc::clone(&self.base);
        let caller = caller.clone();
        Box::pin(async move {
            for layer in &layers {
                layer.before_ready(&caller, pre_sid.clone(), Arc::clone(&host)).await;
            }
            base.before_ready(&caller, pre_sid, host).await;
        })
    }

    fn rollback_before_ready(&self, caller: &OrchestratorCaller, sid: &str, host: &Arc<Host>) {
        for layer in &self.layers {
            layer.rollback_before_ready(caller, sid, host);
        }
        self.base.rollback_before_ready(caller, sid, host);
    }

    fn apply_defaults(&self, rt: &Rc<SessionRuntime>) -> Pin<Box<dyn Future<Output = ()>>> {
        if let Some(top) = self.layers.first() {
            return top.apply_defaults(rt);
        }
        self.base.apply_defaults(rt)
    }

    fn opened(
        &self,
        caller: &OrchestratorCaller,
        rt: &Rc<SessionRuntime>,
        make_default: bool,
        subscribe: Option<bool>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        let layers = self.layers.clone();
        let base = Rc::clone(&self.base);
        let caller = caller.clone();
        let rt = Rc::clone(rt);
        Box::pin(async move {
            for layer in &layers {
                layer.opened(&caller, &rt, make_default, subscribe).await;
            }
            base.opened(&caller, &rt, make_default, subscribe).await;
        })
    }

    fn closed(&self, session_id: &str) {
        for layer in &self.layers {
            layer.closed(session_id);
        }
        self.base.closed(session_id);
    }

    fn resolve_selector(
        &self,
        anchor: &Arc<Host>,
        caller: &OrchestratorCaller,
        selector: &str,
        include_archived: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, OrchestratorError>>>> {
        if let Some(top) = self.layers.first() {
            return top.resolve_selector(anchor, caller, selector, include_archived);
        }
        self.base.resolve_selector(anchor, caller, selector, include_archived)
    }
}
