//! Host → mare requests: one `handle` match over every method, delegating input media,
//! prompt admission, and stream subscriptions to dedicated submodules.

use super::access::{has_method, protocol_methods};
use super::host_tools::register_tools_batch;
use super::inbound::inbound_message;
use super::input_media::dispatch_queue_input;
use super::options::{config_describe, options_get, options_set};
use super::prompt_dispatch::{handle_prompt, handle_prompt_try};
use super::stream_pump::{handle_events_subscribe, maybe_finish_session_switch};
use super::*;

#[cfg(test)]
use super::prompt_dispatch::TEST_PROMPT_SPAWNED_HOOK;
#[cfg(test)]
use mare_host::session_state::prompt_content_fingerprint;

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
    let anchor = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
    let internal = super::failure;
    let invalid = |e: String| rpc_err(proto::ErrorCode::InvalidArguments, e);
    // Domain operations are derived from service contracts; the protocol layer knows no names.
    if !has_method(method)
        && let Some((service, operation)) = method.split_once('.')
        && {
            let target_host = p
                .as_ref()
                .and_then(|v| v.get("session_id"))
                .and_then(J::as_str)
                .and_then(|sid| conn.rpc.manager.session(sid).ok())
                .map(|rt| rt.host.clone());
            target_host.as_deref().unwrap_or(anchor.as_ref()).kernel.service_method(service, operation).is_some()
        }
    {
        if !conn.initialized.get() {
            return Err(rpc_err(
                proto::ErrorCode::InvalidRequest,
                "connection not initialized; call `initialize` first",
            ));
        }
        let arguments = p.clone().unwrap_or_else(|| json!({}));
        let value = super::services::call(conn, service, operation, arguments.clone()).await?;
        maybe_finish_session_switch(conn, service, operation, Some(&arguments), &value, activations).await;
        return Ok(value);
    }
    // peer socket (SPEC §5.11) or restricted remote_admin=false owner (SPEC §5.13)
    if !conn.allowed(method) {
        if conn.is_owner() && !conn.is_remote_admin() {
            if conn.is_remote_transport() {
                tracing::warn!(
                    target: "mare::web_audit",
                    conn_id = conn.id.0,
                    method = %method,
                    "remote protocol call denied (remote_admin = false)"
                );
            }
            return Err(proto::RpcError::coded("denied", format!("`{method}` requires remote_admin")));
        }
        return Err(rpc_err(
            proto::ErrorCode::MethodNotFound,
            format!(
                "`{method}` is not allowed on the peer socket (the session can allow it: peer = {{ allow = {{ \"{method}\" }} }})"
            ),
        ));
    }
    if conn.is_remote_transport() && !super::access::is_peer_default_method(method) {
        tracing::info!(
            target: "mare::web_audit",
            conn_id = conn.id.0,
            method = %method,
            remote_admin = conn.is_remote_admin(),
            "remote protocol call"
        );
    }
    if !has_method(method) {
        return Err(rpc_err(proto::ErrorCode::MethodNotFound, format!("unknown method `{method}`")));
    }
    if !conn.initialized.get() && !matches!(method, methods::INITIALIZE | methods::SHUTDOWN) {
        return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection not initialized; call `initialize` first"));
    }
    match method {
        methods::SERVICES_LIST | methods::SERVICES_REGISTER | methods::REGISTRATIONS_RELEASE => {
            super::services::handle(conn, method, p).await
        }
        methods::PROVIDERS_REGISTER => super::providers::handle(conn, method, p)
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
            let old_caps = conn.caps.borrow().clone();
            let withdraw_ui = old_caps.ui && !caps.ui;
            let withdraw_callbacks = old_caps.callbacks && !caps.callbacks;
            let callbacks_enabled = caps.callbacks;
            *conn.caps.borrow_mut() = caps;
            if is_owner {
                let sessions = conn.rpc.active_sessions();
                if sessions.is_empty() {
                    let _ = apply_initialize_on_session(conn, "", &anchor).await;
                } else {
                    for rt in sessions {
                        apply_initialize_on_session(conn, &rt.session_id, &rt.host).await?;
                    }
                }
            } else {
                let mut ctxs: Vec<(String, Arc<Host>, u64)> = conn
                    .session_ctxs
                    .borrow()
                    .iter()
                    .filter_map(|(sid, (w, c))| w.upgrade().map(|h| (sid.clone(), h, *c)))
                    .collect();
                if let Some((w, c)) = conn.anchor_ctx.borrow().as_ref()
                    && let Some(h) = w.upgrade()
                {
                    ctxs.push((String::new(), h, *c));
                }
                for (sid, h, cid) in ctxs {
                    h.kernel
                        .set_callback_channel(cid, callbacks_enabled.then(|| services::callback_channel(conn, &sid)));
                }
            }
            if withdraw_ui {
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
                conn.global_registrations.borrow_mut().services.clear();
                for (h, cid) in conn.all_host_ctxs() {
                    for id in h.kernel.owner_registrations_matching(cid, "service:") {
                        let _ = h.kernel.release_registration(cid, &id).await;
                    }
                }
            }
            // Admit subsequent pipelined requests before the best-effort session lookup awaits.
            conn.initialized.set(true);
            let session = if let Ok(rt) = conn.rpc.default_session() {
                call_service(&rt.host, "session", "info", vec![])
                    .await
                    .ok()
                    .map(|info| wire_session_json(&rt.host, info))
                    .and_then(|info| serde_json::from_value::<proto::SessionInfo>(info).ok())
                    .filter(|s| s.id.is_some())
            } else {
                None
            };
            let mut methods: Vec<String> =
                protocol_methods().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect();
            methods.extend(super::services::operations(conn));
            let session_id = session.as_ref().and_then(|s| s.id.clone());
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities { methods, callbacks: conn.caps.borrow().clone() },
                session,
                session_id,
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::WORKSPACE_GET => {
            let wp: proto::WorkspaceGetParams = params_req(p).map_err(invalid)?;
            let target = resolve_workspace_host(conn, &wp.cwd)?;
            let res = proto::WorkspaceGetResult {
                root: target.host.workspace_root().to_string_lossy().into_owned(),
                trusted: target.host.is_project_trusted(),
                dirs: target.host.workspace_dirs().map_err(|e| internal(e.into()))?,
            };
            Ok(serde_json::to_value(res).unwrap_or(J::Null))
        }
        methods::WORKSPACE_SET_TRUST => {
            let wp: proto::WorkspaceSetTrustParams = params_req(p).map_err(invalid)?;
            let target = resolve_workspace_host(conn, &wp.cwd)?;
            conn.rpc
                .manager
                .set_workspace_trust(&target.workspace, wp.trusted, wp.save.unwrap_or(true))
                .await
                .map_err(session_error_to_rpc)?;
            Ok(json!({}))
        }
        methods::PROMPT_TRY => handle_prompt_try(conn, p).await,
        methods::PROMPT => handle_prompt(conn, p).await,
        methods::STEER => dispatch_queue_input(conn, p, true).await,
        methods::FOLLOW_UP => dispatch_queue_input(conn, p, false).await,
        methods::ABORT => {
            let ap: proto::AbortParams = params(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, ap.session_id.as_deref(), None).await?;
            let host = &rt.host;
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
                conn.cancel_pending_for_session(Some(methods::APPROVAL_REQUEST), &rt.session_id, "turn cancelled");
                conn.cancel_pending_for_session(Some(methods::MCP_ELICITATION), &rt.session_id, "turn cancelled");
            }
            Ok(reply)
        }
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, gp.session_id.as_deref(), None).await?;
            options_get(&rt.host, gp.keys, gp.describe).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, sp.session_id.as_deref(), None).await?;
            let sync_base = conn.is_owner()
                && (sp.session_id.is_none()
                    || conn.rpc.default_session_id.borrow().as_deref().is_none_or(|d| d == rt.session_id.as_str()));
            options_set(conn, &rt, sp.values, sync_base).await?;
            Ok(ok())
        }
        methods::CONFIG_DESCRIBE => {
            let dp: proto::ConfigDescribeParams = params(p).map_err(invalid)?;
            config_describe(&anchor, dp.keys).await.map_err(internal)
        }
        methods::STATE_GET => {
            let st: proto::SessionTargetParams = params(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, st.session_id.as_deref(), None).await?;
            Ok(rt.host.state().await)
        }
        methods::STATE_SNAPSHOT => serde_json::to_value(
            mare_binding::state_namespace::snapshot(anchor.lua(), p.clone().unwrap_or(J::Null)).await,
        )
        .map_err(|e| internal(e.into())),
        methods::STATE_COMPARE_EXCHANGE => serde_json::to_value(
            mare_binding::state_namespace::compare_exchange(anchor.lua(), p.clone().unwrap_or(J::Null), None).await,
        )
        .map_err(|e| internal(e.into())),
        methods::MODELS_LIST => {
            let m = call_service(&anchor, "llm", "models", vec![]).await.map_err(internal)?;
            let cur = call_service(&anchor, "llm", "current", vec![]).await.unwrap_or(J::Null);
            let models = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            let current = cur.get("ref").and_then(|v| v.as_str()).map(str::to_string);
            Ok(serde_json::to_value(proto::ModelsListResult { models, current }).unwrap_or(J::Null))
        }
        methods::COMPACT => {
            let cp: proto::CompactParams = params(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, cp.session_id.as_deref(), None).await?;
            if rt.host.is_busy().await {
                return Err(rpc_err(proto::ErrorCode::Internal, "agent is busy; cannot compact"));
            }
            let _r = call_service(&rt.host, "compact", "run", vec![cp.instructions.map(J::String).unwrap_or(J::Null)])
                .await
                .map_err(internal)?;
            Ok(ok())
        }
        methods::SHUTDOWN => {
            conn.cancel_pending(None, "shutdown");
            conn.shutdown_requested.set(true);
            Ok(ok())
        }
        methods::EVENTS_LIST => {
            let _: proto::EmptyParams = params(p).map_err(invalid)?;
            Ok(serde_json::to_value(proto::EventsListResult { data: anchor.kernel.list_events() }).unwrap_or(J::Null))
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            if let Some(epoch) = ep.session_epoch.as_deref()
                && epoch.trim().is_empty()
            {
                return Err(invalid("session_epoch must not be empty".into()));
            }
            let res = handle_events_subscribe(conn, ep, activations).await?;
            Ok(serde_json::to_value(res).unwrap_or_else(|_| ok()))
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
            let scope = validate_registration_scope(conn, tp.scope, tp.session_id.as_deref()).await?;
            let ids = register_tools_batch(conn, &scope, tp.tools).await?;
            Ok(serde_json::to_value(proto::ToolsRegisterResult { ids }).unwrap_or_else(|_| ok()))
        }
        methods::PEER_INFO => {
            let me = mare_binding::peers::self_entry().unwrap_or(J::Null);
            let info = proto::PeerInfo {
                name: me.get("name").and_then(J::as_str).unwrap_or("mare").to_string(),
                pid: std::process::id(),
                cwd: anchor.cwd.to_string_lossy().into_owned(),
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
        methods::FLAGS_LIST => Ok(super::packages::flags_list(&anchor)),
        methods::FLAGS_GET => super::packages::flags_get(&anchor, p),
        methods::UI_SELECT_HIGHLIGHT => {
            let hp: proto::UiSelectHighlightParams = params_req(p).map_err(invalid)?;
            let (rt, _) = resolve_session_target(conn, hp.session_id.as_deref(), None).await?;
            let cb = rt.host.answerer.get_active_select(conn.id, &hp.select_id);
            let Some(cb) = cb else {
                return Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview: None }).unwrap_or(J::Null));
            };
            let v: Value = cb.call_async((hp.index + 1, hp.tab + 1)).await.map_err(|e| internal(e.into()))?;
            let preview =
                mare_binding::ui_wire::encode_node_or_string_json(rt.host.lua(), v).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview }).unwrap_or(J::Null))
        }
        methods::UI_ATTACH => ui_bridge::handle_ui_attach(conn, p).await,
        methods::UI_DETACH => ui_bridge::handle_ui_detach(conn, p).await,
        other => Err(rpc_err(proto::ErrorCode::MethodNotFound, format!("unknown method `{other}`"))),
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
