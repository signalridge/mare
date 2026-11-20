//! Bidirectional RPC (`mare --rpc`, SPEC §5.8): JSON-RPC 2.0, one message per line on
//! stdin/stdout. Types and schema live in `mare-protocol`.
//!
//! * host → mare requests are handled concurrently (each in its own local task), so a long
//!   `prompt {wait: true}` never blocks the responses to mare's own callbacks;
//! * mare → host callbacks (`tool.call`, `callback.call`, `ui.*`) are JSON-RPC requests with ids
//!   `mare-<n>`; ordinary callbacks time out after `callbackTimeoutMs` (default 30s, max 600s).
//!   Human approvals have no deadline unless `approvalTimeoutMs` is explicitly set;
//! * everything the host registers (tools, hooks, UI forwarding) belongs to one connection ctx
//!   and is disposed when the connection closes;
//! * stdout carries protocol messages only — logs go to the log file.
//!
//! The same server also runs over a local socket for peer sessions (SPEC §5.11, see `peer.rs`):
//! [`serve`] takes any reader/writer pair. A socket connection is secondary — it never takes over
//! the session's UI (`ui.*` forwarding stays with the primary frontend) and `shutdown` only ends
//! that connection, not the session.
//!
//! Layout: the connection (`Conn`) and the helpers every handler shares live here; `access`
//! (which methods a connection may call), `dispatch` (host → mare requests), `options`,
//! `inbound` (peer messages), `host_tools` (host tools), `forward_approvals`, `tree_hooks` (remote
//! event policy/projection rules), `forward_ui`, and `serve` (the connection loop) hold the rest.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use mlua::{AnyUserData, Function, MultiValue, Table, Value};
use serde_json::{Value as J, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use mare_host::Host;
#[cfg(test)]
use mare_protocol::codes;
use mare_protocol::{self as proto, Message, RequestId, methods};
use mare_shared::lua::{json_to_lua, lua_to_json};

mod access;
mod custom_messages;
mod dispatch;
mod envelope;
mod forward_approvals;
mod forward_ui;
mod fs_rpc;
mod history;
mod host_tools;
mod inbound;
mod mcp;
mod options;
mod packages;
mod peer_client;
mod providers;
mod records;
#[cfg(test)]
#[path = "rpc_harness_tests.rs"]
pub(in crate::rpc) mod rpc_harness;
mod serve;
mod services;
mod tree_hooks;
#[cfg(test)]
mod wait_probe;
mod web;

pub use serve::{run, serve, serve_peer};

/// `mare rpc schema`: the protocol layer (Rust types) plus every remote method derived from the
/// built-in service contracts (SPEC §5.8.1). No provider runs; the contracts are data.
/// The RPC methods derived from the built-in service contracts.
fn contract_methods() -> Result<std::collections::BTreeMap<String, J>> {
    let lua = mlua::Lua::new();
    let contracts: Value =
        lua.load(mare_plugin::service_contracts_lua().as_ref()).set_name("@builtin/service-contracts").eval()?;
    Ok(mare_kernel::contracts::rpc_methods(&lua, contracts)?)
}

/// The static event catalog (`PROTOCOL_EVENTS` merged with built-in contract `events`).
fn static_events() -> Result<std::collections::BTreeMap<String, J>> {
    let lua = mlua::Lua::new();
    let contracts: Value =
        lua.load(mare_plugin::service_contracts_lua().as_ref()).set_name("@builtin/service-contracts").eval()?;
    Ok(mare_kernel::contracts::rpc_events(&lua, contracts)?)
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
    tool_call_id: Option<String>,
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
        if let Some(request) = self.conn.pending.borrow_mut().remove(&self.id) {
            if let Some(call_id) = &request.tool_call_id {
                self.conn.active_tool_calls.borrow_mut().remove(call_id);
            }
            if !self.conn.closed.get() {
                self.conn.notify(methods::CANCEL_REQUEST, json!({ "id": self.id }));
            }
        }
    }
}

