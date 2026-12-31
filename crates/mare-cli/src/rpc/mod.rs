//! Bidirectional RPC: JSON-RPC 2.0, one message per line on
//! stdin/stdout. Types and schema live in `mare-protocol`.
//!
//! * host → mare requests are handled concurrently (each in its own local task), so a long
//!   `prompt {wait: true}` never blocks the responses to mare's own callbacks;
//! * mare → host callbacks (`callback.call`, `ui.*`) are JSON-RPC requests with ids
//!   `mare-<n>`; ordinary callbacks time out after `callback_timeout_ms` (default 30s, max 600s).
//!   Human approvals have no deadline unless `approval_timeout_ms` is explicitly set;
//! * everything the host registers (tools, hooks, UI forwarding) belongs to one connection ctx
//!   and is disposed when the connection closes;
//! * stdout carries protocol messages only — logs go to the log file.
//!
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Weak as SyncWeak};
use std::time::Duration;

use anyhow::Result;
use mlua::{Function, MultiValue, Table, Value};
use serde_json::{Value as J, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use mare_host::{Host, HostManager, HostOptions, SessionError, SessionRuntime};
#[cfg(test)]
use mare_protocol::codes;
use mare_protocol::{self as proto, Message, RequestId, methods};
use mare_shared::lua::{json_to_lua, lua_to_json};

mod access;
mod approval_relay;
#[cfg(test)]
mod approval_wait_tests;
mod capabilities;
mod conn;
mod conn_callbacks;
mod conn_send;
mod conn_subscriptions;
mod dispatch;
mod envelope;
mod forward_approvals;
mod forward_ui;
mod inbound;
mod mcp;
mod options;
mod packages;
mod registrations;
#[cfg(test)]
#[path = "rpc_harness_tests.rs"]
pub(in crate::rpc) mod rpc_harness;
mod runtime;
pub(crate) mod serve;
mod services;
mod session_ext;
mod stream_pump;
mod targets;
mod tree_hooks;
mod ui_bridge;
mod viewer;
#[cfg(test)]
mod wait_probe;

pub use serve::{run_manager, serve, serve_manager, serve_peer, serve_peer_manager};

use approval_relay::{
    AnswererActivationHold, AnswererWaitKind, ApprovalRelay, ParkedAnswererWait, default_approval_reconnect_grace,
};
use capabilities::{
    apply_capabilities_on_session, apply_connection_capabilities, inject_global_registrations_on,
    inject_one_global_registration, install_answerer_leases_on, live_session_for_host, live_sid_for_host,
    prune_session_ctx_for_host, queue_ui_ready_active, queue_ui_ready_for_conn,
};
use conn_subscriptions::{
    EventFilter, PendingActivation, PendingRegistrationDelivery, SubscriptionSlot, event_selected_for_rpc,
};
use registrations::{GlobalRegistrationKind, GlobalRegistrationRecord, GlobalRegistrations};
use targets::{
    ContractTarget, ResolvedRegistrationScope, SessionIdentity, error_pair, find_session_runtime, request_target_host,
    resolve_contract_target, resolve_registration_targets, resolve_session_target, resolve_workspace_host,
    session_error_to_rpc, spec_accepts_session_id, validate_registration_scope,
};

/// `mare rpc schema`: the protocol layer (Rust types) plus every remote method derived from the
/// built-in service contracts. No provider runs; the contracts are data.
/// The RPC methods derived from the built-in service contracts.
fn contract_methods() -> Result<std::collections::BTreeMap<String, J>> {
    Ok(mare_kernel::contracts::rpc_methods_from_contracts(mare_plugin::builtin_service_contracts()?.as_ref()))
}

/// The static event catalog (`PROTOCOL_EVENTS` merged with built-in contract `events`).
fn static_events() -> Result<std::collections::BTreeMap<String, J>> {
    Ok(mare_kernel::contracts::rpc_events_from_contracts(mare_plugin::builtin_service_contracts()?.as_ref())?)
}

pub fn schema_text() -> Result<String> {
    let mut catalog = proto::schema();
    let methods = catalog["methods"].as_object_mut().ok_or_else(|| anyhow::anyhow!("schema has no methods"))?;
    for (name, entry) in contract_methods()? {
        anyhow::ensure!(!methods.contains_key(&name), "contract method `{name}` collides with a protocol method");
        methods.insert(name, entry);
    }
    let events: serde_json::Map<String, J> = static_events()?.into_iter().collect();
    catalog["events"] = J::Object(events);
    let mut text = serde_json::to_string_pretty(&catalog)?;
    text.push('\n');
    Ok(text)
}

tokio::task_local! {
    static REQUEST_CANCEL: tokio_util::sync::CancellationToken;
}

pub(super) fn request_cancel() -> tokio_util::sync::CancellationToken {
    REQUEST_CANCEL.try_with(Clone::clone).unwrap_or_default()
}

struct PendingRequest {
    method: String,
    session_id: Option<String>,
    params: J,
    update_tx: Option<mpsc::Sender<J>>,
    reply: oneshot::Sender<Result<J, proto::RpcError>>,
}
type Pending = RefCell<HashMap<String, PendingRequest>>;

struct RequestGuard {
    connection: Rc<Conn>,
    id: RequestId,
}
impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.connection.requests.borrow_mut().remove(&self.id);
        let remaining = self.connection.inflight.get().saturating_sub(1);
        self.connection.inflight.set(remaining);
        if remaining == 0 {
            self.connection.inflight_notify.notify_waiters();
        }
    }
}

