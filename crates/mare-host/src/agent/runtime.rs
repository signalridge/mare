use std::path::PathBuf;

use mlua::{Function, Lua, Table};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::approvals::bridge_approvals;
use super::{ChildEvent, ParentHost};
use crate::agent_registry::{AgentRegistry, AgentStatus};
use crate::child_transcript::Transcript;
use crate::{Host, HostOptions};
use mare_kernel::TapEvent;
use mare_shared::lua::rt_err;

/// The session that owns this child at spawn time, even if the parent later switches.
#[derive(Clone)]
pub(super) struct ParentSession {
    pub(super) id: String,
    pub(super) generation: String,
    pub(super) children_dir: Option<String>,
}

pub(super) fn current_session_scope(lua: &Lua) -> mlua::Result<Option<(String, String)>> {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else { return Ok(None) };
    let Some(info) = host.session_info()? else { return Ok(None) };
    Ok(Some((info.get("id")?, info.get("generation")?)))
}

pub(super) fn parent_session_identity(lua: &Lua) -> mlua::Result<Option<ParentSession>> {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else { return Ok(None) };
    let Some(svc) = host.service_table("session") else { return Ok(None) };
    let Some(info) = host.session_info()? else { return Ok(None) };
    let disabled = info.get::<Option<bool>>("ephemeral")?.unwrap_or(false)
        || info.get::<Option<bool>>("readonly")?.unwrap_or(false);
    let children_dir = if disabled { None } else { info.get::<Option<String>>("children_dir")? };
    if children_dir.is_some() && info.get::<Option<String>>("path")?.is_none() {
        if mare_binding::exec_ctx::active(lua)?.is_some() {
            return Err(rt_err("parent session must be saved before starting a recorded child from a tool"));
        }
        let (ok, reason): (Option<bool>, Option<String>) =
            svc.get::<Function>("prepare_children")?
                .call(svc.clone())
                .map_err(|e| rt_err(format!("parent session must be saved before starting a recorded child: {e}")))?;
        if ok != Some(true) {
            return Err(rt_err(format!(
                "parent session must be saved before starting a recorded child: {}",
                reason.unwrap_or_else(|| "session writer unavailable".into())
            )));
        }
    }
    Ok(Some(ParentSession { id: info.get("id")?, generation: info.get("generation")?, children_dir }))
}

#[derive(Clone)]
pub(super) struct ChildEndMeta {
    pub(super) child_id: u64,
    pub(super) session_id: String,
    pub(super) agent_id: String,
    pub(super) name: Option<String>,
    pub(super) label: Option<String>,
    pub(super) run_id: Option<String>,
    pub(super) seq: Option<u64>,
    pub(super) parent_session: Option<(String, String)>,
}

pub(super) struct ChildRuntimeArgs {
    pub(super) prompt: String,
    pub(super) cwd: PathBuf,
    pub(super) spec: serde_json::Value,
    pub(super) config: serde_json::Value,
    pub(super) history_model: Option<String>,
    pub(super) parent_policy: Option<mare_binding::ossandbox::Policy>,
    pub(super) carried: mare_shared::carry::Carried,
    pub(super) scope: crate::agent_tree::Scope,
    pub(super) reservation: crate::agent_tree::Reservation,
    pub(super) parent_net_approver: Option<mare_binding::netauth::NetApprover>,
    pub(super) transcript: Option<Transcript>,
    pub(super) origin: serde_json::Value,
    pub(super) shares_rules: bool,
    pub(super) cancel: CancellationToken,
    pub(super) ev_tx: mpsc::Sender<TapEvent>,
    pub(super) steer_rx: mpsc::Receiver<(String, Option<String>)>,
    pub(super) res_tx: watch::Sender<Option<Result<serde_json::Value, super::ChildError>>>,
    pub(super) lifecycle: Option<mpsc::UnboundedSender<ChildEvent>>,
    pub(super) registry: AgentRegistry,
    pub(super) meta: ChildEndMeta,
}