/// Caller privilege principal for an RPC connection, separated from UI/approval answering
/// (`mare_host::AnswererSlot`) and process shutdown ownership (SPEC §5.13.1 #1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Principal {
    Owner { remote_admin: bool },
    Peer,
}

impl Principal {
    pub(super) fn is_owner(self) -> bool {
        matches!(self, Self::Owner { .. })
    }
}

/// One RPC connection (single-threaded: everything runs on the main LocalSet).
struct Conn {
    id: mare_host::ConnId,
    host: Arc<Host>,
    out: mpsc::Sender<OutLine>,
    out_budget: Arc<tokio::sync::Semaphore>,
    out_slots: Arc<tokio::sync::Semaphore>,
    pending: Pending,
    /// connection-wide cancellation token (child of host root token); cancelled on disconnect
    conn_cancel: tokio_util::sync::CancellationToken,
    requests: RefCell<HashMap<RequestId, tokio_util::sync::CancellationToken>>,
    service_registrations: RefCell<HashMap<String, services::Registration>>,
    provider_registrations: RefCell<HashMap<String, providers::Registration>>,
    active_provider_streams: RefCell<HashMap<String, providers::ActiveStream>>,
    owned_disposers: RefCell<HashMap<String, Function>>,
    tool_registrations: RefCell<HashMap<String, Function>>,
    next_id: Cell<u64>,
    caps: RefCell<proto::ClientCapabilities>,
    timeout: Cell<Duration>,
    /// Human approvals wait indefinitely unless the host explicitly sets a limit.
    approval_timeout: Cell<Option<Duration>>,
    /// default event filter applied to unscoped `events.subscribe` & newly created/resumed/forked sessions
    default_filter: RefCell<EventFilter>,
    /// per-session event stream cursors (`SessionTarget` -> cursor + filter + failure watch)
    subscriptions: RefCell<HashMap<mare_kernel::SessionTarget, SubscriptionSlot>>,
    /// failure watch for the internal `status/changed` + `app/shutdown` tracking cursor
    tracking_failure: RefCell<Option<tokio::sync::watch::Receiver<Option<String>>>>,
    /// shared notification across all `EventCursor`s on this connection
    sub_wake: Arc<tokio::sync::Notify>,
    /// the connection's owner record (Kernel::open_owner): what it provides, registers and holds
    /// is attributed to it; disposed on disconnect (CK-3 step 3: no Ctx userdata)
    ctx_id: u64,
    /// uid of the connection's cordis fiber (`rpc:<ctx_id>`), matching `mare_lib.caller_id`
    fiber_uid: Cell<Option<u64>>,
    /// true after a successful `initialize` handshake (admission gate for other methods)
    initialized: Cell<bool>,
    shutdown_requested: Cell<bool>,
    shutdown: Cell<bool>,
    shutdown_notify: tokio::sync::Notify,
    /// the host disconnected: new callbacks fail at once
    closed: Cell<bool>,
    /// the outgoing queue filled up (the host stopped reading): the connection is dropped
    overflowed: Cell<bool>,
    overflow_notify: tokio::sync::Notify,
    event_barrier: mpsc::Sender<oneshot::Sender<()>>,
    /// The output failed; newly scheduled turns must not start.
    output_lost: Cell<bool>,
    /// requests being handled right now (bounded by [`MAX_INFLIGHT`])
    inflight: Cell<usize>,
    inflight_notify: tokio::sync::Notify,
    /// authorization principal (Owner vs Peer)
    principal: Principal,
    /// peer socket: the connecting process's pid from the socket credentials (SO_PEERCRED /
    /// LOCAL_PEERPID), when the platform reports one
    peer_pid: Option<u32>,
    /// pending `peer.notify_when_idle` requests: one `peer.idle` on the next idle (or exit)
    idle_waiters: Cell<u32>,
    idle_subscriptions: RefCell<std::collections::HashSet<String>>,
    idle_retired: RefCell<std::collections::HashSet<String>>,
    peer_clients: RefCell<HashMap<String, mare_binding::peer_client::PeerClient>>,
    /// current session id tracked by request handlers (`initialize`, `session.new`, `session.resume`)
    session_id: RefCell<Option<String>>,
    /// active in-flight `tool.call` entries owned by this connection (keyed by `callId`)
    active_tool_calls: RefCell<HashMap<String, host_tools::ActiveToolCall>>,
    /// active filesystem watches owned by this connection
    fs_watches: RefCell<HashMap<String, tokio::task::JoinHandle<()>>>,
    fs_watches_reserved: Cell<usize>,
    watch_wake: tokio::sync::Notify,
}

