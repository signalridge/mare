use std::path::PathBuf;

use mlua::{Function, Lua, Table};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::approvals::bridge_approvals;
use super::{ChildEvent, ParentHost};
use crate::agent_registry::{AgentRegistry, AgentStatus, PermissionSync, SteerMessage};
use crate::child_transcript::Transcript;
use crate::{Host, HostOptions};
use mare_kernel::TapEvent;
use mare_shared::lua::rt_err;

/// The session that owns this child at spawn time, even if the parent later switches.
#[derive(Clone)]
pub(super) struct ParentSession {
    pub(super) id: String,
    pub(super) session_epoch: String,
    pub(super) children_dir: Option<String>,
}

pub(super) fn current_session_scope(lua: &Lua) -> mlua::Result<Option<(String, String)>> {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else { return Ok(None) };
    let Some(info) = host.session_info()? else { return Ok(None) };
    let (_, session_epoch) = host.kernel.event_log().session_identity();
    Ok(Some((info.get("session_id")?, session_epoch)))
}

pub(super) async fn parent_session_identity(lua: &Lua, in_tool: bool) -> mlua::Result<Option<ParentSession>> {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else { return Ok(None) };
    let Some(svc) = host.service_table(mare_shared::SESSION_SERVICE_NAME) else { return Ok(None) };
    let Some(info) = host.session_info()? else { return Ok(None) };
    let disabled = info.get::<Option<bool>>("ephemeral")?.unwrap_or(false)
        || info.get::<Option<bool>>("readonly")?.unwrap_or(false);
    let children_dir = if disabled { None } else { info.get::<Option<String>>("children_dir")? };
    if children_dir.is_some() && info.get::<Option<String>>("path")?.is_none() {
        if in_tool {
            return Err(rt_err("parent session must be saved before starting a recorded child from a tool"));
        }
        let (ok, reason): (Option<bool>, Option<String>) = svc
            .get::<Function>("prepare_children")?
            .call_async(svc.clone())
            .await
            .map_err(|e| rt_err(format!("parent session must be saved before starting a recorded child: {e}")))?;
        if ok != Some(true) {
            return Err(rt_err(format!(
                "parent session must be saved before starting a recorded child: {}",
                reason.unwrap_or_else(|| "session writer unavailable".into())
            )));
        }
    }
    // Re-read a coherent post-`.await` identity snapshot (`session_id`, `children_dir`, `session_epoch`)
    // so concurrent session switches across `prepare_children().await` never mix old and new fields.
    let Some(info) = host.session_info()? else { return Ok(None) };
    let disabled = info.get::<Option<bool>>("ephemeral")?.unwrap_or(false)
        || info.get::<Option<bool>>("readonly")?.unwrap_or(false);
    let children_dir = if disabled { None } else { info.get::<Option<String>>("children_dir")? };
    let (_, session_epoch) = host.kernel.event_log().session_identity();
    Ok(Some(ParentSession { id: info.get("session_id")?, session_epoch, children_dir }))
}

#[derive(Clone)]
pub(super) struct ChildEndMeta {
    pub(super) child_id: u64,
    pub(super) session_id: String,
    pub(super) agent_id: String,
    pub(super) agent_type: Option<String>,
    pub(super) name: Option<String>,
    pub(super) label: Option<String>,
    pub(super) run_id: Option<String>,
    pub(super) seq: Option<u64>,
    pub(super) parent_session: Option<(String, String)>,
}

pub(super) struct ChildRuntimeArgs {
    pub(super) prompt: String,
    pub(super) cwd: PathBuf,
    pub(super) trust: super::ChildTrust,
    pub(super) spec: serde_json::Value,
    pub(super) config: serde_json::Value,
    pub(super) history_model: Option<String>,
    pub(super) history_effort: Option<String>,
    pub(super) parent_policy: Option<mare_binding::ossandbox::Policy>,
    pub(super) carried: mare_shared::carry::Carried,
    pub(super) scope: crate::agent_tree::Scope,
    pub(super) reservation: crate::agent_tree::Reservation,
    pub(super) parent_net_approver: Option<mare_binding::netauth::NetApprover>,
    pub(super) parent_snapshot: Option<mare_binding::snapshot::SnapshotJournal>,
    pub(super) inherited_projection: mare_binding::projection::InheritedProjection,
    pub(super) transcript: Option<Transcript>,
    pub(super) origin: serde_json::Value,
    pub(super) shares_rules: bool,
    pub(super) inherits_parent_preset: bool,
    pub(super) cancel: CancellationToken,
    pub(super) ev_tx: mpsc::Sender<TapEvent>,
    pub(super) steer_rx: mpsc::Receiver<SteerMessage>,
    pub(super) transcript_cmd_rx: mpsc::UnboundedReceiver<crate::agent_registry::ChildTranscriptCmd>,
    pub(super) res_tx: watch::Sender<Option<Result<serde_json::Value, super::ChildError>>>,
    pub(super) lifecycle: Option<mpsc::UnboundedSender<ChildEvent>>,
    pub(super) registry: AgentRegistry,
    pub(super) bindings: Option<super::ChildBindings>,
    pub(super) meta: ChildEndMeta,
}

struct ChildEndOutcome {
    ok: bool,
    status: AgentStatus,
    status_str: &'static str,
    text: Option<String>,
    error: Option<mare_protocol::events::EventError>,
    error_kind: Option<String>,
    usage: Option<serde_json::Value>,
    truncated: bool,
    stop_reason: Option<String>,
    final_status: Option<serde_json::Value>,
}

impl ChildEndOutcome {
    fn failed(msg: String) -> Self {
        Self {
            ok: false,
            status: AgentStatus::Failed,
            status_str: "failed",
            text: None,
            error: Some(mare_protocol::events::EventError { code: "error".into(), message: msg, data: None }),
            error_kind: Some("error".into()),
            usage: None,
            truncated: false,
            stop_reason: None,
            final_status: None,
        }
    }
}

