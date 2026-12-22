//! `mare.subagent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.

mod approvals;
pub(crate) mod inheritance;
mod resume_narrowing;
mod runtime;

use std::path::PathBuf;

use mlua::{Lua, Table, UserData, UserDataRegistry, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::Host;
use crate::agent_registry::{
    AgentEntry, AgentInfo, AgentRegistry, AgentStatus, BeginResumeError, ChildTranscriptOpen, ChildTranscriptSnapshot,
    ResumeSpec, SteerMessage, try_send_steer,
};
use mare_kernel::TapEvent;
use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua, json_to_lua_lossless_bounded, lua_to_json, rt_err};

use approvals::origin_of;
use inheritance::{
    apply_inheritance, inherits_parent_preset, parent_permission_sync, validate_and_resolve_history_model,
};
use runtime::{
    ChildEndMeta, ChildRuntimeArgs, current_session_scope, parent_session_identity, spawn_child_thread,
    spawn_child_thread_for_resume,
};

pub use crate::approvals::child_events::{ChildApproval, ChildEvent, ChildEventsRx};

/// The host that owns this VM, so `mare.subagent.start` can read the parent's permission preset.
pub struct ParentHost(pub std::sync::Weak<Host>);
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
#[derive(Clone, Default)]
struct ToolCeiling {
    names: Option<std::collections::HashSet<String>>,
    sources: std::collections::HashSet<String>,
    discovery_names: Option<std::collections::HashSet<String>>,
    denied: std::collections::HashSet<String>,
    discovered: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(String, String)>>>,
}

impl ToolCeiling {
    fn allows(&self, name: &str, source: Option<&str>) -> bool {
        let Some(names) = &self.names else {
            return true;
        };
        if self.denied.contains(name) {
            return false;
        }
        match self.discovered.lock() {
            Ok(tools) => {
                if let Some((_, allowed_source)) = tools.iter().find(|(allowed, _)| allowed == name) {
                    return source.is_some_and(|src| src == allowed_source);
                }
            }
            Err(_) => return false,
        }
        if self.discovery_names.as_ref().is_some_and(|allowed| allowed.contains(name)) {
            return match source.filter(|src| !src.is_empty()) {
                Some(src) => self.sources.contains(src),
                None => false,
            };
        }
        if names.contains(name) {
            return true;
        }
        match source.filter(|src| !src.is_empty()) {
            Some(src) => self.discovery_names.is_none() && self.sources.contains(src),
            None => false,
        }
    }

    fn allows_name(&self, name: &str) -> bool {
        if self.denied.contains(name) {
            return false;
        }
        self.names.as_ref().is_none_or(|names| names.contains(name))
            || self.discovered.lock().is_ok_and(|tools| tools.iter().any(|(n, _)| n == name))
            || (!self.sources.is_empty() && self.discovery_names.as_ref().is_some_and(|names| names.contains(name)))
    }

    fn allows_discovered(&self, name: &str, source: Option<&str>) -> bool {
        let Some(source) = source.filter(|src| !src.is_empty()) else {
            return false;
        };
        if self.names.is_none() || self.denied.contains(name) || !self.sources.contains(source) {
            return false;
        }
        if !self.names.as_ref().is_some_and(|names| names.contains(name))
            && self.discovery_names.as_ref().is_some_and(|names| !names.contains(name))
        {
            return false;
        }
        let Ok(mut tools) = self.discovered.lock() else {
            return false;
        };
        if let Some((_, allowed_source)) = tools.iter().find(|(allowed, _)| allowed == name) {
            return allowed_source == source;
        }
        tools.insert((name.to_owned(), source.to_owned()));
        true
    }

    fn allows_source(&self, source: &str) -> bool {
        if source.is_empty() {
            return false;
        }
        if self.names.is_none() {
            return true;
        }
        self.sources.contains(source)
    }

    fn allowed_names(&self) -> Vec<String> {
        let mut names = self.names.clone().unwrap_or_default();
        if let Some(discovery_names) = &self.discovery_names {
            names.extend(discovery_names.iter().cloned());
        }
        if let Ok(discovered) = self.discovered.lock() {
            names.extend(discovered.iter().map(|(name, _)| name.clone()));
        }
        names.retain(|name| !self.denied.contains(name));
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        names
    }
}
struct SessionScopeState {
    active: crate::agent_tree::Scope,
    pending_drains: Vec<crate::agent_tree::Scope>,
    draining: bool,
}
struct SessionScope(std::sync::Arc<std::sync::Mutex<SessionScopeState>>);

struct SessionDrainGuard {
    state: std::sync::Arc<std::sync::Mutex<SessionScopeState>>,
    root: crate::agent_tree::Scope,
}
impl Drop for SessionDrainGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        if st.active.cancel.is_cancelled() {
            let old = std::mem::replace(&mut st.active, self.root.session_scope());
            if old.active_count() > 0 {
                st.pending_drains.push(old);
            }
        }
        st.pending_drains.retain(|s| s.active_count() > 0);
        st.draining = false;
    }
}
const MAX_CHILD_BINDINGS: usize = 256;

#[derive(Default)]
struct ChildBindingMap {
    by_subagent: std::collections::HashMap<String, serde_json::Value>,
    running: std::collections::HashSet<String>,
    finished_order: std::collections::VecDeque<String>,
}

impl ChildBindingMap {
    fn prune_finished(&mut self, mut is_retained: impl FnMut(&str) -> bool) {
        self.finished_order.retain(|id| {
            if !self.by_subagent.contains_key(id) {
                return false;
            }
            if is_retained(id) {
                true
            } else {
                self.by_subagent.remove(id);
                false
            }
        });
        // Fallback safety cap: only evict finished bindings, never live running children.
        while self.by_subagent.len() > MAX_CHILD_BINDINGS {
            let Some(oldest) = self.finished_order.pop_front() else {
                break;
            };
            self.by_subagent.remove(&oldest);
        }
    }

    fn insert_for_parent(
        &mut self,
        subagent_id: String,
        parent_id: &str,
        parent_epoch: &str,
        is_retained: impl FnMut(&str) -> bool,
    ) {
        self.by_subagent.retain(|_, v| {
            v.get("parent_session_id").and_then(serde_json::Value::as_str) == Some(parent_id)
                && v.get("parent_session_epoch").and_then(serde_json::Value::as_str) == Some(parent_epoch)
        });
        self.running.retain(|id| self.by_subagent.contains_key(id));
        self.finished_order.retain(|id| self.by_subagent.contains_key(id));
        let binding = serde_json::json!({
            "subagent_id": subagent_id,
            "parent_session_id": parent_id,
            "parent_session_epoch": parent_epoch,
        });
        self.by_subagent.insert(subagent_id.clone(), binding);
        self.running.insert(subagent_id.clone());
        self.finished_order.retain(|id| id != &subagent_id);
        self.prune_finished(is_retained);
    }

    fn mark_finished(&mut self, subagent_id: &str, is_retained: impl FnMut(&str) -> bool) {
        self.running.remove(subagent_id);
        if self.by_subagent.contains_key(subagent_id) && !self.finished_order.iter().any(|id| id == subagent_id) {
            self.finished_order.push_back(subagent_id.to_owned());
        }
        self.prune_finished(is_retained);
    }
}

#[derive(Clone, Default)]
pub(super) struct ChildBindings(std::sync::Arc<std::sync::Mutex<ChildBindingMap>>);

impl ChildBindings {
    pub(super) fn mark_finished(&self, subagent_id: &str, registry: &AgentRegistry) {
        let retained: std::collections::HashSet<String> =
            registry.list().into_iter().map(|info| info.subagent_id).collect();
        if let Ok(mut guard) = self.0.lock() {
            guard.mark_finished(subagent_id, |id| retained.contains(id));
        }
    }
}
static NEXT_CHILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
const DEFAULT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChildError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ChildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

pub struct AgentHandle {
    id: String,
    info: AgentInfo,
    events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    result: watch::Receiver<Option<Result<serde_json::Value, ChildError>>>,
    cancel: CancellationToken,
    cancel_scope: Option<crate::agent_tree::Scope>,
    inherits_parent_preset: bool,
    steer: mpsc::Sender<SteerMessage>,
}

impl UserData for AgentHandle {
    fn register(m: &mut UserDataRegistry<Self>) {
        use mare_shared::lua::reg;
        reg::sync_method(m, "mare.SubagentHandle", "subagent_id", |_, this, ()| Ok(this.id.clone()));
        reg::sync_method(m, "mare.SubagentHandle", "info", |lua, this, ()| {
            json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(&this.info).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            )
        });
        // next_event() -> {name, payload} | nil when finished
        reg::async_method(m, "mare.SubagentHandle", "next_event", |lua, this, ()| async move {
            match this.events.lock().await.recv().await {
                Some(ev) => {
                    let t = lua.create_table()?;
                    t.set("name", ev.name)?;
                    t.set("payload", json_to_lua(&lua, &ev.payload)?)?;
                    Ok(Value::Table(t))
                }
                None => Ok(Value::Nil),
            }
        });
        // wait() -> result {text, messages, usage} (raises on failure)
        reg::async_method(m, "mare.SubagentHandle", "wait", |lua, this, ()| async move {
            // Completion belongs to the handle, never to an individual waiter. Each call
            // owns its subscription, so cancellation cannot consume a receiver or retain
            // an exclusive lock needed by a later Lua coroutine.
            let mut receiver = this.result.clone();
            let result = receiver
                .wait_for(Option::is_some)
                .await
                .map(|value| value.clone().unwrap())
                .unwrap_or_else(|_| Err(ChildError::Failed("agent task dropped".into())));
            match result {
                Ok(v) => json_to_lua(&lua, &v),
                Err(ChildError::Cancelled) => Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "cancelled",
                    message: "cancelled".into(),
                })),
                Err(ChildError::Failed(msg)) => Err(rt_err(msg)),
            }
        });
        reg::sync_method(m, "mare.SubagentHandle", "cancel", |_, this, ()| {
            if let Some(scope) = &this.cancel_scope {
                scope.cancel_as("parent");
            } else {
                this.cancel.cancel();
            }
            Ok(())
        });
        reg::sync_method(m, "mare.SubagentHandle", "steer", |lua, this, text: String| {
            let sync = match (this.inherits_parent_preset, this.cancel_scope.as_ref()) {
                (true, Some(scope)) => Some(parent_permission_sync(lua, scope)?),
                _ => None,
            };
            try_send_steer(&this.steer, text, peer_caller_source(lua), sync).map_err(rt_err)
        });
    }
}

pub struct SubagentTranscriptReader {
    snapshot: ChildTranscriptSnapshot,
    cursor: AsyncMutex<Option<mare_kernel::EventCursor>>,
    closed: CancellationToken,
}

impl SubagentTranscriptReader {
    fn from_open(open: ChildTranscriptOpen) -> Self {
        match open {
            ChildTranscriptOpen::Live(attached) => Self {
                snapshot: attached.snapshot,
                cursor: AsyncMutex::new(Some(attached.cursor)),
                closed: CancellationToken::new(),
            },
            ChildTranscriptOpen::Finished(snapshot) => {
                Self { snapshot, cursor: AsyncMutex::new(None), closed: CancellationToken::new() }
            }
        }
    }
}

impl UserData for SubagentTranscriptReader {
    fn register(m: &mut UserDataRegistry<Self>) {
        use mare_shared::lua::reg;
        reg::sync_method(m, "mare.SubagentTranscriptReader", "snapshot", |lua, this, ()| {
            json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(&this.snapshot).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            )
        });
        reg::async_method(m, "mare.SubagentTranscriptReader", "next_event", |lua, this, ()| async move {
            let mut guard = this.cursor.lock().await;
            let Some(cursor) = guard.as_mut() else {
                return Ok(Value::Nil);
            };
            let next = tokio::select! {
                biased;
                _ = this.closed.cancelled() => None,
                rec = cursor.recv() => rec,
            };
            let Some(rec) = next else {
                *guard = None;
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            match rec {
                mare_kernel::CursorRecord::Event { event, .. } => {
                    t.set("kind", "event")?;
                    t.set("seq", event.seq)?;
                    t.set("name", event.name)?;
                    t.set("payload", json_to_lua(&lua, &event.payload)?)?;
                }
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    t.set("kind", "cursor_lagged")?;
                    t.set("from_seq", from_seq)?;
                    t.set("to_seq", to_seq)?;
                }
                mare_kernel::CursorRecord::Dropped { count, .. } => {
                    t.set("kind", "cursor_dropped")?;
                    t.set("count", count)?;
                }
            }
            Ok(Value::Table(t))
        });
        reg::sync_method(m, "mare.SubagentTranscriptReader", "close", |_, this, ()| {
            this.closed.cancel();
            if let Ok(mut guard) = this.cursor.try_lock() {
                *guard = None;
            }
            Ok(())
        });
    }
}

fn peer_caller_source(lua: &Lua) -> Option<String> {
    let caller = mare_kernel::current_export_caller()?;
    let is_peer = lua
        .app_data_ref::<std::sync::Weak<mare_kernel::KernelInner>>()
        .and_then(|w| mare_kernel::Kernel::from_weak(&w))
        .is_some_and(|k| k.is_peer_caller(Some(caller)));
    is_peer.then(|| "peer".to_string())
}