#[derive(Clone, Default)]
pub(super) struct EventFilter {
    include: Option<Vec<String>>,
    exclude: Vec<String>,
}

pub(super) struct SubscriptionSlot {
    cursor: mare_kernel::EventCursor,
    filter: Arc<std::sync::RwLock<EventFilter>>,
    failure: tokio::sync::watch::Receiver<Option<String>>,
}

/// Queued cursor replacement/addition or filter update activated strictly *after* the JSON-RPC
/// response line is sent so replay/snapshot records never precede the reply frame.
pub(super) enum PendingActivation {
    Cursor {
        target: mare_kernel::SessionTarget,
        slot: SubscriptionSlot,
        default_filter: Option<EventFilter>,
        snapshot: Option<proto::BaselineSnapshotParams>,
    },
    Filter {
        target: mare_kernel::SessionTarget,
        filter: EventFilter,
    },
}

fn event_selected_for_config(
    tap_config: &Arc<std::sync::Mutex<J>>,
    event_log: &mare_kernel::EventLog,
    primary: bool,
    filter: &Arc<std::sync::RwLock<EventFilter>>,
    name: &str,
) -> bool {
    let cfg = tap_config.lock().unwrap_or_else(|e| e.into_inner());
    let allowed = access::events_stream_allowed_in(primary, &cfg);
    drop(cfg);
    // A peer's `include` narrows, never widens: it only ever selects external (protocol or
    // `expose = "both"`) events.
    allowed
        && (primary || event_log.is_external_event(name))
        && filter.read().expect("event filter poisoned").wants(event_log, name)
}

fn event_selected_for_rpc(
    host: &Arc<Host>,
    primary: bool,
    filter: &Arc<std::sync::RwLock<EventFilter>>,
    name: &str,
) -> bool {
    let tap_config = Arc::clone(&host.kernel.shared_config());
    event_selected_for_config(&tap_config, host.kernel.event_log(), primary, filter, name)
}

fn build_rpc_filter(
    host: &Arc<Host>,
    primary: bool,
    filter: Arc<std::sync::RwLock<EventFilter>>,
) -> mare_kernel::ReliableFilter {
    let tap_config = Arc::downgrade(&host.kernel.shared_config());
    let event_log = host.kernel.event_log().clone();
    Arc::new(move |name| {
        let tap_config = tap_config.upgrade()?;
        event_selected_for_config(&tap_config, &event_log, primary, &filter, name).then_some(true)
    })
}
impl EventFilter {
    fn wants(&self, event_log: &mare_kernel::EventLog, event: &str) -> bool {
        let matches = |pat: &String| access::matches_pattern(pat, event);
        !self.exclude.iter().any(matches)
            && match &self.include {
                Some(include) => include.iter().any(matches),
                None => event_log.is_external_event(event),
            }
    }
}

/// Outgoing lines queued for the writer; a host that stops reading is disconnected when full.
const OUT_QUEUE: usize = 4096;
const OUT_BYTES: usize = 64 * 1024 * 1024;