fn send_child_end(lifecycle: Option<&mpsc::UnboundedSender<ChildEvent>>, meta: ChildEndMeta, outcome: ChildEndOutcome) {
    if let Some(tx) = lifecycle {
        let _ = tx.send(ChildEvent::End(Box::new(crate::approvals::child_events::ChildEnd {
            subagent_id: meta.session_id,
            agent_id: meta.agent_id,
            agent_type: meta.agent_type,
            name: meta.name,
            label: meta.label,
            ok: outcome.ok,
            status: outcome.status_str.into(),
            run_id: meta.run_id,
            seq: meta.seq,
            parent_session: meta.parent_session,
            text: outcome.text,
            error: outcome.error,
            error_kind: outcome.error_kind,
            usage: outcome.usage,
            truncated: outcome.truncated,
            stop_reason: outcome.stop_reason,
            final_status: outcome.final_status,
        })));
    }
}

fn emit_child_end(
    registry: &AgentRegistry,
    bindings: Option<&super::ChildBindings>,
    lifecycle: Option<&mpsc::UnboundedSender<ChildEvent>>,
    meta: ChildEndMeta,
    outcome: ChildEndOutcome,
) {
    registry.mark_finished(&meta.session_id, outcome.status.clone(), outcome.error.clone(), outcome.error_kind.clone());
    if let Some(bindings) = bindings {
        bindings.mark_finished(&meta.session_id, registry);
    }
    send_child_end(lifecycle, meta, outcome);
}

/// Drop guard guaranteeing `registry.mark_finished`, transcript closure, and `ChildEvent::End`
/// even if the child agent thread unwinds on a panic before reaching normal completion.
struct ChildEndGuard {
    registry: AgentRegistry,
    bindings: Option<super::ChildBindings>,
    lifecycle: Option<mpsc::UnboundedSender<ChildEvent>>,
    meta: Option<ChildEndMeta>,
    transcript: Option<Transcript>,
}

impl ChildEndGuard {
    fn new(
        registry: AgentRegistry,
        bindings: Option<super::ChildBindings>,
        lifecycle: Option<mpsc::UnboundedSender<ChildEvent>>,
        meta: ChildEndMeta,
    ) -> Self {
        Self { registry, bindings, lifecycle, meta: Some(meta), transcript: None }
    }

    fn finish(mut self, outcome: ChildEndOutcome) {
        if let Some(meta) = self.meta.take() {
            self.transcript = None;
            emit_child_end(&self.registry, self.bindings.as_ref(), self.lifecycle.as_ref(), meta, outcome);
        }
    }
}

