//! `mare.subagent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.
//!
//! This file holds the state shared by the submodules (session scope, child bindings, child
//! trust, the start error type) and the session drain; `start`, `resume`, `fork`, `ceiling`,
//! `handles` and `install` each own one part of the surface.

mod approvals;
mod capture;
mod ceiling;
mod fork;
mod handles;
pub(crate) mod inheritance;
mod install;
mod resume;
mod resume_narrowing;
mod runtime;
mod start;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use mlua::{Lua, Table, Value};
use tokio::sync::mpsc;

use crate::Host;
use crate::agent_registry::AgentRegistry;
use mare_shared::lua::rt_err;

use runtime::current_session_scope;

pub use crate::approvals::child_events::{ChildApproval, ChildEvent, ChildEventsRx};
pub(crate) use fork::ForkSeed;
pub use handles::{AgentHandle, SubagentTranscriptReader};
pub use install::install;

/// The host that owns this VM, so `mare.subagent.start` can read the parent's permission preset.
pub struct ParentHost(pub std::sync::Weak<Host>);
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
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

/// Cancel the current session's subagents, recording `reason` before a drain that would record its own.
fn cancel_session_as(lua: &Lua, reason: &'static str) {
    if let Some(shared) = lua.app_data_ref::<SessionScope>() {
        shared.0.lock().unwrap().active.cancel_as(reason);
    }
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