struct OutLine {
    text: String,
    _budget: tokio::sync::OwnedSemaphorePermit,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl Conn {
    fn is_owner(&self) -> bool {
        self.principal.is_owner()
    }

    fn is_answerer(&self) -> bool {
        self.host.answerer.is_holder(self.id)
    }

    fn cancel_answerer_pending(&self, reason: &str) {
        for m in [
            methods::APPROVAL_REQUEST,
            methods::UI_SELECT,
            methods::UI_INPUT,
            methods::UI_CONFIRM,
            methods::UI_EDITOR,
            methods::UI_QUESTIONS,
            methods::MCP_ELICITATION,
        ] {
            self.cancel_pending(Some(m), reason);
        }
    }

    /// Queue one outgoing line. The queue is bounded ([`OUT_QUEUE`]): a host that stops reading
    /// while the session keeps producing is disconnected instead of growing memory without limit
    /// (Codex app-server transport.rs:157-165 bounds its channels the same way).
    fn fail_stream(&self) {
        if !self.overflowed.replace(true) {
            self.closed.set(true);
            // This control record bypasses the normal admission check. If the output queue is
            // itself full, disconnect/EOF is the only available incomplete-stream signal.
            if let Ok(line) = serde_json::to_string(&Message::notification(
                methods::STREAM_FAILED,
                json!({"error": "event delivery failed; stream is incomplete"}),
            )) {
                let _ = self.queue_line(line);
            }
            self.overflow_notify.notify_one();
        }
    }

    fn has_tap_failure(&self) -> bool {
        self.tracking_failure.borrow().as_ref().is_some_and(|rx| rx.borrow().is_some())
            || self.subscriptions.borrow().values().any(|s| s.failure.borrow().is_some())
    }

    pub(super) fn open_subscription(
        &self,
        target: mare_kernel::SessionTarget,
        requested_epoch: Option<&str>,
        last_seq: Option<u64>,
        live_only: bool,
        event_filter: EventFilter,
        update_default: bool,
    ) -> Result<(proto::SubscribeMode, String, u64, PendingActivation), proto::RpcError> {
        let default_filter = update_default.then(|| event_filter.clone());
        let filter = Arc::new(std::sync::RwLock::new(event_filter));
        let wants = build_rpc_filter(&self.host, self.is_owner(), Arc::clone(&filter));
        let (outcome, snapshot) = if live_only {
            (
                self.host.kernel.subscribe_cursor(
                    target.clone(),
                    requested_epoch,
                    last_seq,
                    true,
                    wants,
                    Some(self.sub_wake.clone()),
                ),
                None,
            )
        } else {
            let retain_filter = |name: &str| event_selected_for_rpc(&self.host, self.is_owner(), &filter, name);
            self.host
                .kernel
                .subscribe_with_baseline(
                    self.ctx_id,
                    target.clone(),
                    requested_epoch,
                    last_seq,
                    false,
                    wants,
                    Some(self.sub_wake.clone()),
                    &retain_filter,
                    self.baseline_extra_retained(),
                )
                .map_err(|e| failure(anyhow::anyhow!("failed to cut baseline snapshot: {e}")))?
        };
        let mode = outcome.mode;
        let session_epoch = outcome.session_epoch;
        let seq = outcome.seq;
        let activation = PendingActivation::Cursor {
            target,
            slot: SubscriptionSlot { failure: outcome.cursor.failure(), cursor: outcome.cursor, filter },
            default_filter,
            snapshot,
        };
        Ok((mode, session_epoch, seq, activation))
    }

    /// Re-align `filter_only` reply `(session_epoch, seq)` to the post-flush tail right before
    /// sending the response so `reply.seq` never trails events drained during `flush_events().await`.
    pub(super) fn refresh_post_flush_filter_outcome(
        &self,
        outcome: &mut Result<J, proto::RpcError>,
        activations: &[PendingActivation],
    ) {
        let Ok(value) = outcome else { return };
        for act in activations {
            if let PendingActivation::Filter { target, .. } = act {
                let (cur_epoch, cur_tail) = self.host.kernel.event_log().session_tail(target);
                *value = serde_json::to_value(proto::EventsSubscribeResult {
                    mode: proto::SubscribeMode::Live,
                    session_epoch: cur_epoch,
                    seq: cur_tail + 1,
                })
                .unwrap_or(J::Null);
            }
        }
    }

    fn activate_subscriptions(&self, activations: Vec<PendingActivation>) {
        if activations.is_empty() {
            return;
        }
        let mut snapshots = Vec::new();
        {
            let mut subs = self.subscriptions.borrow_mut();
            for act in activations {
                match act {
                    PendingActivation::Cursor { target, slot, default_filter, snapshot } => {
                        if let Some(df) = default_filter {
                            *self.default_filter.borrow_mut() = df;
                        }
                        subs.insert(target, slot);
                        if let Some(snap) = snapshot {
                            snapshots.push(snap);
                        }
                    }
                    PendingActivation::Filter { target, filter } => {
                        *self.default_filter.borrow_mut() = filter.clone();
                        if let Some(slot) = subs.get(&target) {
                            *slot.filter.write().expect("event filter poisoned") = filter;
                            slot.cursor.clear_decisions();
                        }
                    }
                }
            }
        }
        self.host.kernel.taps_changed();
        for snap in snapshots {
            self.notify(methods::SNAPSHOT, json!(snap));
        }
        self.sub_wake.notify_one();
    }

    fn baseline_extra_retained(&self) -> std::collections::BTreeMap<String, J> {
        let mut pending_approvals = Vec::new();
        let mut pending_interactions = Vec::new();
        for (id, req) in self.pending.borrow().iter() {
            let item = json!({ "id": id, "method": req.method, "params": req.params });
            if req.method == methods::APPROVAL_REQUEST {
                pending_approvals.push(item);
            } else if matches!(
                req.method.as_str(),
                methods::UI_SELECT
                    | methods::UI_INPUT
                    | methods::UI_CONFIRM
                    | methods::UI_EDITOR
                    | methods::UI_QUESTIONS
                    | methods::MCP_ELICITATION
            ) {
                pending_interactions.push(item);
            }
        }
        let mut map = std::collections::BTreeMap::new();
        map.insert("pending_approvals".to_string(), J::Array(pending_approvals));
        map.insert("pending_interactions".to_string(), J::Array(pending_interactions));
        map
    }

    fn send(&self, m: &Message) {
        if self.has_tap_failure() {
            self.fail_stream();
        }
        if self.overflowed.get() {
            return;
        }
        let projected;
        let outbound = if let Some(proj) = mare_shared::wire_projection::active_projector(self.host.lua()) {
            let mut copy = m.clone();
            if let Some(params) = &mut copy.params {
                proj.project_json(params);
            }
            if let Some(result) = &mut copy.result {
                proj.project_json(result);
            }
            if let Some(err) = &mut copy.error {
                err.project_with(|s| proj.project_str(s), |data| proj.project_json(data));
            }
            projected = copy;
            &projected
        } else {
            m
        };
        let Ok(s) = serde_json::to_string(outbound) else {
            self.fail_stream();
            return;
        };
        if !self.queue_line(s) {
            self.fail_stream();
        }
    }

    fn send_raw_event(&self, params_json: &str) {
        if self.has_tap_failure() {
            self.fail_stream();
        }
        if self.overflowed.get() {
            return;
        }
        let line = format!(r#"{{"jsonrpc":"2.0","method":"event","params":{params_json}}}"#);
        if !self.queue_line(line) {
            self.fail_stream();
        }
    }

    fn queue_line(&self, text: String) -> bool {
        let Some(bytes) = text.len().checked_add(1).and_then(|n| u32::try_from(n).ok()) else { return false };
        let Ok(slot) = self.out_slots.clone().try_acquire_owned() else { return false };
        let Ok(permit) = self.out_budget.clone().try_acquire_many_owned(bytes) else { return false };
        self.out.try_send(OutLine { text, _budget: permit, _slot: slot }).is_ok()
    }

    async fn flush_events(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        if self.event_barrier.send(tx).await.is_err() || self.closed.get() {
            return false;
        }
        let delivered = rx.await.is_ok();
        if self.closed.get() {
            return false;
        }
        if !delivered {
            self.fail_stream();
            return false;
        }
        true
    }

    fn notify(&self, method: &str, params: J) {
        self.send(&Message::notification(method, params));
    }

    /// Cancel pending callbacks matching a method, refusing their results and notifying the host.
    fn cancel_pending(&self, method: Option<&str>, reason: &str) {
        self.cancel_pending_with(method, proto::RpcError::core(proto::ErrorCode::Internal, reason));
    }

    fn cancel_pending_with(&self, method: Option<&str>, error: proto::RpcError) {
        let pending = {
            let mut map = self.pending.borrow_mut();
            let ids: Vec<_> =
                map.iter().filter(|(_, p)| method.is_none_or(|m| p.method == m)).map(|(id, _)| id.clone()).collect();
            ids.into_iter().filter_map(|id| map.remove(&id).map(|p| (id, p))).collect::<Vec<_>>()
        };
        for (id, p) in pending {
            if let Some(call_id) = &p.tool_call_id {
                self.active_tool_calls.borrow_mut().remove(call_id);
            }
            if !self.closed.get() {
                self.notify(methods::CANCEL_REQUEST, json!({ "id": id }));
            }
            let _ = p.reply.send(Err(error.clone()));
        }
    }

    async fn call(&self, method: &str, params: J) -> Option<J> {
        self.call_with_timeout_tagged(method, None, params, Some(self.timeout.get())).await
    }

    async fn call_tool(&self, method: &str, call_id: String, params: J) -> Option<J> {
        self.call_with_timeout_tagged(method, Some(call_id), params, Some(self.timeout.get())).await
    }

    /// Human approval has no default timeout; disconnect and cancellation still end the wait.
    async fn call_with_timeout(&self, method: &str, params: J, timeout: Option<Duration>) -> Option<J> {
        self.call_with_timeout_tagged(method, None, params, timeout).await
    }

    async fn call_result(
        &self,
        method: &str,
        params: J,
        timeout: Option<Duration>,
    ) -> Result<J, mare_kernel::ServiceCallError> {
        self.call_result_tagged(method, None, None, params, timeout).await
    }

    async fn call_result_with_updates(
        &self,
        method: &str,
        params: J,
        timeout: Option<Duration>,
        update_tx: Option<mpsc::Sender<J>>,
    ) -> Result<J, mare_kernel::ServiceCallError> {
        self.call_result_tagged(method, None, update_tx, params, timeout).await
    }

    async fn call_with_timeout_tagged(
        &self,
        method: &str,
        tool_call_id: Option<String>,
        params: J,
        timeout: Option<Duration>,
    ) -> Option<J> {
        self.call_result_tagged(method, tool_call_id, None, params, timeout).await.ok()
    }

    async fn call_result_tagged(
        &self,
        method: &str,
        tool_call_id: Option<String>,
        update_tx: Option<mpsc::Sender<J>>,
        params: J,
        timeout: Option<Duration>,
    ) -> Result<J, mare_kernel::ServiceCallError> {
        if method == methods::CALLBACK_CALL
            && let Some(proj) = mare_shared::wire_projection::active_projector(self.host.lua())
        {
            proj.check_json_keys(params.get("arguments").unwrap_or(&params))
                .map_err(mare_kernel::ServiceCallError::Arguments)?;
        }
        if self.closed.get() {
            return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
        }
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("mare-{n}");
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(
            id.clone(),
            PendingRequest { method: method.into(), tool_call_id, params: params.clone(), update_tx, reply: tx },
        );
        let _guard = PendingGuard { conn: self, id: id.clone() };
        self.send(&Message::request(RequestId::String(id), method, params));
        if self.closed.get() {
            return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
        }
        let waited = wait_callback(rx, timeout);
        #[cfg(test)]
        let waited = wait_probe::observe(method, waited);
        match waited.await {
            Some(Ok(Ok(v))) => Ok(v),
            Some(Ok(Err(error))) => {
                if self.closed.get() {
                    Err(mare_kernel::ServiceCallError::CallbackDisconnected)
                } else if let Some(code) = error.error_code().map(str::to_owned) {
                    // a coded error from the remote implementation: checked against the
                    // contract like any provider error (a code it does not declare is `internal`)
                    let data = error.data().and_then(|data| data.get("data")).cloned();
                    Err(mare_kernel::ServiceCallError::Coded(mare_kernel::ErrorValue {
                        code,
                        message: mare_shared::errors::bounded(error.message()),
                        data,
                    }))
                } else {
                    // no structured code: an unexpected failure of the remote implementation,
                    // bounded and logged like any other `internal`
                    Err(mare_kernel::internal_error(&format!("remote implementation of {method}"), error.message()))
                }
            }
            Some(Err(_)) => Err(mare_kernel::ServiceCallError::CallbackDisconnected),
            None => Err(mare_kernel::ServiceCallError::CallbackTimeout),
        }
    }
}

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

/// Active session identity `(id, session_epoch, internal generation)` from `EventLog` + `session.info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionIdentity {
    pub id: String,
    pub session_epoch: String,
    /// Internal-only generation token passed to Lua `expected_session` guards; never sent on wire.
    pub generation: Option<String>,
}

impl SessionIdentity {
    pub(super) async fn current(host: &Host) -> Option<Self> {
        let (ev_id, ev_epoch) = host.kernel.event_log().session_identity();
        let info = call_service(host, "session", "info", vec![]).await.ok();
        let info_id = info.as_ref().and_then(|v| v.get("id")).and_then(J::as_str).filter(|s| !s.is_empty());
        let id = ev_id.or_else(|| info_id.map(str::to_string))?;
        let generation = info.as_ref().and_then(|v| v.get("generation")).and_then(J::as_str).map(str::to_string);
        Some(Self { id, session_epoch: ev_epoch, generation })
    }