impl Drop for ChildEndGuard {
    fn drop(&mut self) {
        if let Some(meta) = self.meta.take() {
            if let Some(transcript) = self.transcript.take() {
                let _ = transcript.close(false);
            }
            emit_child_end(
                &self.registry,
                self.bindings.as_ref(),
                self.lifecycle.as_ref(),
                meta,
                ChildEndOutcome::failed("child agent thread panicked".into()),
            );
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static FAIL_NEXT_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn fail_next_spawn_for_test() {
    FAIL_NEXT_SPAWN.with(|flag| flag.set(true));
}

#[cfg(test)]
fn take_test_spawn_failure() -> bool {
    FAIL_NEXT_SPAWN.with(|flag| flag.replace(false))
}

enum SpawnFailurePolicy {
    FailEntry,
    RestoreResumed(Option<Box<crate::agent_registry::AgentEntry>>),
}

pub(super) fn spawn_child_thread(args: ChildRuntimeArgs) -> mlua::Result<()> {
    spawn_child_thread_with(args, SpawnFailurePolicy::FailEntry)
}

pub(super) fn spawn_child_thread_for_resume(
    args: ChildRuntimeArgs,
    prior_entry: Option<crate::agent_registry::AgentEntry>,
) -> mlua::Result<()> {
    spawn_child_thread_with(args, SpawnFailurePolicy::RestoreResumed(prior_entry.map(Box::new)))
}

fn spawn_child_thread_with(args: ChildRuntimeArgs, failure_policy: SpawnFailurePolicy) -> mlua::Result<()> {
    let on_spawn_error = args.lifecycle.clone();
    let failed_registry = args.registry.clone();
    let failed_bindings = args.bindings.clone();
    let failed_meta = args.meta.clone();
    let failed_transcript = args.transcript.clone();
    #[cfg(test)]
    let spawn_res = if take_test_spawn_failure() {
        Err(std::io::Error::other("injected thread spawn failure"))
    } else {
        std::thread::Builder::new().name("mare-agent".into()).spawn(move || run_child_thread(args))
    };
    #[cfg(not(test))]
    let spawn_res = std::thread::Builder::new().name("mare-agent".into()).spawn(move || run_child_thread(args));
    spawn_res.map_err(|e| {
        match failure_policy {
            SpawnFailurePolicy::FailEntry => {
                if let Some(transcript) = failed_transcript {
                    let _ = transcript.close(false);
                }
                emit_child_end(
                    &failed_registry,
                    failed_bindings.as_ref(),
                    on_spawn_error.as_ref(),
                    failed_meta,
                    ChildEndOutcome::failed(e.to_string()),
                );
            }
            SpawnFailurePolicy::RestoreResumed(prior_entry) => {
                if let Some(transcript) = failed_transcript {
                    let _ = transcript.close(true);
                }
                match prior_entry {
                    Some(entry) => failed_registry.restore_entry(*entry),
                    None => failed_registry.remove_entry(&failed_meta.session_id),
                }
                if let Some(bindings) = failed_bindings.as_ref() {
                    bindings.mark_finished(&failed_meta.session_id, &failed_registry);
                }
                send_child_end(on_spawn_error.as_ref(), failed_meta, ChildEndOutcome::failed(e.to_string()));
            }
        }
        rt_err(e)
    })?;
    Ok(())
}

fn run_child_thread(args: ChildRuntimeArgs) {
    mare_shared::profile::set_localset_busy_excluded(true);
    let _reservation = args.reservation;
    let child_id = args.meta.child_id;
    let session_id = args.meta.session_id.clone();
    let parent_session = args.meta.parent_session.clone();
    let registry_for_host = args.registry.clone();
    let transcript = args.transcript;
    let mut end_guard = ChildEndGuard::new(args.registry, args.bindings, args.lifecycle.clone(), args.meta);
    end_guard.transcript = transcript.clone();
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            if let Some(t) = transcript {
                let _ = t.close(false);
            }
            let msg = e.to_string();
            end_guard.finish(ChildEndOutcome::failed(msg.clone()));
            let _ = args.res_tx.send(Some(Err(super::ChildError::Failed(msg))));
            return;
        }
    };
    let local = tokio::task::LocalSet::new();
    let cleanup_scope = args.scope.clone();
    let cleanup_transcript = transcript.clone();
    let (mut res, final_status) = local.block_on(
        &rt,
        run_child_host(ChildHostArgs {
            prompt: args.prompt,
            cwd: args.cwd,
            trust: args.trust,
            spec: args.spec,
            config: args.config,
            history_model: args.history_model,
            history_effort: args.history_effort,
            parent_policy: args.parent_policy,
            carried: args.carried,
            scope: args.scope,
            parent_net_approver: args.parent_net_approver,
            parent_snapshot: args.parent_snapshot,
            inherited_projection: args.inherited_projection,
            transcript,
            origin: args.origin,
            shares_rules: args.shares_rules,
            inherits_parent_preset: args.inherits_parent_preset,
            cancel: args.cancel,
            ev_tx: args.ev_tx,
            steer_rx: args.steer_rx,
            transcript_cmd_rx: args.transcript_cmd_rx,
            approvals: args.lifecycle,
            registry: registry_for_host,
            child_id,
            session_id,
            parent_session,
        }),
    );
    let was_cancelled = matches!(res, Err(super::ChildError::Cancelled))
        || res.as_ref().ok().is_some_and(|value| {
            value.get("termination_reason").and_then(serde_json::Value::as_str) == Some("interrupted")
                || value.get("error_kind").and_then(serde_json::Value::as_str) == Some("aborted")
        });
    local.block_on(&rt, cleanup_scope.drain_as("parent"));
    if let Some(t) = cleanup_transcript {
        end_guard.transcript = None;
        let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
        if let Err(e) = local.block_on(&rt, t.close_async(ok))
            && res.is_ok()
        {
            res = Err(super::ChildError::Failed(format!("closing child transcript: {e:#}")));
        }
    }
    let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
    let (error, error_kind) = match &res {
        Ok(v) => {
            let kind = v.get("error_kind").and_then(|e| e.as_str()).map(str::to_string);
            let err = crate::agent_registry::parse_event_error(v, kind.as_deref());
            (err, kind)
        }
        Err(e) => {
            let is_cancel = matches!(e, super::ChildError::Cancelled);
            let code = if is_cancel { "cancelled" } else { "error" };
            let kind = if is_cancel { "aborted" } else { "error" };
            (
                Some(mare_protocol::events::EventError { code: code.into(), message: e.to_string(), data: None }),
                Some(kind.into()),
            )
        }
    };
    let (status, status_str) = if ok {
        (AgentStatus::Completed, "completed")
    } else if was_cancelled || matches!(res, Err(super::ChildError::Cancelled)) {
        (AgentStatus::Cancelled, "cancelled")
    } else {
        (AgentStatus::Failed, "failed")
    };
    let text = res.as_ref().ok().and_then(|v| v.get("text").and_then(|t| t.as_str())).map(str::to_string);
    let usage = res.as_ref().ok().and_then(|v| v.get(mare_shared::USAGE_KEY).cloned());
    let stop_reason = res.as_ref().ok().and_then(|v| v.get("stop_reason").and_then(|s| s.as_str())).map(str::to_string);
    let truncated = res.as_ref().ok().and_then(|v| v.get("truncated").and_then(|t| t.as_bool())).unwrap_or(false);
    end_guard.finish(ChildEndOutcome {
        ok,
        status,
        status_str,
        text,
        error,
        error_kind,
        usage,
        truncated,
        stop_reason,
        final_status,
    });
    let _ = args.res_tx.send(Some(res));
}

struct ChildHostArgs {
    prompt: String,
    cwd: PathBuf,
    trust: super::ChildTrust,
    spec: serde_json::Value,
    config: serde_json::Value,
    history_model: Option<String>,
    history_effort: Option<String>,
    parent_policy: Option<mare_binding::ossandbox::Policy>,
    carried: mare_shared::carry::Carried,
    scope: crate::agent_tree::Scope,
    parent_net_approver: Option<mare_binding::netauth::NetApprover>,
    parent_snapshot: Option<mare_binding::snapshot::SnapshotJournal>,
    inherited_projection: mare_binding::projection::InheritedProjection,
    transcript: Option<Transcript>,
    origin: serde_json::Value,
    shares_rules: bool,
    inherits_parent_preset: bool,
    cancel: CancellationToken,
    ev_tx: mpsc::Sender<TapEvent>,
    steer_rx: mpsc::Receiver<SteerMessage>,
    transcript_cmd_rx: mpsc::UnboundedReceiver<crate::agent_registry::ChildTranscriptCmd>,
    approvals: Option<mpsc::UnboundedSender<ChildEvent>>,
    registry: AgentRegistry,
    child_id: u64,
    session_id: String,
    parent_session: Option<(String, String)>,
}

#[cfg(test)]
type ChildHostWeakPair = (std::sync::Weak<Host>, std::sync::Weak<mare_kernel::KernelInner>);

#[cfg(test)]
std::thread_local! {
    static CHILD_HOST_WEAKS: std::cell::RefCell<std::collections::HashMap<String, ChildHostWeakPair>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

#[cfg(test)]
fn record_child_host_weak(session_id: &str, host: &std::sync::Arc<Host>) {
    CHILD_HOST_WEAKS.with(|map| {
        map.borrow_mut().insert(session_id.to_string(), (std::sync::Arc::downgrade(host), host.kernel.weak()));
    });
}

#[cfg(test)]
fn take_child_host_weak(session_id: &str) -> Option<ChildHostWeakPair> {
    CHILD_HOST_WEAKS.with(|map| map.borrow_mut().remove(session_id))
}

#[cfg(test)]
pub(super) struct ChildHostTeardownGuard<'a> {
    host: &'a Host,
    done: bool,
}

#[cfg(not(test))]
struct ChildHostTeardownGuard<'a> {
    host: &'a Host,
    done: bool,
}

