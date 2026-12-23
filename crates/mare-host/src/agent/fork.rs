//! `fork`: seed a new child with the parent's history through a temporary session snapshot,
//! and clean that snapshot up across cancellation and dropped futures.

use mlua::{Lua, Table, Value};
use tokio_util::sync::CancellationToken;

use crate::Host;
use mare_shared::lua::{json_to_lua, lua_to_json};

use super::StartError;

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

pub(super) fn parse_fork_selection(spec: &serde_json::Value) -> Result<ForkSelection, StartError> {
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
pub(super) struct ForkParentIdentity {
    session_id: String,
    session_epoch: String,
}

pub(super) fn capture_parent_identity(host: &Host) -> Result<ForkParentIdentity, StartError> {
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

pub(super) fn extract_exec_fork_context(
    lua: &Lua,
) -> (Option<String>, Option<CancellationToken>, Option<CancellationToken>) {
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

pub(super) fn is_fork_cancelled(
    exec_cancel: Option<&CancellationToken>,
    run_cancel: Option<&CancellationToken>,
) -> bool {
    exec_cancel.is_some_and(CancellationToken::is_cancelled) || run_cancel.is_some_and(CancellationToken::is_cancelled)
}

pub(super) async fn cancel_signal(exec_cancel: Option<&CancellationToken>, run_cancel: Option<&CancellationToken>) {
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

pub(super) fn warn_lua_or_tracing(lua: &Lua, message: &str) {
    tracing::warn!("{message}");
    if let Ok(mare) = lua.globals().get::<Table>("mare")
        && let Ok(log) = mare.get::<mlua::Function>("log")
    {
        let _ = log.call::<()>(("warn", message));
    }
}

pub(super) async fn delete_snapshot_via_session(lua: &Lua, host: &Host, snapshot_id: &str) -> Result<(), String> {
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

pub(super) struct SnapCleanupGuard {
    pub(super) lua: Lua,
    pub(super) host: std::sync::Weak<Host>,
    pub(super) snap_id: Option<String>,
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
pub(super) struct PendingSnapshotGuard {
    lua: Lua,
    host: std::sync::Weak<Host>,
    pub(super) task: Option<tokio::task::JoinHandle<Result<Value, StartError>>>,
    pub(super) cleanup_guard: SnapCleanupGuard,
}

impl PendingSnapshotGuard {
    pub(super) fn new(
        lua: Lua,
        host: std::sync::Weak<Host>,
        task: tokio::task::JoinHandle<Result<Value, StartError>>,
    ) -> Self {
        let cleanup_guard = SnapCleanupGuard { lua: lua.clone(), host: host.clone(), snap_id: None };
        Self { lua, host, task: Some(task), cleanup_guard }
    }

    pub(super) async fn finish_and_cleanup(&mut self) {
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
    pub(super) async fn cleanup_now(&mut self) -> Result<(), String> {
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

pub(super) async fn call_session_with_options(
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

pub(super) async fn prepare_fork(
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