    pub(super) fn expected_session(&self) -> Option<J> {
        self.generation.as_deref().map(|generation| json!({ "session_id": self.id, "generation": generation }))
    }
}

/// Strip internal `generation` from a session JSON payload and attach current `session_epoch`.
pub(super) fn wire_session_json(host: &Host, mut value: J) -> J {
    let (ev_id, ev_epoch) = host.kernel.event_log().session_identity();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("generation");
        let id = obj.get("id").and_then(J::as_str);
        if id.is_some() && id == ev_id.as_deref() {
            obj.insert("session_epoch".into(), J::String(ev_epoch));
        }
    }
    value
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ResolvedRegistrationScope {
    All,
    Session(String),
}

async fn resolve_session_target(
    conn: &Conn,
    session_id: Option<&str>,
    expected_epoch: Option<&str>,
) -> Result<Option<SessionIdentity>, proto::RpcError> {
    if let Some(sid) = session_id
        && sid.trim().is_empty()
    {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "session_id must not be empty"));
    }
    if let Some(epoch) = expected_epoch
        && epoch.trim().is_empty()
    {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "expected_epoch must not be empty"));
    }
    let current = SessionIdentity::current(&conn.host).await;
    if let Some(sid) = session_id
        && current.as_ref().map(|c| c.id.as_str()) != Some(sid)
    {
        return Err(proto::RpcError::coded("unknown_session", format!("session `{sid}` is not open in this process")));
    }
    if let Some(epoch) = expected_epoch
        && current.as_ref().map(|c| c.session_epoch.as_str()) != Some(epoch)
    {
        return Err(proto::RpcError::coded("stale_session", "the session changed since expected_epoch was obtained"));
    }
    Ok(current)
}