fn resolve_cwd(lua: &Lua, spec: &serde_json::Value) -> PathBuf {
    spec.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from).unwrap_or_else(|| {
        lua.globals()
            .get::<Table>("mare")
            .and_then(|m| m.get::<String>("cwd"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
    })
}

pub(super) struct ChildTrust {
    pub(super) project_trusted: bool,
    pub(super) trust_arg: Option<String>,
    pub(super) trust_source: Option<String>,
    pub(super) approve_mcps: bool,
}

async fn resolve_child_trust(lua: &Lua, child_cwd: &std::path::Path) -> ChildTrust {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else {
        return ChildTrust { project_trusted: false, trust_arg: None, trust_source: None, approve_mcps: false };
    };
    let parent_args = lua.globals().get::<Table>("mare").and_then(|m| m.get::<Table>("args")).ok();
    let parent_trust_arg = parent_args.as_ref().and_then(|a| a.get::<Option<String>>("trust").ok().flatten());
    let parent_trust_source = parent_args.as_ref().and_then(|a| a.get::<Option<String>>("trust_source").ok().flatten());
    let parent_approve_mcps =
        parent_args.as_ref().and_then(|a| a.get::<Option<bool>>("approve_mcps").ok().flatten()).unwrap_or(false);

    let rr = mare_shared::project::resource_root(child_cwd);
    let subject = mare_shared::project::trust_subject(&rr);
    let child_root = dunce::canonicalize(subject).unwrap_or_else(|_| subject.to_path_buf());
    let same_ws = child_root == host.workspace_root();
    let cli_trust = host.startup_cli_trust();
    let host_trusted = host.is_project_trusted();
    let no_user_plugins = host.no_user_plugins();
    let project_trusted = if same_ws {
        cli_trust != Some(false) && host_trusted
    } else {
        let child_cwd = child_cwd.to_path_buf();
        tokio::task::spawn_blocking(move || {
            crate::resolve_workspace_trust(&child_cwd, false, host_trusted, cli_trust, no_user_plugins)
        })
        .await
        .unwrap_or(false)
    };
    if cli_trust == Some(false) {
        return ChildTrust {
            project_trusted,
            trust_arg: Some("untrusted".into()),
            trust_source: Some("cli".into()),
            approve_mcps: false,
        };
    }
    if same_ws {
        let trust_arg = if project_trusted {
            parent_trust_arg.as_ref().map(|_| "trusted".to_owned())
        } else {
            parent_trust_arg.as_deref().map(|v| match v {
                "untrusted" | "undecided" | "none" => v.to_owned(),
                _ => "untrusted".to_owned(),
            })
        };
        ChildTrust {
            project_trusted,
            trust_arg,
            trust_source: parent_trust_source,
            approve_mcps: project_trusted && parent_approve_mcps,
        }
    } else {
        ChildTrust {
            project_trusted,
            trust_arg: Some(if project_trusted { "trusted" } else { "untrusted" }.into()),
            trust_source: project_trusted.then(|| "saved".into()),
            approve_mcps: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForkSelection {
    None,
    All,
    LastCompleted(std::num::NonZeroU32),
}

#[derive(Clone, Debug)]
pub(crate) struct ForkSeed {
    pub(crate) source_session_id: String,
    pub(crate) source_leaf_entry_id: String,
    pub(crate) messages: Vec<serde_json::Value>,
    pub(crate) completed_turn_ends: Vec<std::num::NonZeroUsize>,
    pub(crate) source_model: Option<String>,
    pub(crate) source_effort: Option<String>,
}

enum StartError {
    Coded(String, String),
    Other(mlua::Error),
}

impl StartError {
    fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Coded(code.into(), message.into())
    }

    fn message(&self) -> String {
        match self {
            Self::Coded(_, msg) => msg.clone(),
            Self::Other(err) => mare_shared::errors::internal_message(&err.to_string()),
        }
    }
}

impl From<mlua::Error> for StartError {
    fn from(err: mlua::Error) -> Self {
        Self::Other(err)
    }
}

fn coded_result(lua: &Lua, code: &str, message: &str) -> mlua::Result<(bool, Value)> {
    let err = mare_shared::lua_error::error_value(lua, code, message, Value::Nil)?;
    Ok((false, Value::Table(err)))
}

fn parse_fork_selection(spec: &serde_json::Value) -> Result<ForkSelection, StartError> {
    match spec.get("fork") {
        None | Some(serde_json::Value::Null) => Ok(ForkSelection::None),
        Some(serde_json::Value::String(s)) if s == "none" => Ok(ForkSelection::None),
        Some(serde_json::Value::String(s)) if s == "all" => Ok(ForkSelection::All),
        Some(serde_json::Value::Number(n)) => {
            let Some(u) = n.as_u64() else {
                return Err(StartError::coded("invalid_arguments", "fork must be none, all, or a positive integer"));
            };
            let Some(nz) = u32::try_from(u).ok().and_then(std::num::NonZeroU32::new) else {
                return Err(StartError::coded("invalid_arguments", "fork must be none, all, or a positive integer"));
            };
            Ok(ForkSelection::LastCompleted(nz))
        }
        Some(_) => Err(StartError::coded("invalid_arguments", "fork must be none, all, or a positive integer")),
    }
}

#[derive(Clone, Debug)]
struct ForkParentIdentity {
    session_id: String,
    session_epoch: String,
}

fn capture_parent_identity(host: &Host) -> Result<ForkParentIdentity, StartError> {
    let Some(info) = host.session_info()? else {
        return Err(StartError::coded("unavailable", "session service is required to fork a subagent"));
    };
    let session_id = info
        .get::<Option<String>>("session_id")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StartError::coded("unavailable", "parent session identity is unavailable"))?;
    let session_epoch = info
        .get::<Option<String>>("session_epoch")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StartError::coded("unavailable", "parent session epoch is unavailable"))?;
    Ok(ForkParentIdentity { session_id, session_epoch })
}

fn extract_exec_fork_context(lua: &Lua) -> (Option<String>, Option<CancellationToken>, Option<CancellationToken>) {
    let Some(ectx) = mare_shared::exec_ctx::current(lua) else {
        return (None, None, None);
    };
    let call_id = ectx.get::<Option<String>>("tool_call_id").ok().flatten().filter(|s| !s.is_empty());
    let token_of = |key: &str| {
        ectx.get::<Option<Value>>(key).ok().flatten().and_then(|v| match v {
            Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
            _ => None,
        })
    };
    (call_id, token_of("cancel"), token_of("run_cancel"))
}

fn is_fork_cancelled(exec_cancel: Option<&CancellationToken>, run_cancel: Option<&CancellationToken>) -> bool {
    exec_cancel.is_some_and(CancellationToken::is_cancelled) || run_cancel.is_some_and(CancellationToken::is_cancelled)
}

async fn cancel_signal(exec_cancel: Option<&CancellationToken>, run_cancel: Option<&CancellationToken>) {
    match (exec_cancel, run_cancel) {
        (Some(a), Some(b)) => tokio::select! {
            _ = a.cancelled() => {}
            _ = b.cancelled() => {}
        },
        (Some(a), None) => a.cancelled().await,
        (None, Some(b)) => b.cancelled().await,
        (None, None) => std::future::pending::<()>().await,
    }
}

fn map_session_error(lua: &Lua, err: mlua::Error) -> StartError {
    if let Some(table) = mare_shared::lua_error::recall_mlua_error(lua, &err)
        && let Ok(code) = table.get::<String>("code")
    {
        let message = table.get::<String>("message").unwrap_or_else(|_| err.to_string());
        if code == "session.no_history" {
            return StartError::coded("unavailable", message);
        }
        if mare_shared::lua_error::is_valid_error_code(&code) {
            return StartError::coded(code, message);
        }
    }
    StartError::Other(err)
}

fn warn_lua_or_tracing(lua: &Lua, message: &str) {
    tracing::warn!("{message}");
    if let Ok(mare) = lua.globals().get::<Table>("mare")
        && let Ok(log) = mare.get::<mlua::Function>("log")
    {
        let _ = log.call::<()>(("warn", message));
    }
}

async fn delete_snapshot_via_session(lua: &Lua, host: &Host, snapshot_id: &str) -> Result<(), String> {
    let Some(svc) = host.service_table(crate::frontend::SESSION_SERVICE) else {
        return Err(format!("temporary snapshot {snapshot_id} could not be deleted: session service unavailable"));
    };
    let delete_fn: mlua::Function =
        svc.get("delete").map_err(|e| format!("temporary snapshot {snapshot_id} could not be deleted: {e}"))?;
    let mut mv = mlua::MultiValue::new();
    mv.push_back(Value::Table(svc));
    mv.push_back(Value::String(
        lua.create_string(snapshot_id)
            .map_err(|e| format!("temporary snapshot {snapshot_id} could not be deleted: {e}"))?,
    ));
    let fut = mare_shared::exec_ctx::scoped_call(lua, None, delete_fn, mv)
        .map_err(|e| format!("temporary snapshot {snapshot_id} could not be deleted: {e}"))?;
    fut.await.map(|_| ()).map_err(|e| {
        let msg = mare_shared::lua_error::recall_code_message(lua, &e)
            .unwrap_or_else(|| mare_shared::errors::internal_message(&e.to_string()));
        format!("temporary snapshot {snapshot_id} could not be deleted: {msg}")
    })
}

struct SnapCleanupGuard {
    lua: Lua,
    host: std::sync::Weak<Host>,
    snap_id: Option<String>,
}

const SNAPSHOT_CANCEL_CLEANUP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn extract_snapshot_id(val: &Value) -> Option<String> {
    match val {
        Value::Table(snap) => snap.get::<Option<String>>("session_id").ok().flatten().filter(|s| !s.is_empty()),
        _ => None,
    }
}

async fn cleanup_snapshot_join_result(
    lua: &Lua,
    host: &std::sync::Weak<Host>,
    join_res: Result<Result<Value, StartError>, tokio::task::JoinError>,
) {
    let Ok(Ok(val)) = join_res else {
        return;
    };
    let Some(id) = extract_snapshot_id(&val) else {
        return;
    };
    let Some(host) = host.upgrade() else {
        warn_lua_or_tracing(lua, &format!("temporary snapshot {id} could not be deleted: host unavailable"));
        return;
    };
    if let Err(err) = delete_snapshot_via_session(lua, &host, &id).await {
        warn_lua_or_tracing(lua, &err);
    }
}

/// Continuously owns cleanup of an in-flight `session.snapshot` call across cancellation and
/// future drops before `SnapCleanupGuard` receives `snap_id`.
struct PendingSnapshotGuard {
    lua: Lua,
    host: std::sync::Weak<Host>,
    task: Option<tokio::task::JoinHandle<Result<Value, StartError>>>,
    cleanup_guard: SnapCleanupGuard,
}

impl PendingSnapshotGuard {
    fn new(lua: Lua, host: std::sync::Weak<Host>, task: tokio::task::JoinHandle<Result<Value, StartError>>) -> Self {
        let cleanup_guard = SnapCleanupGuard { lua: lua.clone(), host: host.clone(), snap_id: None };
        Self { lua, host, task: Some(task), cleanup_guard }
    }

    async fn finish_and_cleanup(&mut self) {
        if self.task.is_some() {
            enum WaitOutcome {
                Joined(Result<Result<Value, StartError>, tokio::task::JoinError>),
                TimedOut,
            }
            let outcome = {
                let task_ref = self.task.as_mut().expect("snapshot task armed");
                tokio::select! {
                    biased;
                    join_res = task_ref => WaitOutcome::Joined(join_res),
                    _ = tokio::time::sleep(SNAPSHOT_CANCEL_CLEANUP_WAIT) => WaitOutcome::TimedOut,
                }
            };
            match outcome {
                WaitOutcome::Joined(join_res) => {
                    self.task = None;
                    if let Ok(Ok(val)) = join_res
                        && let Some(id) = extract_snapshot_id(&val)
                    {
                        self.cleanup_guard.snap_id = Some(id);
                    }
                }
                WaitOutcome::TimedOut => {
                    if let Some(task) = self.task.take() {
                        let lua = self.lua.clone();
                        let host = self.host.clone();
                        tokio::task::spawn_local(async move {
                            let join_res = task.await;
                            cleanup_snapshot_join_result(&lua, &host, join_res).await;
                        });
                    }
                    return;
                }
            }
        }
        if let Err(err) = self.cleanup_guard.cleanup_now().await {
            warn_lua_or_tracing(&self.lua, &err);
        }
    }
}

impl Drop for PendingSnapshotGuard {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let lua = self.lua.clone();
        let host = self.host.clone();
        tokio::task::spawn_local(async move {
            let join_res = task.await;
            cleanup_snapshot_join_result(&lua, &host, join_res).await;
        });
    }
}

impl SnapCleanupGuard {
    async fn cleanup_now(&mut self) -> Result<(), String> {
        let Some(id) = self.snap_id.clone() else {
            return Ok(());
        };
        let Some(host) = self.host.upgrade() else {
            self.snap_id = None;
            return Err(format!("temporary snapshot {id} could not be deleted: host unavailable"));
        };
        let res = delete_snapshot_via_session(&self.lua, &host, &id).await;
        self.snap_id = None;
        res
    }
}

impl Drop for SnapCleanupGuard {
    fn drop(&mut self) {
        if let Some(id) = self.snap_id.take()
            && let Some(host) = self.host.upgrade()
        {
            let lua = self.lua.clone();
            tokio::task::spawn_local(async move {
                if let Err(err) = delete_snapshot_via_session(&lua, &host, &id).await {
                    warn_lua_or_tracing(&lua, &err);
                }
            });
        }
    }
}

async fn call_session_with_options(
    lua: &Lua,
    host: &Host,
    method: &str,
    options: serde_json::Value,
) -> Result<Value, StartError> {
    let svc = host
        .service_table(crate::frontend::SESSION_SERVICE)
        .ok_or_else(|| StartError::coded("unavailable", "session service is required to fork a subagent"))?;
    let func: mlua::Function = svc.get(method)?;
    let opts_val = json_to_lua(lua, &options)?;
    let mut mv = mlua::MultiValue::new();
    mv.push_back(Value::Table(svc));
    mv.push_back(opts_val);
    let fut = mare_shared::exec_ctx::scoped_call(lua, None, func, mv)?;
    let results = fut.await.map_err(|e| map_session_error(lua, e))?;
    Ok(results.into_iter().next().unwrap_or(Value::Nil))
}

async fn prepare_fork(
    lua: &Lua,
    host: &std::sync::Arc<Host>,
    parent: &ForkParentIdentity,
    selection: ForkSelection,
    initiating_call: Option<&str>,
    exec_cancel: Option<&CancellationToken>,
    run_cancel: Option<&CancellationToken>,
) -> Result<Option<(ForkSeed, SnapCleanupGuard)>, StartError> {
    if selection == ForkSelection::None {
        return Ok(None);
    }
    if is_fork_cancelled(exec_cancel, run_cancel) {
        return Err(StartError::coded("cancelled", "subagent preparation was cancelled"));
    }
    let mut snap_opts = serde_json::Map::new();
    snap_opts.insert("session_id".into(), serde_json::Value::String(parent.session_id.clone()));
    if let ForkSelection::LastCompleted(n) = selection {
        snap_opts.insert("last_completed_turns".into(), serde_json::Value::from(n.get()));
    }
    if let Some(call_id) = initiating_call {
        snap_opts.insert("initiating_tool_call_id".into(), serde_json::Value::String(call_id.to_owned()));
    }
    let lua_for_snap = lua.clone();
    let host_for_snap = std::sync::Arc::clone(host);
    let opts_for_snap = serde_json::Value::Object(snap_opts);
    let mut pending_snap = PendingSnapshotGuard::new(
        lua.clone(),
        std::sync::Arc::downgrade(host),
        tokio::task::spawn_local(async move {
            call_session_with_options(&lua_for_snap, &host_for_snap, "snapshot", opts_for_snap).await
        }),
    );
    let snap_val = tokio::select! {
        biased;
        _ = cancel_signal(exec_cancel, run_cancel) => {
            pending_snap.finish_and_cleanup().await;
            return Err(StartError::coded("cancelled", "subagent preparation was cancelled"));
        }
        join_res = pending_snap.task.as_mut().expect("snapshot task armed") => {
            pending_snap.task = None;
            join_res.map_err(|e| StartError::coded("internal", format!("session snapshot task failed: {e}")))??
        }
    };
    let Value::Table(snap) = snap_val else {
        return Err(StartError::coded("invalid_arguments", "session snapshot returned unexpected value"));
    };
    let snap_id = snap
        .get::<Option<String>>("session_id")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StartError::coded("invalid_arguments", "temporary snapshot is missing session_id"))?;
    let mut guard =
        SnapCleanupGuard { lua: lua.clone(), host: std::sync::Arc::downgrade(host), snap_id: Some(snap_id.clone()) };

    let prep_result: Result<ForkSeed, StartError> = async {
        let snap_parent = snap.get::<Option<String>>("parent_session_id")?;
        if snap_parent.as_deref() != Some(parent.session_id.as_str()) {
            return Err(StartError::coded(
                "invalid_arguments",
                "snapshot parent does not match the initiating session",
            ));
        }
        let snap_leaf = snap.get::<Option<String>>("leaf_entry_id")?;
        let source_leaf =
            snap.get::<Option<String>>("source_leaf_entry_id")?.filter(|s| !s.is_empty()).ok_or_else(|| {
                StartError::coded("invalid_arguments", "temporary snapshot is missing source_leaf_entry_id")
            })?;

        let ctx_val = tokio::select! {
            biased;
            _ = cancel_signal(exec_cancel, run_cancel) => {
                return Err(StartError::coded("cancelled", "subagent preparation was cancelled"));
            }
            res = call_session_with_options(
                lua,
                host,
                "snapshot_context",
                serde_json::json!({ "session_id": snap_id, "allow_memory": false }),
            ) => res?,
        };
        let Value::Table(context) = ctx_val else {
            return Err(StartError::coded("invalid_arguments", "snapshot_context returned unexpected value"));
        };
        let persisted = context.get::<Option<bool>>("persisted")?.unwrap_or(false);
        let ctx_sid = context.get::<Option<String>>("session_id")?;
        let ctx_leaf = context.get::<Option<String>>("leaf_entry_id")?;
        if !persisted || ctx_sid.as_deref() != Some(snap_id.as_str()) || ctx_leaf != snap_leaf {
            return Err(StartError::coded("invalid_arguments", "temporary snapshot changed while preparing the child"));
        }

        if is_fork_cancelled(exec_cancel, run_cancel) {
            return Err(StartError::coded("cancelled", "subagent preparation was cancelled"));
        }
        let current = capture_parent_identity(host)?;
        if current.session_id != parent.session_id || current.session_epoch != parent.session_epoch {
            return Err(StartError::coded("stale_session", "parent session changed while preparing the child"));
        }

        let msgs_val: Value = context.get("messages")?;
        let messages = match lua_to_json(lua, msgs_val)? {
            serde_json::Value::Array(arr) => arr,
            _ => return Err(StartError::coded("invalid_arguments", "snapshot_context messages must be an array")),
        };

        let mut completed_turn_ends = Vec::new();
        let indices_val: Value = context.get("completed_turn_indices")?;
        if !indices_val.is_nil() {
            let serde_json::Value::Array(indices) = lua_to_json(lua, indices_val)? else {
                return Err(StartError::coded("invalid_arguments", "invalid completed history boundaries"));
            };
            let count = messages.len();
            for value in indices {
                let Some(index) = value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(std::num::NonZeroUsize::new)
                    .filter(|n| n.get() <= count)
                else {
                    return Err(StartError::coded("invalid_arguments", "invalid completed history boundary"));
                };
                if completed_turn_ends.last().is_some_and(|last: &std::num::NonZeroUsize| *last >= index) {
                    return Err(StartError::coded(
                        "invalid_arguments",
                        "completed history boundaries must be ordered and unique",
                    ));
                }
                completed_turn_ends.push(index);
            }
        }

        let source_model = context.get::<Option<String>>("model")?;
        let source_effort = context.get::<Option<String>>("effort")?;
        if let Some(effort) = source_effort.as_deref()
            && effort.is_empty()
        {
            return Err(StartError::coded("invalid_arguments", "snapshot source effort must be a non-empty string"));
        }
        if !messages.is_empty() {
            let model_ref = source_model
                .as_deref()
                .filter(|m| !m.is_empty())
                .ok_or_else(|| StartError::coded("invalid_arguments", "cannot identify the snapshot's source model"))?;
            let llm_svc = host.service_table(mare_shared::LLM_SERVICE_NAME).ok_or_else(|| {
                StartError::coded("unavailable", "cannot identify the source model of forked history")
            })?;
            let resolve: mlua::Function = llm_svc.get("resolve")?;
            let resolved: Option<Table> = resolve.call_async((llm_svc, model_ref)).await?;
            if resolved.is_none() {
                return Err(StartError::coded("invalid_arguments", "snapshot source model is unavailable"));
            }
        }

        Ok(ForkSeed {
            source_session_id: parent.session_id.clone(),
            source_leaf_entry_id: source_leaf,
            messages,
            completed_turn_ends,
            source_model,
            source_effort,
        })
    }
    .await;

    match prep_result {
        Ok(seed) => Ok(Some((seed, guard))),
        Err(prep_err) => {
            if let Err(cleanup_err) = guard.cleanup_now().await {
                let code = match &prep_err {
                    StartError::Coded(c, _) if c == "cancelled" || c == "stale_session" => c.clone(),
                    _ => "internal".to_string(),
                };
                return Err(StartError::coded(code, format!("{}; {cleanup_err}", prep_err.message())));
            }
            Err(prep_err)
        }
    }
}