impl Drop for ChildHostTeardownGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            crate::session_orchestrator::teardown_closed_host_lua(self.host);
        }
    }
}

async fn run_child_host(
    mut args: ChildHostArgs,
) -> (Result<serde_json::Value, super::ChildError>, Option<serde_json::Value>) {
    if args.cancel.is_cancelled() {
        return (Err(super::ChildError::Cancelled), None);
    }
    let mut child_args = serde_json::Map::new();
    for key in [
        "agent_label",
        "persona",
        "sections",
        "system",
        "params",
        "permission_ceiling",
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
    if let Some(sources) = args.spec.get("tool_discovery_sources").filter(|v| !v.is_null()) {
        child_args.insert("tool_discovery_sources".into(), sources.clone());
    }
    if let Some(names) = args.spec.get("tool_discovery_names").filter(|v| !v.is_null()) {
        child_args.insert("tool_discovery_names".into(), names.clone());
    }
    if let Some(denied) = args.spec.get("tool_ceiling_denied").filter(|v| !v.is_null()) {
        child_args.insert("tool_ceiling_denied".into(), denied.clone());
    }
    if let Some(discovered) = args.spec.get("tool_ceiling_discovered").filter(|v| !v.is_null()) {
        child_args.insert("tool_ceiling_discovered".into(), discovered.clone());
    }
    if let Some(explicit) = args.spec.get("tool_explicit_declarations").filter(|v| !v.is_null()) {
        child_args.insert("tool_explicit_declarations".into(), explicit.clone());
    }
    child_args.insert("no_session".into(), serde_json::Value::Bool(args.transcript.is_none()));
    if let Some(trust) = args.trust.trust_arg {
        child_args.insert("trust".into(), serde_json::Value::String(trust));
    }
    if let Some(source) = args.trust.trust_source {
        child_args.insert("trust_source".into(), serde_json::Value::String(source));
    }
    if args.trust.approve_mcps {
        child_args.insert("approve_mcps".into(), serde_json::Value::Bool(true));
    }
    if let Some(transcript) = &args.transcript {
        child_args.insert("recorded_session_path".into(), transcript.path().to_string_lossy().to_string().into());
    }
    let cancel_scope = args.scope.clone();
    let progress_id = args.session_id.clone();
    let has_session_file = args.transcript.is_some();
    let startup = Host::new_child(
        HostOptions {
            cwd: args.cwd,
            mode: mare_shared::ui::Mode::Child,
            config: args.config,
            load_init: false,
            project_trusted: args.trust.project_trusted,
            args: serde_json::Value::Object(child_args),
            no_user_plugins: false,
        },
        args.parent_policy,
        args.carried,
        args.scope,
        args.parent_net_approver,
        args.parent_snapshot,
        args.session_id,
    );
    let host = tokio::select! {
        biased;
        _ = args.cancel.cancelled() => return (Err(super::ChildError::Cancelled), None),
        host = startup => match host {
            Ok(h) => h,
            Err(e) => return (Err(super::ChildError::Failed(e.to_string())), None),
        },
    };
    #[cfg(test)]
    record_child_host_weak(&progress_id, &host);
    let mut teardown_guard = ChildHostTeardownGuard { host: &host, done: false };
    if let Err(e) = mare_binding::projection::inherit_into(host.lua(), &args.inherited_projection) {
        host.shutdown().await;
        return (Err(super::ChildError::Failed(e.to_string())), None);
    }
    if let Some(t) = &args.transcript
        && let Err(e) = crate::child_transcript::install(&host, t.clone())
    {
        host.shutdown().await;
        return (Err(super::ChildError::Failed(e.to_string())), None);
    }
    // the child's identity (`mare.agent_id`): background jobs it starts belong to it,
    // not to the main agent
    if let Ok(m) = host.lua().globals().get::<Table>("mare") {
        let _ = m.raw_set("agent_id", format!("agent-{}", args.child_id));
    }
    let progress_tx = args.approvals.clone();
    let progress_parent = args.parent_session.clone();
    // approvals bubble up to the parent
    if let Some(tx) = args.approvals {
        // without the bridge nobody can answer: approvals stay `unavailable` (denied)
        if let Err(e) = bridge_approvals(&host, tx, args.origin, args.shares_rules, args.inherits_parent_preset) {
            tracing::warn!("sub-agent approvals: {e}");
        }
    }
    let ev_cursor = host.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
    let ev_tx = args.ev_tx;
    let ev_task = tokio::task::spawn_local(forward_child_events(
        ev_cursor,
        ev_tx,
        progress_tx,
        progress_id.clone(),
        progress_parent,
    ));
    let h_tr = host.clone();
    let tr_session_id = progress_id.clone();
    let tr_registry = args.registry.clone();
    let transcript_task = tokio::task::spawn_local(async move {
        while let Some(cmd) = args.transcript_cmd_rx.recv().await {
            match cmd {
                crate::agent_registry::ChildTranscriptCmd::Attach { reply } => {
                    let res = attach_child_transcript(&h_tr, &tr_session_id, &tr_registry, has_session_file).await;
                    let _ = reply.send(res);
                }
            }
        }
    });
    let h2 = host.clone();
    let steer_scope = cancel_scope.clone();
    let steer_task = tokio::task::spawn_local(async move {
        while let Some(mut msg) = args.steer_rx.recv().await {
            let receipt_tx = msg.receipt.take();
            if let Some(sync) = msg.permission_sync {
                apply_child_permission_sync(&h2, &steer_scope, sync).await;
            }
            let mut opts = serde_json::Map::new();
            if let Some(src) = msg.source {
                opts.insert("source".into(), serde_json::Value::String(src));
            }
            let client_id = msg.client_id.clone();
            if let Some(cid) = client_id.as_ref() {
                opts.insert("client_id".into(), serde_json::Value::String(cid.clone()));
            }
            let res = h2.steer_with_receipt(&msg.text, serde_json::Value::Object(opts)).await;
            if let Some(tx) = receipt_tx {
                let payload = res
                    .map(|val| crate::agent_registry::SteerReceipt {
                        accepted: true,
                        input_id: val.get("input_id").and_then(|v| v.as_str()).map(str::to_string),
                        client_id: val.get("client_id").and_then(|v| v.as_str()).map(str::to_string).or(client_id),
                        error: None,
                    })
                    .map_err(|e| e.to_string());
                let _ = tx.send(payload);
            }
        }
    });
    let mut opts = serde_json::Map::new();
    for key in ["messages", "system", mare_shared::TOOLS_KEY, "output_schema", "source"] {
        if let Some(v) = args.spec.get(key).filter(|v| !v.is_null()) {
            opts.insert(key.to_string(), v.clone());
        }
    }
    if let Some(hm) = args.history_model {
        opts.insert("history_model".to_string(), serde_json::Value::String(hm));
    }
    if let Some(he) = args.history_effort {
        opts.insert("history_effort".to_string(), serde_json::Value::String(he));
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
    transcript_task.abort();
    let _ = steer_task.await;
    let _ = transcript_task.await;
    let final_status = capture_child_status(&host);
    let retained_messages = capture_child_messages(&host);
    let (last_model, last_effort) = capture_child_model(&host);
    args.registry.set_final_snapshot(&progress_id, retained_messages, final_status.clone());
    args.registry.update_resume_model(&progress_id, last_model, last_effort);
    let persist_error = host
        .service_table(mare_shared::AGENT_SERVICE_NAME)
        .and_then(|svc| svc.get::<Function>("persist_error").ok()?.call::<Option<String>>(svc.clone()).ok().flatten());
    host.shutdown().await;
    tokio::task::yield_now().await;
    ev_task.abort();
    let _ = ev_task.await;
    crate::session_orchestrator::teardown_closed_host_lua(&host);
    teardown_guard.done = true;
    if let Some(error) = persist_error {
        return (Err(super::ChildError::Failed(format!("child transcript persistence failed: {error}"))), final_status);
    }
    (r, final_status)
}

fn is_child_transcript_event(name: &str) -> bool {
    matches!(
        name,
        "turn/started"
            | "turn/completed"
            | "step/started"
            | "step/completed"
            | "item/started"
            | "item/completed"
            | "item/delta"
            | "queue/changed"
            | "status/changed"
            | "agent/note"
            | "agent/note-dropped"
            | "host/notice"
            | "kernel/error"
            | "kernel/stalled"
            | "compact/started"
            | "compact/completed"
            | "compact/idle"
            | "pipeline/tool-dispatching"
    )
}

fn capture_child_status(host: &Host) -> Option<serde_json::Value> {
    let svc = host.service_table("status")?;
    let get_fn: Function = svc.get("get").ok()?;
    let val: mlua::Value = get_fn.call(svc).ok()?;
    mare_shared::lua::lua_to_json(host.lua(), val).ok()
}

fn capture_child_messages(host: &Host) -> Option<Vec<serde_json::Value>> {
    let svc = host.service_table(mare_shared::AGENT_SERVICE_NAME)?;
    let list_fn: Function = svc.get("list_messages").ok()?;
    let val: mlua::Value = list_fn.call(svc).ok()?;
    let json = mare_shared::lua::lua_to_json(host.lua(), val).ok()?;
    json.get("data").and_then(|v| v.as_array()).cloned()
}

fn capture_child_model(host: &Host) -> (Option<String>, Option<String>) {
    let Some(svc) = host.service_table(mare_shared::LLM_SERVICE_NAME) else {
        return (None, None);
    };
    let model = svc
        .get::<Function>("current")
        .ok()
        .and_then(|f| f.call::<Option<Table>>(svc.clone()).ok().flatten())
        .and_then(|t| t.get::<Option<String>>("ref").ok().flatten())
        .filter(|s| !s.is_empty());
    let effort = svc
        .get::<Function>("effort")
        .ok()
        .and_then(|f| f.call::<Option<String>>(svc).ok().flatten())
        .filter(|s| !s.is_empty());
    (model, effort)
}

async fn attach_child_transcript(
    host: &Host,
    session_id: &str,
    registry: &AgentRegistry,
    has_session_file: bool,
) -> Result<crate::agent_registry::ChildTranscriptAttached, String> {
    static NEXT_OWNER_CTX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let owner_ctx = NEXT_OWNER_CTX.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let messages = capture_child_messages(host);
    let status_info = capture_child_status(host);
    let wants = std::sync::Arc::new(|name: &str| Some(is_child_transcript_event(name)));
    let retain_filter = |name: &str| is_child_transcript_event(name);
    let (outcome, snapshot) = host
        .kernel
        .subscribe_with_baseline(
            owner_ctx,
            None,
            None,
            false,
            wants,
            None,
            &retain_filter,
            std::collections::BTreeMap::new(),
            true,
            Some(std::sync::Arc::new(|_| true)),
        )
        .map_err(|e| e.to_string())?;

    let mut state = None;
    let mut queue = None;
    let mut active_turn = None;
    let mut active_items = None;
    if let Some(snap) = snapshot {
        state = snap.retained.get("state").and_then(|v| v.as_str()).map(str::to_string);
        queue = snap.retained.get("queue").cloned();
        active_turn = snap.retained.get("active_turn").cloned();
        if snap.parts.iter().any(|p| p == "active_items")
            && let Some(baseline_id) = snap.baseline_id.as_deref()
        {
            let mut items = Vec::new();
            let mut cursor: Option<String> = None;
            while let Ok(page) =
                host.kernel.read_baseline_page(owner_ctx, baseline_id, "active_items", cursor.as_deref(), None)
            {
                items.extend(page.data);
                if page.next_cursor.is_none() {
                    break;
                }
                cursor = page.next_cursor;
            }
            active_items = Some(items);
        } else {
            active_items = snap.retained.get("active_items").and_then(|v| v.as_array()).cloned();
        }
        host.kernel.release_baselines_for_owner(owner_ctx);
    }

    let info = registry.get(session_id);
    Ok(crate::agent_registry::ChildTranscriptAttached {
        snapshot: crate::agent_registry::ChildTranscriptSnapshot {
            subagent_id: session_id.to_string(),
            live: true,
            status: info.as_ref().map(|i| i.status.clone()).unwrap_or(AgentStatus::Running),
            has_session_file,
            session_epoch: Some(outcome.session_epoch.clone()),
            seq: Some(outcome.seq),
            messages,
            state,
            queue,
            active_turn,
            active_items,
            status_info,
            error: info.and_then(|i| i.error),
        },
        cursor: outcome.cursor,
    })
}

/// Resynchronize an unpinned child VM's sandbox ceiling and permissions preset when continued via
/// `steer` after the parent changed presets. Skips no-op updates so an ordinary steer without a
/// parent preset change preserves existing session grants, and aborts if an ancestor tightened
/// concurrently after the steer snapshot was captured.
async fn apply_child_permission_sync(host: &Host, scope: &crate::agent_tree::Scope, sync: PermissionSync) {
    let lua = host.lua();
    let current_ceiling = mare_binding::ossandbox::ceiling(lua);
    let current_arg_ceiling = lua
        .globals()
        .get::<Table>("mare")
        .ok()
        .and_then(|m| m.get::<Table>("args").ok())
        .and_then(|args| args.get::<Option<String>>("permission_ceiling").ok())
        .flatten();
    let live_preset = host.service_table(mare_shared::PERMISSIONS_SERVICE_NAME).and_then(|svc| {
        let f: Function = svc.get("preset").ok()?;
        f.call::<String>(svc).ok()
    });
    let same_policy = format!("{:?}", current_ceiling) == format!("{:?}", sync.policy);
    let same_arg = match sync.preset.as_deref() {
        Some(preset) => current_arg_ceiling.as_deref() == Some(preset),
        None => true,
    };
    let same_live = match sync.preset.as_deref() {
        Some(preset) => live_preset.as_deref().is_none_or(|p| p == preset),
        None => true,
    };
    if same_policy && same_arg && same_live {
        return;
    }
    if !scope.resync_policy(sync.policy.as_ref(), sync.expected_tighten_seq) {
        return;
    }
    if let Some(preset) = sync.preset.as_deref() {
        if let Ok(mare) = lua.globals().get::<Table>("mare")
            && let Ok(args) = mare.get::<Table>("args")
        {
            let _ = args.set("permission_ceiling", preset);
        }
        if let Some(svc) = host.service_table(mare_shared::PERMISSIONS_SERVICE_NAME)
            && let Ok(set_fn) = svc.get::<Function>("set")
            && let Err(e) = set_fn.call_async::<mlua::Value>((svc, preset)).await
        {
            tracing::warn!("sub-agent permission resync to {} failed: {e}", preset);
        }
    }
}

async fn forward_child_events(
    mut ev_cursor: mare_kernel::EventCursor,
    ev_tx: mpsc::Sender<TapEvent>,
    progress_tx: Option<mpsc::UnboundedSender<ChildEvent>>,
    progress_id: String,
    progress_parent: Option<(String, String)>,
) {
    let mut ev_open = true;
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
                if ev_open {
                    match ev_tx.try_send(event) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(dropped)) => {
                            tracing::warn!(
                                subagent_id = %progress_id,
                                event = %dropped.name,
                                "sub-agent handle event channel full; dropping event"
                            );
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            ev_open = false;
                        }
                    }
                }
                if !ev_open && progress_tx.as_ref().is_none_or(mpsc::UnboundedSender::is_closed) {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_end_outcome_failed_populates_error_fields() {
        let out = ChildEndOutcome::failed("child crashed".into());
        assert!(!out.ok);
        assert_eq!(out.status, AgentStatus::Failed);
        assert_eq!(out.status_str, "failed");
        assert_eq!(out.error.as_ref().map(|e| e.message.as_str()), Some("child crashed"));
        assert_eq!(out.error.as_ref().map(|e| e.code.as_str()), Some("error"));
        assert_eq!(out.error_kind.as_deref(), Some("error"));
    }

    #[test]
    fn child_end_guard_marks_registry_failed_and_emits_end_on_panic() {
        let registry = AgentRegistry::default();
        let (res_tx, res_rx) = watch::channel(None);
        let (steer_tx, _steer_rx) = mpsc::channel(1);
        let resv = registry.reserve_name(Some("worker-panic")).unwrap();
        registry.insert(
            resv,
            crate::agent_registry::AgentEntry {
                info: crate::agent_registry::AgentInfo {
                    subagent_id: "child-panic-1".into(),
                    agent_type: None,
                    name: Some("worker-panic".into()),
                    label: Some("worker".into()),
                    run_id: Some("run-1".into()),
                    seq: Some(1),
                    task: Some("test panic unwind".into()),
                    parent_session_id: Some("parent-1".into()),
                    status: AgentStatus::Running,
                    started_at_ms: 1,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                parent_session_epoch: Some("ep-1".into()),
                result_rx: res_rx,
                cancel: CancellationToken::new(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer: steer_tx,
                transcript_cmd: None,
                has_session_file: false,
                retained_messages: None,
                final_status: None,
                collected: false,
                resume_spec: None,
                resuming: false,
            },
        );
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let meta = ChildEndMeta {
            child_id: 7,
            session_id: "child-panic-1".into(),
            agent_id: "agent-7".into(),
            agent_type: None,
            name: Some("worker-panic".into()),
            label: Some("worker".into()),
            run_id: Some("run-1".into()),
            seq: Some(1),
            parent_session: Some(("parent-1".into(), "ep-1".into())),
        };
        let guard = ChildEndGuard::new(registry.clone(), None, Some(ev_tx), meta);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            let _tx = res_tx;
            panic!("simulated child thread panic");
        }));
        assert!(panicked.is_err());

        let entries = registry.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, AgentStatus::Failed, "registry must not stay Running after child panic");
        assert!(
            entries[0].error.as_ref().is_some_and(|e| e.message.contains("panicked")),
            "expected panic error recorded on registry entry: {:?}",
            entries[0].error
        );
        match ev_rx.try_recv().expect("expected ChildEvent::End emitted on panic unwind") {
            ChildEvent::End(end) => {
                assert_eq!(end.subagent_id, "child-panic-1");
                assert!(!end.ok);
                assert_eq!(end.status, "failed");
                assert!(end.error.as_ref().is_some_and(|e| e.message.contains("panicked")));
            }
            _ => panic!("expected ChildEvent::End"),
        }
        assert!(ev_rx.try_recv().is_err(), "panic unwind must emit ChildEvent::End exactly once");
    }

    #[test]
    fn child_end_guard_finish_emits_once_and_disarms_drop() {
        let registry = AgentRegistry::default();
        let (_res_tx, res_rx) = watch::channel(None);
        let (steer_tx, _steer_rx) = mpsc::channel(1);
        let resv = registry.reserve_name(None).unwrap();
        registry.insert(
            resv,
            crate::agent_registry::AgentEntry {
                info: crate::agent_registry::AgentInfo {
                    subagent_id: "child-ok-1".into(),
                    agent_type: None,
                    name: None,
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 1,
                    ended_at_ms: None,
                    error: None,
                    error_kind: None,
                },
                parent_session_epoch: None,
                result_rx: res_rx,
                cancel: CancellationToken::new(),
                cancel_scope: None,
                inherits_parent_preset: false,
                steer: steer_tx,
                transcript_cmd: None,
                has_session_file: false,
                retained_messages: None,
                final_status: None,
                collected: false,
                resume_spec: None,
                resuming: false,
            },
        );
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let meta = ChildEndMeta {
            child_id: 8,
            session_id: "child-ok-1".into(),
            agent_id: "agent-8".into(),
            agent_type: None,
            name: None,
            label: None,
            run_id: None,
            seq: None,
            parent_session: None,
        };
        let guard = ChildEndGuard::new(registry.clone(), None, Some(ev_tx), meta);
        guard.finish(ChildEndOutcome {
            ok: true,
            status: AgentStatus::Completed,
            status_str: "completed",
            text: Some("done".into()),
            error: None,
            error_kind: None,
            usage: None,
            truncated: true,
            stop_reason: Some("length".into()),
            final_status: None,
        });

        let entries = registry.list();
        assert_eq!(entries[0].status, AgentStatus::Completed);
        assert!(matches!(
            ev_rx.try_recv().ok(),
            Some(ChildEvent::End(end))
                if end.ok
                    && end.status == "completed"
                    && end.truncated
                    && end.stop_reason.as_deref() == Some("length")
        ));
        assert!(ev_rx.try_recv().is_err(), "disarmed guard must not emit a duplicate ChildEvent::End");
    }

    #[tokio::test]
    async fn forward_child_events_delivers_progress_when_handle_channel_is_full_or_closed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                // Case 1: bounded ev_tx is full (capacity 1, never drained) — progress must still flow.
                let k1 = mare_kernel::Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let cursor1 = k1.open_cursor(std::sync::Arc::new(|_| Some(true)));
                let (ev_tx1, _ev_rx1) = mpsc::channel(1);
                let (prog_tx1, mut prog_rx1) = mpsc::unbounded_channel();
                let task1 = tokio::task::spawn_local(forward_child_events(
                    cursor1,
                    ev_tx1,
                    Some(prog_tx1),
                    "child-full".into(),
                    Some(("p1".into(), "ep1".into())),
                ));
                for i in 0..4 {
                    k1.emit_json("step/started", serde_json::json!({ "n": i })).await;
                    k1.emit_json("status/changed", serde_json::json!({ "phase": "running", "n": i })).await;
                }
                let mut seen_full = 0;
                for _ in 0..4 {
                    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), prog_rx1.recv())
                        .await
                        .expect("progress must not stall when ev_tx is full")
                        .expect("progress channel must stay open");
                    if matches!(ev, ChildEvent::Progress { .. }) {
                        seen_full += 1;
                    }
                }
                assert_eq!(seen_full, 4);
                task1.abort();

                // Case 2: ev_rx is dropped (Closed) — progress must still flow.
                let k2 = mare_kernel::Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let cursor2 = k2.open_cursor(std::sync::Arc::new(|_| Some(true)));
                let (ev_tx2, ev_rx2) = mpsc::channel(1);
                drop(ev_rx2);
                let (prog_tx2, mut prog_rx2) = mpsc::unbounded_channel();
                let task2 = tokio::task::spawn_local(forward_child_events(
                    cursor2,
                    ev_tx2,
                    Some(prog_tx2),
                    "child-closed".into(),
                    Some(("p1".into(), "ep1".into())),
                ));
                k2.emit_json("step/started", serde_json::json!({ "n": 0 })).await;
                k2.emit_json("status/changed", serde_json::json!({ "phase": "running", "n": 1 })).await;
                k2.emit_json("status/changed", serde_json::json!({ "phase": "idle", "n": 2 })).await;
                let mut seen_closed = 0;
                for _ in 0..2 {
                    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), prog_rx2.recv())
                        .await
                        .expect("progress must continue after ev_rx is dropped")
                        .expect("progress channel must stay open");
                    if matches!(ev, ChildEvent::Progress { .. }) {
                        seen_closed += 1;
                    }
                }
                assert_eq!(seen_closed, 2);
                task2.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn run_child_host_releases_kernel_and_lua_vm_on_all_exit_paths() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let run_case = |label: &str,
                                script: serde_json::Value,
                                model: &str,
                                pre_cancel: bool,
                                cancel_after_ms: Option<u64>| {
                    let label = label.to_string();
                    let model = model.to_string();
                    async move {
                        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
                        let dir = std::env::temp_dir().join(format!("mare-child-drop-{label}-{ts}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        let sid = format!("child-drop-{label}-{ts}");
                        let registry = AgentRegistry::default();
                        let (_res_tx, res_rx) = watch::channel(None);
                        let (steer_tx, steer_rx) = mpsc::channel(4);
                        let (_tcmd_tx, tcmd_rx) = mpsc::unbounded_channel();
                        let (ev_tx, mut ev_rx) = mpsc::channel(64);
                        let resv = registry.reserve_name(Some(&label)).unwrap();
                        let cancel = CancellationToken::new();
                        if pre_cancel {
                            cancel.cancel();
                        }
                        let drain_ev = tokio::task::spawn_local({
                            let c = cancel.clone();
                            let cancel_on_event = cancel_after_ms.is_some();
                            async move {
                                let mut cancelled = false;
                                while ev_rx.recv().await.is_some() {
                                    if cancel_on_event && !cancelled {
                                        cancelled = true;
                                        c.cancel();
                                    }
                                }
                            }
                        });
                        registry.insert(
                            resv,
                            crate::agent_registry::AgentEntry {
                                info: crate::agent_registry::AgentInfo {
                                    subagent_id: sid.clone(),
                                    agent_type: None,
                                    name: Some(label.clone()),
                                    label: Some(label.clone()),
                                    run_id: None,
                                    seq: None,
                                    task: None,
                                    parent_session_id: None,
                                    status: AgentStatus::Running,
                                    started_at_ms: 1,
                                    ended_at_ms: None,
                                    error: None,
                                    error_kind: None,
                                },
                                parent_session_epoch: None,
                                result_rx: res_rx,
                                cancel: cancel.clone(),
                                cancel_scope: None,
                                inherits_parent_preset: false,
                                steer: steer_tx,
                                transcript_cmd: None,
                                has_session_file: false,
                                retained_messages: None,
                                final_status: None,
                                collected: false,
                                resume_spec: None,
                                resuming: false,
                            },
                        );
                        let config = serde_json::json!({
                            "model": model,
                            "plugins": {
                                "permissions": { "enabled": false },
                                "onboarding": { "plugins": false },
                                "provider-faux": { "script_json": script.to_string() }
                            }
                        });
                        let (res, _final_status) = run_child_host(ChildHostArgs {
                            prompt: "say hi".into(),
                            cwd: dir.clone(),
                            trust: super::super::ChildTrust {
                                project_trusted: false,
                                trust_arg: None,
                                trust_source: None,
                                approve_mcps: false,
                            },
                            spec: serde_json::json!({}),
                            config,
                            history_model: None,
                            history_effort: None,
                            parent_policy: None,
                            carried: mare_shared::carry::Carried::default(),
                            scope: crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap(),
                            parent_net_approver: None,
                            parent_snapshot: None,
                            inherited_projection: mare_binding::projection::InheritedProjection::default(),
                            transcript: None,
                            origin: serde_json::json!({ "type": "subagent" }),
                            shares_rules: false,
                            inherits_parent_preset: false,
                            cancel,
                            ev_tx,
                            steer_rx,
                            transcript_cmd_rx: tcmd_rx,
                            approvals: None,
                            registry,
                            child_id: 1,
                            session_id: sid.clone(),
                            parent_session: None,
                        })
                        .await;
                        drop(drain_ev);
                        tokio::task::yield_now().await;
                        let pair = take_child_host_weak(&sid);
                        let _ = std::fs::remove_dir_all(&dir);
                        (res, pair)
                    }
                };

                // 1. Completed subagent releases Host and Kernel/Lua VM.
                let (res_ok, pair_ok) =
                    run_case("completed", serde_json::json!([{ "text": "done" }]), "faux/echo", false, None).await;
                assert!(res_ok.is_ok(), "completed child failed: {res_ok:?}");
                let (wh_ok, wk_ok) = pair_ok.expect("completed child weak refs missing");
                assert_eq!(wh_ok.strong_count(), 0, "Host leaked on completed child");
                assert_eq!(wk_ok.strong_count(), 0, "Kernel/Lua VM leaked on completed child");

                // 2. Failed subagent turn releases Host and Kernel/Lua VM.
                let (res_err, pair_err) =
                    run_case("failed", serde_json::json!([{ "error": "simulated failure" }]), "faux/echo", false, None)
                        .await;
                assert!(res_err.is_ok() || res_err.is_err());
                let (wh_err, wk_err) = pair_err.expect("failed child weak refs missing");
                assert_eq!(wh_err.strong_count(), 0, "Host leaked on failed child");
                assert_eq!(wk_err.strong_count(), 0, "Kernel/Lua VM leaked on failed child");

                // 3. Cancelled mid-turn subagent releases Host and Kernel/Lua VM.
                let (res_can, pair_can) = run_case(
                    "cancelled",
                    serde_json::json!([{ "text": "slow", "delay_ms": 5000 }]),
                    "faux/echo",
                    false,
                    Some(150),
                )
                .await;
                assert!(matches!(res_can, Err(super::super::ChildError::Cancelled)), "{res_can:?}");
                let (wh_can, wk_can) = pair_can.expect("cancelled child weak refs missing");
                assert_eq!(wh_can.strong_count(), 0, "Host leaked on cancelled child");
                assert_eq!(wk_can.strong_count(), 0, "Kernel/Lua VM leaked on cancelled child");

                // 4. Early teardown guard path releases Host and Kernel/Lua VM without run completion.
                let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
                let dir = std::env::temp_dir().join(format!("mare-child-early-drop-{ts}"));
                std::fs::create_dir_all(&dir).unwrap();
                let early_host = Host::new_child(
                    HostOptions {
                        cwd: dir.clone(),
                        mode: mare_shared::ui::Mode::Child,
                        config: serde_json::json!({
                            "model": "faux/echo",
                            "plugins": { "permissions": { "enabled": false }, "onboarding": { "plugins": false } }
                        }),
                        load_init: false,
                        project_trusted: false,
                        args: serde_json::json!({ "no_session": true }),
                        no_user_plugins: true,
                    },
                    None,
                    mare_shared::carry::Carried::default(),
                    crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap(),
                    None,
                    None,
                    format!("early-drop-{ts}"),
                )
                .await
                .unwrap();
                let wh_early = std::sync::Arc::downgrade(&early_host);
                let wk_early = early_host.kernel.weak();
                {
                    let _guard = ChildHostTeardownGuard { host: &early_host, done: false };
                    early_host.shutdown().await;
                }
                drop(early_host);
                tokio::task::yield_now().await;
                assert_eq!(wh_early.strong_count(), 0, "Host leaked on early drop guard");
                assert_eq!(wk_early.strong_count(), 0, "Kernel/Lua VM leaked on early drop guard");
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }
}