async fn require_session_target(
    conn: &Conn,
    session_id: &str,
    expected_epoch: Option<&str>,
) -> Result<SessionIdentity, proto::RpcError> {
    resolve_session_target(conn, Some(session_id), expected_epoch).await?.ok_or_else(|| {
        proto::RpcError::coded("unknown_session", format!("session `{session_id}` is not open in this process"))
    })
}

fn error_pair(e: proto::RpcError) -> (&'static str, String) {
    let code = match e.error_code() {
        Some("unknown_session") => "unknown_session",
        Some("stale_session") => "stale_session",
        Some("denied") => "denied",
        Some("unavailable") => "unavailable",
        Some("busy") => "busy",
        _ => "invalid_arguments",
    };
    (code, e.message().to_owned())
}

fn resolve_workspace_host<'a>(conn: &'a Conn, cwd: &str) -> Result<&'a Arc<Host>, proto::RpcError> {
    if cwd.trim().is_empty() {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "cwd must not be empty"));
    }
    let req = dunce::canonicalize(std::path::Path::new(cwd)).unwrap_or_else(|_| std::path::PathBuf::from(cwd));
    let host_cwd = dunce::canonicalize(&conn.host.cwd).unwrap_or_else(|_| conn.host.cwd.clone());
    let host_root = conn.host.workspace_root();
    if req == host_cwd || req == host_root {
        Ok(&conn.host)
    } else {
        Err(proto::RpcError::coded("unknown_session", format!("workspace `{cwd}` is not open in this process")))
    }
}