fn validate_start_spec_shape(spec: &serde_json::Value) -> Result<ForkSelection, StartError> {
    if !spec.is_object() {
        return Err(StartError::coded("invalid_arguments", "start requires an options table"));
    }
    let prompt = spec
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| StartError::coded("invalid_arguments", "start requires a string prompt"))?;
    if prompt.trim().is_empty() {
        return Err(StartError::coded("invalid_arguments", "subagent prompt must not be empty"));
    }
    match spec.get(crate::frontend::TOOLS) {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(values)) => {
            for value in values {
                if !value.is_string() {
                    return Err(StartError::coded("invalid_arguments", "tools must contain strings"));
                }
            }
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tools must be an array")),
    }
    match spec.get("name") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::String(s)) => {
            if s.is_empty() || s.len() > 128 || s.trim().is_empty() {
                return Err(StartError::coded(
                    "invalid_arguments",
                    "subagent name must be a non-empty string up to 128 bytes",
                ));
            }
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "name must be a string")),
    }
    if let Some(schema) = spec.get("output_schema").filter(|v| !v.is_null()) {
        mare_shared::schema::OutputSchema::compile(schema.clone())
            .map_err(|e| StartError::coded("invalid_arguments", format!("invalid output_schema: {e}")))?;
    }
    let fork = parse_fork_selection(spec)?;
    if fork != ForkSelection::None && spec.get("messages").is_some_and(|v| !v.is_null()) {
        return Err(StartError::coded("invalid_arguments", "messages and a non-none fork cannot be combined"));
    }
    Ok(fork)
}

/// start{prompt, model, effort, system, cwd, config = {plugins = {...}}, tools = {"read",...},
///       messages = {...} | fork = "none"|"all"|integer, plugins_only = bool}
async fn start_raw(lua: Lua, opts: Value) -> mlua::Result<(bool, Value)> {
    let caller = StartCallerSnapshot {
        peer_source: peer_caller_source(&lua),
        in_tool: mare_shared::exec_ctx::current(&lua).is_some(),
        active_policy: mare_binding::exec_ctx::active(&lua)?.map(|a| a.policy),
        exec_cancel: None,
        run_cancel: None,
    };
    let Value::Table(opts) = opts else {
        return coded_result(&lua, "invalid_arguments", "start requires an options table");
    };
    let spec = match lua_to_json(&lua, Value::Table(opts)) {
        Ok(spec) => spec,
        Err(e) => return coded_result(&lua, "invalid_arguments", &format!("invalid start options: {e}")),
    };
    let fork = match validate_start_spec_shape(&spec) {
        Ok(fork) => fork,
        Err(StartError::Coded(code, msg)) => return coded_result(&lua, &code, &msg),
        Err(StartError::Other(err)) => return Err(err),
    };
    let (initiating_call, exec_cancel, run_cancel) = extract_exec_fork_context(&lua);
    let caller = StartCallerSnapshot { exec_cancel, run_cancel, ..caller };
    let prepared = if fork != ForkSelection::None {
        if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
            && let Some(session) = host.service_table(crate::frontend::SESSION_SERVICE)
            && session
                .get::<Option<mlua::Function>>("switching")?
                .map(|f| f.call::<bool>(session.clone()))
                .transpose()?
                .unwrap_or(false)
        {
            return coded_result(
                &lua,
                "subagent.tree_closed",
                "cannot start a subagent while the session is switching",
            );
        }
        {
            let Some(session_scope) = lua.app_data_ref::<SessionScope>() else {
                return Err(rt_err("agent tree unavailable"));
            };
            let state = session_scope.0.lock().unwrap();
            if state.draining || state.active.cancel.is_cancelled() {
                return coded_result(&lua, "subagent.tree_closed", "agent_tree_closed");
            }
        }
        let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else {
            return coded_result(&lua, "unavailable", "session service is required to fork a subagent");
        };
        let parent = match capture_parent_identity(&host) {
            Ok(p) => p,
            Err(StartError::Coded(code, msg)) => return coded_result(&lua, &code, &msg),
            Err(StartError::Other(err)) => return Err(err),
        };
        match prepare_fork(
            &lua,
            &host,
            &parent,
            fork,
            initiating_call.as_deref(),
            caller.exec_cancel.as_ref(),
            caller.run_cancel.as_ref(),
        )
        .await
        {
            Ok(Some((seed, guard))) => Some((seed, guard)),
            Ok(None) => None,
            Err(StartError::Coded(code, msg)) => return coded_result(&lua, &code, &msg),
            Err(StartError::Other(err)) => return Err(err),
        }
    } else {
        None
    };

    let (seed, guard) = match prepared {
        Some((s, g)) => (Some(s), Some(g)),
        None => (None, None),
    };
    if let Some(mut g) = guard {
        // Delete the temporary snapshot before spawning the child VM/thread so
        // cancelling mid-cleanup cannot leave an unowned running child thread.
        if let Err(cleanup_err) = g.cleanup_now().await {
            warn_lua_or_tracing(&lua, &cleanup_err);
        }
    }
    if fork != ForkSelection::None && is_fork_cancelled(caller.exec_cancel.as_ref(), caller.run_cancel.as_ref()) {
        return coded_result(&lua, "cancelled", "subagent preparation was cancelled");
    }
    match start_prepared(&lua, spec, seed, caller).await {
        Ok((handle, _)) => Ok((true, Value::UserData(lua.create_userdata(handle)?))),
        Err(StartError::Coded(code, msg)) => coded_result(&lua, &code, &msg),
        Err(StartError::Other(err)) => Err(err),
    }
}

#[derive(Default)]
struct StartCallerSnapshot {
    peer_source: Option<String>,
    in_tool: bool,
    active_policy: Option<mare_binding::ossandbox::Policy>,
    exec_cancel: Option<CancellationToken>,
    run_cancel: Option<CancellationToken>,
}

fn ensure_start_still_valid(
    lua: &Lua,
    expected_scope: Option<&(String, String)>,
    scope: &crate::agent_tree::Scope,
    exec_cancel: Option<&CancellationToken>,
    run_cancel: Option<&CancellationToken>,
) -> Result<(), StartError> {
    if is_fork_cancelled(exec_cancel, run_cancel) {
        return Err(StartError::coded("cancelled", "subagent start was cancelled"));
    }
    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(session) = host.service_table(crate::frontend::SESSION_SERVICE)
        && session
            .get::<Option<mlua::Function>>("switching")?
            .map(|f| f.call::<bool>(session.clone()))
            .transpose()?
            .unwrap_or(false)
    {
        return Err(StartError::coded(
            "subagent.tree_closed",
            "cannot start a subagent while the session is switching",
        ));
    }
    let session_scope = lua.app_data_ref::<SessionScope>().ok_or_else(|| rt_err("agent tree unavailable"))?;
    let (draining, active_cancelled) = {
        let state = session_scope.0.lock().unwrap();
        (state.draining, state.active.cancel.is_cancelled())
    };
    if draining || active_cancelled || scope.cancel.is_cancelled() {
        return Err(StartError::coded("subagent.tree_closed", "agent_tree_closed"));
    }
    if current_session_scope(lua)?.as_ref() != expected_scope {
        return Err(StartError::coded("subagent.tree_closed", "cannot start a subagent after switching sessions"));
    }
    Ok(())
}

fn apply_tool_ceiling(lua: &Lua, spec: &mut serde_json::Value) -> Result<(), StartError> {
    let inherited_ceiling = lua.app_data_ref::<ToolCeiling>().map(|ceiling| ceiling.clone());
    match spec.get(crate::frontend::TOOLS) {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && ceiling.names.is_some()
            {
                spec[crate::frontend::TOOLS] = serde_json::json!(ceiling.allowed_names());
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut names = values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| StartError::coded("invalid_arguments", "tools must contain strings"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling
                && ceiling.names.is_some()
            {
                names.retain(|name| ceiling.allows_name(name));
                names.sort();
                names.dedup();
                spec[crate::frontend::TOOLS] = serde_json::json!(names);
            }
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tools must be an array")),
    }
    match spec.get("tool_discovery_sources") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(values)) => {
            let mut sources = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_discovery_sources must contain nonempty strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                sources.retain(|source| ceiling.allows_source(source));
            }
            sources.sort();
            sources.dedup();
            spec["tool_discovery_sources"] = serde_json::json!(sources);
        }
        Some(_) => {
            return Err(StartError::coded("invalid_arguments", "tool_discovery_sources must be an array"));
        }
    }
    match spec.get("tool_discovery_names") {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && let Some(inherited) = &ceiling.discovery_names
            {
                let mut names: Vec<_> = inherited.iter().filter(|name| ceiling.allows_name(name)).cloned().collect();
                names.sort();
                spec["tool_discovery_names"] = serde_json::json!(names);
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut names = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|name| !name.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_discovery_names must contain nonempty strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                names.retain(|name| ceiling.allows_name(name));
            }
            names.sort();
            names.dedup();
            spec["tool_discovery_names"] = serde_json::json!(names);
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tool_discovery_names must be an array")),
    }
    match spec.get("tool_ceiling_denied") {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && !ceiling.denied.is_empty()
            {
                let mut denied: Vec<_> = ceiling.denied.iter().cloned().collect();
                denied.sort();
                spec["tool_ceiling_denied"] = serde_json::json!(denied);
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut denied = values
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_ceiling_denied must contain strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                denied.extend(ceiling.denied.iter().cloned());
            }
            denied.sort();
            denied.dedup();
            spec["tool_ceiling_denied"] = serde_json::json!(denied);
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tool_ceiling_denied must be an array")),
    }
    match spec.get("tool_explicit_declarations") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(values)) => {
            let allowed: std::collections::HashSet<_> = spec
                .get(crate::frontend::TOOLS)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let denied: std::collections::HashSet<_> = spec
                .get("tool_ceiling_denied")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let has_tools_ceiling = spec.get(crate::frontend::TOOLS).is_some_and(serde_json::Value::is_array);
            let mut explicit = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|name| !name.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded(
                            "invalid_arguments",
                            "tool_explicit_declarations must contain nonempty strings",
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            explicit.retain(|name| {
                !denied.contains(name.as_str())
                    && (!has_tools_ceiling || allowed.contains(name.as_str()))
                    && inherited_ceiling.as_ref().is_none_or(|ceiling| ceiling.allows_name(name))
            });
            explicit.sort();
            explicit.dedup();
            spec["tool_explicit_declarations"] = serde_json::json!(explicit);
        }
        Some(_) => {
            return Err(StartError::coded("invalid_arguments", "tool_explicit_declarations must be an array"));
        }
    }
    if let Some(ceiling) = &inherited_ceiling {
        let allowed: std::collections::HashSet<_> = spec
            .get(crate::frontend::TOOLS)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        let denied: std::collections::HashSet<_> = spec
            .get("tool_ceiling_denied")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        if let Ok(discovered) = ceiling.discovered.lock() {
            let mut pairs: Vec<_> = discovered
                .iter()
                .filter(|(name, _)| allowed.contains(name.as_str()) && !denied.contains(name.as_str()))
                .map(|(name, source)| serde_json::json!({ "name": name, "source": source }))
                .collect();
            pairs.sort_by(|a, b| {
                a.get("name")
                    .and_then(serde_json::Value::as_str)
                    .cmp(&b.get("name").and_then(serde_json::Value::as_str))
            });
            if !pairs.is_empty() {
                spec["tool_ceiling_discovered"] = serde_json::Value::Array(pairs);
            }
        }
    }
    Ok(())
}

