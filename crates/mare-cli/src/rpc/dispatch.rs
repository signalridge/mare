//! Host → mare requests: one `handle` match over every method, delegating input media,
//! prompt admission, and stream subscriptions to dedicated submodules.

use super::access::{has_method, protocol_methods};
use super::host_tools::register_tools_batch;
use super::inbound::inbound_message;
use super::options::{config_describe, options_get, options_set};
use super::stream_pump::{handle_events_subscribe, maybe_finish_session_switch};
use super::*;

pub(super) fn rpc_err(code: proto::ErrorCode, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::core(code, message)
}
const MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;

fn effective_verdict_policy(
    host: &Host,
    verdict: &mlua::Table,
) -> Result<Option<mare_binding::ossandbox::Policy>, proto::RpcError> {
    let lua = host.lua();
    let grant_val: Value = verdict.get("sandbox_grant").unwrap_or(Value::Nil);
    let mut policy = if !grant_val.is_nil() {
        mare_binding::ossandbox::Policy::from_lua(lua, &grant_val, &host.cwd).map_err(|e| {
            rpc_err(
                proto::ErrorCode::InvalidArguments,
                format!("image path attachment denied: invalid sandbox_grant: {e}"),
            )
        })?
    } else {
        mare_binding::ossandbox::current(lua)
    };
    if let Ok(Some(sandboxes)) = verdict.get::<Option<mlua::Table>>("sandboxes") {
        for pair in sandboxes.sequence_values::<Value>() {
            let v = pair.map_err(|e| {
                rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    format!("image path attachment denied: invalid sandbox: {e}"),
                )
            })?;
            if v.is_nil() {
                continue;
            }
            let constraint = mare_binding::ossandbox::Policy::from_lua(lua, &v, &host.cwd).map_err(|e| {
                rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    format!("image path attachment denied: invalid sandbox: {e}"),
                )
            })?;
            policy = match (policy, constraint) {
                (Some(a), Some(b)) => Some(a.intersect(&b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
    }
    let ceilinged = mare_binding::ossandbox::enforce_ceiling(lua, policy);
    Ok(mare_binding::deny_read::keep(lua, ceilinged))
}

async fn check_permissions_read(
    host: &Host,
    path: &std::path::Path,
) -> Result<Option<mare_binding::ossandbox::Policy>, proto::RpcError> {
    let Some((provider_plugin, _)) = host.kernel.service_provider("permissions") else {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    };
    // a voter of tool/before adjudicates the read: a plain observer of it does not (a-rnh4 #3)
    if host.kernel.voter_count("tool/before") == 0 {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    }
    let lua = host.lua();
    let lua_err = |e: mlua::Error| rpc_err(proto::ErrorCode::Internal, e.to_string());
    let args = lua.create_table().map_err(lua_err)?;
    args.set("path", path.to_string_lossy().into_owned()).map_err(lua_err)?;
    let call = lua.create_table().map_err(lua_err)?;
    call.set("id", "rpc-image-attachment").map_err(lua_err)?;
    call.set("name", "read").map_err(lua_err)?;
    call.set("arguments", args).map_err(lua_err)?;
    call.set("cwd", host.cwd.to_string_lossy().into_owned()).map_err(lua_err)?;

    let info = lua.create_table().map_err(lua_err)?;
    info.set("side_effect", "read").map_err(lua_err)?;
    info.set("read_only", true).map_err(lua_err)?;
    info.set("unconfined", false).map_err(lua_err)?;

    let verdict = host
        .kernel
        .policy("tool/before", MultiValue::from_vec(vec![Value::Table(call), Value::Table(info)]))
        .await
        .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, format!("image path attachment denied: {e}")))?;
    let decision: Option<String> = verdict.get("decision").ok();
    if decision.as_deref() != Some("allow") {
        let reason: Option<String> = verdict.get("reason").ok();
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            reason.unwrap_or_else(|| "image path attachment denied by permissions policy".into()),
        ));
    }
    let approved_by_provider = verdict
        .get::<mlua::Table>("approved_by")
        .ok()
        .map(|t| t.sequence_values::<String>().any(|r| r.as_deref().ok() == Some(provider_plugin.as_str())))
        .unwrap_or(false);
    if !approved_by_provider {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "image path attachment denied: permissions provider did not adjudicate read access",
        ));
    }
    effective_verdict_policy(host, &verdict)
}