struct ChildEndOutcome {
    ok: bool,
    status: AgentStatus,
    status_str: &'static str,
    text: Option<String>,
    error: Option<String>,
    usage: Option<serde_json::Value>,
}

impl ChildEndOutcome {
    fn failed(msg: String) -> Self {
        Self { ok: false, status: AgentStatus::Failed, status_str: "failed", text: None, error: Some(msg), usage: None }
    }
}

fn emit_child_end(
    registry: &AgentRegistry,
    lifecycle: Option<&mpsc::UnboundedSender<ChildEvent>>,
    meta: ChildEndMeta,
    outcome: ChildEndOutcome,
) {
    registry.mark_finished(&meta.session_id, outcome.status, outcome.error.clone());
    if let Some(tx) = lifecycle {
        let _ = tx.send(ChildEvent::End {
            subagent_id: meta.session_id,
            agent_id: meta.agent_id,
            name: meta.name,
            label: meta.label,
            ok: outcome.ok,
            status: outcome.status_str.into(),
            run_id: meta.run_id,
            seq: meta.seq,
            parent_session: meta.parent_session,
            text: outcome.text,
            error: outcome.error,
            usage: outcome.usage,
        });
    }
}

pub(super) fn spawn_child_thread(args: ChildRuntimeArgs) -> mlua::Result<()> {
    let on_spawn_error = args.lifecycle.clone();
    let failed_registry = args.registry.clone();
    let failed_meta = args.meta.clone();
    std::thread::Builder::new().name("mare-agent".into()).spawn(move || run_child_thread(args)).map_err(|e| {
        emit_child_end(&failed_registry, on_spawn_error.as_ref(), failed_meta, ChildEndOutcome::failed(e.to_string()));
        rt_err(e)
    })?;
    Ok(())
}

fn run_child_thread(mut args: ChildRuntimeArgs) {
    let _reservation = args.reservation;
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            let msg = e.to_string();
            if let Some(mut transcript) = args.transcript.take() {
                let _ = transcript.close(false);
            }
            emit_child_end(&args.registry, args.lifecycle.as_ref(), args.meta, ChildEndOutcome::failed(msg.clone()));
            let _ = args.res_tx.send(Some(Err(super::ChildError::Failed(msg))));
            return;
        }
    };
    let local = tokio::task::LocalSet::new();
    let cleanup_scope = args.scope.clone();
    let transcript = args.transcript.map(|t| std::rc::Rc::new(std::cell::RefCell::new(t)));
    let cleanup_transcript = transcript.clone();
    let mut res = local.block_on(
        &rt,
        run_child_host(ChildHostArgs {
            prompt: args.prompt,
            cwd: args.cwd,
            spec: args.spec,
            config: args.config,
            history_model: args.history_model,
            parent_policy: args.parent_policy,
            carried: args.carried,
            scope: args.scope,
            parent_net_approver: args.parent_net_approver,
            transcript,
            origin: args.origin,
            shares_rules: args.shares_rules,
            cancel: args.cancel,
            ev_tx: args.ev_tx,
            steer_rx: args.steer_rx,
            approvals: args.lifecycle.clone(),
            child_id: args.meta.child_id,
            session_id: args.meta.session_id.clone(),
            parent_session: args.meta.parent_session.clone(),
        }),
    );
    let was_cancelled = matches!(res, Err(super::ChildError::Cancelled))
        || res.as_ref().ok().is_some_and(|value| {
            value.get("termination_reason").and_then(serde_json::Value::as_str) == Some("interrupted")
                || value.get("error_kind").and_then(serde_json::Value::as_str) == Some("aborted")
        });
    local.block_on(&rt, cleanup_scope.drain_as("parent"));
    if let Some(t) = cleanup_transcript {
        let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
        if let Err(e) = t.borrow_mut().close(ok)
            && res.is_ok()
        {
            res = Err(super::ChildError::Failed(format!("closing child transcript: {e:#}")));
        }
    }
    let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
    let error = match &res {
        Ok(v) => v.get("error").and_then(|e| e.as_str()).map(str::to_string),
        Err(e) => Some(e.to_string()),
    };
    let (status, status_str) = if ok {
        (AgentStatus::Completed, "completed")
    } else if was_cancelled || matches!(res, Err(super::ChildError::Cancelled)) {
        (AgentStatus::Cancelled, "cancelled")
    } else {
        (AgentStatus::Failed, "failed")
    };
    let text = res.as_ref().ok().and_then(|v| v.get("text").and_then(|t| t.as_str())).map(str::to_string);
    let usage = res.as_ref().ok().and_then(|v| v.get("usage").cloned());
    emit_child_end(
        &args.registry,
        args.lifecycle.as_ref(),
        args.meta,
        ChildEndOutcome { ok, status, status_str, text, error, usage },
    );
    let _ = args.res_tx.send(Some(res));
}