async fn start_prepared(
    lua: &Lua,
    mut spec: serde_json::Value,
    mut seed: Option<ForkSeed>,
    caller: StartCallerSnapshot,
) -> Result<(AgentHandle, AgentInfo), StartError> {
    // Validate arguments first so refusal precedence is deterministic:
    // arguments -> tree state -> duplicate name -> capacity/depth.
    if !spec.is_object() {
        return Err(StartError::coded("invalid_arguments", "start requires an options table"));
    }
    let fork = parse_fork_selection(&spec)?;
    if fork != ForkSelection::None && spec.get("messages").is_some_and(|v| !v.is_null()) {
        return Err(StartError::coded("invalid_arguments", "messages and a non-none fork cannot be combined"));
    }
    spec.as_object_mut().expect("validated object").remove("tool_ceiling_discovered");
    spec.as_object_mut().expect("validated object").remove("fork");
    if let Some(seed_ref) = &seed {
        spec["messages"] = serde_json::Value::Array(seed_ref.messages.clone());
    }
    if let Some(src) = caller.peer_source {
        if let Some(obj) = spec.as_object_mut() {
            obj.insert("source".into(), serde_json::Value::String(src));
        } else {
            return Err(StartError::coded("invalid_arguments", "start requires an options table"));
        }
    }
    apply_tool_ceiling(lua, &mut spec)?;
    let mut prompt = spec
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| StartError::coded("invalid_arguments", "start requires a string prompt"))?;
    if prompt.trim().is_empty() {
        return Err(StartError::coded("invalid_arguments", "subagent prompt must not be empty"));
    }
    let requested_name = match spec.get("name") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            if s.is_empty() || s.len() > 128 || s.trim().is_empty() {
                return Err(StartError::coded(
                    "invalid_arguments",
                    "subagent name must be a non-empty string up to 128 bytes",
                ));
            }
            Some(s.clone())
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "name must be a string")),
    };
    if let Some(model_val) = spec.get("model").filter(|v| !v.is_null()) {
        let model_ref = model_val
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| StartError::coded("invalid_arguments", "subagent model must be a non-empty string"))?;
        // The child loads its own plugins (custom `config.plugins`, or another project's plugins
        // for a `cwd` under a different project root): only it can tell whether the model exists.
        // Read-only subagent types (`explore`, `plan`) inject `config.plugins.permissions` only.
        let has_custom_plugins = spec
            .get("config")
            .and_then(|c| c.get("plugins"))
            .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| m.keys().any(|k| k != "permissions")));
        let parent = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade());
        let other_workspace = spec.get("cwd").and_then(|v| v.as_str()).is_some_and(|cwd| {
            parent.as_ref().is_some_and(|host| {
                let root = |p: &std::path::Path| mare_shared::project::resource_root(p).root;
                root(&host.cwd.join(cwd)) != root(&host.cwd)
            })
        });
        if !has_custom_plugins
            && !other_workspace
            && let Some(host) = parent
            && let Some(llm_svc) = host.service_table(mare_shared::LLM_SERVICE_NAME)
        {
            let resolve: mlua::Function = llm_svc.get("resolve")?;
            let resolved: Option<Table> = resolve.call_async((llm_svc, model_ref)).await?;
            if resolved.is_none() {
                return Err(StartError::coded("invalid_arguments", format!("unknown subagent model: {model_ref}")));
            }
        }
    }
    if let Some(schema) = spec.get("output_schema").filter(|v| !v.is_null()) {
        mare_shared::schema::OutputSchema::compile(schema.clone())
            .map_err(|e| StartError::coded("invalid_arguments", format!("invalid output_schema: {e}")))?;
    }

    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(session) = host.service_table(crate::frontend::SESSION_SERVICE)
        && session
            .get::<Option<mlua::Function>>("switching")?
            .map(|f| f.call::<bool>(session.clone()))
            .transpose()?
            .unwrap_or(false)
    {
        return Err(StartError::coded(
            "subagent.tree_closed",
            "cannot start a subagent while the session is switching",
        ));
    }
    let session_scope = lua.app_data_ref::<SessionScope>().ok_or_else(|| rt_err("agent tree unavailable"))?;
    let scope = {
        let state = session_scope.0.lock().unwrap();
        if state.draining || state.active.cancel.is_cancelled() {
            return Err(StartError::coded("subagent.tree_closed", "agent_tree_closed"));
        }
        state.active.clone()
    };
    drop(session_scope);
    let expected_scope = current_session_scope(lua)?;
    let registry = registry(lua)?;
    let name_reservation = registry
        .reserve_name(requested_name.as_deref())
        .map_err(|msg| StartError::coded("subagent.duplicate_name", msg))?;
    let (scope, reservation) = scope.reserve().map_err(|reason| match reason {
        "agent_tree_closed" => StartError::coded("subagent.tree_closed", reason),
        "agent_depth_limit" | "agent_capacity_limit" => StartError::coded("subagent.limit_reached", reason),
        other => StartError::Other(rt_err(other)),
    })?;
    ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    )?;
    let cwd = resolve_cwd(lua, &spec);
    let inherits_preset = inherits_parent_preset(&spec);
    let trust = resolve_child_trust(lua, &cwd).await;
    ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    )?;
    let mut raw_spec = spec.clone();
    if let Some(obj) = raw_spec.as_object_mut() {
        obj.remove("messages");
        obj.remove("prompt");
        obj.remove("source");
    }
    let (parent_policy, config, carried) = apply_inheritance(lua, &mut spec, caller.active_policy)?;
    let (history_model, history_effort) = validate_and_resolve_history_model(lua, &spec, seed.as_ref())?;
    let inherited_projection = mare_binding::projection::snapshot_for_child(lua)?;
    let active_projector = mare_shared::wire_projection::active_projector(lua);
    if let Some(projector) = active_projector.as_ref() {
        prompt = projector.project_str(&prompt);
        for key in ["label", "name", "task", "description", "phase", "agent_label", "agent_type", "type", "system"] {
            if let Some(value) = spec.get_mut(key) {
                projector.project_json(value);
            }
        }
        if let Some(value) = spec.get_mut("messages") {
            projector.project_message_json(value);
        }
        if let Some(seed_mut) = seed.as_mut() {
            for message in &mut seed_mut.messages {
                projector.project_message_json(message);
            }
        }
    }

    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::SESSION_LOG_CAPACITY);
    let (res_tx, res_rx) = watch::channel(None);
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());
    let parent_session = parent_session_identity(lua, caller.in_tool).await?;
    ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    )?;
    let mut prepared_transcript = match &parent_session {
        Some(parent) if parent.children_dir.is_some() => Some(crate::child_transcript::Transcript::prepare(
            parent.children_dir.as_deref().unwrap(),
            &parent.id,
            &cwd,
            &spec,
            seed.as_ref(),
            active_projector.as_ref(),
        )?),
        _ => None,
    };
    if let Some(prepared) = prepared_transcript.as_mut()
        && let Some(mut narrowing) = resume_narrowing::capture(&raw_spec)
    {
        if let Some(p) = active_projector.as_ref() {
            p.project_json_with_keys(&mut narrowing);
        }
        prepared.set_resume_narrowing(narrowing);
    }
    let _ = seed.take();
    // Materialize the child transcript off-reactor BEFORE emitting ChildEvent::Start or
    // spawning the child thread so listeners (`subagent/started`) and immediate cancellations
    // never race with initial `.jsonl` creation.
    let transcript = match prepared_transcript {
        Some(prepared) => Some(
            crate::child_transcript::Transcript::create_from_prepared_async(prepared)
                .await
                .map_err(|e| StartError::Other(rt_err(e)))?,
        ),
        None => None,
    };
    #[cfg(test)]
    tests::run_after_transcript_create_hook();
    if let Err(err) = ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    ) {
        if let Some(transcript) = transcript
            && let Err(cleanup_err) = transcript.discard_unpublished().await
        {
            warn_lua_or_tracing(lua, &cleanup_err);
        }
        return Err(err);
    }
    let session_id = transcript.as_ref().map(|t| t.id.clone()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let child_bindings = lua.app_data_ref::<ChildBindings>().map(|b| b.clone());
    if let (Some(parent), Some(bindings)) = (&parent_session, &child_bindings) {
        let retained: std::collections::HashSet<String> =
            registry.list().into_iter().map(|info| info.subagent_id).collect();
        let mut guard = bindings.0.lock().unwrap();
        guard.insert_for_parent(session_id.clone(), &parent.id, &parent.session_epoch, |id| retained.contains(id));
    }

    let agent_id = format!("agent-{child_id}");
    let agent_type = spec.get("agent_type").or_else(|| spec.get("type")).and_then(|v| v.as_str()).map(str::to_string);
    let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
    let public_name = requested_name
        .as_deref()
        .map(|name| active_projector.as_ref().map_or_else(|| name.to_string(), |p| p.project_str(name)));
    let run_id = spec
        .get("run_id")
        .and_then(|v| v.as_str())
        .map(|r| active_projector.as_ref().map_or_else(|| r.to_string(), |p| p.project_str(r)));
    let seq = spec.get("seq").and_then(|v| v.as_u64());
    let mut origin = origin_of(child_id, &session_id, &spec);
    let task = origin.get("task").and_then(|v| v.as_str()).map(str::to_string);
    let parent_identity = parent_session.as_ref().map(|p| (p.id.clone(), p.session_epoch.clone()));
    if let Some(tx) = &lifecycle {
        let _ = tx.send(ChildEvent::Start {
            subagent_id: session_id.clone(),
            agent_id: agent_id.clone(),
            agent_type: agent_type.clone(),
            name: public_name.clone(),
            label: label.clone(),
            run_id: run_id.clone(),
            seq,
            task: task.clone(),
            parent_session: parent_identity.clone(),
        });
    }
    if let Some(parent) = &parent_session {
        origin["parent_session_id"] = parent.id.clone().into();
        origin["parent_session_epoch"] = parent.session_epoch.clone().into();
    }
    let shares_rules = crate::approvals::shared_rule::shares_parent_rules(&spec);
    let parent_net_approver = mare_binding::netauth::approver(lua);
    // the turn that starts the subagent: every write it makes is recorded there, however far
    // the parent's journal advances while it runs in the background
    let parent_snapshot = mare_binding::snapshot::handle(lua).pinned_to_current();
    if spec.get("agent_label").is_none()
        && let Some(l) = origin.get("label").cloned()
    {
        spec["agent_label"] = l;
    }

    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(crate::agent_registry::STEER_QUEUE_CAPACITY);
    let (transcript_cmd_tx, transcript_cmd_rx) = mpsc::unbounded_channel();
    let has_session_file = transcript.is_some();
    let transcript_path = transcript.as_ref().map(|t| t.path().to_path_buf());
    let cancel = scope.cancel.clone();
    let entry_info = AgentInfo {
        subagent_id: session_id.clone(),
        agent_type: agent_type.clone(),
        name: public_name.clone(),
        label: label.clone(),
        run_id: run_id.clone(),
        seq,
        task,
        parent_session_id: parent_session.as_ref().map(|p| p.id.clone()),
        status: AgentStatus::Running,
        started_at_ms: mare_shared::time::now_ms(),
        ended_at_ms: None,
        error: None,
        error_kind: None,
    };
    let resume_spec = ResumeSpec { raw_spec, cwd: cwd.clone(), transcript_path, last_model: None, last_effort: None };
    registry.insert(
        name_reservation,
        AgentEntry {
            info: entry_info.clone(),
            parent_session_epoch: parent_session.as_ref().map(|p| p.session_epoch.clone()),
            result_rx: res_rx.clone(),
            cancel: cancel.clone(),
            cancel_scope: Some(scope.clone()),
            inherits_parent_preset: inherits_preset,
            steer: steer_tx.clone(),
            transcript_cmd: Some(transcript_cmd_tx),
            has_session_file,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: Some(resume_spec),
            resuming: false,
        },
    );
    // A child agent gets its own VM, owned by its own thread + single-threaded runtime (the
    // actor model again); it talks to the parent only through Send channels.
    spawn_child_thread(ChildRuntimeArgs {
        prompt,
        cwd,
        trust,
        spec,
        config,
        history_model,
        history_effort,
        parent_policy,
        carried,
        scope: scope.clone(),
        reservation,
        parent_net_approver,
        parent_snapshot: Some(parent_snapshot),
        inherited_projection,
        transcript,
        origin,
        shares_rules,
        inherits_parent_preset: inherits_preset,
        cancel: cancel.clone(),
        ev_tx,
        steer_rx,
        transcript_cmd_rx,
        res_tx,
        lifecycle,
        registry,
        bindings: child_bindings,
        meta: ChildEndMeta {
            child_id,
            session_id: session_id.clone(),
            agent_id,
            agent_type,
            name: public_name,
            label,
            run_id,
            seq,
            parent_session: parent_identity,
        },
    })?;
    Ok((
        AgentHandle {
            id: session_id,
            info: entry_info.clone(),
            events: AsyncMutex::new(ev_rx),
            result: res_rx,
            cancel,
            cancel_scope: Some(scope),
            inherits_parent_preset: inherits_preset,
            steer: steer_tx,
        },
        entry_info,
    ))
}

fn narrow_resume_spec_from_opts(raw_spec: &mut serde_json::Value, opts: &serde_json::Value) {
    let Some(spec_obj) = raw_spec.as_object_mut() else {
        return;
    };
    if let Some(opts_tools) = opts.get(crate::frontend::TOOLS).and_then(serde_json::Value::as_array) {
        let allowed: std::collections::HashSet<&str> =
            opts_tools.iter().filter_map(serde_json::Value::as_str).collect();
        let next = match spec_obj.get(crate::frontend::TOOLS).and_then(serde_json::Value::as_array) {
            Some(prev) => prev
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|name| allowed.contains(*name))
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            None => allowed.into_iter().map(str::to_owned).collect::<Vec<_>>(),
        };
        spec_obj.insert(crate::frontend::TOOLS.into(), serde_json::json!(next));
    }
    if let Some(opts_denied) = opts.get("tool_ceiling_denied").and_then(serde_json::Value::as_array) {
        let mut denied: Vec<String> = spec_obj
            .get("tool_ceiling_denied")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        let mut seen: std::collections::HashSet<String> = denied.iter().cloned().collect();
        for name in opts_denied.iter().filter_map(serde_json::Value::as_str) {
            if seen.insert(name.to_owned()) {
                denied.push(name.to_owned());
            }
        }
        spec_obj.insert("tool_ceiling_denied".into(), serde_json::json!(denied));
    }
    if opts.get("permission").and_then(serde_json::Value::as_str) == Some("read-only") {
        spec_obj.insert("permission".into(), serde_json::json!("read-only"));
    }
    if opts.get("permission_ceiling").and_then(serde_json::Value::as_str) == Some("read-only") {
        spec_obj.insert("permission_ceiling".into(), serde_json::json!("read-only"));
    }
    if let Some(opts_ceilings) = opts.get("approval_policy_ceilings").and_then(serde_json::Value::as_array) {
        let mut ceilings: Vec<serde_json::Value> =
            spec_obj.get("approval_policy_ceilings").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        for item in opts_ceilings {
            if !ceilings.contains(item) {
                ceilings.push(item.clone());
            }
        }
        spec_obj.insert("approval_policy_ceilings".into(), serde_json::Value::Array(ceilings));
    }
    if let Some(opts_policy) = opts.get("approval_policy").and_then(serde_json::Value::as_str) {
        match opts_policy {
            "never" => {
                spec_obj.insert("approval_policy".into(), serde_json::json!("never"));
            }
            "untrusted" => {
                let mut ceilings: Vec<serde_json::Value> = spec_obj
                    .get("approval_policy_ceilings")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let untrusted = serde_json::json!("untrusted");
                if !ceilings.contains(&untrusted) {
                    ceilings.push(untrusted);
                }
                spec_obj.insert("approval_policy_ceilings".into(), serde_json::Value::Array(ceilings));
            }
            _ => {}
        }
    }
    if let Some(ceilings) = spec_obj.get("approval_policy_ceilings").and_then(serde_json::Value::as_array) {
        if ceilings.iter().any(|v| v.as_str() == Some("never")) {
            spec_obj.insert("approval_policy".into(), serde_json::json!("never"));
        } else if ceilings.iter().any(|v| v.as_str() == Some("untrusted"))
            && spec_obj.get("approval_policy").and_then(serde_json::Value::as_str) == Some("ask")
        {
            spec_obj.insert("approval_policy".into(), serde_json::json!("untrusted"));
        }
    }
    if let Some(perm_cfg) = opts.pointer("/config/plugins/permissions")
        && opts.get("permission").and_then(serde_json::Value::as_str) == Some("read-only")
    {
        if !spec_obj.get("config").is_some_and(serde_json::Value::is_object) {
            spec_obj.insert("config".into(), serde_json::json!({}));
        }
        mare_config::merge_json(
            spec_obj.get_mut("config").unwrap(),
            serde_json::json!({ "plugins": { "permissions": perm_cfg } }),
        );
    }
}

fn resolve_llm_model_ref(lua: &Lua, model_ref: &str) -> mlua::Result<Option<String>> {
    if model_ref.is_empty() {
        return Ok(None);
    }
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else {
        return Ok(None);
    };
    let Some(svc) = host.service_table(mare_shared::LLM_SERVICE_NAME) else {
        return Ok(None);
    };
    let resolve: mlua::Function = svc.get("resolve")?;
    let Some(model) = resolve.call::<Option<Table>>((svc, model_ref))? else {
        return Ok(None);
    };
    Ok(Some(model.get::<String>("ref")?))
}

fn resolve_history_model_for_resume(
    lua: &Lua,
    last_model: Option<&str>,
    last_effort: Option<&str>,
    messages: &[serde_json::Value],
) -> mlua::Result<(Option<String>, Option<String>)> {
    if messages.is_empty() {
        return Ok((None, None));
    }
    if let Some(model_ref) = last_model
        && let Some(resolved) = resolve_llm_model_ref(lua, model_ref)?
    {
        return Ok((Some(resolved), last_effort.map(str::to_owned)));
    }
    let host = lua
        .app_data_ref::<ParentHost>()
        .and_then(|p| p.0.upgrade())
        .ok_or_else(|| rt_err("cannot identify the source model of resumed history"))?;
    let svc = host
        .service_table(mare_shared::LLM_SERVICE_NAME)
        .ok_or_else(|| rt_err("cannot identify the source model of resumed history"))?;
    let current: mlua::Function = svc.get("current")?;
    let model: Table = current.call(svc)?;
    Ok((Some(model.get::<String>("ref")?), None))
}

async fn resume_raw(lua: Lua, (id_val, opts): (Value, Value)) -> mlua::Result<(bool, Value)> {
    let Value::String(id_s) = id_val else {
        return coded_result(&lua, "invalid_arguments", "resume requires a subagent id or name string");
    };
    let id_or_name = id_s.to_str()?.to_owned();
    if id_or_name.trim().is_empty() {
        return coded_result(&lua, "invalid_arguments", "subagent id must not be empty");
    }
    let Value::Table(opts) = opts else {
        return coded_result(&lua, "invalid_arguments", "resume requires an options table");
    };
    let opts_json = match lua_to_json(&lua, Value::Table(opts)) {
        Ok(v) => v,
        Err(e) => return coded_result(&lua, "invalid_arguments", &format!("invalid resume options: {e}")),
    };
    let (initiating_call, exec_cancel, run_cancel) = extract_exec_fork_context(&lua);
    let _ = initiating_call;
    let caller = StartCallerSnapshot {
        peer_source: peer_caller_source(&lua),
        in_tool: mare_shared::exec_ctx::current(&lua).is_some(),
        active_policy: mare_binding::exec_ctx::active(&lua)?.map(|a| a.policy),
        exec_cancel,
        run_cancel,
    };
    match resume_prepared(&lua, &id_or_name, opts_json, caller).await {
        Ok((handle, _)) => Ok((true, Value::UserData(lua.create_userdata(handle)?))),
        Err(StartError::Coded(code, msg)) => coded_result(&lua, &code, &msg),
        Err(StartError::Other(err)) => Err(err),
    }
}

