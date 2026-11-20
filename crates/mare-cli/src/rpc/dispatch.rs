//! Host → mare requests: one `handle` match over every method (with attachments, prompt
//! dedup and session lookup).

use super::access::{has_method, protocol_methods};
use super::forward_approvals::set_approvals;
use super::forward_ui::forward_ui;
use super::host_tools::{register_tools_batch, unregister_tools};
use super::inbound::inbound_message;
use super::options::{config_describe, options_get, options_set};
use super::*;

fn rpc_err(code: proto::ErrorCode, message: impl Into<String>) -> proto::RpcError {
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
    raw_path: &str,
) -> Result<mare_binding::image::Encoded, proto::RpcError> {
    if !conn.is_owner() {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "peer connections cannot attach image paths; pass inline base64 `data` instead",
        ));
    }
    let unresolved = mare_binding::fs::resolve_path(&conn.host.cwd, raw_path);
    let path = mare_binding::fs::normalize_lexical(&unresolved);
    let policy = check_permissions_read(&conn.host, &path).await?;
    super::fs_rpc::check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)
        .map_err(|(c, m)| proto::RpcError::coded(c, m))?;

    let cwd = conn.host.cwd.clone();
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
    super::fs_rpc::check_policy(policy.as_ref(), "read", &opened, &conn.host.cwd)
        .map_err(|(c, m)| proto::RpcError::coded(c, m))?;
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
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            options_get(host, gp.keys, gp.describe).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            options_set(conn, sp.values).await?;
            Ok(ok())
        }
        methods::CONFIG_DESCRIBE => {
            let dp: proto::ConfigDescribeParams = params(p).map_err(invalid)?;
            config_describe(host, dp.keys).await.map_err(internal)
        }
        methods::STATE_GET => Ok(host.state().await),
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
        methods::SHUTDOWN => {
            conn.cancel_pending(None, "shutdown");
            conn.shutdown_requested.set(true);
            Ok(ok())
        }
        methods::EVENTS_LIST => {
            let _: proto::EmptyParams = params(p).map_err(invalid)?;
            Ok(serde_json::to_value(proto::EventsListResult { data: proto::event_registry::list_events() })
                .unwrap_or(J::Null))
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            let res = handle_events_subscribe(conn, host, ep, activations)?;
            Ok(serde_json::to_value(res).unwrap_or_else(|_| ok()))
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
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
mod tests {
    use super::*;

    #[test]
    fn rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path() {
        if std::env::var_os("MARE_ISOLATED_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rpc::dispatch::tests::rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path",
                ])
                .env("MARE_HOME", home.path())
                .env("MARE_ISOLATED_TEST", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "isolated child test failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            return;
        }

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mare_home = std::path::PathBuf::from(std::env::var_os("MARE_HOME").expect("MARE_HOME must be set"));
        let isolated_sessions = mare_shared::paths::sessions_dir();
        assert!(isolated_sessions.starts_with(&mare_home), "{}", isolated_sessions.display());

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        let ws = mare_home.join("ws");
        let proj_dir = isolated_sessions.join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&proj_dir).unwrap();
        let iso_path = proj_dir.join("2026-01-01T00-00-00_iso.jsonl");
        let iso_id = "isolated-sess-0001";
        std::fs::write(
            &iso_path,
            format!(
                "{}\n{}\n",
                json!({"type": "session", "version": 2, "id": iso_id, "cwd": &ws}),
                json!({"type": "name", "name": "isolated-target"}),
            ),
        )
        .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);

        *crate::session_addr::TEST_SESSIONS_ROOT.lock().unwrap() = Some(isolated_sessions.clone());
        *crate::session_addr::TEST_INDEX_HOOK.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }));

        local.block_on(&rt, async move {
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task =
                tokio::task::spawn_local(super::super::serve::serve(host.clone(), sr, sw, true, async move {
                    let _ = shutdown_rx.await;
                }));

            let resolve_host = host.clone();
            let resolve_task = tokio::task::spawn_local(async move {
                crate::session_addr::resolve_session(&resolve_host, "isolated-target", true, false).await
            });

            // Drive the client from a separate OS thread with bounded timeouts so a blocked
            // single-threaded server LocalSet fails promptly instead of hanging.
            let client_thread = std::thread::spawn(move || {
                let crt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                crt.block_on(async move {
                    let (cr, mut cw) = tokio::io::split(client);
                    let mut cr = tokio::io::BufReader::new(cr);
                    let mut line = String::new();

                    cw.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#)
                        .await
                        .unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                        .await
                        .expect("initialize timeout")
                        .unwrap();

                    entered_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("resolve_session did not enter index work");

                    // While index work is held, options.get must still respond.
                    cw.write_all(br#"{"jsonrpc":"2.0","id":3,"method":"options.get","params":{}}"#).await.unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();

                    line.clear();
                    tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                        .await
                        .expect("options.get blocked while index work was held")
                        .unwrap();
                    let opt_resp: J = serde_json::from_str(&line).unwrap();
                    assert_eq!(opt_resp["id"], 3, "{opt_resp}");
                    assert!(opt_resp["result"].is_object(), "{opt_resp}");

                    // Release index work, then load the isolated session via `session.load`.
                    release_tx.send(()).unwrap();
                    cw.write_all(
                        br#"{"jsonrpc":"2.0","id":2,"method":"session.load","params":{"session_id":"isolated-target"}}"#,
                    )
                    .await
                    .unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();
                    let res_resp: J = loop {
                        line.clear();
                        tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                            .await
                            .expect("session.load did not finish after release")
                            .unwrap();
                        let v: J = serde_json::from_str(&line).unwrap();
                        if v.get("id").is_some() {
                            break v;
                        }
                    };
                    assert_eq!(res_resp["id"], 2, "{res_resp}");
                    assert_eq!(res_resp["result"]["session_id"], iso_id, "{res_resp}");
                });
            });

            // Poll until the client OS thread finishes so the LocalSet drives the server.
            while !client_thread.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            client_thread.join().unwrap();
            assert_eq!(resolve_task.await.unwrap().unwrap(), iso_path.to_string_lossy());
            assert!(isolated_sessions.join(mare_store::index::DB_NAME).is_file());
            let _ = shutdown_tx.send(());
            server_task.await.unwrap();
            host.shutdown().await;
        });

        *crate::session_addr::TEST_INDEX_HOOK.lock().unwrap() = None;
        *crate::session_addr::TEST_SESSIONS_ROOT.lock().unwrap() = None;
    }
}
