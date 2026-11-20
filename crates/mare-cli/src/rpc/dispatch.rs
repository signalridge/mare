//! Host → mare requests: one `handle` match over every method (with attachments, prompt
//! dedup and session lookup).

use super::access::{has_method, protocol_methods};
use super::forward_approvals::set_approvals;
use super::forward_ui::forward_ui;
use super::host_tools::{register_tools_batch, unregister_tools};
use super::inbound::inbound_message;
use super::input_media::dispatch_queue_input;
use super::options::{config_describe, options_get, options_set};
use super::prompt_cache;
use super::*;

pub(super) fn rpc_err(code: proto::ErrorCode, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::core(code, message)
}
pub(super) struct AbortLink(Option<tokio::task::AbortHandle>);

impl Drop for AbortLink {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub(super) fn link_cancel(
    primary: &tokio_util::sync::CancellationToken,
    secondary: &tokio_util::sync::CancellationToken,
) -> (tokio_util::sync::CancellationToken, AbortLink) {
    let combined = primary.child_token();
    if secondary.is_cancelled() {
        combined.cancel();
        return (combined, AbortLink(None));
    }
    let c = combined.clone();
    let s = secondary.clone();
    let handle = tokio::task::spawn_local(async move {
        s.cancelled().await;
        c.cancel();
    });
    (combined, AbortLink(Some(handle.abort_handle())))
}

pub(super) fn unsupported(capability: &str, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::coded("unsupported", message).with_data(json!({ "capability": capability }))
}

fn track_active_session(conn: &Conn, info: &J) {
    if let Some(id) = info.get("session_id").or_else(|| info.get("id")).and_then(J::as_str) {
        *conn.session_id.borrow_mut() = Some(id.to_string());
    }
}

fn finish_session_switch(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    info: &J,
    subscribe: Option<bool>,
    activations: &mut Vec<PendingActivation>,
) {
    track_active_session(conn, info);
    if subscribe != Some(false) && access::events_stream_allowed(conn) {
        let target: mare_kernel::SessionTarget = conn.session_id.borrow().clone().into();
        let (_, cur_epoch) = host.kernel.event_log().session_identity();
        let filter = conn.default_filter.borrow().clone();
        match conn.open_subscription(target, Some(&cur_epoch), Some(0), false, filter, false) {
            Ok((_, _, _, activation)) => activations.push(activation),
            Err(e) => tracing::warn!("baseline subscribe on session switch failed: {}", e.message()),
        }
    }
}

fn maybe_finish_session_switch(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    service: &str,
    operation: &str,
    arguments: Option<&J>,
    value: &J,
    activations: &mut Vec<PendingActivation>,
) {
    if service == "session" && matches!(operation, "create" | "load" | "fork") {
        let subscribe = arguments.and_then(|a| a.get("subscribe")).and_then(J::as_bool);
        finish_session_switch(conn, host, value, subscribe, activations);
    }
}

fn handle_events_subscribe(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    ep: proto::EventsSubscribeParams,
    activations: &mut Vec<PendingActivation>,
) -> Result<proto::EventsSubscribeResult, proto::RpcError> {
    access::check_events_subscribe(conn, ep.include.as_deref(), &ep.exclude.clone().unwrap_or_default())?;
    let current_open = host.kernel.event_log().session_identity().0;
    if let Some(ref requested) = ep.session_id
        && current_open.as_deref() != Some(requested.as_str())
    {
        return Err(proto::RpcError::coded(
            "unknown_session",
            format!("session `{requested}` is not open in this process"),
        ));
    }

    let filter_only = ep.session_id.is_none() && ep.session_epoch.is_none() && ep.last_seq.is_none();
    let new_filter = EventFilter { include: ep.include, exclude: ep.exclude.unwrap_or_default() };
    let target: mare_kernel::SessionTarget = ep.session_id.or(current_open).into();

    if filter_only && conn.subscriptions.borrow().contains_key(&target) {
        let (cur_epoch, cur_tail) = host.kernel.event_log().session_tail(&target);
        activations.push(PendingActivation::Filter { target, filter: new_filter });
        return Ok(proto::EventsSubscribeResult {
            mode: proto::SubscribeMode::Live,
            session_epoch: cur_epoch,
            seq: cur_tail + 1,
        });
    }

    let (mode, session_epoch, seq, activation) =
        conn.open_subscription(target, ep.session_epoch.as_deref(), ep.last_seq, filter_only, new_filter, filter_only)?;
    activations.push(activation);
    Ok(proto::EventsSubscribeResult { mode, session_epoch, seq })
}

/// Handle one host → mare request and return any stream cursor activations to install after sending the reply.
pub(super) async fn handle_with_activations(
    conn: &Rc<Conn>,
    method: &str,
    p: &Option<J>,
) -> (Result<J, proto::RpcError>, Vec<PendingActivation>) {
    let mut activations = Vec::new();
    let res = handle(conn, method, p, &mut activations).await;
    (res, activations)
}

/// Handle one host → mare request. Errors become JSON-RPC errors.
async fn handle(
    conn: &Rc<Conn>,
    method: &str,
    p: &Option<J>,
    activations: &mut Vec<PendingActivation>,
) -> Result<J, proto::RpcError> {
    let host = &conn.host;
    let internal = super::failure;
    let invalid = |e: String| rpc_err(proto::ErrorCode::InvalidArguments, e);
    // Domain operations are derived from service contracts; the protocol layer knows no names.
    if !has_method(method)
        && let Some((service, operation)) = method.split_once('.')
        && conn.host.kernel.service_method(service, operation).is_some()
    {
        if !conn.initialized.get() {
            return Err(rpc_err(
                proto::ErrorCode::InvalidRequest,
                "connection not initialized; call `initialize` first",
            ));
        }
        let arguments = p.clone().unwrap_or_else(|| json!({}));
        let value = super::services::call(conn, service, operation, arguments.clone()).await?;
        maybe_finish_session_switch(conn, host, service, operation, Some(&arguments), &value, activations);
        return Ok(value);
    }
    // peer socket (SPEC §5.11): only the default methods unless the session allows more
    if !conn.allowed(method) {
        return Err(rpc_err(
            proto::ErrorCode::MethodNotFound,
            format!(
                "`{method}` is not allowed on the peer socket (the session can allow it: peer = {{ allow = {{ \"{method}\" }} }})"
            ),
        ));
    }
    if !has_method(method) {
        return Err(rpc_err(proto::ErrorCode::MethodNotFound, format!("unknown method `{method}`")));
    }
    if !conn.initialized.get() && !matches!(method, methods::INITIALIZE | methods::SHUTDOWN) {
        return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection not initialized; call `initialize` first"));
    }
    match method {
        methods::SERVICES_CALL => {
            let value = super::services::handle(conn, method, p).await?;
            if let Some(obj) = p.as_ref().and_then(J::as_object)
                && let (Some(svc), Some(op)) =
                    (obj.get("service").and_then(J::as_str), obj.get("method").and_then(J::as_str))
            {
                maybe_finish_session_switch(conn, host, svc, op, obj.get("arguments"), &value, activations);
            }
            Ok(value)
        }
        methods::SERVICES_LIST
        | methods::SERVICES_REGISTER
        | methods::SERVICES_UNREGISTER
        | methods::REGISTRATIONS_RELEASE => super::services::handle(conn, method, p).await,
        methods::PROVIDERS_REGISTER | methods::PROVIDERS_UNREGISTER => super::providers::handle(conn, method, p)
            .await
            .map_err(|(code, message)| proto::RpcError::coded(code, message)),
        methods::INITIALIZE => {
            let ip: proto::InitializeParams = params(p).map_err(invalid)?;
            if let Some(v) = &ip.protocol_version
                && !proto::compatible(v)
            {
                return Err(proto::RpcError::coded(
                    "unsupported_version",
                    format!("protocol {v} is not supported (server speaks {})", proto::PROTOCOL_VERSION),
                ));
            }
            conn.timeout.set(Duration::from_millis(
                ip.callback_timeout_ms
                    .unwrap_or(proto::DEFAULT_CALLBACK_TIMEOUT_MS)
                    .clamp(1, proto::MAX_CALLBACK_TIMEOUT_MS),
            ));
            conn.approval_timeout.set(ip.approval_timeout_ms.map(Duration::from_millis));
            // a peer connection never takes over the session's UI / approvals / elicitation
            let is_owner = conn.is_owner();
            let mut caps = ip.capabilities.clone();
            caps.ui &= is_owner;
            caps.approvals &= is_owner;
            caps.elicitation &= is_owner;
            let wants_answerer = caps.ui || caps.approvals || caps.elicitation;
            if wants_answerer {
                let weak = Rc::downgrade(conn);
                host.answerer.acquire(
                    host.lua(),
                    conn.id,
                    Box::new(move |reason| {
                        if let Some(c) = weak.upgrade() {
                            c.cancel_answerer_pending(reason);
                            let mut c_caps = c.caps.borrow_mut();
                            c_caps.ui = false;
                            c_caps.approvals = false;
                            c_caps.elicitation = false;
                        }
                    }),
                );
            }
            if caps.ui {
                forward_ui(conn).map_err(|e| internal(e.into()))?;
            }
            set_approvals(conn, caps.approvals).map_err(|e| internal(e.into()))?;
            if !caps.tools {
                conn.active_tool_calls.borrow_mut().clear();
            }
            super::mcp::set_elicitation(conn, caps.elicitation).map_err(|e| internal(e.into()))?;
            let withdraw_ui = conn.caps.borrow().ui && !caps.ui;
            let withdraw_callbacks = conn.caps.borrow().callbacks && !caps.callbacks;
            host.kernel
                .set_callback_channel(conn.ctx_id, caps.callbacks.then(|| super::services::callback_channel(conn)));
            let withdraw_services = conn.caps.borrow().services && !caps.services;
            let withdraw_providers = conn.caps.borrow().providers && !caps.providers;
            *conn.caps.borrow_mut() = caps;
            if withdraw_ui {
                conn.host.answerer.restore_ui(conn.host.lua(), conn.id);
                for m in [
                    methods::UI_SELECT,
                    methods::UI_INPUT,
                    methods::UI_CONFIRM,
                    methods::UI_EDITOR,
                    methods::UI_QUESTIONS,
                ] {
                    conn.cancel_pending(Some(m), "ui capability withdrawn");
                }
            }
            if withdraw_callbacks {
                conn.cancel_pending_with(
                    Some(methods::CALLBACK_CALL),
                    proto::RpcError::coded("unsupported", "this connection no longer answers callback.call"),
                );
            }
            if !wants_answerer {
                host.answerer.release(host.lua(), conn.id, "answerer capabilities withdrawn");
            }
            // Admit subsequent pipelined requests before the best-effort session lookup awaits.
            conn.initialized.set(true);
            if let Ok(info) = call_service(host, "session", "info", vec![]).await {
                track_active_session(conn, &info);
            }
            if withdraw_services {
                conn.cancel_pending(Some(methods::SERVICE_CALL), "services capability withdrawn");
                super::services::withdraw_all(conn).await;
            }
            if withdraw_providers {
                conn.cancel_pending(Some(methods::PROVIDER_STREAM), "providers capability withdrawn");
                super::providers::withdraw_all(conn).await;
            }
            let mut methods: Vec<String> =
                protocol_methods().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect();
            methods.extend(super::services::operations(conn));
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities { methods, callbacks: conn.caps.borrow().clone() },
                session_id: conn.session_id.borrow().clone(),
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::WORKSPACE_GET => {
            let wp: proto::WorkspaceGetParams = params_req(p).map_err(invalid)?;
            let target = resolve_workspace_host(conn, &wp.cwd)?;
            let res = proto::WorkspaceGetResult {
                root: target.workspace_root().to_string_lossy().into_owned(),
                trusted: target.is_project_trusted(),
                dirs: target.workspace_dirs().map_err(|e| internal(e.into()))?,
            };
            Ok(serde_json::to_value(res).unwrap_or(J::Null))
        }
        methods::WORKSPACE_SET_TRUST => {
            let wp: proto::WorkspaceSetTrustParams = params_req(p).map_err(invalid)?;
            let target = resolve_workspace_host(conn, &wp.cwd)?;
            target.set_workspace_trust(wp.trusted, wp.save.unwrap_or(true)).await.map_err(internal)?;
            Ok(json!({}))
        }
        methods::PROMPT_TRY => prompt_cache::prompt_try(conn, host, p).await,
        methods::PROMPT => prompt_cache::prompt(conn, host, p).await,
        methods::STEER => dispatch_queue_input(conn, host, p, true).await,
        methods::FOLLOW_UP => dispatch_queue_input(conn, host, p, false).await,
        methods::ABORT => {
            let ap: proto::AbortParams = params(p).map_err(invalid)?;
            resolve_session_target(conn, ap.session_id.as_deref(), None).await?;
            let mut reply = host.abort_with_inputs_for(ap.request_id.as_deref()).await.map_err(|e| {
                let msg = e.to_string();
                if let Some(rest) = msg.strip_prefix("REQUEST_ID_CONFLICT: ") {
                    proto::RpcError::coded("request_id_conflict", rest.to_string())
                } else {
                    internal(e)
                }
            })?;
            let replayed = reply.get("replayed").and_then(J::as_bool) == Some(true);
            let side_only = reply.get("side_only").and_then(J::as_bool) == Some(true);
            if let Some(obj) = reply.as_object_mut() {
                obj.remove("replayed");
                obj.remove("side_only");
            }
            if !replayed && !side_only {
                conn.cancel_pending(Some(methods::APPROVAL_REQUEST), "turn cancelled");
                conn.cancel_pending(Some(methods::MCP_ELICITATION), "turn cancelled");
            }
            Ok(reply)
        }
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            resolve_session_target(conn, gp.session_id.as_deref(), None).await?;
            options_get(host, gp.keys, gp.describe).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            resolve_session_target(conn, sp.session_id.as_deref(), None).await?;
            options_set(conn, sp.values).await?;
            Ok(ok())
        }
        methods::CONFIG_DESCRIBE => {
            let dp: proto::ConfigDescribeParams = params(p).map_err(invalid)?;
            config_describe(host, dp.keys).await.map_err(internal)
        }
        methods::STATE_GET => {
            let st: proto::SessionTargetParams = params(p).map_err(invalid)?;
            resolve_session_target(conn, st.session_id.as_deref(), None).await?;
            Ok(host.state().await)
        }
        methods::STATE_SNAPSHOT => serde_json::to_value(
            mare_binding::state_namespace::snapshot(host.lua(), p.clone().unwrap_or(J::Null)).await,
        )
        .map_err(|e| internal(e.into())),
        methods::STATE_COMPARE_EXCHANGE => serde_json::to_value(
            mare_binding::state_namespace::compare_exchange(host.lua(), p.clone().unwrap_or(J::Null), None).await,
        )
        .map_err(|e| internal(e.into())),
        methods::MODELS_LIST => {
            let m = call_service(host, "llm", "models", vec![]).await.map_err(internal)?;
            let cur = call_service(host, "llm", "current", vec![]).await.unwrap_or(J::Null);
            let models = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            let current = cur.get("ref").and_then(|v| v.as_str()).map(str::to_string);
            Ok(serde_json::to_value(proto::ModelsListResult { models, current }).unwrap_or(J::Null))
        }
        methods::COMPACT => {
            let cp: proto::CompactParams = params(p).map_err(invalid)?;
            resolve_session_target(conn, cp.session_id.as_deref(), None).await?;
            if host.is_busy().await {
                return Err(rpc_err(proto::ErrorCode::Internal, "agent is busy; cannot compact"));
            }
            let r = call_service(host, "compact", "run", vec![cp.instructions.map(J::String).unwrap_or(J::Null)])
                .await
                .map_err(internal)?;
            Ok(json!({ "ok": !r.is_null() && r != J::Bool(false) }))
        }
        methods::SHUTDOWN => {
            conn.cancel_pending(None, "shutdown");
            conn.shutdown_requested.set(true);
            Ok(ok())
        }
        methods::EVENTS_LIST => {
            let _: proto::EmptyParams = params(p).map_err(invalid)?;
            Ok(serde_json::to_value(proto::EventsListResult { data: conn.host.kernel.list_events() })
                .unwrap_or(J::Null))
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            validate_registration_scope(conn, ep.scope, ep.session_id.as_deref()).await?;
            if let Some(epoch) = ep.session_epoch.as_deref() {
                if epoch.trim().is_empty() {
                    return Err(invalid("session_epoch must not be empty".into()));
                }
                if ep.session_id.is_some() {
                    resolve_session_target(conn, ep.session_id.as_deref(), None).await?;
                }
            }
            let res = handle_events_subscribe(conn, host, ep, activations)?;
            Ok(serde_json::to_value(res).unwrap_or_else(|_| ok()))
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
            validate_registration_scope(conn, tp.scope, tp.session_id.as_deref()).await?;
            let ids = register_tools_batch(conn, tp.tools).await?;
            Ok(serde_json::to_value(proto::ToolsRegisterResult { ok: true, ids }).unwrap_or_else(|_| ok()))
        }
        methods::TOOLS_UNREGISTER => {
            let up: proto::ToolsUnregisterParams = params_req(p).map_err(invalid)?;
            let removed = unregister_tools(conn, up.ids).await?;
            Ok(serde_json::to_value(proto::ToolsUnregisterResult { ok: true, removed }).unwrap_or_else(|_| ok()))
        }
        methods::PEER_INFO => {
            let me = mare_binding::peers::self_entry().unwrap_or(J::Null);
            let info = proto::PeerInfo {
                name: me.get("name").and_then(J::as_str).unwrap_or("mare").to_string(),
                pid: std::process::id(),
                cwd: host.cwd.to_string_lossy().into_owned(),
                version: env!("CARGO_PKG_VERSION").into(),
                allowed: protocol_methods()
                    .filter(|m| conn.allowed(m))
                    .map(|s| s.to_string())
                    .chain(super::services::operations(conn))
                    .collect(),
                delivery_modes: vec!["trigger_turn".into(), "queue_only".into()],
            };
            Ok(serde_json::to_value(info).unwrap_or(J::Null))
        }
        methods::PEER_MESSAGE => {
            let mp: proto::PeerMessageParams = params_req(p).map_err(invalid)?;
            let status =
                inbound_message(conn, mp).await.map_err(|(code, message)| proto::RpcError::coded(code, message))?;
            Ok(serde_json::to_value(status).unwrap_or(J::Null))
        }
        methods::FS_WATCH => fs_rpc::handle_watch(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_UNWATCH => fs_rpc::handle_unwatch(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FLAGS_LIST => Ok(super::packages::flags_list(host)),
        methods::FLAGS_GET => super::packages::flags_get(host, p),
        methods::UI_SELECT_HIGHLIGHT => {
            let hp: proto::UiSelectHighlightParams = params_req(p).map_err(invalid)?;
            resolve_session_target(conn, hp.session_id.as_deref(), None).await?;
            let cb = host.answerer.get_active_select(conn.id, &hp.select_id);
            let Some(cb) = cb else {
                return Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview: None }).unwrap_or(J::Null));
            };
            let v: Value = cb.call_async((hp.index + 1, hp.tab + 1)).await.map_err(|e| internal(e.into()))?;
            let preview = if matches!(v, Value::Nil) {
                None
            } else {
                Some(mare_binding::ui::render_node_text(&host.ui, v, 80).map_err(|e| internal(e.into()))?)
            };
            Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview }).unwrap_or(J::Null))
        }
        other => Err(rpc_err(proto::ErrorCode::MethodNotFound, format!("unknown method `{other}`"))),
    }
}

#[cfg(test)]
type PromptSpawnedHook = Box<dyn Fn(&tokio_util::sync::CancellationToken) + Send + Sync>;

/// Runs right after the `prompt` task is spawned and before it is first polled.
#[cfg(test)]
static TEST_PROMPT_SPAWNED_HOOK: std::sync::Mutex<Option<PromptSpawnedHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(super) fn run_test_prompt_spawned_hook(cancel: &tokio_util::sync::CancellationToken) {
    let hook = TEST_PROMPT_SPAWNED_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = hook.as_ref() {
        f(cancel);
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