async fn resume_prepared(
    lua: &Lua,
    id_or_name: &str,
    opts: serde_json::Value,
    caller: StartCallerSnapshot,
) -> Result<(AgentHandle, AgentInfo), StartError> {
    if !opts.is_object() {
        return Err(StartError::coded("invalid_arguments", "resume requires an options table"));
    }
    let mut prompt = opts
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| StartError::coded("invalid_arguments", "resume requires a string prompt"))?;
    if prompt.trim().is_empty() {
        return Err(StartError::coded("invalid_arguments", "subagent prompt must not be empty"));
    }
    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(session) = host.service_table(crate::frontend::SESSION_SERVICE)
        && session
            .get::<Option<mlua::Function>>("switching")?
            .map(|f| f.call::<bool>(session.clone()))
            .transpose()?
            .unwrap_or(false)
    {
        return Err(StartError::coded(
            "subagent.tree_closed",
            "cannot resume a subagent while the session is switching",
        ));
    }
    let session_scope = lua.app_data_ref::<SessionScope>().ok_or_else(|| rt_err("agent tree unavailable"))?;
    let scope = {
        let state = session_scope.0.lock().unwrap();
        if state.draining || state.active.cancel.is_cancelled() {
            return Err(StartError::coded("subagent.tree_closed", "agent_tree_closed"));
        }
        state.active.clone()
    };
    drop(session_scope);
    let expected_scope = current_session_scope(lua)?;
    let registry = registry(lua)?;

    enum ResumeSource {
        InMemory {
            seed: Box<crate::agent_registry::ResumeSeed>,
            guard: crate::agent_registry::ResumeGuard,
        },
        Disk {
            session_id: String,
            path: PathBuf,
            name_reservation: crate::agent_registry::NameReservation,
            requested_name: Option<String>,
        },
    }

    let source = match registry.begin_resume(id_or_name) {
        Ok((seed, guard)) => ResumeSource::InMemory { seed: Box::new(seed), guard },
        Err(BeginResumeError::Rejected(msg)) => {
            return Err(StartError::coded("subagent.resume_rejected", msg));
        }
        Err(BeginResumeError::Unknown) => {
            let Some(raw_path) = opts.get("transcript_path").and_then(serde_json::Value::as_str) else {
                return Err(StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}")));
            };
            let Some(parent) = parent_session_identity(lua, caller.in_tool).await? else {
                return Err(StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}")));
            };
            let Some(children_dir) = parent.children_dir.as_deref() else {
                return Err(StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}")));
            };
            let agents_root = dunce::canonicalize(PathBuf::from(children_dir).join("agents")).map_err(|_| {
                StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}"))
            })?;
            let canon_path = dunce::canonicalize(raw_path).map_err(|_| {
                StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}"))
            })?;
            if !canon_path.starts_with(&agents_root) {
                return Err(StartError::coded("subagent.unknown_subagent", format!("unknown subagent: {id_or_name}")));
            }
            let target_id = opts
                .get("subagent_id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id_or_name)
                .to_owned();
            let requested_name = opts.get("name").and_then(serde_json::Value::as_str).map(str::to_owned);
            let name_reservation = registry
                .reserve_name(requested_name.as_deref())
                .map_err(|msg| StartError::coded("subagent.duplicate_name", msg))?;
            ResumeSource::Disk { session_id: target_id, path: canon_path, name_reservation, requested_name }
        }
    };

    let (scope, reservation) = scope.reserve().map_err(|reason| match reason {
        "agent_tree_closed" => StartError::coded("subagent.tree_closed", reason),
        "agent_depth_limit" | "agent_capacity_limit" => StartError::coded("subagent.limit_reached", reason),
        other => StartError::Other(rt_err(other)),
    })?;
    ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    )?;

    let parent_session = parent_session_identity(lua, caller.in_tool).await?;
    ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    )?;

    let (
        session_id,
        cwd,
        raw_spec,
        transcript,
        prior_messages,
        last_model,
        last_effort,
        in_mem_guard,
        disk_name_res,
        requested_name,
    ) = match source {
        ResumeSource::InMemory { seed, guard } => {
            let mut raw = seed.spec.raw_spec.clone();
            narrow_resume_spec_from_opts(&mut raw, &opts);
            let (transcript, prior_messages, last_model, last_effort) = if seed.has_session_file {
                let path = seed.spec.transcript_path.clone().ok_or_else(|| {
                    StartError::coded("subagent.resume_rejected", format!("missing transcript path for {}", seed.id))
                })?;
                let expected_parent = parent_session.as_ref().map(|p| p.id.clone());
                let reopened =
                    crate::child_transcript::Transcript::reopen_async(path, seed.id.clone(), expected_parent)
                        .await
                        .map_err(|e| match e {
                            crate::child_transcript::ReopenTranscriptError::Mismatch(m) => {
                                StartError::coded("subagent.unknown_subagent", m)
                            }
                            crate::child_transcript::ReopenTranscriptError::Rejected(m) => {
                                StartError::coded("subagent.resume_rejected", m)
                            }
                            crate::child_transcript::ReopenTranscriptError::Io(m) => StartError::Other(rt_err(m)),
                        })?;
                let msgs = reopened.messages;
                let lm = seed.spec.last_model.clone().or(reopened.last_model);
                let le = seed.spec.last_effort.clone().or(reopened.last_effort);
                (Some(reopened.transcript), msgs, lm, le)
            } else {
                (
                    None,
                    seed.retained_messages.clone().unwrap_or_default(),
                    seed.spec.last_model.clone(),
                    seed.spec.last_effort.clone(),
                )
            };
            (
                seed.id.clone(),
                seed.spec.cwd.clone(),
                raw,
                transcript,
                prior_messages,
                last_model,
                last_effort,
                Some(guard),
                None,
                seed.info.name.clone(),
            )
        }
        ResumeSource::Disk { session_id, path, name_reservation, requested_name } => {
            let expected_parent = parent_session.as_ref().map(|p| p.id.clone());
            let reopened = crate::child_transcript::Transcript::reopen_async(path, session_id.clone(), expected_parent)
                .await
                .map_err(|e| match e {
                    crate::child_transcript::ReopenTranscriptError::Mismatch(m) => {
                        StartError::coded("subagent.unknown_subagent", m)
                    }
                    crate::child_transcript::ReopenTranscriptError::Rejected(m) => {
                        StartError::coded("subagent.resume_rejected", m)
                    }
                    crate::child_transcript::ReopenTranscriptError::Io(m) => StartError::Other(rt_err(m)),
                })?;
            let mut raw = serde_json::json!({});
            if let Some(saved) = &reopened.narrowing {
                resume_narrowing::restore(&mut raw, saved);
            }
            if let Some(obj) = raw.as_object_mut() {
                if let Some(t) = reopened.agent_type {
                    obj.insert("type".into(), serde_json::Value::String(t.clone()));
                    obj.insert("agent_type".into(), serde_json::Value::String(t));
                }
                if let Some(l) = reopened.label {
                    obj.insert("label".into(), serde_json::Value::String(l));
                }
                if let Some(n) = &requested_name {
                    obj.insert("name".into(), serde_json::Value::String(n.clone()));
                }
                if let Some(task) = reopened.task {
                    obj.insert("task".into(), serde_json::Value::String(task));
                }
                if let Some(run_id) = reopened.run_id {
                    obj.insert("run_id".into(), serde_json::Value::String(run_id));
                }
                if let Some(seq) = reopened.seq {
                    obj.insert("seq".into(), serde_json::Value::from(seq));
                }
                if let Some(system) = opts.get("system").and_then(serde_json::Value::as_str) {
                    obj.insert("system".into(), serde_json::Value::String(system.to_owned()));
                }
                if let Some(model_ref) = reopened.last_model.as_deref()
                    && let Ok(Some(resolved)) = resolve_llm_model_ref(lua, model_ref)
                {
                    obj.insert("model".into(), serde_json::Value::String(resolved));
                    if let Some(effort) = reopened.last_effort.as_deref() {
                        obj.insert("effort".into(), serde_json::Value::String(effort.to_owned()));
                    }
                }
            }
            narrow_resume_spec_from_opts(&mut raw, &opts);
            let cwd = reopened
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| resolve_cwd(lua, &opts));
            (
                session_id,
                cwd,
                raw,
                Some(reopened.transcript),
                reopened.messages,
                reopened.last_model,
                reopened.last_effort,
                None,
                Some(name_reservation),
                requested_name,
            )
        }
    };

    if let Err(err) = ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    ) {
        if let Some(t) = transcript {
            let _ = t.close_async(true).await;
        }
        return Err(err);
    }

    let updated_resume_raw = raw_spec.clone();
    let mut spec = raw_spec;
    spec["prompt"] = serde_json::Value::String(prompt.clone());
    if let Some(src) = caller.peer_source
        && let Some(obj) = spec.as_object_mut()
    {
        obj.insert("source".into(), serde_json::Value::String(src));
    }
    if let Err(err) = apply_tool_ceiling(lua, &mut spec) {
        if let Some(t) = transcript {
            let _ = t.close_async(true).await;
        }
        return Err(err);
    }
    let inherits_preset = inherits_parent_preset(&spec);
    let trust = resolve_child_trust(lua, &cwd).await;
    if let Err(err) = ensure_start_still_valid(
        lua,
        expected_scope.as_ref(),
        &scope,
        caller.exec_cancel.as_ref(),
        caller.run_cancel.as_ref(),
    ) {
        if let Some(t) = transcript {
            let _ = t.close_async(true).await;
        }
        return Err(err);
    }
    let (parent_policy, config, carried) = match apply_inheritance(lua, &mut spec, caller.active_policy) {
        Ok(res) => res,
        Err(e) => {
            if let Some(t) = transcript {
                let _ = t.close_async(true).await;
            }
            return Err(StartError::Other(e));
        }
    };
    let (history_model, history_effort) =
        match resolve_history_model_for_resume(lua, last_model.as_deref(), last_effort.as_deref(), &prior_messages) {
            Ok(res) => res,
            Err(e) => {
                if let Some(t) = transcript {
                    let _ = t.close_async(true).await;
                }
                return Err(StartError::Other(e));
            }
        };
    spec["messages"] = serde_json::Value::Array(prior_messages);

    let inherited_projection = match mare_binding::projection::snapshot_for_child(lua) {
        Ok(p) => p,
        Err(e) => {
            if let Some(t) = transcript {
                let _ = t.close_async(true).await;
            }
            return Err(StartError::Other(e));
        }
    };
    let active_projector = mare_shared::wire_projection::active_projector(lua);
    if let Some(projector) = active_projector.as_ref() {
        prompt = projector.project_str(&prompt);
        for key in ["label", "name", "task", "description", "phase", "agent_label", "agent_type", "type", "system"] {
            if let Some(value) = spec.get_mut(key) {
                projector.project_json(value);
            }
        }
        if let Some(value) = spec.get_mut("messages") {
            projector.project_message_json(value);
        }
    }

    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::SESSION_LOG_CAPACITY);
    let (res_tx, res_rx) = watch::channel(None);
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());

    let child_bindings = lua.app_data_ref::<ChildBindings>().map(|b| b.clone());
    if let (Some(parent), Some(bindings)) = (&parent_session, &child_bindings) {
        let retained: std::collections::HashSet<String> =
            registry.list().into_iter().map(|info| info.subagent_id).collect();
        let mut guard = bindings.0.lock().unwrap();
        guard.insert_for_parent(session_id.clone(), &parent.id, &parent.session_epoch, |id| retained.contains(id));
    }

    let agent_id = format!("agent-{child_id}");
    let agent_type = spec.get("agent_type").or_else(|| spec.get("type")).and_then(|v| v.as_str()).map(str::to_string);
    let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
    let public_name = requested_name
        .as_deref()
        .map(|name| active_projector.as_ref().map_or_else(|| name.to_string(), |p| p.project_str(name)));
    let run_id = spec
        .get("run_id")
        .and_then(|v| v.as_str())
        .map(|r| active_projector.as_ref().map_or_else(|| r.to_string(), |p| p.project_str(r)));
    let seq = spec.get("seq").and_then(|v| v.as_u64());
    let mut origin = origin_of(child_id, &session_id, &spec);
    let task = origin.get("task").and_then(|v| v.as_str()).map(str::to_string);
    let parent_identity = parent_session.as_ref().map(|p| (p.id.clone(), p.session_epoch.clone()));
    if let Some(tx) = &lifecycle {
        let _ = tx.send(ChildEvent::Start {
            subagent_id: session_id.clone(),
            agent_id: agent_id.clone(),
            agent_type: agent_type.clone(),
            name: public_name.clone(),
            label: label.clone(),
            run_id: run_id.clone(),
            seq,
            task: task.clone(),
            parent_session: parent_identity.clone(),
        });
    }
    if let Some(parent) = &parent_session {
        origin["parent_session_id"] = parent.id.clone().into();
        origin["parent_session_epoch"] = parent.session_epoch.clone().into();
    }
    let shares_rules = crate::approvals::shared_rule::shares_parent_rules(&spec);
    let parent_net_approver = mare_binding::netauth::approver(lua);
    let parent_snapshot = mare_binding::snapshot::handle(lua).pinned_to_current();
    if spec.get("agent_label").is_none()
        && let Some(l) = origin.get("label").cloned()
    {
        spec["agent_label"] = l;
    }

    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(crate::agent_registry::STEER_QUEUE_CAPACITY);
    let (transcript_cmd_tx, transcript_cmd_rx) = mpsc::unbounded_channel();
    let has_session_file = transcript.is_some();
    let transcript_path = transcript.as_ref().map(|t| t.path().to_path_buf());
    let cancel = scope.cancel.clone();
    let entry_info = AgentInfo {
        subagent_id: session_id.clone(),
        agent_type: agent_type.clone(),
        name: public_name.clone(),
        label: label.clone(),
        run_id: run_id.clone(),
        seq,
        task,
        parent_session_id: parent_session.as_ref().map(|p| p.id.clone()),
        status: AgentStatus::Running,
        started_at_ms: mare_shared::time::now_ms(),
        ended_at_ms: None,
        error: None,
        error_kind: None,
    };
    let next_resume_spec =
        ResumeSpec { raw_spec: updated_resume_raw, cwd: cwd.clone(), transcript_path, last_model, last_effort };
    let prior_entry = if let Some(guard) = in_mem_guard {
        guard.commit(
            entry_info.clone(),
            res_rx.clone(),
            cancel.clone(),
            Some(scope.clone()),
            inherits_preset,
            steer_tx.clone(),
            Some(transcript_cmd_tx),
            next_resume_spec,
        )
    } else if let Some(name_reservation) = disk_name_res {
        registry.insert(
            name_reservation,
            AgentEntry {
                info: entry_info.clone(),
                parent_session_epoch: parent_session.as_ref().map(|p| p.session_epoch.clone()),
                result_rx: res_rx.clone(),
                cancel: cancel.clone(),
                cancel_scope: Some(scope.clone()),
                inherits_parent_preset: inherits_preset,
                steer: steer_tx.clone(),
                transcript_cmd: Some(transcript_cmd_tx),
                has_session_file,
                retained_messages: None,
                final_status: None,
                collected: false,
                resume_spec: Some(next_resume_spec),
                resuming: false,
            },
        );
        None
    } else {
        None
    };

    spawn_child_thread_for_resume(
        ChildRuntimeArgs {
            prompt,
            cwd,
            trust,
            spec,
            config,
            history_model,
            history_effort,
            parent_policy,
            carried,
            scope: scope.clone(),
            reservation,
            parent_net_approver,
            parent_snapshot: Some(parent_snapshot),
            inherited_projection,
            transcript,
            origin,
            shares_rules,
            inherits_parent_preset: inherits_preset,
            cancel: cancel.clone(),
            ev_tx,
            steer_rx,
            transcript_cmd_rx,
            res_tx,
            lifecycle,
            registry,
            bindings: child_bindings,
            meta: ChildEndMeta {
                child_id,
                session_id: session_id.clone(),
                agent_id,
                agent_type,
                name: public_name,
                label,
                run_id,
                seq,
                parent_session: parent_identity,
            },
        },
        prior_entry,
    )?;
    Ok((
        AgentHandle {
            id: session_id,
            info: entry_info.clone(),
            events: AsyncMutex::new(ev_rx),
            result: res_rx,
            cancel,
            cancel_scope: Some(scope),
            inherits_parent_preset: inherits_preset,
            steer: steer_tx,
        },
        entry_info,
    ))
}

fn registry(lua: &Lua) -> mlua::Result<AgentRegistry> {
    let registry = lua
        .app_data_ref::<AgentRegistry>()
        .map(|r| r.clone())
        .ok_or_else(|| rt_err("subagent registry unavailable"))?;
    Ok(registry.for_session(current_session_scope(lua)?))
}

const SUBAGENT_TABLE_KEY: &str = "mare.subagent_table";

pub(crate) fn subagent_table(lua: &Lua) -> mlua::Result<Table> {
    lua.named_registry_value(SUBAGENT_TABLE_KEY)
}

pub(crate) async fn drain_session_as(
    lua: &Lua,
    reason: &'static str,
    timeout: std::time::Duration,
) -> mlua::Result<()> {
    drain_session_inner(
        lua,
        reason,
        timeout,
        "subagents did not stop in time",
        "child notifications did not drain in time",
    )
    .await
}