/// A dropped callback future must not leave a stale request at the host.
struct PendingGuard<'a> {
    conn: &'a Conn,
    id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.conn.pending.borrow_mut().remove(&self.id).is_some() && !self.conn.closed.get() {
            self.conn.notify(methods::CANCEL_REQUEST, json!({ "id": self.id }));
        }
    }
}

/// Caller privilege principal for an RPC connection, separated from UI/approval answering
/// (`mare_host::AnswererSlot`) and process shutdown ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Principal {
    Owner,
    Peer,
    /// View-only browser client attached to a TUI-mode host.
    Viewer,
}

impl Principal {
    pub(super) fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }
    pub(super) fn is_viewer(self) -> bool {
        matches!(self, Self::Viewer)
    }
}

/// Runtime option defaults applied when spawning brand-new sessions via `session.create`
/// without polluting CLI-layer `base_opts.config` (`options.set` must not elevate runtime
/// writes into the `cli` config layer).
#[derive(Clone, Debug, Default)]
pub(super) struct RuntimeDefaults {
    pub anchor_session_id: Option<String>,
    pub anchor_host: Option<SyncWeak<Host>>,
    pub anchor_reload_epoch: Option<u64>,
    /// The anchor a `session.create` switched to after these defaults were written, with its
    /// reload epoch then: a `/reload config` there clears them too.
    pub switched_anchor: Option<(String, SyncWeak<Host>, u64)>,
    pub model: Option<J>,
    pub effort: Option<J>,
    pub options: serde_json::Map<String, J>,
}

/// Process-level multi-session RPC coordinator holding [`HostManager`], active connections, and
/// `Scope::All` injection notifications across all loaded [`SessionRuntime`]s.
pub struct RpcRuntime {
    pub manager: Rc<HostManager>,
    pub(super) base_opts: RefCell<HostOptions>,
    anchor_cwd: std::path::PathBuf,
    anchor_startup_trusted: bool,
    anchor_cli_trust: Option<bool>,
    pub(super) runtime_defaults: RefCell<RuntimeDefaults>,
    pub(super) fallback_host: RefCell<Option<Arc<Host>>>,
    pub(super) anchor_session_id: RefCell<Option<String>>,
    connections: RefCell<HashMap<mare_host::ConnId, Weak<Conn>>>,
    approval_relays: RefCell<HashMap<usize, Rc<ApprovalRelay>>>,
    rpc_replacing_hosts: RefCell<HashMap<usize, (bool, bool)>>,
    parked_waits: RefCell<Vec<Weak<ParkedAnswererWait>>>,
    pub(super) approval_reconnect_grace: Cell<Duration>,
    pub(super) event_wake: tokio::sync::watch::Sender<u64>,
    pub(super) shutdown_on_drop: bool,
    pub(super) attached_host: Option<Arc<Host>>,
    peer_cleanup: RefCell<Option<Box<dyn FnOnce()>>>,
    ext_layer_id: Cell<Option<u64>>,
    rekey_hook_id: Cell<Option<u64>>,
    shell_sink_id: Cell<Option<u64>>,
    on_viewers_changed: RefCell<Option<ViewersChangedFn>>,
}