struct ChildHostArgs {
    prompt: String,
    cwd: PathBuf,
    spec: serde_json::Value,
    config: serde_json::Value,
    history_model: Option<String>,
    parent_policy: Option<mare_binding::ossandbox::Policy>,
    carried: mare_shared::carry::Carried,
    scope: crate::agent_tree::Scope,
    parent_net_approver: Option<mare_binding::netauth::NetApprover>,
    transcript: Option<std::rc::Rc<std::cell::RefCell<Transcript>>>,
    origin: serde_json::Value,
    shares_rules: bool,
    cancel: CancellationToken,
    ev_tx: mpsc::Sender<TapEvent>,
    steer_rx: mpsc::Receiver<(String, Option<String>)>,
    approvals: Option<mpsc::UnboundedSender<ChildEvent>>,
    child_id: u64,
    session_id: String,
    parent_session: Option<(String, String)>,
}

async fn run_child_host(mut args: ChildHostArgs) -> Result<serde_json::Value, super::ChildError> {
    if args.cancel.is_cancelled() {
        return Err(super::ChildError::Cancelled);
    }
    let mut child_args = serde_json::Map::new();
    for key in [
        "agent_label",
        "persona",
        "sections",
        "system",
        "params",
        "permission",
        "permission_ceiling",
        "approval_policy",
        "approval_policy_ceilings",
        "approval_review_required",
        "required_services",
    ] {
        if let Some(value) = args.spec.get(key) {
            child_args.insert(key.into(), value.clone());
        }
    }
    if let Some(tools) = args.spec.get(crate::frontend::TOOLS).filter(|v| !v.is_null()) {
        child_args.insert("tool_ceiling".into(), tools.clone());
    }
    child_args.insert("no_session".into(), serde_json::Value::Bool(args.transcript.is_none()));
    if let Some(transcript) = &args.transcript {
        child_args
            .insert("recorded_session_path".into(), transcript.borrow().path().to_string_lossy().to_string().into());
    }
    let cancel_scope = args.scope.clone();
    let progress_id = args.session_id.clone();
    let startup = Host::new_child(
        HostOptions {
            cwd: args.cwd,
            mode: mare_shared::ui::Mode::Child,
            config: args.config,
            load_init: false,
            project_trusted: false,
            args: serde_json::Value::Object(child_args),
            no_user_plugins: false,
        },
        args.parent_policy,
        args.carried,
        args.scope,
        args.parent_net_approver,
        args.session_id,
    );
    let host = tokio::select! {
        biased;
        _ = args.cancel.cancelled() => return Err(super::ChildError::Cancelled),
        host = startup => host.map_err(|e| super::ChildError::Failed(e.to_string()))?,
    };
    if let Some(t) = &args.transcript {
        crate::child_transcript::install(&host, t.clone()).map_err(|e| super::ChildError::Failed(e.to_string()))?;
    }
    // the child's identity (`mare.agent_id`): background jobs it starts belong to it,
    // not to the main agent (SPEC §5.7)
    if let Ok(m) = host.lua().globals().get::<Table>("mare") {
        let _ = m.raw_set("agent_id", format!("agent-{}", args.child_id));
    }
    let progress_tx = args.approvals.clone();
    let progress_parent = args.parent_session.clone();
    // approvals bubble up to the parent (SPEC §5.9 part six)
    if let Some(tx) = args.approvals {
        // without the bridge nobody can answer: approvals stay `unavailable` (denied)
        if let Err(e) = bridge_approvals(&host, tx, args.origin, args.shares_rules) {
            tracing::warn!("sub-agent approvals: {e}");
        }
    }
    let mut ev_cursor = host.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
    let ev_tx = args.ev_tx;
    let ev_task = tokio::task::spawn_local(async move {
        while let Some(rec) = ev_cursor.recv().await {
            match rec {
                mare_kernel::CursorRecord::Event { event, .. } => {
                    if event.name == "status/changed"
                        && let Some(tx) = &progress_tx
                    {
                        let _ = tx.send(ChildEvent::Progress {
                            subagent_id: progress_id.clone(),
                            parent_session: progress_parent.clone(),
                            progress: event.payload.clone(),
                        });
                    }
                    if ev_tx.send(event).await.is_err() {
                        break;
                    }
                }
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    tracing::warn!(from_seq, to_seq, "sub-agent event cursor lagged");
                }
                mare_kernel::CursorRecord::Dropped { count, .. } => {
                    tracing::warn!(count, "sub-agent event cursor dropped events");
                }
            }
        }
    });
    let h2 = host.clone();
    let steer_task = tokio::task::spawn_local(async move {
        while let Some((s, source)) = args.steer_rx.recv().await {
            if let Some(src) = source {
                let _ = h2.steer_with(&s, serde_json::json!({ "source": src })).await;
            } else {
                let _ = h2.steer(&s).await;
            }
        }
    });
    let mut opts = serde_json::Map::new();
    for key in ["messages", "system", "tools", "output_schema", "source"] {
        if let Some(v) = args.spec.get(key).filter(|v| !v.is_null()) {
            opts.insert(key.to_string(), v.clone());
        }
    }
    if let Some(hm) = args.history_model {
        opts.insert("history_model".to_string(), serde_json::Value::String(hm));
    }
    if args.spec.get("_fork_origin").is_some()
        && let Some(effort) = args.spec.get("_history_effort").and_then(serde_json::Value::as_str)
    {
        opts.insert("history_effort".to_string(), serde_json::Value::String(effort.to_string()));
    }
    let opts = serde_json::Value::Object(opts);
    let prompt = host.prompt(&args.prompt, opts);
    tokio::pin!(prompt);
    let r = tokio::select! {
        biased;
        _ = args.cancel.cancelled() => {
            let _ = host.abort_with_cause(&cancel_scope.cancel_reason()).await;
            // Keep polling the in-flight prompt until it has persisted its interruption
            // and run completion listeners before closing the child host/transcript.
            let _ = tokio::time::timeout(host.shutdown_grace(), &mut prompt).await;
            Err(super::ChildError::Cancelled)
        },
        r = &mut prompt => r.map_err(|e| super::ChildError::Failed(e.to_string())),
    };
    steer_task.abort();
    let persist_error = host
        .service_table("agent")
        .and_then(|svc| svc.get::<Function>("persist_error").ok()?.call::<Option<String>>(svc.clone()).ok().flatten());
    host.shutdown().await;
    tokio::task::yield_now().await;
    ev_task.abort();
    if let Some(error) = persist_error {
        return Err(super::ChildError::Failed(format!("child transcript persistence failed: {error}")));
    }
    r
}