async fn join_all_units<F: std::future::Future<Output = ()>>(futs: impl IntoIterator<Item = F>) {
    let mut pending: Vec<Option<std::pin::Pin<Box<F>>>> = futs.into_iter().map(|f| Some(Box::pin(f))).collect();
    std::future::poll_fn(|cx| {
        let mut all_ready = true;
        for slot in &mut pending {
            if let Some(fut) = slot.as_mut() {
                if fut.as_mut().poll(cx).is_ready() {
                    *slot = None;
                } else {
                    all_ready = false;
                }
            }
        }
        if all_ready { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    })
    .await;
}

async fn drain_session_inner(
    lua: &Lua,
    reason: &'static str,
    timeout: std::time::Duration,
    stop_timeout_msg: &'static str,
    notify_timeout_msg: &'static str,
) -> mlua::Result<()> {
    let Some(shared) = lua.app_data_ref::<SessionScope>().map(|s| s.0.clone()) else {
        return Ok(());
    };
    let root = lua.app_data_ref::<crate::agent_tree::Scope>().ok_or_else(|| rt_err("agent tree unavailable"))?.clone();
    let (state, scopes) = {
        let mut state = shared.lock().unwrap();
        if state.draining {
            return Err(rt_err("subagent session drain already in progress"));
        }
        state.draining = true;
        state.pending_drains.retain(|s| s.active_count() > 0);
        let mut scopes = state.pending_drains.clone();
        scopes.push(state.active.clone());
        drop(state);
        (shared, scopes)
    };
    let _guard = SessionDrainGuard { state: state.clone(), root: root.clone() };
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::time::timeout_at(deadline, join_all_units(scopes.iter().map(|scope| scope.drain_as(reason))))
        .await
        .map_err(|_| rt_err(stop_timeout_msg))?;
    let forwarding = {
        let rx = lua.app_data_ref::<ChildEventsRx>().ok_or_else(|| rt_err("child event queue unavailable"))?;
        let rx = rx.0.lock().unwrap();
        match rx.as_ref() {
            None => true,
            Some(pending) if pending.is_empty() => false,
            Some(_) => return Err(rt_err("child event forwarding has not started")),
        }
    };
    if forwarding {
        let tx = lua.app_data_ref::<ChildEvents>().ok_or_else(|| rt_err("child event queue unavailable"))?.0.clone();
        let (done, wait) = tokio::sync::oneshot::channel();
        tx.send(ChildEvent::Barrier(done)).map_err(|_| rt_err("child event forwarding stopped"))?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::timeout(remaining, wait)
            .await
            .map_err(|_| rt_err(notify_timeout_msg))?
            .map_err(|_| rt_err("child event forwarding stopped"))?;
    }
    let mut st = state.lock().unwrap();
    st.pending_drains.retain(|s| s.active_count() > 0);
    st.active = root.session_scope();
    Ok(())
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(AgentRegistry::default());
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildBindings::default());
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let args_table = mare.get::<Option<Table>>("args")?;
    let tool_ceiling =
        args_table.as_ref().map(|args| args.get::<Option<Vec<String>>>("tool_ceiling")).transpose()?.flatten();
    let tool_discovery_sources = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_discovery_sources"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .filter(|source| !source.is_empty())
        .collect();
    let tool_discovery_names = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_discovery_names"))
        .transpose()?
        .flatten()
        .map(|names| names.into_iter().collect());
    let tool_ceiling_discovered: std::collections::HashSet<_> = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<Table>>>("tool_ceiling_discovered"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let name = entry.get::<String>("name")?;
            let source = entry.get::<String>("source")?;
            if name.is_empty() || source.is_empty() {
                return Err(mlua::Error::RuntimeError("invalid inherited discovered tool".into()));
            }
            Ok((name, source))
        })
        .collect::<mlua::Result<_>>()?;
    let tool_ceiling_denied = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_ceiling_denied"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .collect();
    lua.set_app_data(ToolCeiling {
        names: tool_ceiling.map(|names| names.into_iter().collect()),
        sources: tool_discovery_sources,
        discovery_names: tool_discovery_names,
        denied: tool_ceiling_denied,
        discovered: std::sync::Arc::new(std::sync::Mutex::new(tool_ceiling_discovered)),
    });
    let root = lua.app_data_ref::<crate::agent_tree::Scope>().ok_or_else(|| rt_err("agent tree unavailable"))?.clone();
    lua.set_app_data(SessionScope(std::sync::Arc::new(std::sync::Mutex::new(SessionScopeState {
        active: root.session_scope(),
        pending_drains: Vec::new(),
        draining: false,
    }))));
    use mare_shared::lua::reg;
    let t = lua.create_table()?;
    t.set(
        "start",
        mare_shared::lua_error::wrap_coded(
            lua,
            "@subagent/wrap",
            reg::async_fn(lua, "mare.subagent.start", start_raw)?,
        )?,
    )?;
    t.set(
        "resume",
        mare_shared::lua_error::wrap_coded(
            lua,
            "@subagent/wrap",
            reg::async_fn(lua, "mare.subagent.resume", resume_raw)?,
        )?,
    )?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "tool_allowed", |lua, (name, source): (String, Option<String>)| {
        let ceiling = lua.app_data_ref::<ToolCeiling>().ok_or_else(|| rt_err("tool ceiling unavailable"))?;
        Ok(ceiling.allows(&name, source.as_deref()))
    })?;
    reg::set_sync_fn(
        lua,
        &t,
        "mare.subagent",
        "tool_discovered_allowed",
        |lua, (name, source): (String, Option<String>)| {
            let ceiling = lua.app_data_ref::<ToolCeiling>().ok_or_else(|| rt_err("tool ceiling unavailable"))?;
            Ok(ceiling.allows_discovered(&name, source.as_deref()))
        },
    )?;
    reg::set_async_fn(lua, &t, "mare.subagent", "drain_session", |lua, ()| async move {
        let timeout = lua
            .app_data_ref::<ParentHost>()
            .and_then(|p| p.0.upgrade())
            .map(|host| host.shutdown_grace())
            .unwrap_or(DEFAULT_DRAIN_TIMEOUT);
        drain_session_inner(
            &lua,
            "session_switch",
            timeout,
            "subagents did not stop before the session switch",
            "child notifications did not drain before the session switch",
        )
        .await
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "list", |lua, ()| {
        let list = registry(lua)?.list();
        json_to_lua_lossless_bounded(lua, &serde_json::to_value(list).map_err(rt_err)?, HISTORY_LOSSLESS_MAX_NODES)
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "get", |lua, id: Value| {
        let Value::String(id) = id else { return Err(rt_err("subagent_id must be a string")) };
        let id = id.to_str()?.to_owned();
        let item = registry(lua)?.get(&id);
        match item {
            Some(info) => json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(info).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            ),
            None => Ok(Value::Nil),
        }
    })?;
    reg::set_async_fn(lua, &t, "mare.subagent", "wait", |lua, (id, opts): (String, Option<Table>)| async move {
        let reg = registry(&lua)?;
        let timeout_ms = match opts.as_ref().map(|o| o.get::<Value>("timeout_ms")).transpose()? {
            None | Some(Value::Nil) => None,
            Some(Value::Integer(ms)) if ms >= 0 => Some(ms as u64),
            Some(Value::Integer(_)) => return Err(rt_err("invalid timeout_ms: must be >= 0")),
            Some(_) => return Err(rt_err("invalid timeout_ms: expected integer")),
        };
        let cancel =
            opts.as_ref().and_then(|o| o.get::<Option<Value>>("cancel").ok().flatten()).and_then(|v| match v {
                Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                _ => None,
            });
        let res = reg.wait(&id, timeout_ms, cancel).await.map_err(rt_err)?;
        json_to_lua_lossless_bounded(&lua, &serde_json::to_value(res).map_err(rt_err)?, HISTORY_LOSSLESS_MAX_NODES)
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "steer", |lua, (id, text): (String, String)| {
        registry(lua)?
            .steer_with_sync(&id, text, peer_caller_source(lua), |scope| {
                parent_permission_sync(lua, scope).map(Some).map_err(|e| e.to_string())
            })
            .map_err(rt_err)
    })?;
    reg::set_async_fn(
        lua,
        &t,
        "mare.subagent",
        "steer_with_receipt",
        |lua, (id, text, opts): (String, String, Option<Table>)| async move {
            let reg = registry(&lua)?;
            let src = peer_caller_source(&lua);
            let client_id = opts.and_then(|o| o.get::<Option<String>>("client_id").ok().flatten());
            let receipt = reg
                .steer_with_receipt(&id, text, src, client_id, |scope| {
                    parent_permission_sync(&lua, scope).map(Some).map_err(|e| e.to_string())
                })
                .await
                .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::to_value(receipt).map_err(rt_err)?)
        },
    )?;
    reg::set_async_fn(lua, &t, "mare.subagent", "open_transcript", |lua, id: String| async move {
        let reg = registry(&lua)?;
        let open = reg.open_transcript(&id).await.map_err(rt_err)?;
        Ok(SubagentTranscriptReader::from_open(open))
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "cancel", |lua, id: String| registry(lua)?.cancel(&id).map_err(rt_err))?;
    // Only bindings minted by this host are eligible to join a live row to a transcript.
    reg::set_sync_fn(lua, &t, "mare.subagent", "identity", |lua, id: Value| {
        let Value::String(id) = id else {
            return Err(rt_err("subagent identity id must be a string"));
        };
        let id = id.to_str()?.to_owned();
        let scope = current_session_scope(lua)?;
        let binding = lua.app_data_ref::<ChildBindings>().and_then(|b| {
            let guard = b.0.lock().ok()?;
            let binding = guard.by_subagent.get(&id).cloned()?;
            let (parent, session_epoch) = scope.as_ref()?;
            (binding.get("parent_session_id").and_then(serde_json::Value::as_str) == Some(parent.as_str())
                && binding.get("parent_session_epoch").and_then(serde_json::Value::as_str)
                    == Some(session_epoch.as_str()))
            .then_some(binding)
        });
        match binding {
            Some(binding) => json_to_lua(lua, &binding),
            None => Ok(Value::Nil),
        }
    })?;
    // what of a config value would not reach a sub-agent's VM (functions it can't carry)
    reg::set_sync_fn(lua, &t, "mare.subagent", "uncarried", |lua, v: Value| mare_shared::carry::uncarried(lua, v))?;
    crate::approvals::proposed_rule::install(lua, &t)?;
    lua.set_named_registry_value(SUBAGENT_TABLE_KEY, t.clone())?;
    mare.set(mare_plugin::SUBAGENT_GLOBAL_NAME, t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::ObjectLike;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn discovered_tool_authorization_is_exact_source_bound_and_cloned_for_nested_agents() {
        let source = "mcp:cold|approved-config".to_owned();
        let other_source = "mcp:cold|different-config".to_owned();
        let name = "mcp__cold__echo";
        let ceiling = ToolCeiling {
            names: Some(std::collections::HashSet::from(["tool_search".to_owned()])),
            sources: std::collections::HashSet::from([source.clone()]),
            discovery_names: Some(std::collections::HashSet::from([name.to_owned()])),
            denied: Default::default(),
            discovered: std::sync::Arc::default(),
        };

        assert!(ceiling.allows_discovered(name, Some(&source)));
        assert!(!ceiling.allows_discovered(name, Some(&other_source)));
        assert!(!ceiling.allows_discovered("mcp__cold__other", Some(&source)));

        let nested = ceiling.clone();
        assert!(nested.allows_name(name));
        assert!(!nested.allows(name, None));
        assert!(nested.allows(name, Some(&source)));
        assert!(!nested.allows(name, Some(&other_source)));
        assert!(!nested.allows("mcp__cold__other", Some(&source)));

        let rehydrated = ToolCeiling {
            names: Some(std::collections::HashSet::from(["tool_search".to_owned(), name.to_owned()])),
            sources: std::collections::HashSet::from([source.clone(), other_source.clone()]),
            discovery_names: None,
            denied: Default::default(),
            discovered: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::from([(
                name.to_owned(),
                source.clone(),
            )]))),
        };
        assert!(rehydrated.allows(name, Some(&source)));
        assert!(!rehydrated.allows(name, Some(&other_source)));
    }

    fn assert_pending(future: std::pin::Pin<&mut impl Future>) {
        assert!(matches!(future.poll(&mut Context::from_waker(Waker::noop())), Poll::Pending));
    }

    async fn cancelled_wait_preserves_result(outcome: Option<Result<serde_json::Value, String>>) {
        let lua = Lua::new();
        let (tx, rx) = watch::channel(None);
        let (_events_tx, events) = mpsc::channel(1);
        let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let handle = lua
            .create_userdata(AgentHandle {
                id: "child-1".into(),
                info: AgentInfo {
                    subagent_id: "child-1".into(),
                    agent_type: None,
                    name: None,
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                events: AsyncMutex::new(events),
                result: rx,
                cancel: cancel.clone(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer,
            })
            .unwrap();
        let mut first = Box::pin(handle.call_async_method::<Value>("wait", ()));
        let mut second = Box::pin(handle.call_async_method::<Value>("wait", ()));
        assert_pending(first.as_mut());
        assert_pending(second.as_mut());
        drop(first);
        // Cancellation only drops this wait; the child and the second waiter remain live.
        assert!(!cancel.is_cancelled());
        assert_pending(second.as_mut());
        let expected = outcome.clone().unwrap_or_else(|| Err("agent task dropped".into()));
        match outcome {
            Some(result) => {
                tx.send(Some(result.map_err(ChildError::Failed))).unwrap();
            }
            None => drop(tx),
        }
        let result = second.await;
        let repeated = handle.call_async_method::<Value>("wait", ()).await;
        for actual in [result, repeated] {
            match &expected {
                Ok(value) => assert_eq!(lua_to_json(&lua, actual.unwrap()).unwrap(), *value),
                Err(error) => assert!(actual.unwrap_err().to_string().contains(error)),
            }
        }
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_completion() {
        cancelled_wait_preserves_result(Some(Ok(serde_json::json!({"text": "finished"})))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_error() {
        cancelled_wait_preserves_result(Some(Err("child failed".into()))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_sender_drop() {
        cancelled_wait_preserves_result(None).await;
    }

    #[tokio::test]
    async fn mare_subagent_large_history_identity_and_timeout_validation() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        lua.set_app_data(crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap());
        install(&lua, &mare).unwrap();

        let reg = lua.app_data_ref::<AgentRegistry>().unwrap().clone();
        // Big child (> 10,000 JSON nodes across messages)
        let res = reg.reserve_name(Some("big-child")).unwrap();
        let (res_tx, res_rx) = watch::channel(None);
        let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        reg.insert(
            res,
            AgentEntry {
                info: AgentInfo {
                    subagent_id: "big-session-id".into(),
                    agent_type: None,
                    name: Some("big-child".into()),
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                parent_session_epoch: None,
                result_rx: res_rx,
                cancel: CancellationToken::new(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer,
                transcript_cmd: None,
                has_session_file: false,
                retained_messages: None,
                final_status: None,
                collected: false,
                resume_spec: None,
                resuming: false,
            },
        );
        let big_msgs: Vec<serde_json::Value> = (0..2_500)
            .map(|i| serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": i }] }))
            .collect();
        reg.mark_finished("big-session-id", AgentStatus::Completed, None, None);
        res_tx.send(Some(Ok(serde_json::json!({ "text": "big-ok", "messages": big_msgs, "usage": null })))).unwrap();

        // Bindings are only visible to their owning session, never by a numeric alias.
        {
            let bindings = lua.app_data_ref::<ChildBindings>().unwrap();
            let mut g = bindings.0.lock().unwrap();
            let b = serde_json::json!({
                "subagent_id": "big-session-id",
                "parent_session_id": "parent-1",
                "parent_session_epoch": "gen-1"
            });
            g.by_subagent.insert("big-session-id".into(), b);
        }

        // Running child for zero-timeout check
        let run_res = reg.reserve_name(Some("slow-child")).unwrap();
        let (_run_tx, run_rx) = watch::channel(None);
        let (run_steer, _run_steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        reg.insert(
            run_res,
            AgentEntry {
                info: AgentInfo {
                    subagent_id: "slow-session-id".into(),
                    agent_type: None,
                    name: Some("slow-child".into()),
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                parent_session_epoch: None,
                result_rx: run_rx,
                cancel: CancellationToken::new(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer: run_steer,
                transcript_cmd: None,
                has_session_file: false,
                retained_messages: None,
                final_status: None,
                collected: false,
                resume_spec: None,
                resuming: false,
            },
        );

        let (msg_len, usage_nil, id_by_str, id_by_num, zero_to, neg_err): (usize, bool, bool, bool, bool, String) = lua
            .load(
                r#"
                local w = mare.subagent.wait("big-child")
                assert(w.text == "big-ok")
                local by_s = mare.subagent.identity("big-session-id")
                local numeric_ok = pcall(mare.subagent.identity, 7)
                local z = mare.subagent.wait("slow-child", { timeout_ms = 0 })
                local ok_neg, err_neg = pcall(mare.subagent.wait, "big-child", { timeout_ms = -1 })
                assert(not ok_neg)
                return #w.messages, w.usage == nil, by_s == nil, not numeric_ok, z.timed_out, tostring(err_neg)
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(msg_len, 2_500);
        assert!(usage_nil);
        assert!(id_by_str && id_by_num, "bindings cannot be inspected without an owning session");
        assert!(zero_to);
        assert!(neg_err.contains("timeout_ms"), "{neg_err}");
    }

    #[tokio::test]
    async fn mare_subagent_start_emits_structured_error_codes_in_deterministic_order() {
        let setup = |config: serde_json::Value| {
            let lua = Lua::new();
            let mare = lua.create_table().unwrap();
            lua.globals().set("mare", mare.clone()).unwrap();
            lua.set_app_data(crate::agent_tree::Scope::root(&config).unwrap());
            install(&lua, &mare).unwrap();
            lua
        };
        let call_code = |lua: &Lua, expr: &str| {
            let lua = lua.clone();
            let expr = expr.to_owned();
            async move {
                lua.load(format!(
                    r#"
                    local ok, err = pcall(function() return {expr} end)
                    assert(not ok, "expected refusal for: {expr}")
                    assert(type(err) == "table", "expected structured mare.Error table, got: " .. type(err) .. " (" .. tostring(err) .. ")")
                    return err.code, tostring(err)
                    "#
                ))
                .eval_async::<(String, String)>()
                .await
                .unwrap()
            }
        };

        // Surface exposes `start` and not `spawn`.
        let lua = setup(serde_json::json!({ "agents": { "max_active": 0 } }));
        let (has_start, has_spawn): (bool, bool) =
            lua.load("return type(mare.subagent.start) == 'function', mare.subagent.spawn ~= nil").eval().unwrap();
        assert!(has_start && !has_spawn);

        // Argument validation runs before capacity/tree checks and returns `invalid_arguments`.
        for expr in [
            "mare.subagent.start()",
            "mare.subagent.start('bad')",
            "mare.subagent.start({})",
            "mare.subagent.start({ prompt = 123 })",
            "mare.subagent.start({ prompt = 'hi', tools = 'read' })",
            "mare.subagent.start({ prompt = 'hi', tools = { 1 } })",
            "mare.subagent.start({ prompt = 'hi', name = 42 })",
            "mare.subagent.start({ prompt = 'hi', output_schema = { type = 123 } })",
            "mare.subagent.start({ prompt = 'hi', fork = 0 })",
            "mare.subagent.start({ prompt = 'hi', fork = 'all', messages = {} })",
        ] {
            let (code, text) = call_code(&lua, expr).await;
            assert_eq!(code, "invalid_arguments", "{expr}: {text}");
        }

        // Capacity limit returns `subagent.limit_reached`.
        let (cap_code, cap_text) = call_code(&lua, "mare.subagent.start({ prompt = 'over-cap' })").await;
        assert_eq!(cap_code, "subagent.limit_reached", "{cap_text}");

        // Depth limit returns `subagent.limit_reached`.
        let depth_lua = setup(serde_json::json!({ "agents": { "max_active": 4, "max_depth": 0 } }));
        let (depth_code, depth_text) = call_code(&depth_lua, "mare.subagent.start({ prompt = 'too-deep' })").await;
        assert_eq!(depth_code, "subagent.limit_reached", "{depth_text}");

        // Duplicate name returns `subagent.duplicate_name` and takes precedence over capacity limits.
        let dup_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
        let reg = dup_lua.app_data_ref::<AgentRegistry>().unwrap().clone();
        let _held = reg.reserve_name(Some("worker")).unwrap();
        let (dup_code, dup_text) = call_code(&dup_lua, "mare.subagent.start({ prompt = 'hi', name = 'worker' })").await;
        assert_eq!(dup_code, "subagent.duplicate_name", "{dup_text}");

        let dup_over_cap = setup(serde_json::json!({ "agents": { "max_active": 0 } }));
        let cap_reg = dup_over_cap.app_data_ref::<AgentRegistry>().unwrap().clone();
        let _held_cap = cap_reg.reserve_name(Some("worker")).unwrap();
        let (dup_cap_code, dup_cap_text) =
            call_code(&dup_over_cap, "mare.subagent.start({ prompt = 'hi', name = 'worker' })").await;
        assert_eq!(dup_cap_code, "subagent.duplicate_name", "{dup_cap_text}");

        // Closed/draining tree returns `subagent.tree_closed`, while invalid arguments still win first.
        let closed_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
        {
            let scope = closed_lua.app_data_ref::<SessionScope>().unwrap();
            scope.0.lock().unwrap().draining = true;
        }
        let (drain_code, drain_text) =
            call_code(&closed_lua, "mare.subagent.start({ prompt = 'while-draining' })").await;
        assert_eq!(drain_code, "subagent.tree_closed", "{drain_text}");
        let (inv_first, inv_text) = call_code(&closed_lua, "mare.subagent.start({})").await;
        assert_eq!(inv_first, "invalid_arguments", "{inv_text}");

        let cancelled_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
        {
            let scope = cancelled_lua.app_data_ref::<SessionScope>().unwrap();
            scope.0.lock().unwrap().active.cancel_as("host");
        }
        let (cancel_code, cancel_text) =
            call_code(&cancelled_lua, "mare.subagent.start({ prompt = 'after-cancel' })").await;
        assert_eq!(cancel_code, "subagent.tree_closed", "{cancel_text}");
    }

    #[test]
    fn child_binding_map_preserves_running_entries_and_evicts_finished_bindings() {
        let mut map = ChildBindingMap::default();

        // A long-running child must survive even when >MAX_CHILD_BINDINGS short-lived children finish.
        map.insert_for_parent("running-0".into(), "session-1", "epoch-1", |_| true);
        for i in 0..(MAX_CHILD_BINDINGS + 12) {
            let id = format!("finished-{i}");
            map.insert_for_parent(id.clone(), "session-1", "epoch-1", |_| true);
            map.mark_finished(&id, |_| true);
        }
        assert!(map.by_subagent.contains_key("running-0"), "running child binding must never be evicted by FIFO cap");
        assert_eq!(map.by_subagent.len(), MAX_CHILD_BINDINGS);
        assert!(!map.by_subagent.contains_key("finished-0"), "oldest finished binding must be evicted by fallback cap");
        assert!(map.by_subagent.contains_key(&format!("finished-{}", MAX_CHILD_BINDINGS + 11)));

        // Finished bindings pruned from AgentRegistry are cleaned up immediately on finish.
        let latest = format!("finished-{}", MAX_CHILD_BINDINGS + 11);
        map.insert_for_parent("short-child".into(), "session-1", "epoch-1", |id| id == latest);
        map.mark_finished("short-child", |id| id == "short-child");
        assert!(map.by_subagent.contains_key("running-0"), "running child still preserved");
        assert!(map.by_subagent.contains_key("short-child"), "retained finished child still queryable");
        assert!(!map.by_subagent.contains_key(&latest), "unretained finished child cleaned up on completion");

        // Switching to a new parent session/epoch drops prior session bindings immediately.
        map.insert_for_parent("child-new".into(), "session-2", "epoch-2", |_| true);
        assert_eq!(map.by_subagent.len(), 1);
        assert!(map.by_subagent.contains_key("child-new"));
    }

    #[tokio::test]
    async fn drain_session_tracks_timed_out_scope_until_reservation_drops() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        lua.set_app_data(
            crate::agent_tree::Scope::root(&serde_json::json!({ "agents": { "max_active": 4 } })).unwrap(),
        );
        install(&lua, &mare).unwrap();

        let shared = lua.app_data_ref::<SessionScope>().unwrap().0.clone();
        let (_child_scope, stubborn_res) = {
            let st = shared.lock().unwrap();
            st.active.reserve().unwrap()
        };

        // First drain cancels the scope and times out, rotating `active` while retaining the old scope in `pending_drains`.
        let err1 = drain_session_as(&lua, "session_switch", std::time::Duration::ZERO)
            .await
            .expect_err("first drain must time out while stubborn reservation is held");
        assert!(err1.to_string().contains("did not stop"), "{err1}");

        // Current session can still spawn into the fresh rotated active scope.
        let (fresh_child, fresh_res) = {
            let st = shared.lock().unwrap();
            assert_eq!(st.pending_drains.len(), 1, "timed-out scope must be retained in pending_drains");
            st.active.reserve().unwrap()
        };

        // Keep `fresh_res` alive while draining with zero timeout: even though the older stubborn
        // scope in `pending_drains` times out, concurrent drain must STILL cancel the fresh active scope.
        let err2 = drain_session_as(&lua, "session_switch", std::time::Duration::ZERO)
            .await
            .expect_err("second drain must still fail while timed-out scope has a live reservation");
        assert!(err2.to_string().contains("did not stop"), "{err2}");
        assert!(
            fresh_child.cancel.is_cancelled(),
            "concurrent drain must cancel newer active scope even when an older pending scope times out"
        );
        drop(fresh_res);

        // Once the stubborn reservation drops, draining succeeds and prunes `pending_drains`.
        drop(stubborn_res);
        drain_session_as(&lua, "session_switch", DEFAULT_DRAIN_TIMEOUT)
            .await
            .expect("drain must succeed after stubborn reservation drops");
        assert!(shared.lock().unwrap().pending_drains.is_empty(), "drained scopes must be pruned");
    }

    #[tokio::test]
    async fn snap_cleanup_guard_stays_armed_when_cleanup_future_is_dropped_mid_await() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let deleted_for_lua = deleted.clone();
                let notify = std::sync::Arc::new(tokio::sync::Notify::new());
                let notify_for_lua = notify.clone();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
                let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                    let deleted_for_lua = deleted_for_lua.clone();
                    let notify_for_lua = notify_for_lua.clone();
                    async move {
                        tokio::task::yield_now().await;
                        deleted_for_lua.lock().unwrap().push(id);
                        notify_for_lua.notify_one();
                        Ok(())
                    }
                })
                .unwrap();
                session_svc.set("delete", delete_fn).unwrap();

                let mut guard = SnapCleanupGuard {
                    lua: lua.clone(),
                    host: std::sync::Arc::downgrade(&host),
                    snap_id: Some("snap-drop-test".to_string()),
                };
                {
                    let mut fut = std::pin::pin!(guard.cleanup_now());
                    let waker = std::task::Waker::noop();
                    let mut cx = std::task::Context::from_waker(waker);
                    // First poll enters `delete_snapshot_via_session` and yields before completion.
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                }
                // `snap_id` must still be armed so Drop schedules fallback cleanup.
                assert_eq!(guard.snap_id.as_deref(), Some("snap-drop-test"));
                drop(guard);
                tokio::time::timeout(std::time::Duration::from_secs(2), notify.notified())
                    .await
                    .expect("Drop fallback cleanup must run when cleanup_now was cancelled mid-await");
                assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-test"]);
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn cancel_signal_fires_on_exec_or_run_cancel_during_prepare_fork() {
        let exec_tok = CancellationToken::new();
        let run_tok = CancellationToken::new();
        let exec_clone = exec_tok.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            exec_clone.cancel();
        });
        let hit = tokio::select! {
            biased;
            _ = cancel_signal(Some(&exec_tok), Some(&run_tok)) => true,
            _ = std::future::pending::<()>() => false,
        };
        assert!(hit);
        assert!(is_fork_cancelled(Some(&exec_tok), Some(&run_tok)));
    }

    #[tokio::test]
    async fn pending_snapshot_guard_cleans_snapshot_created_during_in_flight_cancel() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let deleted_for_lua = deleted.clone();
                let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
                let delete_notify_lua = delete_notify.clone();
                let entered = std::sync::Arc::new(tokio::sync::Notify::new());
                let entered_lua = entered.clone();
                let release = std::sync::Arc::new(tokio::sync::Notify::new());
                let release_lua = release.clone();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

                let snap_fn = mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| {
                    let entered_lua = entered_lua.clone();
                    let release_lua = release_lua.clone();
                    async move {
                        entered_lua.notify_one();
                        release_lua.notified().await;
                        let res = lua.create_table()?;
                        res.set("session_id", "snap-in-flight-1")?;
                        Ok(res)
                    }
                })
                .unwrap();
                let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                    let deleted_for_lua = deleted_for_lua.clone();
                    let delete_notify_lua = delete_notify_lua.clone();
                    async move {
                        deleted_for_lua.lock().unwrap().push(id);
                        delete_notify_lua.notify_one();
                        Ok(())
                    }
                })
                .unwrap();
                session_svc.set("snapshot", snap_fn).unwrap();
                session_svc.set("delete", delete_fn).unwrap();

                let exec_tok = CancellationToken::new();
                let exec_tok_cancel = exec_tok.clone();
                tokio::task::spawn_local(async move {
                    entered.notified().await;
                    exec_tok_cancel.cancel();
                    tokio::task::yield_now().await;
                    release.notify_one();
                });

                let lua_for_snap = lua.clone();
                let host_for_snap = std::sync::Arc::clone(&host);
                let mut pending = PendingSnapshotGuard::new(
                    lua.clone(),
                    std::sync::Arc::downgrade(&host),
                    tokio::task::spawn_local(async move {
                        call_session_with_options(
                            &lua_for_snap,
                            &host_for_snap,
                            "snapshot",
                            serde_json::json!({ "session_id": "parent-1" }),
                        )
                        .await
                    }),
                );
                let cancelled = tokio::select! {
                    biased;
                    _ = cancel_signal(Some(&exec_tok), None) => {
                        pending.finish_and_cleanup().await;
                        true
                    }
                    _ = pending.task.as_mut().unwrap() => {
                        pending.task = None;
                        false
                    }
                };
                assert!(cancelled, "cancel_signal should win while snapshot call awaits completion");
                assert_eq!(
                    deleted.lock().unwrap().as_slice(),
                    &["snap-in-flight-1"],
                    "snapshot committed just as cancel fired must be deleted before finish_and_cleanup returns"
                );
                let _ = delete_notify;
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn pending_snapshot_guard_finish_and_cleanup_dropped_while_waiting_spawns_fallback_cleanup() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let deleted_for_lua = deleted.clone();
                let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
                let delete_notify_lua = delete_notify.clone();
                let release = std::sync::Arc::new(tokio::sync::Notify::new());
                let release_lua = release.clone();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

                let snap_fn = mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| {
                    let release_lua = release_lua.clone();
                    async move {
                        release_lua.notified().await;
                        let res = lua.create_table()?;
                        res.set("session_id", "snap-drop-wait-1")?;
                        Ok(res)
                    }
                })
                .unwrap();
                let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                    let deleted_for_lua = deleted_for_lua.clone();
                    let delete_notify_lua = delete_notify_lua.clone();
                    async move {
                        deleted_for_lua.lock().unwrap().push(id);
                        delete_notify_lua.notify_one();
                        Ok(())
                    }
                })
                .unwrap();
                session_svc.set("snapshot", snap_fn).unwrap();
                session_svc.set("delete", delete_fn).unwrap();

                let lua_for_snap = lua.clone();
                let host_for_snap = std::sync::Arc::clone(&host);
                let mut pending = PendingSnapshotGuard::new(
                    lua.clone(),
                    std::sync::Arc::downgrade(&host),
                    tokio::task::spawn_local(async move {
                        call_session_with_options(
                            &lua_for_snap,
                            &host_for_snap,
                            "snapshot",
                            serde_json::json!({ "session_id": "parent-wait" }),
                        )
                        .await
                    }),
                );
                {
                    let mut fut = std::pin::pin!(pending.finish_and_cleanup());
                    let waker = std::task::Waker::noop();
                    let mut cx = std::task::Context::from_waker(waker);
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                }
                assert!(pending.task.is_some(), "task must stay armed when finish_and_cleanup is dropped mid-wait");
                drop(pending);
                release.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(2), delete_notify.notified())
                    .await
                    .expect("Drop fallback must spawn cleanup when finish_and_cleanup is dropped while waiting");
                assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-wait-1"]);
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn pending_snapshot_guard_finish_and_cleanup_dropped_during_delete_spawns_fallback_cleanup() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let deleted_for_lua = deleted.clone();
                let delete_entered = std::sync::Arc::new(tokio::sync::Notify::new());
                let delete_entered_lua = delete_entered.clone();
                let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
                let delete_notify_lua = delete_notify.clone();
                let (release_tx, release_rx) = tokio::sync::watch::channel(false);
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

                let snap_fn =
                    mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| async move {
                        let res = lua.create_table()?;
                        res.set("session_id", "snap-drop-del-1")?;
                        Ok(res)
                    })
                    .unwrap();
                let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                    let deleted_for_lua = deleted_for_lua.clone();
                    let delete_entered_lua = delete_entered_lua.clone();
                    let delete_notify_lua = delete_notify_lua.clone();
                    let mut release_rx = release_rx.clone();
                    async move {
                        delete_entered_lua.notify_one();
                        let _ = release_rx.wait_for(|&v| v).await;
                        deleted_for_lua.lock().unwrap().push(id);
                        delete_notify_lua.notify_one();
                        Ok(())
                    }
                })
                .unwrap();
                session_svc.set("snapshot", snap_fn).unwrap();
                session_svc.set("delete", delete_fn).unwrap();

                let lua_for_snap = lua.clone();
                let host_for_snap = std::sync::Arc::clone(&host);
                let mut pending = PendingSnapshotGuard::new(
                    lua.clone(),
                    std::sync::Arc::downgrade(&host),
                    tokio::task::spawn_local(async move {
                        call_session_with_options(
                            &lua_for_snap,
                            &host_for_snap,
                            "snapshot",
                            serde_json::json!({ "session_id": "parent-del" }),
                        )
                        .await
                    }),
                );
                // Let the spawned snapshot task finish, then run finish_and_cleanup until delete suspends.
                tokio::task::yield_now().await;
                {
                    let finish = pending.finish_and_cleanup();
                    tokio::select! {
                        biased;
                        _ = finish => panic!("finish_and_cleanup should suspend while delete awaits release"),
                        _ = delete_entered.notified() => {}
                    }
                }
                assert_eq!(
                    pending.cleanup_guard.snap_id.as_deref(),
                    Some("snap-drop-del-1"),
                    "cleanup_guard must stay armed when finish_and_cleanup is dropped mid-delete"
                );
                drop(pending);
                let _ = release_tx.send(true);
                tokio::time::timeout(std::time::Duration::from_secs(2), delete_notify.notified())
                    .await
                    .expect("Drop fallback must delete snapshot when finish_and_cleanup is dropped mid-delete");
                assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-del-1"]);
                let _ = host.shutdown().await;
            })
            .await;
    }

    std::thread_local! {
        static AFTER_TRANSCRIPT_CREATE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_after_transcript_create_hook() {
        if let Some(hook) = AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
    }

    struct AfterTranscriptHookGuard;
    impl Drop for AfterTranscriptHookGuard {
        fn drop(&mut self) {
            AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| {
                cell.borrow_mut().take();
            });
        }
    }

    fn count_jsonl_and_lock_files(dir: &std::path::Path) -> usize {
        fn walk(dir: &std::path::Path, count: &mut usize) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk(&p, count);
                } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e == "jsonl" || e == "lock") {
                    *count += 1;
                }
            }
        }
        let mut count = 0;
        walk(dir, &mut count);
        count
    }

    #[tokio::test]
    async fn start_prepared_discards_unpublished_transcript_when_cancelled_post_create() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let children_root = crate::test_utils::TempDir::new("mare-post-create-cancel-test");
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let children_dir_str = children_root.path().to_str().unwrap().to_owned();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
                let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                    let t = lua.create_table()?;
                    t.set("session_id", "parent-cancel-test")?;
                    t.set("children_dir", children_dir_str.as_str())?;
                    t.set("path", "/tmp/parent-cancel-test.jsonl")?;
                    t.set("ephemeral", false)?;
                    t.set("readonly", false)?;
                    Ok(Some(t))
                })
                .unwrap();
                session_svc.set("info", info_fn).unwrap();

                let exec_tok = CancellationToken::new();
                let exec_tok_for_hook = exec_tok.clone();
                let children_root_for_hook = children_root.path().to_path_buf();
                let _hook_guard = AfterTranscriptHookGuard;
                AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| {
                    *cell.borrow_mut() = Some(Box::new(move || {
                        assert_eq!(
                            count_jsonl_and_lock_files(&children_root_for_hook),
                            2,
                            "child transcript and lock file must exist before post-create cancel hook fires"
                        );
                        exec_tok_for_hook.cancel();
                    }));
                });

                let res = start_prepared(
                    &lua,
                    serde_json::json!({ "prompt": "hello", "name": "cancel-after-create" }),
                    None,
                    StartCallerSnapshot { exec_cancel: Some(exec_tok), ..Default::default() },
                )
                .await;
                match res {
                    Err(StartError::Coded(code, _)) => assert_eq!(code, "cancelled"),
                    Err(StartError::Other(err)) => panic!("expected cancelled error, got other error: {err}"),
                    Ok(_) => panic!("expected cancelled error, got Ok"),
                }
                assert_eq!(
                    count_jsonl_and_lock_files(children_root.path()),
                    0,
                    "cancelled start_prepared must discard unpublished transcript and lock files"
                );
                assert!(
                    registry(&lua).unwrap().list().is_empty(),
                    "cancelled start_prepared must not insert registry entry"
                );
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn start_prepared_aborts_on_session_switch_during_prepare_children_await() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let children_root = crate::test_utils::TempDir::new("mare-post-await-switch-test");
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let children_dir_str = children_root.path().to_str().unwrap().to_owned();
                let current_id = std::sync::Arc::new(std::sync::Mutex::new("parent-before-switch".to_string()));
                let current_id_info = current_id.clone();
                let current_id_prepare = current_id.clone();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
                let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                    let t = lua.create_table()?;
                    let id = current_id_info.lock().unwrap().clone();
                    t.set("session_id", id.as_str())?;
                    t.set("children_dir", children_dir_str.as_str())?;
                    t.set("ephemeral", false)?;
                    t.set("readonly", false)?;
                    Ok(Some(t))
                })
                .unwrap();
                let prepare_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, _svc: Table| {
                    let current_id_prepare = current_id_prepare.clone();
                    async move {
                        *current_id_prepare.lock().unwrap() = "parent-after-switch".to_string();
                        Ok((true, Value::Nil))
                    }
                })
                .unwrap();
                session_svc.set("info", info_fn).unwrap();
                session_svc.set("prepare_children", prepare_fn).unwrap();

                let res = start_prepared(
                    &lua,
                    serde_json::json!({ "prompt": "hello", "name": "switch-during-await" }),
                    None,
                    StartCallerSnapshot::default(),
                )
                .await;
                match res {
                    Err(StartError::Coded(code, _)) => assert_eq!(code, "subagent.tree_closed"),
                    Err(StartError::Other(err)) => {
                        panic!("expected subagent.tree_closed on session switch, got other error: {err}")
                    }
                    Ok(_) => panic!("expected subagent.tree_closed on session switch, got Ok"),
                }
                assert_eq!(
                    count_jsonl_and_lock_files(children_root.path()),
                    0,
                    "session switch during parent_session_identity must not create a child transcript"
                );
                assert!(
                    registry(&lua).unwrap().list().is_empty(),
                    "session switch abort must not insert registry entry"
                );
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn agent_handle_wait_preserves_structured_cancelled_code() {
        let lua = Lua::new();
        let make_handle = |id: &str, outcome: Result<serde_json::Value, ChildError>| {
            let (_ev_tx, ev_rx) = mpsc::channel(1);
            let (_res_tx, res_rx) = watch::channel(Some(outcome));
            let (steer_tx, _steer_rx) = mpsc::channel(1);
            AgentHandle {
                id: id.to_string(),
                info: AgentInfo {
                    subagent_id: id.to_string(),
                    agent_type: None,
                    name: None,
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Cancelled,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                events: AsyncMutex::new(ev_rx),
                result: res_rx,
                cancel: CancellationToken::new(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer: steer_tx,
            }
        };

        let cancelled_ud = lua.create_userdata(make_handle("c-1", Err(ChildError::Cancelled))).unwrap();
        let wait_cancelled = lua
            .load("local h = ... return h:wait()")
            .call_async::<mlua::Value>(cancelled_ud)
            .await
            .expect_err("cancelled wait must error");
        let coded = match &wait_cancelled {
            mlua::Error::CallbackError { cause, .. } => {
                cause.downcast_ref::<mare_shared::errors::Coded>().or_else(|| match cause.as_ref() {
                    mlua::Error::ExternalError(arc) => arc.downcast_ref::<mare_shared::errors::Coded>(),
                    _ => None,
                })
            }
            mlua::Error::ExternalError(arc) => arc.downcast_ref::<mare_shared::errors::Coded>(),
            _ => None,
        }
        .expect("cancelled wait error must carry Coded metadata");
        assert_eq!(coded.code, "cancelled");
        assert_eq!(coded.message, "cancelled");
        assert!(wait_cancelled.to_string().contains("cancelled"));

        let failed_ud =
            lua.create_userdata(make_handle("c-2", Err(ChildError::Failed("provider cancelled".into())))).unwrap();
        let wait_failed = lua
            .load("local h = ... return h:wait()")
            .call_async::<mlua::Value>(failed_ud)
            .await
            .expect_err("failed wait must error");
        let is_coded_cancelled = match &wait_failed {
            mlua::Error::CallbackError { cause, .. } => match cause.as_ref() {
                mlua::Error::ExternalError(arc) => {
                    arc.downcast_ref::<mare_shared::errors::Coded>().is_some_and(|c| c.code == "cancelled")
                }
                _ => false,
            },
            mlua::Error::ExternalError(arc) => {
                arc.downcast_ref::<mare_shared::errors::Coded>().is_some_and(|c| c.code == "cancelled")
            }
            _ => false,
        };
        assert!(!is_coded_cancelled, "ordinary failure mentioning 'cancelled' must not carry code=cancelled");
    }

    #[test]
    fn agent_seed_and_spec_messages_preserve_schema_with_role_and_session_secrets() {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let redact = |s: &str| s.replace("role", "[R_ROLE]").replace("session", "[R_SESS]");
        let projector = mare_shared::wire_projection::WireProjector::new(
            active,
            std::sync::Arc::new(|_| {}),
            std::sync::Arc::new(redact),
            std::sync::Arc::new(|b| b.to_vec()),
            std::sync::Arc::new(|| panic!("unused")),
        );
        let mut spec = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "my role in session" },
                    { "type": "tool_use", "id": "t1", "name": "role", "input": { "role": "admin", "session": "s1" } }
                ]
            }]
        });
        let mut seed_messages = vec![serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "role ok" }]
        })];

        projector.project_message_json(spec.get_mut("messages").unwrap());
        for message in &mut seed_messages {
            projector.project_message_json(message);
        }

        assert_eq!(spec["messages"][0]["role"], "user");
        assert_eq!(spec["messages"][0]["content"][0]["type"], "text");
        assert_eq!(spec["messages"][0]["content"][0]["text"], "my [R_ROLE] in [R_SESS]");
        assert_eq!(spec["messages"][0]["content"][1]["type"], "tool_use");
        assert_eq!(spec["messages"][0]["content"][1]["name"], "[R_ROLE]");
        assert!(spec["messages"][0]["content"][1]["input"].get("role").is_none());
        assert_eq!(spec["messages"][0]["content"][1]["input"]["[R_ROLE]"], "admin");
        assert_eq!(spec["messages"][0]["content"][1]["input"]["[R_SESS]"], "s1");

        assert_eq!(seed_messages[0]["role"], "assistant");
        assert_eq!(seed_messages[0]["content"][0]["type"], "text");
        assert_eq!(seed_messages[0]["content"][0]["text"], "[R_ROLE] ok");
    }

    /// Issue #1061: If spawning the OS thread fails during InMemory or Disk resume, the child's
    /// prior Completed status (and transcript `ok = true`) must be restored so it remains
    /// resumable rather than permanently marked Failed/unresumable.
    #[tokio::test]
    async fn resume_preserves_resumability_when_spawn_child_thread_fails() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let children_root = crate::test_utils::TempDir::new("mare-resume-spawn-fail");
                let script = serde_json::json!([
                    { "text": "turn-1-ok" },
                    { "text": "turn-2-ok" },
                    { "text": "disk-turn-2-ok" }
                ]);
                let host = Host::new(crate::HostOptions {
                    cwd: std::env::temp_dir(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "onboarding": { "plugins": false },
                            "provider-faux": { "script_json": script.to_string() }
                        }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let children_dir_str = children_root.path().to_str().unwrap().to_owned();
                let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
                let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                    let t = lua.create_table()?;
                    t.set("session_id", "parent-resume-test")?;
                    t.set("children_dir", children_dir_str.as_str())?;
                    t.set("ephemeral", false)?;
                    t.set("readonly", false)?;
                    Ok(Some(t))
                })
                .unwrap();
                let prepare_fn =
                    mare_shared::lua::reg::test_async_fn(&lua, |_, _svc: Table| async { Ok((true, Value::Nil)) })
                        .unwrap();
                session_svc.set("info", info_fn).unwrap();
                session_svc.set("prepare_children", prepare_fn).unwrap();

                // 1. Start and complete a recorded subagent.
                let (handle, info) = start_prepared(
                    &lua,
                    serde_json::json!({ "prompt": "turn 1", "name": "inmem-worker" }),
                    None,
                    StartCallerSnapshot::default(),
                )
                .await
                .map_err(|e| e.message())
                .unwrap();
                let sid = info.subagent_id.clone();
                let ud = lua.create_userdata(handle).unwrap();
                let _: Value = lua.load("local h = ... return h:wait()").call_async(ud).await.unwrap();
                let reg = registry(&lua).unwrap();
                assert_eq!(reg.get(&sid).unwrap().status, AgentStatus::Completed);

                // Locate transcript path on disk (under `children_dir/agents/<run_id>/...`).
                fn find_jsonl(dir: &std::path::Path) -> Option<PathBuf> {
                    for entry in std::fs::read_dir(dir).ok()? {
                        let p = entry.ok()?.path();
                        if p.is_dir() {
                            if let Some(found) = find_jsonl(&p) {
                                return Some(found);
                            }
                        } else if p.extension().is_some_and(|e| e == "jsonl") {
                            return Some(p);
                        }
                    }
                    None
                }
                let transcript_path =
                    find_jsonl(&children_root.path().join("agents")).expect("recorded child transcript must exist");

                // 2. Inject thread spawn failure during InMemory resume.
                runtime::fail_next_spawn_for_test();
                let err = resume_prepared(
                    &lua,
                    &sid,
                    serde_json::json!({ "prompt": "turn 2" }),
                    StartCallerSnapshot::default(),
                )
                .await;
                assert!(err.is_err(), "injected spawn failure must error");

                let after_inmem_fail = reg.get(&sid).expect("InMemory entry must remain in registry");
                assert_eq!(
                    after_inmem_fail.status,
                    AgentStatus::Completed,
                    "InMemory resume spawn failure must restore Completed status instead of marking Failed"
                );
                let reopened = crate::child_transcript::Transcript::reopen_async(
                    transcript_path.clone(),
                    sid.clone(),
                    Some("parent-resume-test".into()),
                )
                .await
                .expect("transcript must remain cleanly closed with ok=true after resume spawn failure");
                reopened.transcript.close_async(true).await.unwrap();

                // Retrying InMemory resume must succeed.
                let (handle2, _) = resume_prepared(
                    &lua,
                    &sid,
                    serde_json::json!({ "prompt": "turn 2 retry" }),
                    StartCallerSnapshot::default(),
                )
                .await
                .map_err(|e| e.message())
                .expect("InMemory resume retry must succeed after spawn failure recovery");
                let ud2 = lua.create_userdata(handle2).unwrap();
                let _: Value = lua.load("local h = ... return h:wait()").call_async(ud2).await.unwrap();
                assert_eq!(reg.get(&sid).unwrap().status, AgentStatus::Completed);

                // 3. Inject thread spawn failure during Disk resume (fresh registry without in-memory entry).
                reg.remove_entry(&sid);
                runtime::fail_next_spawn_for_test();
                let disk_err = resume_prepared(
                    &lua,
                    &sid,
                    serde_json::json!({
                        "prompt": "disk turn 2",
                        "transcript_path": transcript_path.to_str().unwrap(),
                        "name": "disk-worker"
                    }),
                    StartCallerSnapshot::default(),
                )
                .await;
                assert!(disk_err.is_err(), "injected spawn failure on Disk resume must error");
                assert!(reg.get(&sid).is_none(), "failed Disk resume must not leave a Failed entry blocking retry");
                let reopened_disk = crate::child_transcript::Transcript::reopen_async(
                    transcript_path.clone(),
                    sid.clone(),
                    Some("parent-resume-test".into()),
                )
                .await
                .expect("transcript must remain ok=true after Disk resume spawn failure");
                reopened_disk.transcript.close_async(true).await.unwrap();

                // Retrying Disk resume with the same name must succeed.
                let (handle3, _) = resume_prepared(
                    &lua,
                    &sid,
                    serde_json::json!({
                        "prompt": "disk turn 2 retry",
                        "transcript_path": transcript_path.to_str().unwrap(),
                        "name": "disk-worker"
                    }),
                    StartCallerSnapshot::default(),
                )
                .await
                .map_err(|e| e.message())
                .expect("Disk resume retry with same name must succeed after spawn failure recovery");
                let ud3 = lua.create_userdata(handle3).unwrap();
                let _: Value = lua.load("local h = ... return h:wait()").call_async(ud3).await.unwrap();

                host.shutdown().await;
            })
            .await;
    }

    #[test]
    fn narrow_resume_spec_from_opts_preserves_and_narrows_approval_policy_and_ceilings() {
        let mut disk_raw = serde_json::json!({ "type": "explore", "agent_type": "explore" });
        narrow_resume_spec_from_opts(
            &mut disk_raw,
            &serde_json::json!({
                "approval_policy": "never",
                "approval_policy_ceilings": ["never"],
            }),
        );
        assert_eq!(disk_raw["approval_policy"], "never");
        assert_eq!(disk_raw["approval_policy_ceilings"], serde_json::json!(["never"]));

        let mut stricter_raw = serde_json::json!({
            "approval_policy": "never",
            "approval_policy_ceilings": ["never"],
        });
        narrow_resume_spec_from_opts(
            &mut stricter_raw,
            &serde_json::json!({
                "approval_policy": "ask",
                "approval_policy_ceilings": ["untrusted", "never"],
            }),
        );
        assert_eq!(stricter_raw["approval_policy"], "never");
        assert_eq!(stricter_raw["approval_policy_ceilings"], serde_json::json!(["never", "untrusted"]));

        let mut ask_raw = serde_json::json!({ "approval_policy": "ask" });
        narrow_resume_spec_from_opts(
            &mut ask_raw,
            &serde_json::json!({
                "approval_policy": "untrusted",
                "approval_policy_ceilings": ["untrusted"],
            }),
        );
        assert_eq!(ask_raw["approval_policy"], "untrusted");
        assert_eq!(ask_raw["approval_policy_ceilings"], serde_json::json!(["untrusted"]));
    }

    #[test]
    fn narrow_resume_spec_from_opts_does_not_widen_nested_never_policy_to_untrusted() {
        let mut raw = serde_json::json!({
            "approval_policy_ceilings": ["untrusted"],
            "config": {
                "plugins": {
                    "approvals": {
                        "policy": "never"
                    }
                }
            }
        });
        narrow_resume_spec_from_opts(&mut raw, &serde_json::json!({}));
        let policy = raw.get("approval_policy").and_then(serde_json::Value::as_str);
        assert!(
            matches!(policy, None | Some("never")),
            "nested never policy must not be widened to untrusted on empty resume opts: {raw}"
        );

        let mut raw_with_opts = serde_json::json!({
            "approval_policy_ceilings": ["untrusted"],
            "config": {
                "plugins": {
                    "approvals": {
                        "policy": "never"
                    }
                }
            }
        });
        narrow_resume_spec_from_opts(&mut raw_with_opts, &serde_json::json!({ "approval_policy": "untrusted" }));
        let policy_with_opts = raw_with_opts.get("approval_policy").and_then(serde_json::Value::as_str);
        assert!(
            matches!(policy_with_opts, None | Some("never")),
            "nested never policy must not be widened by untrusted resume opts: {raw_with_opts}"
        );

        let mut inherited_raw = serde_json::json!({
            "approval_policy_ceilings": ["untrusted"],
        });
        narrow_resume_spec_from_opts(&mut inherited_raw, &serde_json::json!({}));
        assert!(
            inherited_raw.get("approval_policy").is_none(),
            "missing policy under untrusted ceiling must defer narrowing until parent config inheritance: {inherited_raw}"
        );
        assert_eq!(inherited_raw["approval_policy_ceilings"], serde_json::json!(["untrusted"]));
    }
}
