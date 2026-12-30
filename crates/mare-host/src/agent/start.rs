//! `mare.subagent.start`: validate a start spec, prepare an optional fork, and spawn the child
//! VM and thread.

use mlua::{Lua, Table, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::agent_registry::{AgentEntry, AgentInfo, AgentStatus, ResumeSpec, SteerMessage};
use mare_shared::lua::{lua_to_json, rt_err};

use super::approvals::origin_of;
use super::ceiling::apply_tool_ceiling;
use super::fork::{
    ForkSeed, ForkSelection, capture_parent_identity, extract_exec_fork_context, is_fork_cancelled,
    parse_fork_selection, prepare_fork, warn_lua_or_tracing,
};
use super::handles::AgentHandle;
use super::inheritance::{apply_inheritance, inherits_parent_preset, validate_and_resolve_history_model};
use super::resume_narrowing;
use super::runtime::{
    ChildEndMeta, ChildRuntimeArgs, current_session_scope, parent_session_identity, spawn_child_thread,
};
use super::{
    ChildBindings, ChildEvent, ChildEvents, NEXT_CHILD, ParentHost, SessionScope, StartError, coded_result,
    peer_caller_source, registry, resolve_child_trust, resolve_cwd,
};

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
pub(super) async fn start_raw(lua: Lua, opts: Value) -> mlua::Result<(bool, Value)> {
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
pub(super) struct StartCallerSnapshot {
    pub(super) peer_source: Option<String>,
    pub(super) in_tool: bool,
    pub(super) active_policy: Option<mare_binding::ossandbox::Policy>,
    pub(super) exec_cancel: Option<CancellationToken>,
    pub(super) run_cancel: Option<CancellationToken>,
}

pub(super) fn ensure_start_still_valid(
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

pub(super) async fn start_prepared(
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
    let has_parent_history = seed.is_some() || spec.get("messages").is_some_and(|v| !v.is_null());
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
    super::tests::run_after_transcript_create_hook();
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
    if has_parent_history
        && let Some(parent) = &parent_session
        && let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(spill) = host.service_table("spill")
        && let Ok(share) = spill.get::<mlua::Function>("share")
    {
        let mut mv = mlua::MultiValue::new();
        mv.push_back(mlua::Value::Table(spill));
        mv.push_back(mlua::Value::String(lua.create_string(&parent.id)?));
        mv.push_back(mlua::Value::String(lua.create_string(&session_id)?));
        match mare_shared::exec_ctx::scoped_call(lua, None, share, mv) {
            Ok(fut) => {
                if let Err(err) = fut.await {
                    warn_lua_or_tracing(lua, &format!("spill share failed for child {session_id}: {err}"));
                }
            }
            Err(err) => warn_lua_or_tracing(lua, &format!("spill share failed for child {session_id}: {err}")),
        }
    }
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