fn same_opened_path(opened: &std::path::Path, expected: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        dunce::simplified(opened).as_os_str().eq_ignore_ascii_case(dunce::simplified(expected).as_os_str())
    }
    #[cfg(target_os = "macos")]
    {
        if opened == expected {
            return true;
        }
        for alias in ["var", "tmp", "etc"] {
            if let Ok(rest) = expected.strip_prefix(std::path::Path::new("/").join(alias)) {
                return opened == std::path::Path::new("/private").join(alias).join(rest);
            }
        }
        false
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        opened == expected
    }
}

pub(super) async fn read_policy_image(
    conn: &Conn,
    host: &Host,
    raw_path: &str,
) -> Result<mare_binding::image::Encoded, proto::RpcError> {
    if !conn.is_owner() {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "peer connections cannot attach image paths; pass inline base64 `data` instead",
        ));
    }
    let unresolved = mare_binding::fs::resolve_path(&host.cwd, raw_path);
    let path = mare_binding::fs::normalize_lexical(&unresolved);
    let policy = check_permissions_read(host, &path).await?;
    mare_binding::fs::check_policy(policy.as_ref(), "read", &path, &host.cwd)
        .map_err(|m| proto::RpcError::coded("invalid_arguments", m))?;

    let cwd = host.cwd.clone();
    let path_for_open = unresolved.clone();
    let file = tokio::task::spawn_blocking(move || mare_binding::fs::open_no_follow(&path_for_open, Some(&cwd)))
        .await
        .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?
        .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot open image `{raw_path}`: {e}")))?;

    let opened = mare_binding::fs::opened_path(&file).map_err(|e| {
        rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot verify opened image path `{raw_path}`: {e}"))
    })?;
    if !same_opened_path(&opened, &path) {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            format!("image path `{raw_path}` resolved to unexpected target `{}`", opened.display()),
        ));
    }
    mare_binding::fs::check_policy(policy.as_ref(), "read", &opened, &host.cwd)
        .map_err(|m| proto::RpcError::coded("invalid_arguments", m))?;
    let reopened = mare_binding::fs::opened_path(&file).map_err(|e| {
        rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot re-verify opened image path `{raw_path}`: {e}"))
    })?;
    if !same_opened_path(&reopened, &opened) {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            format!("image path `{raw_path}` changed during policy check"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let handle_meta = file.metadata().map_err(|e| {
            rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot stat opened image `{raw_path}`: {e}"))
        })?;
        let path_meta = std::fs::symlink_metadata(&opened).map_err(|e| {
            rpc_err(proto::ErrorCode::InvalidArguments, format!("image path `{raw_path}` changed on disk: {e}"))
        })?;
        if handle_meta.dev() != path_meta.dev() || handle_meta.ino() != path_meta.ino() {
            return Err(rpc_err(
                proto::ErrorCode::InvalidArguments,
                format!("image path `{raw_path}` identity changed during policy check"),
            ));
        }
    }

    let shown = raw_path.to_string();
    let bytes = tokio::task::spawn_blocking(move || {
        mare_binding::fs::read_file_capped(file, Some(MAX_ATTACHMENT_BYTES), &shown)
    })
    .await
    .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?
    .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, e.to_string()))?;
    mare_binding::image::load_bytes(&bytes, 2000).map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))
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
            let baseline_host = (service == "baseline" && operation == "read")
                .then(|| {
                    p.as_ref()
                        .and_then(|v| v.get("baseline_id"))
                        .and_then(J::as_str)
                        .and_then(|id| conn.baseline_host(id).map(|(h, _)| h))
                })
                .flatten();
            let named_host = p
                .as_ref()
                .and_then(|v| v.get("session_id"))
                .and_then(J::as_str)
                .filter(|s| !s.trim().is_empty())
                .and_then(|sid| conn.rpc.manager.session(sid).ok())
                .map(|rt| rt.host.clone());
            baseline_host
                .as_deref()
                .and_then(|h| h.kernel.service_method(service, operation))
                .or_else(|| {
                    named_host
                        .as_deref()
                        .and_then(|h| h.kernel.service_method(service, operation))
                        .filter(spec_accepts_session_id)
                })
                .or_else(|| anchor.kernel.service_method(service, operation))
                .is_some()
        }
    {
        if !conn.is_ready() {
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
    let target_host = request_target_host(conn, method, p);
    if !conn.allowed_on(&target_host, method) {
        if conn.is_owner() && !conn.is_remote_admin_on(&target_host) {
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
            remote_admin = conn.is_remote_admin_on(&target_host),
            "remote protocol call"
        );
    }
    if !has_method(method) {
        return Err(rpc_err(proto::ErrorCode::MethodNotFound, format!("unknown method `{method}`")));
    }
    if !conn.is_ready() && !matches!(method, methods::INITIALIZE | methods::SHUTDOWN) {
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
            if conn.handshake.get() != HandshakeState::Uninitialized {
                return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection already initialized"));
            }
            let ip: proto::InitializeParams = params_req(p).map_err(invalid)?;
            if !proto::compatible(&ip.protocol_version) {
                return Err(proto::RpcError::coded(
                    "unsupported_version",
                    format!(
                        "protocol {} is not supported (server speaks {})",
                        ip.protocol_version,
                        proto::PROTOCOL_VERSION
                    ),
                ));
            }
            let permit = conn
                .cap_gate
                .acquire()
                .await
                .map_err(|_| rpc_err(proto::ErrorCode::InvalidRequest, "connection closed"))?;
            if conn.closed.get() {
                return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection closed"));
            }
            if conn.handshake.get() != HandshakeState::Uninitialized {
                return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection already initialized"));
            }
            struct InitGuard<'a> {
                conn: &'a Conn,
                armed: bool,
            }
            impl Drop for InitGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        self.conn.handshake.set(HandshakeState::Uninitialized);
                    }
                }
            }
            conn.handshake.set(HandshakeState::Initializing);
            let mut guard = InitGuard { conn, armed: true };
            let prev_timeout = conn.timeout.get();
            let prev_approval_timeout = conn.approval_timeout.get();
            conn.timeout.set(Duration::from_millis(
                ip.callback_timeout_ms
                    .unwrap_or(proto::DEFAULT_CALLBACK_TIMEOUT_MS)
                    .clamp(1, proto::MAX_CALLBACK_TIMEOUT_MS),
            ));
            conn.approval_timeout.set(ip.approval_timeout_ms.map(Duration::from_millis));
            let effective_caps = match apply_connection_capabilities(conn, ip.capabilities).await {
                Ok(c) => c,
                Err(e) => {
                    conn.timeout.set(prev_timeout);
                    conn.approval_timeout.set(prev_approval_timeout);
                    return Err(e);
                }
            };
            if conn.closed.get() {
                conn.timeout.set(prev_timeout);
                conn.approval_timeout.set(prev_approval_timeout);
                return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection closed"));
            }
            guard.armed = false;
            conn.handshake.set(HandshakeState::Ready);
            drop(permit);

            let (session_id, session_epoch, session) = if let Ok(rt) = conn.rpc.default_session() {
                let (_, ev_epoch) = rt.host.kernel.event_log().session_identity();
                let snap = mare_shared::authority::act_for(
                    None,
                    call_service(&rt.host, "session", "get", vec![J::String(rt.session_id.clone())]),
                )
                .await
                .ok();
                let sid = snap
                    .as_ref()
                    .and_then(|s| s.get("session_id").and_then(J::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| rt.session_id.clone());
                let epoch = snap
                    .as_ref()
                    .and_then(|s| s.get("session_epoch").and_then(J::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or(ev_epoch);
                (Some(sid), Some(epoch), snap)
            } else {
                (None, None, None)
            };
            let mut methods: Vec<String> =
                protocol_methods().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect();
            methods.extend(super::services::operations(conn));
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities { methods, callbacks: effective_caps },
                session_id,
                session_epoch,
                session,
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::CONNECTION_SET_CAPABILITIES => {
            let sp: proto::SetCapabilitiesParams = params_req(p).map_err(invalid)?;
            let _permit = conn
                .cap_gate
                .acquire()
                .await
                .map_err(|_| rpc_err(proto::ErrorCode::InvalidRequest, "connection closed"))?;
            if conn.closed.get() {
                return Err(rpc_err(proto::ErrorCode::InvalidRequest, "connection closed"));
            }
            let capabilities = apply_connection_capabilities(conn, sp.capabilities.into()).await?;
            Ok(serde_json::to_value(proto::SetCapabilitiesResult { capabilities }).unwrap_or(J::Null))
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
            if matches!(scope, ResolvedRegistrationScope::All) {
                for rt in resolve_registration_targets(conn, &scope)? {
                    if !conn.allowed_on(&rt.host, methods::TOOLS_REGISTER) {
                        return Err(proto::RpcError::coded("denied", "`tools.register` requires remote_admin"));
                    }
                }
            }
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