type ViewersChangedFn = Box<dyn Fn(usize)>;

impl Drop for RpcRuntime {
    fn drop(&mut self) {
        if let (Some(host), Some(id)) = (&self.attached_host, self.shell_sink_id.take()) {
            host.shell.remove_broadcast_sink(id);
        }
        for weak in self.parked_waits.borrow_mut().drain(..) {
            if let Some(entry) = weak.upgrade() {
                entry.aborted.set(true);
                entry.notify.notify_waiters();
            }
        }
        for (_, relay) in self.approval_relays.borrow_mut().drain() {
            relay.release_voters_sync();
        }
        if let Some(id) = self.ext_layer_id.take() {
            self.manager.orchestrator().remove_ext(id);
        }
        if let Some(id) = self.rekey_hook_id.take() {
            self.manager.remove_session_rekey(id);
        }
        if let Some(cleanup) = self.peer_cleanup.borrow_mut().take() {
            cleanup();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HandshakeState {
    Uninitialized,
    Initializing,
    Ready,
}

/// One RPC connection (single-threaded: everything runs on the main LocalSet).
struct Conn {
    id: mare_host::ConnId,
    rpc: Rc<RpcRuntime>,
    host: Arc<Host>,
    out: mpsc::Sender<OutLine>,
    out_budget: Arc<tokio::sync::Semaphore>,
    out_slots: Arc<tokio::sync::Semaphore>,
    pending: Pending,
    /// connection-wide cancellation token (cancelled on disconnect)
    conn_cancel: tokio_util::sync::CancellationToken,
    requests: RefCell<HashMap<RequestId, tokio_util::sync::CancellationToken>>,
    /// Per-session Kernel owner contexts (`session_id -> (weak Host, ctx_id)`).
    session_ctxs: RefCell<HashMap<String, (SyncWeak<Host>, u64)>>,
    /// Host-level fallback Kernel context used only when zero sessions are loaded.
    anchor_ctx: RefCell<Option<(SyncWeak<Host>, u64)>>,
    global_registrations: RefCell<GlobalRegistrations>,
    reg_gate: Rc<tokio::sync::Semaphore>,
    next_id: Cell<u64>,
    caps: RefCell<proto::ClientCapabilities>,
    cap_revision: Cell<u64>,
    cap_gate: Rc<tokio::sync::Semaphore>,
    timeout: Cell<Duration>,
    /// Human approvals wait indefinitely unless the host explicitly sets a limit.
    approval_timeout: Cell<Option<Duration>>,
    /// default event filter applied to unscoped `events.subscribe` & newly created/resumed/forked sessions
    default_filter: RefCell<EventFilter>,
    /// whether this connection auto-subscribes to newly opened sessions (`events.subscribe` without `session_id`)
    default_subscribe_all: Cell<bool>,
    /// sessions explicitly subscribed via `events.subscribe { session_id }`
    explicit_sessions: RefCell<std::collections::HashSet<String>>,
    /// sessions explicitly created/loaded with `subscribe = false`
    suppressed_subscriptions: RefCell<std::collections::HashSet<String>>,
    /// sessions whose subscription activation is currently deferred in an in-flight request's
    /// `REQUEST_ACTIVATIONS` scope (prevents `stream_pump` from auto-subscribing before reply)
    deferred_subscriptions: RefCell<HashMap<String, usize>>,
    /// notifications emitted during an in-flight `registration_context` service call, buffered
    /// by registration ID until `PendingActivation::RegistrationNotes` flushes after the reply
    pending_registration_notes: RefCell<HashMap<String, Vec<(String, J)>>>,
    /// per-session event stream cursors (`session_id` -> cursor + filter + failure watch)
    subscriptions: RefCell<HashMap<String, SubscriptionSlot>>,
    /// failure watches for internal per-session `status/changed` tracking cursors
    tracking_failures: RefCell<HashMap<String, tokio::sync::watch::Receiver<Option<String>>>>,
    /// shared notification across all `EventCursor`s on this connection
    sub_wake: Arc<tokio::sync::Notify>,
    /// explicit connection handshake state (admission gate for other methods)
    handshake: Cell<HandshakeState>,
    shutdown_requested: Cell<bool>,
    shutdown: Cell<bool>,
    shutdown_notify: tokio::sync::Notify,
    /// the host disconnected: new callbacks fail at once
    closed: Cell<bool>,
    /// the outgoing queue filled up (the host stopped reading): the connection is dropped
    overflowed: Cell<bool>,
    overflow_notify: tokio::sync::Notify,
    ws_close_code: Option<Arc<std::sync::atomic::AtomicU16>>,
    event_barrier: mpsc::Sender<oneshot::Sender<()>>,
    /// The output failed; newly scheduled turns must not start.
    output_lost: Cell<bool>,
    /// requests being handled right now (bounded by [`MAX_INFLIGHT`])
    inflight: Cell<usize>,
    inflight_notify: tokio::sync::Notify,
    /// authorization principal (Owner vs Peer)
    principal: Principal,
    /// whether this connection owns the server process lifecycle (stdio owner vs web/peer client)
    owns_process_lifecycle: bool,
    /// set when an interactive/non-lifecycle connection drops over transport without explicit shutdown
    transport_dropped: Cell<bool>,
    /// hosts where `capabilities.approvals` was explicitly withdrawn or closed without handover
    approvals_revoked_hosts: RefCell<std::collections::HashSet<usize>>,
    /// hosts where `capabilities.ui` / UI responder was explicitly withdrawn or closed without handover
    ui_revoked_hosts: RefCell<std::collections::HashSet<usize>>,
    /// hosts where this connection explicitly attached with `responder = false`
    ui_declined_hosts: RefCell<std::collections::HashSet<usize>>,
    /// hosts where this connection's AnswererSlot was replaced by another connection (handover)
    replaced_hosts: RefCell<std::collections::HashSet<usize>>,
    /// count of in-flight initialize / set_capabilities / ui.attach responses holding answerer activation
    answerer_activation_inflight: Cell<u32>,
    /// whether this connection arrived over a network/WebSocket listener
    remote_transport: bool,
    /// peer socket: the connecting process's pid from the socket credentials (SO_PEERCRED /
    /// LOCAL_PEERPID), when the platform reports one
    peer_pid: Option<u32>,
    #[cfg(test)]
    test_flush_barrier: RefCell<Option<(Rc<tokio::sync::Notify>, Rc<tokio::sync::Notify>)>>,
    #[cfg(test)]
    test_disconnect_barrier: RefCell<Option<(Rc<tokio::sync::Notify>, Rc<tokio::sync::Notify>)>>,
}

/// Outgoing lines queued for the writer; a host that stops reading is disconnected when full.
pub(crate) const OUT_QUEUE: usize = 4096;
pub(crate) const OUT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) struct OutLine {
    pub(crate) text: String,
    _budget: tokio::sync::OwnedSemaphorePermit,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

const UI_PROMPT_METHODS: &[&str] =
    &[methods::UI_SELECT, methods::UI_INPUT, methods::UI_CONFIRM, methods::UI_EDITOR, methods::UI_QUESTIONS];

fn project_message_all(m: &Message, projs: &[mare_shared::wire_projection::WireProjector]) -> Message {
    let mut copy = m.clone();
    for proj in projs {
        if let Some(params) = &mut copy.params {
            proj.project_json(params);
        }
        if let Some(result) = &mut copy.result {
            proj.project_json(result);
        }
        if let Some(err) = &mut copy.error {
            err.project_with(|s| proj.project_str(s), |data| proj.project_json(data));
        }
    }
    copy
}

#[cfg(test)]
fn project_message(m: &Message, proj: &mare_shared::wire_projection::WireProjector) -> Message {
    project_message_all(m, std::slice::from_ref(proj))
}

#[cfg(test)]
mod projection_tests;

async fn wait_callback(
    rx: oneshot::Receiver<Result<J, proto::RpcError>>,
    timeout: Option<Duration>,
) -> Option<Result<Result<J, proto::RpcError>, oneshot::error::RecvError>> {
    match timeout {
        Some(duration) => tokio::time::timeout(duration, rx).await.ok(),
        None => Some(rx.await),
    }
}

fn params<T: serde::de::DeserializeOwned + Default>(p: &Option<J>) -> Result<T, String> {
    match p {
        None | Some(J::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string()),
    }
}

fn params_req<T: serde::de::DeserializeOwned>(p: &Option<J>) -> Result<T, String> {
    serde_json::from_value(p.clone().unwrap_or(J::Null)).map_err(|e| e.to_string())
}

/// A Lua failure as it reaches a hand-written RPC method: a mare.Error the Lua side raised is the
/// coded error it was (recalled by its print, mare_shared::lua_error); anything else stays as it
/// is and leaves as `internal`.
pub(super) fn coded(lua: &mlua::Lua, error: anyhow::Error) -> anyhow::Error {
    let Some(value) = mare_shared::lua_error::recall_error(lua, &error.to_string()) else { return error };
    let (Ok(code), Ok(message)) = (value.get::<String>("code"), value.get::<String>("message")) else { return error };
    if code == "internal" || !(mare_shared::errors::is_core(&code) || mare_shared::errors::is_domain_code(&code)) {
        return error;
    }
    let data = match value.get::<Value>("data") {
        Ok(Value::Nil) | Err(_) => None,
        Ok(data) => mare_shared::lua::strict_lua_to_json(lua, data).ok(),
    };
    anyhow::Error::new(mare_kernel::ServiceCallError::Coded(mare_kernel::ErrorValue { code, message, data }))
}

/// The RPC error of a hand-written method's failure: a coded error keeps its code, anything else
/// is `internal` (sent with a fixed message, see RpcError::normalized).
pub(crate) fn failure(error: anyhow::Error) -> proto::RpcError {
    for cause in error.chain() {
        if let Some(coded) = cause.downcast_ref::<mare_kernel::ServiceCallError>() {
            return services::error(coded.clone());
        }
        if let Some(coded) = cause.downcast_ref::<mare_shared::errors::Coded>() {
            return proto::RpcError::coded(coded.code, coded.message.clone());
        }
        // an mlua error keeps an external cause out of the std chain
        if let Some(lua) = cause.downcast_ref::<mlua::Error>()
            && let Some(coded) = lua.downcast_ref::<mare_shared::errors::Coded>()
        {
            return proto::RpcError::coded(coded.code, coded.message.clone());
        }
    }
    proto::RpcError::core(proto::ErrorCode::Internal, error.to_string())
}

async fn call_service_inner(host: &Host, service: &str, method: &str, args: Vec<J>, check_tuple: bool) -> Result<J> {
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(json_to_lua(lua, &a)?);
    }
    let r = host.call_service(service, method, mv).await.map_err(|error| coded(lua, error))?;
    let mut iter = r.into_iter();
    let first = iter.next();
    if check_tuple
        && matches!(first, None | Some(Value::Nil) | Some(Value::Boolean(false)))
        && let Some(Value::String(err)) = iter.next()
    {
        anyhow::bail!("{}", err.to_string_lossy());
    }
    Ok(match first {
        Some(Value::Nil) | None => J::Null,
        Some(v) => lua_to_json(lua, v)?,
    })
}

pub(crate) async fn call_service(host: &Host, service: &str, method: &str, args: Vec<J>) -> Result<J> {
    call_service_inner(host, service, method, args, false).await
}

pub(crate) async fn call_service_checked(host: &Host, service: &str, method: &str, args: Vec<J>) -> Result<J> {
    call_service_inner(host, service, method, args, true).await
}

fn ok() -> J {
    json!({})
}

fn new_turn_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
    format!("{:x}{:x}", t as u64, N.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod callback_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn human_approval_can_wait_past_thirty_seconds_without_a_deadline() {
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(wait_callback(rx, None));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(!task.is_finished(), "a human approval must not time out by default");
        tx.send(Ok(json!({"decision":"allow"}))).unwrap();
        assert_eq!(task.await.unwrap().unwrap().unwrap().unwrap()["decision"], "allow");

        let (_tx, rx) = oneshot::channel();
        let task = tokio::spawn(wait_callback(rx, Some(Duration::from_millis(10))));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(11)).await;
        assert!(task.await.unwrap().is_none(), "an explicit deadline must still expire");
    }

    #[test]
    fn rpc_error_mapping_and_session_identity_preserve_wire_codes() {
        // `failure` preserves ServiceCallError, Coded, mlua::Error::external(Coded), and falls back to Internal.
        let svc_err = mare_kernel::ServiceCallError::coded("agent.busy", "busy now");
        assert_eq!(failure(anyhow::Error::new(svc_err)).error_code(), Some("agent.busy"));

        let coded_err = mare_shared::errors::Coded { code: "denied", message: "nope".into() };
        assert_eq!(failure(anyhow::Error::new(coded_err)).error_code(), Some("denied"));

        let lua_coded =
            mlua::Error::external(mare_shared::errors::Coded { code: "stale_session", message: "stale".into() });
        assert_eq!(failure(anyhow::Error::new(lua_coded)).error_code(), Some("stale_session"));

        let plain = failure(anyhow::anyhow!("boom"));
        assert_eq!(plain.code(), -32603);
        assert_eq!(plain.error_code(), Some("internal"));

        // `session_error_to_rpc` maps every lifecycle error variant to its exact wire error code.
        assert_eq!(session_error_to_rpc(SessionError::ShuttingDown).error_code(), Some("unavailable"));
        assert_eq!(session_error_to_rpc(SessionError::ConfigWorkerClosed).error_code(), Some("unavailable"));
        assert_eq!(session_error_to_rpc(SessionError::Unavailable("down".into())).error_code(), Some("unavailable"));
        assert_eq!(session_error_to_rpc(SessionError::AlreadyLoaded("s1".into())).error_code(), Some("busy"));
        assert_eq!(session_error_to_rpc(SessionError::Loading("s1".into())).error_code(), Some("busy"));
        assert_eq!(
            session_error_to_rpc(SessionError::ResumeFailed { code: Some("cancelled".into()), message: "stop".into() })
                .error_code(),
            Some("cancelled")
        );
        assert_eq!(
            session_error_to_rpc(SessionError::ResumeFailed {
                code: Some("session.unknown_item".into()),
                message: "missing".into(),
            })
            .error_code(),
            Some("session.unknown_item")
        );
        assert_eq!(
            session_error_to_rpc(SessionError::ResumeFailed { code: None, message: "bad".into() }).error_code(),
            Some("invalid_arguments")
        );
        assert_eq!(session_error_to_rpc(SessionError::MissingSessionId).error_code(), Some("invalid_arguments"));
        assert_eq!(
            session_error_to_rpc(SessionError::HostFailed(anyhow::Error::new(mare_shared::errors::Coded {
                code: "denied",
                message: "blocked".into(),
            })))
            .error_code(),
            Some("denied")
        );

        // `error_pair` preserves structured codes and defaults unrecognised codes to `invalid_arguments`.
        for code in ["unknown_session", "stale_session", "denied", "unavailable", "busy"] {
            assert_eq!(error_pair(proto::RpcError::coded(code, "m")), (code, "m".into()));
        }
        assert_eq!(error_pair(proto::RpcError::coded("other", "m")), ("invalid_arguments", "m".into()));

        // `SessionIdentity::expected_session` encodes both id and epoch.
        let id = SessionIdentity { id: "s-9".into(), session_epoch: "ep-3".into() };
        assert_eq!(id.expected_session(), Some(json!({ "session_id": "s-9", "session_epoch": "ep-3" })));

        // RPC service error formatting strips Lua `stack traceback:` and internal `.lua:` paths (#820).
        let raw_lua_err = mlua::Error::RuntimeError(
            "runtime error: preset/plugins/lua/tools/file_tools.lua:88: rewrite rejected\nstack traceback:\n\tpreset/plugins/lua/tools/file_tools.lua:88: in function 'run'".into(),
        );
        let svc_internal = mare_kernel::ServiceCallError::from(raw_lua_err);
        let rpc_err = services::error(svc_internal);
        let msg = rpc_err.message();
        assert!(msg.contains("service call failed"), "expected clean RPC internal error message: {msg}");
        assert!(!msg.contains("stack traceback"), "RPC error leaked Lua traceback: {msg}");
        assert!(!msg.contains(".lua:"), "RPC error leaked internal .lua: path: {msg}");
    }
}

#[cfg(test)]
mod contract_schema_tests {
    /// Snapshot of the contract-derived half of `mare rpc schema` (the protocol half is
    /// mare-protocol's `schema.json`). After an intentional contract change:
    /// `UPDATE_SCHEMA=1 cargo test -p mare-cli contract_schema`.
    #[test]
    fn contract_schema_snapshot() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("contract-schema.json");
        let now = serde_json::to_value(super::contract_methods().unwrap()).unwrap();
        if std::env::var_os("UPDATE_SCHEMA").is_some() {
            std::fs::write(&path, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
        }
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_default()).unwrap_or_default();
        assert!(snap == now, "contract RPC schema changed — review, then UPDATE_SCHEMA=1");
        let methods = now.as_object().expect("contract methods map");
        for m in ["session.create", "session.load", "session.fork", "session.rewind", "session.update"] {
            let res = &methods[m]["result"];
            let req: Vec<&str> =
                res["required"].as_array().unwrap().iter().filter_map(serde_json::Value::as_str).collect();
            assert!(req.contains(&"session_epoch"), "{m} must require session_epoch in result schema: {res}");
        }
        let fork_props = methods["session.fork"]["params"]["properties"].as_object().unwrap();
        for removed in ["switch", "model", "effort"] {
            assert!(!fork_props.contains_key(removed), "session.fork must omit {removed}: {fork_props:?}");
        }
        for (name, spec) in methods {
            if let Some(props) = spec["params"]["properties"].as_object() {
                assert!(!props.contains_key("expected_session"), "{name} must not expose expected_session");
                assert!(!props.contains_key("generation"), "{name} must not expose generation");
            }
        }
        // the full catalog builds: no contract method collides with a protocol method
        super::schema_text().unwrap();
    }

    #[test]
    fn compact_measure_result_schema_validates_all_return_shapes() {
        let lua = mlua::Lua::new();
        let val: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        let json = mare_shared::lua::lua_to_json(&lua, val).unwrap();
        let result_schema = json["compact"]["methods"]["measure"]["result"].clone();
        let wrapper = serde_json::json!({
            "type": "object",
            "properties": { "value": result_schema },
            "required": ["value"],
            "additionalProperties": false
        });
        let schema = mare_shared::schema::Schema::compile_contract(wrapper).unwrap();

        for valid in [
            serde_json::json!(1200),
            serde_json::json!({
                "tokens": 1200,
                "estimated": true,
                "includes_overhead": true,
                "usage_estimated": true
            }),
            serde_json::json!({
                "system": 100,
                "instructions": 0,
                "skills": 0,
                "tools": 50,
                "messages": 200,
                "tool_results": 0,
                "images": 0,
                "total": 350
            }),
        ] {
            schema
                .validate(&serde_json::json!({ "value": valid }))
                .unwrap_or_else(|e| panic!("expected valid compact.measure result {valid}: {e}"));
        }
    }
}
