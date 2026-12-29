//! `mare.subagent.resume`: continue a finished child, from the in-memory registry entry or from
//! its transcript on disk.

use std::path::PathBuf;

use mlua::{Lua, Table, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::agent_registry::{AgentEntry, AgentInfo, AgentStatus, BeginResumeError, ResumeSpec, SteerMessage};
use mare_shared::lua::{lua_to_json, rt_err};

use super::approvals::origin_of;
use super::ceiling::apply_tool_ceiling;
use super::fork::extract_exec_fork_context;
use super::handles::AgentHandle;
use super::inheritance::{apply_inheritance, inherits_parent_preset};
use super::resume_narrowing::{self, narrow_resume_spec_from_opts};
use super::runtime::{
    ChildEndMeta, ChildRuntimeArgs, current_session_scope, parent_session_identity, spawn_child_thread_for_resume,
};
use super::start::{StartCallerSnapshot, ensure_start_still_valid};
use super::{
    ChildBindings, ChildEvent, ChildEvents, NEXT_CHILD, ParentHost, SessionScope, StartError, coded_result,
    peer_caller_source, registry, resolve_child_trust, resolve_cwd,
};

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

pub(super) async fn resume_raw(lua: Lua, (id_val, opts): (Value, Value)) -> mlua::Result<(bool, Value)> {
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

pub(super) async fn resume_prepared(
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
                if let Some(sections) = opts.get("sections").filter(|v| v.is_array()) {
                    obj.insert("sections".into(), sections.clone());
                }
                // The selection saved at start wins over the type's current one.
                if let Some(skills) = opts.get("skills").filter(|v| v.is_array()) {
                    obj.entry("skills").or_insert_with(|| skills.clone());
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