async fn validate_registration_scope(
    conn: &Conn,
    scope: Option<proto::RegistrationScopeKind>,
    session_id: Option<&str>,
) -> Result<ResolvedRegistrationScope, proto::RpcError> {
    match scope {
        Some(proto::RegistrationScopeKind::All) => {
            if !conn.is_owner() {
                return Err(proto::RpcError::coded("denied", "scope `all` is only allowed on the primary connection"));
            }
            if session_id.is_some() {
                return Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_id cannot be set when scope is `all`",
                ));
            }
            Ok(ResolvedRegistrationScope::All)
        }
        Some(proto::RegistrationScopeKind::Session) => {
            let sid = session_id.ok_or_else(|| {
                proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_id is required when scope is `session`",
                )
            })?;
            require_session_target(conn, sid, None).await?;
            Ok(ResolvedRegistrationScope::Session(sid.to_owned()))
        }
        None => {
            if let Some(sid) = session_id {
                require_session_target(conn, sid, None).await?;
                Ok(ResolvedRegistrationScope::Session(sid.to_owned()))
            } else if conn.is_owner() {
                Ok(ResolvedRegistrationScope::All)
            } else if let Some(current) = SessionIdentity::current(&conn.host).await {
                Ok(ResolvedRegistrationScope::Session(current.id))
            } else {
                Ok(ResolvedRegistrationScope::All)
            }
        }
    }
}

pub(crate) async fn call_service_scoped(
    host: &Host,
    service: &str,
    method: &str,
    args: Vec<J>,
    session_scoped: bool,
) -> Result<J, proto::RpcError> {
    let req_cancel = request_cancel();
    let session_cancel = session_scoped.then(|| host.session_cancel_token());
    match mare_shared::cancel::or_cancel_both(
        call_service(host, service, method, args),
        &req_cancel,
        session_cancel.as_ref(),
    )
    .await
    {
        Ok(res) => res.map_err(failure),
        Err(_) => Err(proto::RpcError::core(proto::ErrorCode::Cancelled, format!("`{service}.{method}` cancelled"))),
    }
}

/// A session operation that commits (switch, fork, archive, delete, transition). The request
/// may cancel it only before it starts: once started it runs in the session's own writer and
/// finishes regardless, so the reply reports what actually happened instead of `cancelled`
/// (M8-CG #1). A request cancelled before the start is refused as before.
pub(crate) async fn call_service_committing(
    host: &Host,
    service: &str,
    method: &str,
    args: Vec<J>,
) -> Result<J, proto::RpcError> {
    if request_cancel().is_cancelled() {
        return Err(proto::RpcError::core(proto::ErrorCode::Cancelled, format!("`{service}.{method}` cancelled")));
    }
    call_service(host, service, method, args).await.map_err(failure)
}

/// After a committed switch: the session that is now active, read without a cancellation race.
pub(crate) async fn committed_session_info(host: &Host) -> Result<J, proto::RpcError> {
    let info = call_service(host, "session", "info", vec![]).await.map_err(failure)?;
    Ok(wire_session_json(host, info))
}

fn ok() -> J {
    json!({ "ok": true })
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
        // the full catalog builds: no contract method collides with a protocol method
        super::schema_text().unwrap();
    }
}
