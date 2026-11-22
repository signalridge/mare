//! One JSON bridge to the kernel service exports. No provider names belong here.
use tokio_util::sync::CancellationToken;

use crate::session_addr::{SelectorError, resolve_session};

use super::*;

/// A service error on the wire (SPEC 5.8.1): the number follows from the code, `data.code` is
/// the code a Lua caller sees, `data.data` the code's additional data.
pub(super) fn error(error: mare_kernel::ServiceCallError) -> proto::RpcError {
    let wire = proto::RpcError::coded(error.code(), error.public_message());
    match error.data() {
        Some(data) => wire.with_data(data.clone()),
        None => wire,
    }
}

fn failure(kind: &str, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::coded(kind, message)
}

fn caller_owner(conn: &Conn) -> String {
    if conn.is_owner() {
        format!("rpc:owner:{}:{}", conn.id.0, conn.is_remote_admin())
    } else {
        format!("rpc:peer:{}", conn.id.0)
    }
}

/// A contract method is callable by the primary connection. A peer may call it when the
/// contract says `access = "peer_default"`, or when the contract says `access = "peer"` and the
/// session grants the exact operation name; `primary` methods are never grantable to peers.
fn allowed_on(conn: &Conn, host: &Host, service: &str, method: &str, access: &str) -> bool {
    if conn.is_owner() {
        return conn.is_remote_admin_on(host) || !super::access::withheld_for_non_admin_contract(service, method);
    }
    match access {
        "peer_default" => true,
        "peer" => conn.granted_on(host, &format!("{service}.{method}")),
        _ => false,
    }
}

/// May this connection perform contract operation `service.method` on `host`?
pub(super) fn permits_on(conn: &Conn, host: &Host, service: &str, method: &str) -> bool {
    if conn.is_owner() {
        return allowed_on(conn, host, service, method, "owner");
    }
    host.kernel
        .service_method(service, method)
        .is_some_and(|spec| allowed_on(conn, host, service, method, spec.access_name()))
}

/// Connection-level caller access policy registered on `host.kernel` for `ensure_session_ctx`.
pub(super) fn caller_access(conn: &Rc<Conn>, host: &Arc<Host>) -> Option<mare_kernel::CallerAccess> {
    if conn.is_owner() && conn.is_remote_admin() {
        return None;
    }
    let is_peer = !conn.is_owner();
    let conn = Rc::downgrade(conn);
    let host = Arc::downgrade(host);
    Some(mare_kernel::CallerAccess {
        is_peer,
        allows: Rc::new(move |service, method, access| {
            conn.upgrade()
                .zip(host.upgrade())
                .is_some_and(|(conn, host)| allowed_on(&conn, &host, service, method, access))
        }),
    })
}

fn ensure_in_project(
    unrestricted: bool,
    project_cwd: &std::path::Path,
    target_cwd: Option<&std::path::Path>,
    err: impl FnOnce() -> proto::RpcError,
) -> Result<(), proto::RpcError> {
    if unrestricted || target_cwd.is_some_and(|dir| canonical_dir(dir) == project_cwd) { Ok(()) } else { Err(err()) }
}

/// The remote operations this connection may call, as `service.method` names.
pub(super) fn operations(conn: &Conn) -> Vec<String> {
    let host = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
    let mut names = vec![];
    for service in host.kernel.service_exports() {
        let name = service["name"].as_str().unwrap_or_default();
        for (method, spec) in service["methods"].as_object().into_iter().flatten() {
            if allowed_on(conn, &host, name, method, spec["access"].as_str().unwrap_or_default()) {
                names.push(format!("{name}.{method}"));
            }
        }
    }
    names
}

async fn invoke_export_on(
    target: &Arc<Host>,
    ctx_id: u64,
    service: &str,
    method: &str,
    arguments: J,
    confined: bool,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<J, mare_kernel::ServiceCallError> {
    invoke_export_on_with_id(target, ctx_id, service, method, arguments, confined, cancel, None).await
}

#[allow(clippy::too_many_arguments)]
async fn invoke_export_on_with_id(
    target: &Arc<Host>,
    ctx_id: u64,
    service: &str,
    method: &str,
    arguments: J,
    confined: bool,
    cancel: tokio_util::sync::CancellationToken,
    registration_id: Option<String>,
) -> Result<J, mare_kernel::ServiceCallError> {
    let reader = super::tree_hooks::connection_ctx_on(target, ctx_id);
    if !confined {
        return target
            .kernel
            .call_service_export_with_id(ctx_id, reader, service, method, arguments, cancel, registration_id)
            .await;
    }
    let lua = target.lua();
    let host = target.clone();
    let service = service.to_owned();
    let method = method.to_owned();
    let slot: Rc<std::cell::RefCell<Option<Result<J, mare_kernel::ServiceCallError>>>> =
        Rc::new(std::cell::RefCell::new(None));
    let slot_write = slot.clone();
    let call_fn = lua
        .create_async_function(move |_, ()| {
            let host = host.clone();
            let reader = reader.clone();
            let service = service.clone();
            let method = method.clone();
            let arguments = arguments.clone();
            let cancel = cancel.clone();
            let registration_id = registration_id.clone();
            let slot_write = slot_write.clone();
            async move {
                let res = host
                    .kernel
                    .call_service_export_with_id(ctx_id, reader, &service, &method, arguments, cancel, registration_id)
                    .await;
                *slot_write.borrow_mut() = Some(res);
                Ok(())
            }
        })
        .map_err(mare_kernel::ServiceCallError::from)?;
    mare_binding::exec_ctx::run_host_query(lua, &target.cwd, call_fn, mlua::MultiValue::new())
        .await
        .map_err(mare_kernel::ServiceCallError::from)?;
    slot.borrow_mut().take().unwrap_or_else(|| Err(mare_kernel::ServiceCallError::Cancelled))
}

fn canonical_dir(path: &std::path::Path) -> std::path::PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn map_selector_err(may_list: bool, e: anyhow::Error) -> proto::RpcError {
    match e.downcast_ref::<SelectorError>() {
        Some(err) => failure("invalid_arguments", err.for_caller(may_list)),
        None => super::failure(e),
    }
}

fn lookup_session_op_receipt(
    conn: &Conn,
    op: &str,
    req_id: Option<&str>,
    fp: &J,
) -> Result<Option<(String, J)>, proto::RpcError> {
    let Some(rid) = req_id else {
        return Ok(None);
    };
    let receipt = conn.rpc.session_op_receipts.borrow().get(&(op.to_owned(), rid.to_owned())).cloned();
    let Some((prev_fp, prev_sid, prev_snap)) = receipt else {
        return Ok(None);
    };
    if &prev_fp != fp {
        return Err(failure("request_id_conflict", "request_id was reused with different parameters"));
    }
    Ok(Some((prev_sid, prev_snap)))
}

fn store_session_op_receipt(conn: &Conn, op: &str, req_id: Option<String>, fp: J, sid: &str, snap: &J) {
    if let Some(rid) = req_id {
        conn.rpc.session_op_receipts.borrow_mut().insert((op.to_owned(), rid), (fp, sid.to_owned(), snap.clone()));
    }
}

async fn replay_session_op_receipt(
    conn: &Rc<Conn>,
    op: &str,
    req_id: Option<&str>,
    fp: &J,
    subscribe: Option<bool>,
) -> Result<Option<J>, proto::RpcError> {
    let Some((prev_sid, prev_snap)) = lookup_session_op_receipt(conn, op, req_id, fp)? else {
        return Ok(None);
    };
    if let Ok(rt) = conn.rpc.manager.session(&prev_sid)
        && prev_snap.get("session_epoch").and_then(J::as_str)
            == Some(rt.host.kernel.event_log().session_identity().1.as_str())
    {
        return finish_opened_session_with_snap(conn, &rt, true, subscribe, Some(prev_snap)).await.map(Some);
    }
    Ok(Some(prev_snap))
}

fn stamp_loaded_epoch(conn: &Conn, obj: &mut serde_json::Map<String, J>, row_sid: &str) {
    if let Ok(rt) = conn.rpc.manager.session(row_sid) {
        obj.insert("loaded".into(), J::Bool(true));
        obj.insert("session_epoch".into(), J::String(rt.host.kernel.event_log().session_identity().1));
    } else {
        obj.insert("loaded".into(), J::Bool(false));
        obj.remove("session_epoch");
    }
}

async fn finish_opened_session_with_snap(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    make_default: bool,
    subscribe: Option<bool>,
    existing_snap: Option<J>,
) -> Result<J, proto::RpcError> {
    if subscribe == Some(false) {
        conn.suppressed_subscriptions.borrow_mut().insert(rt.session_id.clone());
    } else if subscribe == Some(true) {
        conn.suppressed_subscriptions.borrow_mut().remove(&rt.session_id);
    }
    conn.rpc.on_session_opened(rt, Some(conn), make_default).await;
    match existing_snap {
        Some(snap) => Ok(snap),
        None => call_service(&rt.host, "session", "get", vec![J::String(rt.session_id.clone())])
            .await
            .map_err(super::failure),
    }
}

async fn finish_opened_session(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    make_default: bool,
    subscribe: Option<bool>,
) -> Result<J, proto::RpcError> {
    finish_opened_session_with_snap(conn, rt, make_default, subscribe, None).await
}

async fn call_session_lifecycle(
    conn: &Rc<Conn>,
    anchor: &Arc<Host>,
    method: &str,
    arguments: &J,
) -> Result<J, proto::RpcError> {
    let invalid = |message: &str| failure("invalid_arguments", message);
    let obj = arguments.as_object().ok_or_else(|| invalid("arguments must be an object"))?;
    let opt_str = |k: &str| -> Result<Option<String>, proto::RpcError> {
        match obj.get(k) {
            Some(v) => v.as_str().map(|s| Some(s.to_owned())).ok_or_else(|| invalid(&format!("{k} must be a string"))),
            None => Ok(None),
        }
    };
    let req_id = match obj.get("request_id") {
        Some(v) => match v.as_str() {
            Some(s) if !s.is_empty() => Some(s.to_owned()),
            _ => return Err(invalid("request_id must be a non-empty string")),
        },
        None => None,
    };
    let subscribe = match obj.get("subscribe") {
        Some(v) => Some(v.as_bool().ok_or_else(|| invalid("subscribe must be a boolean"))?),
        None => None,
    };
    let may_list = permits_on(conn, anchor, "session", "list");
    let unrestricted = permits_on(conn, anchor, "session", "update");
    let project_cwd = canonical_dir(&conn.rpc.base_opts.borrow().cwd);
    if let Some(spec) = anchor.kernel.service_method("session", method) {
        let mut shaped = arguments.clone();
        mare_shared::schema::shape_empty(&mut shaped, &spec.wire_params());
        let schema =
            mare_shared::schema::Schema::compile_contract(spec.wire_params()).map_err(|e| failure("internal", e))?;
        schema.validate(&shaped).map_err(|e| invalid(&e))?;
    }
    match method {
        "create" => {
            let cwd = opt_str("cwd")?;
            let name = opt_str("name")?;
            let fp = json!({ "cwd": cwd, "name": name });
            if let Some(prev_snap) =
                replay_session_op_receipt(conn, "create", req_id.as_deref(), &fp, subscribe).await?
            {
                return Ok(prev_snap);
            }
            if let Some(ref raw_cwd) = cwd {
                if raw_cwd.trim().is_empty() {
                    return Err(invalid("cwd must not be empty"));
                }
                let path = std::path::PathBuf::from(raw_cwd);
                let resolved = if path.is_absolute() { path } else { project_cwd.join(path) };
                ensure_in_project(unrestricted, &project_cwd, Some(&resolved), || {
                    failure("denied", "restricted callers cannot create sessions outside the current project")
                })?;
            }
            let mut opts = conn.rpc.clone_clean_session_opts(cwd.as_deref(), None)?;
            if let Some(args) = opts.args.as_object_mut()
                && let Some(ref n) = name
            {
                args.insert("name".into(), J::String(n.clone()));
            }
            let rt = conn.rpc.manager.create_session(opts).await.map_err(session_error_to_rpc)?;
            let defaults = conn.rpc.runtime_defaults.borrow().clone();
            if let Some(model) = defaults.model
                && let Err(e) = call_service(&rt.host, "llm", "set_model", vec![model, json!({ "save": false })]).await
            {
                tracing::warn!("applying runtime default model to new session `{}` failed: {e}", rt.session_id);
            }
            if let Some(effort) = defaults.effort
                && let Err(e) =
                    call_service(&rt.host, "llm", "set_effort", vec![effort, json!({ "save": false })]).await
            {
                tracing::warn!("applying runtime default effort to new session `{}` failed: {e}", rt.session_id);
            }
            let snap_pre = call_service(&rt.host, "session", "get", vec![J::String(rt.session_id.clone())])
                .await
                .map_err(super::failure)?;
            if rt.host.kernel.event_log().session_tail().1 == 0 {
                let mut payload = json!({ "id": rt.session_id, "reason": "new" });
                if let Some(path) = snap_pre.get("path").and_then(J::as_str)
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("path".into(), J::String(path.to_owned()));
                }
                let _ = rt.host.kernel.event_log().admit_json("session/changed", payload).await;
            }
            let snap = finish_opened_session_with_snap(conn, &rt, true, subscribe, Some(snap_pre)).await?;
            store_session_op_receipt(conn, "create", req_id, fp, &rt.session_id, &snap);
            Ok(snap)
        }
        "load" => {
            let sid = opt_str("session_id")?;
            let path_arg = opt_str("path")?;
            let (selector, by_path) = match (sid, path_arg) {
                (Some(s), None) => (s, false),
                (None, Some(p)) => {
                    if !conn.is_owner() {
                        return Err(invalid("only the primary connection may load a session by path"));
                    }
                    (p, true)
                }
                (Some(_), Some(_)) => {
                    return Err(invalid("pass either `session_id` or `path`, not both"));
                }
                (None, None) => {
                    return Err(invalid("`session_id` or `path` is required"));
                }
            };
            if !by_path && let Ok(rt) = conn.rpc.manager.session(&selector) {
                ensure_in_project(unrestricted, &project_cwd, Some(&rt.host.cwd), || {
                    invalid(&format!("no session matches `{selector}`"))
                })?;
                return finish_opened_session(conn, &rt, true, subscribe).await;
            }
            let resolved_path = resolve_session(anchor, &selector, conn.is_owner(), false)
                .await
                .map_err(|e| map_selector_err(may_list, e))?;
            let header = mare_store::read_header(std::path::Path::new(&resolved_path));
            let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(std::path::Path::new);
            ensure_in_project(unrestricted, &project_cwd, header_cwd, || {
                invalid(&format!("no session matches `{selector}`"))
            })?;
            let header_sid = header.as_ref().and_then(|v| v.get("id")).and_then(J::as_str).map(str::to_owned);
            if let Some(ref existing_id) = header_sid
                && let Ok(rt) = conn.rpc.manager.session(existing_id)
            {
                ensure_in_project(unrestricted, &project_cwd, Some(&rt.host.cwd), || {
                    invalid(&format!("no session matches `{selector}`"))
                })?;
                return finish_opened_session(conn, &rt, true, subscribe).await;
            }
            let mut opts = conn.rpc.clone_clean_session_opts(None, Some(false))?;
            if let Some(args) = opts.args.as_object_mut() {
                args.insert("resume".into(), J::String(resolved_path));
            }
            let pre_sid = header_sid.clone();
            type PreparedLoadHost = Rc<std::cell::RefCell<Option<(String, Arc<Host>)>>>;
            let prepared: PreparedLoadHost = Rc::new(std::cell::RefCell::new(None));
            let load_res = conn
                .rpc
                .manager
                .load_session_with_before_ready(header_sid.as_deref(), opts, {
                    let conn = Rc::clone(conn);
                    let prepared = Rc::clone(&prepared);
                    move |host| async move {
                        if !conn.is_owner() || !conn.is_ready() || conn.closed.get() {
                            return;
                        }
                        let Ok(_permit) = conn.cap_gate.acquire().await else {
                            return;
                        };
                        if !conn.is_ready() || conn.closed.get() {
                            return;
                        }
                        let caps = conn.caps.borrow().clone();
                        let sid = pre_sid.or_else(|| host.kernel.event_log().session_identity().0).unwrap_or_default();
                        if !sid.is_empty() {
                            *prepared.borrow_mut() = Some((sid.clone(), Arc::clone(&host)));
                            let _ = super::apply_capabilities_on_session(&conn, &sid, &host, &caps).await;
                        }
                    }
                })
                .await;
            let rt = match load_res {
                Ok(rt) => rt,
                Err(err) => {
                    if let Some((sid, failed_host)) = prepared.borrow_mut().take() {
                        conn.remove_session_ctx_if_host(&sid, &failed_host);
                    }
                    return Err(session_error_to_rpc(err));
                }
            };
            if let Some(err) = crate::headless::resume_error(&rt.host).await {
                let _ = conn.rpc.manager.close_session(&rt.session_id).await;
                conn.rpc.on_session_closed(&rt.session_id);
                let code = if err.contains("cancelled") { "cancelled" } else { "invalid_arguments" };
                return Err(failure(code, err));
            }
            finish_opened_session(conn, &rt, true, subscribe).await
        }
        "fork" => {
            let sid = opt_str("session_id")?.ok_or_else(|| invalid("session_id is required"))?;
            let expected_epoch = opt_str("expected_epoch")?;
            if let Some(ref exp) = expected_epoch
                && exp.trim().is_empty()
            {
                return Err(invalid("expected_epoch must not be empty"));
            }
            let before_item_id = opt_str("before_item_id")?;
            let name = opt_str("name")?;
            let fp = json!({
                "session_id": sid,
                "before_item_id": before_item_id,
                "name": name,
            });
            if let Some(prev_snap) = replay_session_op_receipt(conn, "fork", req_id.as_deref(), &fp, subscribe).await? {
                return Ok(prev_snap);
            }
            let source_rt = match find_session_runtime(conn, &sid).await {
                Ok(rt) => {
                    ensure_in_project(unrestricted, &project_cwd, Some(&rt.host.cwd), || {
                        failure("unknown_session", format!("no session matches `{sid}`"))
                    })?;
                    Some(rt)
                }
                Err(_) => None,
            };
            if let Some(ref exp) = expected_epoch {
                let Some(ref rt) = source_rt else {
                    return Err(failure("stale_session", "the session changed since expected_epoch was obtained"));
                };
                let identity = SessionIdentity::current_for_runtime(rt).await;
                if identity.session_epoch != *exp {
                    return Err(failure("stale_session", "the session changed since expected_epoch was obtained"));
                }
            }
            let mut opts = conn.rpc.clone_clean_session_opts(None, Some(false))?;
            if let Some(args) = opts.args.as_object_mut() {
                args.insert("fork_session".into(), J::Bool(true));
                if let Some(ref entry) = before_item_id {
                    args.insert("fork_before_entry".into(), J::String(entry.clone()));
                }
                if let Some(ref n) = name {
                    args.insert("name".into(), J::String(n.clone()));
                }
            }
            let rt = match source_rt {
                Some(source_rt) => {
                    conn.rpc.manager.fork_session(&source_rt.session_id, opts).await.map_err(session_error_to_rpc)?
                }
                None => {
                    let resolved_path = resolve_session(anchor, &sid, conn.is_owner(), false)
                        .await
                        .map_err(|e| map_selector_err(may_list, e))?;
                    let header = mare_store::read_header(std::path::Path::new(&resolved_path));
                    let header_cwd =
                        header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(std::path::Path::new);
                    ensure_in_project(unrestricted, &project_cwd, header_cwd, || {
                        failure("unknown_session", format!("no session matches `{sid}`"))
                    })?;
                    if let Some(args) = opts.args.as_object_mut() {
                        args.insert("resume".into(), J::String(resolved_path));
                    }
                    conn.rpc.manager.create_session(opts).await.map_err(session_error_to_rpc)?
                }
            };
            if let Some(err) = crate::headless::resume_error(&rt.host).await {
                let _ = conn.rpc.manager.close_session(&rt.session_id).await;
                conn.rpc.on_session_closed(&rt.session_id);
                let code = if err.contains("entry is absent") { "session.unknown_entry" } else { "invalid_arguments" };
                return Err(failure(code, err));
            }
            let snap = finish_opened_session(conn, &rt, true, subscribe).await?;
            store_session_op_receipt(conn, "fork", req_id, fp, &rt.session_id, &snap);
            Ok(snap)
        }
        "close" => {
            let sid = opt_str("session_id")?.ok_or_else(|| invalid("session_id is required"))?;
            if sid.trim().is_empty() {
                return Err(invalid("session_id must not be empty"));
            }
            let expected_epoch = opt_str("expected_epoch")?;
            if let Some(ref exp) = expected_epoch {
                if exp.trim().is_empty() {
                    return Err(invalid("expected_epoch must not be empty"));
                }
                match require_session_target(conn, &sid, Some(exp)).await {
                    Ok(_) => {}
                    Err(e) if e.error_code() == Some("unknown_session") => {
                        return Err(failure("stale_session", "the session changed since expected_epoch was obtained"));
                    }
                    Err(e) => return Err(e),
                }
            }
            let _report = conn.rpc.manager.close_session(&sid).await.map_err(session_error_to_rpc)?;
            conn.rpc.on_session_closed(&sid);
            Ok(json!({}))
        }
        _ => unreachable!(),
    }
}

async fn rollback_installed(installed: &[(String, Arc<Host>, u64)], id: &str) {
    for (_, prev_host, prev_ctx) in installed {
        let _ = prev_host.kernel.release_registration(*prev_ctx, id).await;
    }
}

/// Call one contract method for a JSON caller.
pub(super) async fn call(conn: &Rc<Conn>, service: &str, method: &str, mut arguments: J) -> Result<J, proto::RpcError> {
    let invalid = |message: &str| failure("invalid_arguments", message);
    let anchor = conn.rpc.ensure_live_anchor_host().await?;
    let obj = arguments.as_object();
    let named_rt = obj
        .and_then(|o| o.get("session_id"))
        .and_then(J::as_str)
        .filter(|s| !s.trim().is_empty())
        .and_then(|sid| conn.rpc.manager.session(sid).ok());
    let baseline_target = (service == "baseline" && method == "read")
        .then(|| obj.and_then(|o| o.get("baseline_id")).and_then(J::as_str).and_then(|id| conn.baseline_host(id)))
        .flatten();
    let spec = baseline_target
        .as_ref()
        .and_then(|(host, _)| host.kernel.service_method(service, method))
        .or_else(|| {
            named_rt
                .as_ref()
                .and_then(|rt| rt.host.kernel.service_method(service, method))
                .filter(spec_accepts_session_id)
        })
        .or_else(|| anchor.kernel.service_method(service, method))
        .ok_or_else(|| failure("method_not_found", format!("unknown method `{service}.{method}`")))?;
    let session_rt = spec_accepts_session_id(&spec).then(|| named_rt.clone()).flatten();
    if service == "session"
        && conn.rpc.attached_host.is_none()
        && let Some(ref srt) = session_rt
    {
        let project_cwd = canonical_dir(&conn.rpc.base_opts.borrow().cwd);
        ensure_in_project(permits_on(conn, &srt.host, "session", "update"), &project_cwd, Some(&srt.host.cwd), || {
            failure("unknown_session", format!("unknown session: {}", srt.session_id))
        })?;
    }
    let workspace_rt = if spec.scope == mare_kernel::contracts::Scope::Workspace {
        obj.and_then(|o| o.get("cwd")).and_then(J::as_str).and_then(|cwd| resolve_workspace_host(conn, cwd).ok())
    } else {
        None
    };
    let default_rt =
        if named_rt.is_none() && !(service == "session" && matches!(method, "archive" | "unarchive" | "delete")) {
            conn.rpc.default_session().ok()
        } else {
            None
        };
    let perm_host = baseline_target
        .as_ref()
        .map(|(host, _)| host)
        .or_else(|| workspace_rt.as_ref().or(session_rt.as_ref()).or(default_rt.as_ref()).map(|r| &r.host))
        .unwrap_or(&anchor);
    if !allowed_on(conn, perm_host, service, method, spec.access_name()) {
        if conn.is_remote_transport() {
            tracing::warn!(
                target: "mare::web_audit",
                conn_id = conn.id.0,
                operation = %format!("{service}.{method}"),
                remote_admin = conn.is_remote_admin_on(perm_host),
                "remote service call denied"
            );
        }
        let msg = if conn.is_owner() && !conn.is_remote_admin_on(perm_host) {
            format!("`{service}.{method}` requires remote_admin")
        } else {
            format!("`{service}.{method}` is not allowed on this connection")
        };
        return Err(failure("denied", msg));
    }
    if conn.is_remote_transport() && spec.access_name() == "primary" {
        tracing::info!(
            target: "mare::web_audit",
            conn_id = conn.id.0,
            operation = %format!("{service}.{method}"),
            remote_admin = conn.is_remote_admin_on(perm_host),
            "remote primary service call"
        );
    }
    if service == "session"
        && matches!(method, "create" | "load" | "fork" | "close")
        && conn.rpc.attached_host.is_none()
        && anchor.kernel.service_provider("session").is_some_and(|(_, origin)| origin == mare_kernel::Origin::Builtin)
    {
        return call_session_lifecycle(conn, &anchor, method, &arguments).await;
    }
    if spec.supports_registration_scope() {
        let _reg_permit = conn.reg_gate.acquire().await.map_err(|_| failure("internal", "registration gate closed"))?;
        let obj_mut = arguments.as_object_mut().ok_or_else(|| invalid("arguments must be an object"))?;
        let scope = match obj_mut.remove("scope") {
            Some(J::Null) | None => None,
            Some(v) => {
                Some(serde_json::from_value::<proto::RegistrationScopeKind>(v).map_err(|e| invalid(&e.to_string()))?)
            }
        };
        let session_id = match obj_mut.remove("session_id") {
            Some(J::Null) | None => None,
            Some(J::String(s)) => {
                if s.trim().is_empty() {
                    return Err(invalid("session_id must not be empty"));
                }
                Some(s)
            }
            Some(_) => return Err(invalid("session_id must be a string")),
        };
        let resolved_scope = validate_registration_scope(conn, scope, session_id.as_deref()).await?;
        let mut targets = resolve_registration_targets(conn, &resolved_scope)?;
        targets.sort_by(|a, b| a.session_id.cmp(&b.session_id));

        let check_host = targets.first().map(|rt| &rt.host).unwrap_or(&anchor);
        let callback_names =
            check_host.kernel.validate_export_call(service, method, arguments.clone()).map_err(error)?;
        if !callback_names.is_empty() && !conn.caps.borrow().callbacks {
            return Err(error(mare_kernel::ServiceCallError::coded(
                "unsupported",
                "this connection does not answer callback.call",
            )));
        }

        let seq = conn.next_id.get();
        conn.next_id.set(seq + 1);
        let logical_id = format!("rpc-reg-{}-{seq}", conn.id.0);

        let cancel = request_cancel();
        if cancel.is_cancelled() {
            return Err(error(mare_kernel::ServiceCallError::Cancelled));
        }
        let mut installed: Vec<(String, Arc<Host>, u64)> = Vec::with_capacity(targets.len());
        for rt in &targets {
            let target_spec = rt
                .host
                .kernel
                .service_method(service, method)
                .ok_or_else(|| failure("method_not_found", format!("unknown method `{service}.{method}`")))?;
            if !allowed_on(conn, &rt.host, service, method, target_spec.access_name()) {
                let msg = if conn.is_owner() && !conn.is_remote_admin_on(&rt.host) {
                    format!("`{service}.{method}` requires remote_admin")
                } else {
                    format!("`{service}.{method}` is not allowed on this connection")
                };
                rollback_installed(&installed, &logical_id).await;
                return Err(failure("denied", msg));
            }
            let ctx_id = match conn.ensure_session_ctx(&rt.session_id, &rt.host).await {
                Ok(id) => id,
                Err(err) => {
                    rollback_installed(&installed, &logical_id).await;
                    return Err(err);
                }
            };
            let res = CALL_SESSION
                .scope(
                    rt.session_id.clone(),
                    CALL_CONN.scope(
                        Rc::downgrade(conn),
                        invoke_export_on_with_id(
                            &rt.host,
                            ctx_id,
                            service,
                            method,
                            arguments.clone(),
                            target_spec.confined,
                            cancel.clone(),
                            Some(logical_id.clone()),
                        ),
                    ),
                )
                .await;
            if let Err(err) = res {
                rollback_installed(&installed, &logical_id).await;
                return Err(error(err));
            }
            installed.push((rt.session_id.clone(), rt.host.clone(), ctx_id));
        }

        if conn.closed.get() {
            rollback_installed(&installed, &logical_id).await;
            return Err(error(mare_kernel::ServiceCallError::CallbackDisconnected));
        }

        if service == "llm"
            && method == "register_provider"
            && arguments.get("replace") == Some(&J::Bool(true))
            && let Some(pname) = arguments.get("provider").and_then(J::as_str)
        {
            let installed_sids: std::collections::BTreeSet<String> =
                installed.iter().map(|(sid, _, _)| sid.clone()).collect();
            let superseded: Vec<(String, bool)> = {
                let globals = conn.global_registrations.borrow();
                globals
                    .by_id
                    .iter()
                    .filter_map(|(gid, rec)| match &rec.kind {
                        GlobalRegistrationKind::Contract {
                            service: s, method: m, validated_arguments: args, ..
                        } if s == "llm"
                            && m == "register_provider"
                            && args.get("provider").and_then(J::as_str) == Some(pname) =>
                        {
                            let fully_replaced =
                                matches!(resolved_scope, ResolvedRegistrationScope::All) || rec.scope == resolved_scope;
                            Some((gid.clone(), fully_replaced))
                        }
                        _ => None,
                    })
                    .collect()
            };
            for (old_id, fully_replaced) in superseded {
                if fully_replaced {
                    for (host, cid) in conn.all_host_ctxs() {
                        let _ = host.kernel.release_registration(cid, &old_id).await;
                    }
                    conn.global_registrations.borrow_mut().remove(&old_id);
                } else {
                    for (_, host, cid) in &installed {
                        let _ = host.kernel.release_registration(*cid, &old_id).await;
                    }
                    if let Some(rec) = conn.global_registrations.borrow_mut().by_id.get_mut(&old_id) {
                        for sid in &installed_sids {
                            rec.active_session_instances.remove(sid);
                        }
                    }
                }
            }
        }

        let active_session_instances = installed.into_iter().map(|(sid, _, _)| sid).collect();
        conn.global_registrations.borrow_mut().insert(
            logical_id.clone(),
            GlobalRegistrationRecord {
                kind: GlobalRegistrationKind::Contract {
                    service: service.to_owned(),
                    method: method.to_owned(),
                    validated_arguments: arguments,
                    callback_names,
                },
                scope: resolved_scope,
                active_session_instances,
            },
        );
        return Ok(json!({ "registration_id": logical_id }));
    }
    let owner = caller_owner(conn);
    mare_shared::txn_scope::scope_caller_owner(Some(owner), async move {
        let object = arguments.as_object_mut().ok_or_else(|| invalid("arguments must be an object"))?;
        match spec.scope {
            mare_kernel::contracts::Scope::Host => {
                let expected_epoch = if service == "session" && matches!(method, "rewind" | "snapshot") {
                    match object.remove("expected_epoch") {
                        Some(J::String(s)) if !s.trim().is_empty() => Some(s),
                        Some(_) => return Err(invalid("expected_epoch must be a non-empty string")),
                        None => None,
                    }
                } else {
                    None
                };
                let resolved_target = if let Some(ref exp) = expected_epoch {
                    let named_sid = object.get("session_id").and_then(J::as_str);
                    if let Some(sid) = named_sid
                        && sid.trim().is_empty()
                    {
                        return Err(invalid("session_id must not be empty"));
                    }
                    match resolve_session_target(conn, named_sid, Some(exp)).await {
                        Ok(target) => Some(target),
                        Err(e) if e.error_code() == Some("unknown_session") && named_sid.is_some() => {
                            return Err(failure(
                                "stale_session",
                                "the session changed since expected_epoch was obtained",
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };
                let cancel =
                    if service == "session" && matches!(method, "create" | "load" | "fork" | "close" | "rewind") {
                        let req = request_cancel();
                        if req.is_cancelled() {
                            return Err(error(mare_kernel::ServiceCallError::Cancelled));
                        }
                        // Committed session switches cannot roll back once started; report the committed outcome (M8-CG #1).
                        tokio_util::sync::CancellationToken::new()
                    } else {
                        request_cancel()
                    };
                let default_rt = (service == "session" && method == "rewind" && named_rt.is_none())
                    .then(|| conn.rpc.default_session().ok())
                    .flatten();
                let resolved_rt = resolved_target.as_ref().map(|(rt, _)| rt);
                let target_host = if service == "session" && matches!(method, "archive" | "unarchive" | "delete") {
                    &anchor
                } else {
                    baseline_target
                        .as_ref()
                        .map(|(host, _)| host)
                        .or_else(|| {
                            ((service == "session" && matches!(method, "get" | "rewind" | "snapshot"))
                                || (service == "hooks" && method == "subscribe"))
                                .then(|| resolved_rt.or(named_rt.as_ref()).or(default_rt.as_ref()))
                                .flatten()
                                .or(session_rt.as_ref())
                                .map(|rt| &rt.host)
                        })
                        .unwrap_or(&anchor)
                };
                let sid = resolved_rt
                    .or(named_rt.as_ref())
                    .or(default_rt.as_ref())
                    .or(session_rt.as_ref())
                    .map(|rt| rt.session_id.clone())
                    .or_else(|| conn.rpc.default_session_id.borrow().clone())
                    .or_else(|| conn.rpc.active_sessions().into_iter().next().map(|rt| rt.session_id.clone()))
                    .unwrap_or_default();
                let ctx_id = match baseline_target.as_ref() {
                    Some((_, ctx_id)) => *ctx_id,
                    None => conn.ensure_session_ctx(&sid, target_host).await?,
                };
                if let Some(ref exp) = expected_epoch {
                    let live_matches = match resolved_rt {
                        Some(rt) => find_session_runtime(conn, &rt.session_id)
                            .await
                            .is_ok_and(|cur| Arc::ptr_eq(&cur.host, target_host)),
                        None => true,
                    };
                    let cur_epoch = target_host.kernel.event_log().session_identity().1;
                    if !live_matches || cur_epoch != *exp {
                        return Err(failure("stale_session", "the session changed since expected_epoch was obtained"));
                    }
                }
                let call = invoke_export_on(target_host, ctx_id, service, method, arguments, spec.confined, cancel);
                let mut out = CALL_CONN
                    .scope(Rc::downgrade(conn), async {
                        if service == "session" && method == "list" && conn.rpc.attached_host.is_none() {
                            let loaded_entries = conn
                                .rpc
                                .active_sessions()
                                .into_iter()
                                .map(|rt| mare_host::LoadedSessionEntry {
                                    session_id: rt.session_id.clone(),
                                    session_epoch: Some(rt.host.kernel.event_log().session_identity().1),
                                })
                                .collect();
                            mare_host::scope_loaded_sessions(loaded_entries, call).await
                        } else {
                            call.await
                        }
                    })
                    .await
                    .map_err(error)?;
                if service == "session"
                    && method == "get"
                    && conn.rpc.attached_host.is_none()
                    && let Some(obj) = out.as_object_mut()
                    && let Some(row_sid) = obj.get("session_id").and_then(J::as_str).map(str::to_owned)
                {
                    stamp_loaded_epoch(conn, obj, &row_sid);
                }
                if service == "session"
                    && method == "list"
                    && conn.rpc.attached_host.is_none()
                    && let Some(rows) = out.get_mut("data").and_then(J::as_array_mut)
                {
                    for row in rows.iter_mut() {
                        if let Some(obj) = row.as_object_mut()
                            && let Some(row_sid) = obj.get("session_id").and_then(J::as_str).map(str::to_owned)
                        {
                            stamp_loaded_epoch(conn, obj, &row_sid);
                        }
                    }
                }
                if conn.rpc.attached_host.is_some()
                    && service == "session"
                    && matches!(method, "create" | "load" | "fork")
                    && let (Some(new_sid), _) = target_host.kernel.event_log().session_identity()
                {
                    *conn.rpc.default_session_id.borrow_mut() = Some(new_sid);
                }
                Ok(out)
            }
            mare_kernel::contracts::Scope::Workspace => {
                let cwd = object
                    .remove("cwd")
                    .as_ref()
                    .and_then(J::as_str)
                    .ok_or_else(|| invalid("cwd is required"))?
                    .to_owned();
                let rt = resolve_workspace_host(conn, &cwd)?;
                let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
                CALL_CONN
                    .scope(
                        Rc::downgrade(conn),
                        invoke_export_on(&rt.host, ctx_id, service, method, arguments, spec.confined, request_cancel()),
                    )
                    .await
                    .map_err(error)
            }
            mare_kernel::contracts::Scope::Session => {
                // There is no current session on the wire: the caller names it. The call is bound to
                // that session instance `(id, session_epoch)` and holds it: no switch starts until
                // the call ends, so it never acts on or reports another session.
                if object.contains_key("expected_session") {
                    return Err(invalid("unknown field `expected_session`; use `session_id` and `expected_epoch`"));
                }
                let named = object
                    .remove("session_id")
                    .as_ref()
                    .and_then(J::as_str)
                    .ok_or_else(|| invalid("session_id is required"))?
                    .to_owned();
                let expected_epoch = match object.remove("expected_epoch") {
                    Some(J::String(s)) if !s.trim().is_empty() => Some(s),
                    Some(_) => return Err(invalid("expected_epoch must be a non-empty string")),
                    None => None,
                };
                let (rt, instance) = {
                    let cancel_tok = conn.rpc.manager.session(&named).ok().map(|rt| rt.host.session_cancel_token());
                    mare_shared::cancel::or_cancel_both(
                        require_session_target(conn, &named, expected_epoch.as_deref()),
                        &request_cancel(),
                        cancel_tok.as_ref(),
                    )
                    .await
                    .map_err(|_| failure("cancelled", "connection closed"))??
                };
                if service == "agent" {
                    if matches!(method, "prompt" | "continue") {
                        if conn.is_owner() && rt.host.kernel.service_method("agent", "cancel").is_none() {
                            return Err(failure("unsupported", "agent does not support turn-scoped cancellation"));
                        }
                        if conn.output_lost.get() {
                            return Err(proto::RpcError::core(proto::ErrorCode::Internal, "RPC output disconnected"));
                        }
                        if let Some(err) = mare_shared::cancel::or_cancel_both(
                            crate::headless::resume_error(&rt.host),
                            &request_cancel(),
                            Some(&rt.host.session_cancel_token()),
                        )
                        .await
                        .map_err(|_| failure("cancelled", "connection closed"))?
                        {
                            return Err(failure(
                                "unavailable",
                                format!("startup blocked: {err} — session.create or session.load can fix it"),
                            ));
                        }
                        if let Some(schema) = object.get("output_schema").filter(|s| !s.is_null()) {
                            mare_shared::schema::OutputSchema::compile(schema.clone())
                                .map_err(|e| anyhow::anyhow!("{e}"))
                                .and_then(|_| {
                                    mare_shared::lua::json_to_lua_lossless(rt.host.lua(), schema)
                                        .map_err(|e| anyhow::anyhow!("{e}"))
                                })
                                .map_err(|e| invalid(&format!("invalid output_schema: {e}")))?;
                        }
                    }
                    if matches!(method, "prompt" | "steer" | "update_queued")
                        && let Some(J::Array(parts)) = object.get_mut("input")
                    {
                        for part in parts.iter_mut() {
                            let Some(part_obj) = part.as_object_mut() else { continue };
                            if part_obj.get("type").and_then(J::as_str) == Some("image")
                                && part_obj.get("data").and_then(J::as_str).is_none_or(str::is_empty)
                                && let Some(path) = part_obj.get("path").and_then(J::as_str).map(str::to_owned)
                            {
                                if !conn.is_owner() {
                                    return Err(invalid(
                                        "peer connections cannot attach image paths; pass inline base64 `data` instead",
                                    ));
                                }
                                let encoded = super::dispatch::read_policy_image(conn, &rt.host, &path).await?;
                                part_obj.insert("mime".into(), J::String(encoded.mime.to_string()));
                                part_obj.insert("data".into(), J::String(encoded.data));
                                part_obj.remove("path");
                            }
                        }
                    }
                    if matches!(method, "prompt" | "steer") {
                        if !conn.is_owner() {
                            object.insert("source".into(), J::String("peer".into()));
                        } else if object.get("source").is_none_or(J::is_null) {
                            object.insert("source".into(), J::String("rpc".into()));
                        }
                    }
                }
                let allow_poisoned = rt.host.kernel.allows_when_poisoned(service, method);
                let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
                // Re-verify session identity after async admission / image reads, then hold the session.
                if conn.rpc.attached_host.is_none()
                    && !find_session_runtime(conn, &named).await.is_ok_and(|cur| Arc::ptr_eq(&cur.host, &rt.host))
                {
                    return Err(failure(
                        "stale_session",
                        format!("session `{named}` changed before `{service}.{method}` ran"),
                    ));
                }
                let hold = SessionHold::take_on(&rt.host, allow_poisoned)?;
                let before = (instance.id, instance.session_epoch);
                let cur = open_session(&rt.host).await;
                if cur.as_ref() != Some(&before) || rt.host.session_cancel_token().is_cancelled() {
                    drop(hold);
                    return Err(failure(
                        "stale_session",
                        format!("session `{named}` changed before `{service}.{method}` ran"),
                    ));
                }
                let session_cancel = rt.host.session_cancel_token();
                let call =
                    invoke_export_on(&rt.host, ctx_id, service, method, arguments, spec.confined, request_cancel());
                let scoped = CALL_SESSION.scope(named.clone(), CALL_CONN.scope(Rc::downgrade(conn), call));
                let value = match mare_shared::cancel::OrCancelExt::or_cancel(scoped, &session_cancel).await {
                    Ok(res) => res.map_err(error),
                    Err(_) => Err(failure("cancelled", format!("`{service}.{method}` cancelled"))),
                };
                let after = open_session(&rt.host).await;
                drop(hold);
                let value = value?;
                if after.as_ref() != Some(&before) {
                    return Err(failure(
                        "stale_session",
                        format!("session `{named}` changed while `{service}.{method}` ran"),
                    ));
                }
                if service == "agent"
                    && method == "cancel"
                    && value.get("turn_id").and_then(J::as_str).is_some()
                    && value.get("duplicate").and_then(J::as_bool) != Some(true)
                {
                    conn.cancel_pending_for_session(Some(methods::APPROVAL_REQUEST), &rt.session_id, "turn cancelled");
                    conn.cancel_pending_for_session(Some(methods::MCP_ELICITATION), &rt.session_id, "turn cancelled");
                }
                if service == "ui"
                    && method == "set_keymap"
                    && let Some(reg_id) = value.get("registration_id").and_then(J::as_str)
                {
                    conn.ui_keymap_regs.borrow_mut().entry(rt.session_id.clone()).or_default().push(reg_id.to_owned());
                }
                Ok(value)
            }
        }
    })
    .await
}

/// A hold on the current session for one bound call; released however the call ends. There is
/// no unbound way through: without a session provider that can hold, the call is refused.
struct SessionHold(Option<Function>);
impl SessionHold {
    fn take_on(host: &Host, allow_poisoned: bool) -> Result<Self, proto::RpcError> {
        if allow_poisoned && mare_binding::exec_gate::poison_reason(host.lua()).is_some() {
            return Ok(Self(None));
        }
        let unavailable = |why: String| failure("unavailable", why);
        let session = host
            .service_table("session")
            .ok_or_else(|| unavailable("session-scoped calls need a session service".into()))?;
        let hold = session
            .get::<Function>("hold")
            .map_err(|_| unavailable("the session service cannot bind a call to its session (no `hold`)".into()))?;
        hold.call::<Function>(session)
            .map(|release| Self(Some(release)))
            .map_err(|e| failure("stale_session", e.to_string()))
    }
}
impl Drop for SessionHold {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.call::<()>(());
        }
    }
}

tokio::task_local! {
    /// The session a session-scoped call is bound to; reverse callbacks carry it.
    static CALL_SESSION: String;
    /// Active JSON-RPC caller connection for UI shell contract methods.
    pub(super) static CALL_CONN: std::rc::Weak<Conn>;
}

/// The current session instance: its id and in-memory `session_epoch` (rotates on every
/// session create, load, or switch).
pub(super) async fn open_session(host: &Host) -> Option<(String, String)> {
    let identity = SessionIdentity::current(host).await?;
    Some((identity.id, identity.session_epoch))
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, proto::RpcError> {
    let invalid = |message: String| failure("invalid_arguments", message);
    match method {
        methods::SERVICES_LIST => {
            let _: proto::EmptyParams = super::params(params).map_err(invalid)?;
            let host = conn.rpc.ensure_live_anchor_host().await?;
            let mut list = vec![];
            for mut service in host.kernel.service_exports() {
                let name = service["name"].as_str().unwrap_or_default().to_owned();
                if let Some(methods) = service["methods"].as_object_mut() {
                    methods.retain(|method, spec| {
                        allowed_on(conn, &host, &name, method, spec["access"].as_str().unwrap_or_default())
                    });
                    if !methods.is_empty() {
                        list.push(service);
                    }
                }
            }
            Ok(json!(list))
        }
        methods::SERVICES_REGISTER => {
            let _reg_permit =
                conn.reg_gate.acquire().await.map_err(|_| failure("internal", "registration gate closed"))?;
            let definition: proto::services::RegisterParams = params_req(params).map_err(invalid)?;
            let scope = validate_registration_scope(conn, definition.scope, definition.session_id.as_deref()).await?;
            if matches!(scope, ResolvedRegistrationScope::All) {
                for rt in resolve_registration_targets(conn, &scope)? {
                    if !conn.allowed_on(&rt.host, methods::SERVICES_REGISTER) {
                        return Err(failure("denied", "`services.register` requires remote_admin"));
                    }
                }
            }
            register(conn, &scope, definition).await.map_err(|error| invalid(error.to_string()))
        }
        methods::REGISTRATIONS_RELEASE => {
            let _reg_permit =
                conn.reg_gate.acquire().await.map_err(|_| failure("internal", "registration gate closed"))?;
            let request: proto::services::ReleaseParams = params_req(params).map_err(invalid)?;
            conn.global_registrations.borrow_mut().remove(&request.registration_id);
            for (host, ctx_id) in conn.all_host_ctxs() {
                let _ = host.kernel.release_registration(ctx_id, &request.registration_id).await.map_err(error)?;
            }
            Ok(serde_json::to_value(proto::services::ReleaseResult {}).unwrap_or_else(|_| json!({})))
        }
        _ => Err(failure("method_not_found", "unknown service operation")),
    }
}

#[derive(Clone)]
struct RemoteMethod {
    connection: std::rc::Weak<Conn>,
    host: SyncWeak<Host>,
    session_id: String,
    registration: String,
    method: String,
    arguments: mare_shared::schema::Schema,
    /// the parameters' JSON Schema: a Lua caller's empty tables take its shape
    params: J,
    response: mare_shared::schema::Schema,
    cancel: tokio_util::sync::CancellationToken,
    /// session-scoped: every callback names the session it acts on
    session_scoped: bool,
}

impl RemoteMethod {
    async fn invoke(&self, lua: &mlua::Lua, caller: Value, mut arguments: J) -> mlua::Result<Value> {
        use mare_kernel::ServiceCallError as E;
        mare_shared::schema::shape_empty(&mut arguments, &self.params);
        self.arguments.validate(&arguments).map_err(|error| mlua::Error::external(E::Arguments(error)))?;
        let connection = self.connection.upgrade().ok_or_else(|| mlua::Error::external(E::CallbackDisconnected))?;
        let host = self.host.upgrade().ok_or_else(|| mlua::Error::external(E::Unavailable))?;
        host.kernel.check_service_scope(true).map_err(mlua::Error::external)?;
        let (caller_id, caller_cancel) = match &caller {
            Value::Nil => (None, tokio_util::sync::CancellationToken::new()),
            Value::Integer(owner) => {
                let (id, cancel) = host.kernel.service_caller(*owner as u64).map_err(mlua::Error::external)?;
                (Some(id.to_string()), cancel)
            }
            _ => return Err(mlua::Error::external(E::CallerDisposed)),
        };
        if self.cancel.is_cancelled() || !connection.caps.borrow().callbacks {
            return Err(mlua::Error::external(E::Unavailable));
        }
        let cap_rev = connection.cap_revision.get();
        let session_id = match CALL_SESSION.try_with(Clone::clone) {
            Ok(id) => Some(id),
            Err(_) if self.session_scoped => Some(self.session_id.clone()),
            Err(_) => None,
        };
        let turn_id = host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
        if connection.closed.get() || connection.cap_revision.get() != cap_rev || !connection.caps.borrow().callbacks {
            return Err(mlua::Error::external(E::Unavailable));
        }
        let params = serde_json::to_value(proto::CallbackCallParams {
            registration_id: self.registration.clone(),
            callback: self.method.clone(),
            session_id,
            turn_id,
            call_id: None,
            caller_id,
            arguments,
        })
        .map_err(mlua::Error::external)?;
        let value = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(mlua::Error::external(E::Unavailable)),
            _ = caller_cancel.cancelled() => return Err(mlua::Error::external(E::CallerDisposed)),
            value = connection.call_result_with_updates(methods::CALLBACK_CALL, params, Some(connection.timeout.get()), None) => {
                value.map_err(mlua::Error::external)?
            }
        };
        if caller_cancel.is_cancelled() {
            return Err(mlua::Error::external(E::CallerDisposed));
        }
        if self.cancel.is_cancelled()
            || connection.closed.get()
            || connection.cap_revision.get() != cap_rev
            || !connection.caps.borrow().callbacks
        {
            return Err(mlua::Error::external(E::Unavailable));
        }
        self.response.validate(&json!({"value":value})).map_err(|error| mlua::Error::external(E::Result(error)))?;
        mare_shared::lua::json_to_lua_lossless(lua, &value)
    }
}

/// One remote method as the kernel sees it: its contract entry and its positional mapping.
struct RemoteSpec {
    session_scoped: bool,
    params: J,
    result: J,
    order: Vec<String>,
    rest: bool,
    entry: Option<Table>,
}

/// The wire form of a method: the declared contract's entry when the service already has a
/// contract (the remote implements that interface), else the registrant's own declaration.
fn remote_spec(
    lua: &mlua::Lua,
    declared: Option<&mare_kernel::ServiceContract>,
    service: &str,
    name: &str,
    spec: &proto::services::MethodSpec,
) -> mlua::Result<RemoteSpec> {
    let invalid = |message: String| mlua::Error::runtime(message);
    let size = |value: &Option<J>| {
        value.as_ref().is_some_and(|value| value.to_string().len() > mare_kernel::SERVICE_SCHEMA_MAX_BYTES)
    };
    if size(&spec.parameters) || size(&spec.result) {
        return Err(invalid("service schema exceeds 64 KiB".into()));
    }
    if !mare_kernel::contracts::method_name(name) {
        return Err(invalid(format!("invalid service method `{name}`")));
    }
    if let Some(contract) = declared {
        let method = contract
            .methods
            .get(name)
            .ok_or_else(|| invalid(format!("`{service}.{name}` is not a method of the declared contract")))?;
        let same = |given: &Option<J>, declared: &J| -> mlua::Result<bool> {
            match given {
                Some(given) => mare_shared::schema::try_json_equal(given, declared).map_err(mlua::Error::runtime),
                None => Ok(true),
            }
        };
        let order_matches = spec.param_order.is_empty() || spec.param_order == method.order;
        // expose, access and scope belong to the declared contract: given, they must repeat it
        let named = |given: &Option<String>, declared: &str| given.as_deref().is_none_or(|given| given == declared);
        let model_matches = named(&spec.expose, method.expose_name())
            && named(&spec.access, method.access_name())
            && named(&spec.scope, method.scope_name());
        if !same(&spec.parameters, &method.params)?
            || !same(&spec.result, &method.result)?
            || !order_matches
            || !model_matches
        {
            return Err(invalid(format!(
                "`{service}.{name}` differs from the declared contract (omit parameters, result, param_order, expose, access and scope, or repeat them exactly)"
            )));
        }
        return Ok(RemoteSpec {
            session_scoped: method.scope == mare_kernel::contracts::Scope::Session,
            params: method.params.clone(),
            result: method.result.clone(),
            order: method.order.clone(),
            rest: method.rest,
            entry: None,
        });
    }
    let parameters =
        spec.parameters.clone().ok_or_else(|| invalid("parameters are required for a new service".into()))?;
    let result = spec.result.clone().ok_or_else(|| invalid("result is required for a new service".into()))?;
    if spec.param_order.len() > 64 {
        return Err(invalid("invalid service method".into()));
    }
    // Parameters the order does not place travel in the trailing opts table.
    let properties = parameters.get("properties").and_then(J::as_object);
    let rest = !(properties.is_none_or(|properties| properties.keys().all(|key| spec.param_order.contains(key)))
        && parameters.get("additionalProperties") == Some(&J::Bool(false)));
    let mut order = spec.param_order.clone();
    if rest {
        order.push(mare_kernel::contracts::REST.into());
    }
    let entry = lua.create_table()?;
    let doc =
        if spec.doc.is_empty() { format!("{service}.{name}, provided by an RPC connection") } else { spec.doc.clone() };
    entry.set("doc", doc)?;
    entry.set("params", mare_shared::lua::json_to_lua_lossless(lua, &parameters)?)?;
    entry.set("result", mare_shared::lua::json_to_lua_lossless(lua, &result)?)?;
    entry.set("order", lua.create_sequence_from(order)?)?;
    // the contract model's own fields and defaults (parsed and checked by the kernel like any
    // contract): access primary, scope host; a registration is exposed to both by default
    entry.set("expose", spec.expose.as_deref().unwrap_or("both"))?;
    if let Some(access) = &spec.access {
        entry.set("access", access.as_str())?;
    }
    if let Some(scope) = &spec.scope {
        entry.set("scope", scope.as_str())?;
    }
    entry.set("optional", spec.optional)?;
    Ok(RemoteSpec {
        session_scoped: spec.scope.as_deref() == Some("session"),
        params: parameters,
        result,
        order: spec.param_order.clone(),
        rest,
        entry: Some(entry),
    })
}

/// Can a remote connection provide the whole of an existing contract? Every method needs a
/// wire form; provider plumbing (spi) and registering methods cannot cross the wire from a remote
/// service registration.
fn remotely_implementable(service: &str, contract: &mare_kernel::ServiceContract) -> Result<(), String> {
    use mare_kernel::contracts::Expose;
    if !contract.full {
        return Err(format!("`{service}` has no wire contract yet; it cannot be provided over RPC"));
    }
    // the reasons in order of what blocks most: plumbing, registrations, then missing wire forms
    type Blocks = fn(&mare_kernel::contracts::MethodSpec) -> bool;
    let blockers: [(&str, Blocks); 3] = [
        ("is provider plumbing (spi)", |spec| spec.expose == Expose::Spi),
        ("returns a registration, which cannot cross the wire from a remote service registration", |spec| {
            spec.registration
        }),
        ("has no wire form", |spec| !spec.typed || !spec.callbacks.is_empty()),
    ];
    for (reason, blocks) in blockers {
        if let Some((method, _)) = contract.methods.iter().find(|(_, spec)| blocks(spec)) {
            return Err(format!("`{service}` cannot be provided over RPC: `{method}` {reason}"));
        }
    }
    Ok(())
}

/// A JSON caller's service becomes an ordinary provider: of the declared contract when the
/// service has one, else of the contract it declares. The kernel derives its JSON adapter like
/// any other; Lua callers reach it positionally. Running outside local confinement is a
/// property of this backend, not of the contract.
#[allow(clippy::too_many_arguments)]
async fn install_service_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    ctx_id: u64,
    id: &str,
    cancel: CancellationToken,
    own: &[String],
    definition: &proto::services::RegisterParams,
) -> mlua::Result<()> {
    if host.kernel.service(&definition.name).is_some() && !definition.replace {
        return Err(mlua::Error::runtime("service already has a provider; replacement must be explicit"));
    }
    let declared = if own.is_empty() {
        host.kernel.declared_contract(&definition.name)
    } else {
        host.kernel.static_contract(&definition.name)
    };
    if let Some(contract) = &declared {
        remotely_implementable(&definition.name, contract).map_err(mlua::Error::runtime)?;
    }
    let lua = host.lua();
    let implementation = lua.create_table()?;
    let methods = lua.create_table()?;
    for (name, spec) in &definition.methods {
        let wire = remote_spec(lua, declared.as_ref(), &definition.name, name, spec)?;
        let arguments =
            mare_shared::schema::Schema::compile_contract(wire.params.clone()).map_err(mlua::Error::runtime)?;
        let response =
            mare_shared::schema::Schema::compile_contract(mare_kernel::contracts::result_wrapper(&wire.result))
                .map_err(mlua::Error::runtime)?;
        let remote = RemoteMethod {
            connection: Rc::downgrade(conn),
            host: Arc::downgrade(host),
            session_id: session_id.to_owned(),
            registration: id.to_owned(),
            method: name.clone(),
            arguments,
            params: wire.params.clone(),
            response,
            cancel: cancel.clone(),
            session_scoped: wire.session_scoped,
        };
        let (positional, rest) = (wire.order.clone(), wire.rest);
        implementation.set(
            name.as_str(),
            lua.create_async_function(move |lua, (_implementation, caller, args): (Value, Value, MultiValue)| {
                let remote = remote.clone();
                let order = positional.clone();
                async move {
                    if args.len() > order.len() + usize::from(rest) {
                        return Err(mlua::Error::runtime("too many positional service arguments"));
                    }
                    let mut object = serde_json::Map::new();
                    for (index, value) in args.into_iter().enumerate() {
                        if value.is_nil() {
                            continue;
                        }
                        match order.get(index) {
                            Some(key) => {
                                object.insert(key.clone(), mare_shared::lua::strict_lua_to_json(&lua, value)?);
                            }
                            None => match mare_shared::lua::strict_lua_to_json(&lua, value)? {
                                J::Object(options) => {
                                    for (key, value) in options {
                                        if order.contains(&key) || object.contains_key(&key) {
                                            return Err(mlua::Error::runtime(format!(
                                                "service option `{key}` is also a positional parameter"
                                            )));
                                        }
                                        object.insert(key, value);
                                    }
                                }
                                _ => return Err(mlua::Error::runtime("service options must be a table")),
                            },
                        }
                    }
                    remote.invoke(&lua, caller, J::Object(object)).await
                }
            })?,
        )?;
        if let Some(entry) = wire.entry {
            methods.set(name.as_str(), entry)?;
        }
    }
    let options = lua.create_table()?;
    if declared.is_none() {
        let contract = lua.create_table()?;
        contract.set("methods", methods)?;
        options.set("contract", contract)?;
    }
    options.set("unconfined", true)?;
    host.kernel.check_admission(
        ctx_id,
        &definition.name,
        &mlua::Value::Table(implementation.clone()),
        Some(options.clone()),
        !own.is_empty(),
    )?;
    for old_id in own {
        host.kernel.release_registration(ctx_id, old_id).await.map_err(mlua::Error::external)?;
    }
    let remove =
        super::tree_hooks::provide_on(host, ctx_id, &definition.name, mlua::Value::Table(implementation), options)
            .await?;
    host.kernel
        .insert_connection_registration(ctx_id, Some(id.to_owned()), remove, Some(cancel))
        .map_err(mlua::Error::external)?;
    Ok(())
}

async fn register(
    conn: &Rc<Conn>,
    scope: &ResolvedRegistrationScope,
    definition: proto::services::RegisterParams,
) -> mlua::Result<J> {
    let invalid = mlua::Error::runtime;
    if !conn.caps.borrow().callbacks {
        return Err(invalid("callbacks capability is required"));
    }
    if !mare_kernel::contracts::service_name(&definition.name)
        || definition.methods.is_empty()
        || definition.methods.len() > 64
    {
        return Err(invalid("invalid service name or method count"));
    }
    let targets = resolve_registration_targets(conn, scope).map_err(|e| mlua::Error::runtime(e.message()))?;
    let service_prefix = format!("service:{}:", definition.name);
    let mut target_ctxs = Vec::with_capacity(targets.len());
    for rt in &targets {
        let ctx_id =
            conn.ensure_session_ctx(&rt.session_id, &rt.host).await.map_err(|e| mlua::Error::runtime(e.message()))?;
        let existing = rt.host.kernel.owner_registrations_matching(ctx_id, "service:");
        if existing.len() >= 64 {
            return Err(invalid("service registration limit exceeded"));
        }
        let own: Vec<String> = if definition.replace {
            existing.into_iter().filter(|id| id.starts_with(&service_prefix)).collect()
        } else {
            vec![]
        };
        target_ctxs.push((rt.session_id.clone(), rt.host.clone(), ctx_id, own));
    }
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("service:{}:{n}", definition.name);
    let mut installed_sids = std::collections::BTreeSet::new();
    for (idx, (sid, host, ctx_id, own)) in target_ctxs.iter().enumerate() {
        let cancel = tokio_util::sync::CancellationToken::new();
        if let Err(err) = install_service_on(conn, sid, host, *ctx_id, &id, cancel, own, &definition).await {
            for (_, prev_host, prev_ctx, _) in &target_ctxs[..idx] {
                let _ = prev_host.kernel.release_registration(*prev_ctx, &id).await;
            }
            return Err(err);
        }
        installed_sids.insert(sid.clone());
    }
    {
        let mut globals = conn.global_registrations.borrow_mut();
        if definition.replace {
            let replaced: Vec<String> = globals
                .by_id
                .iter()
                .filter_map(|(gid, rec)| match &rec.kind {
                    GlobalRegistrationKind::Service { definition: s } if s.name == definition.name => Some(gid.clone()),
                    _ => None,
                })
                .collect();
            for gid in replaced {
                globals.remove(&gid);
            }
        }
        globals.insert(
            id.clone(),
            GlobalRegistrationRecord {
                kind: GlobalRegistrationKind::Service { definition: definition.clone() },
                scope: scope.clone(),
                active_session_instances: installed_sids,
            },
        );
    }
    Ok(json!({"id":id,"name":definition.name}))
}

pub(super) async fn inject_global_contract_on(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    id: &str,
    service: &str,
    method: &str,
    arguments: &J,
    callback_names: &[String],
) -> Result<(), String> {
    if !callback_names.is_empty() && !conn.caps.borrow().callbacks {
        return Err("this connection does not answer callback.call".into());
    }
    let spec =
        rt.host.kernel.service_method(service, method).ok_or_else(|| format!("unknown method `{service}.{method}`"))?;
    if !allowed_on(conn, &rt.host, service, method, spec.access_name()) {
        return Err(format!("`{service}.{method}` is not allowed on this connection"));
    }
    let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await.map_err(|e| e.message().to_owned())?;
    CALL_SESSION
        .scope(
            rt.session_id.clone(),
            CALL_CONN.scope(
                Rc::downgrade(conn),
                invoke_export_on_with_id(
                    &rt.host,
                    ctx_id,
                    service,
                    method,
                    arguments.clone(),
                    spec.confined,
                    CancellationToken::new(),
                    Some(id.to_owned()),
                ),
            ),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(super) async fn inject_global_service_on(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    id: &str,
    def: &proto::services::RegisterParams,
) -> Result<(), String> {
    let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await.map_err(|e| e.message().to_owned())?;
    let own: Vec<String> = if def.replace {
        let prefix = format!("service:{}:", def.name);
        rt.host
            .kernel
            .owner_registrations_matching(ctx_id, "service:")
            .into_iter()
            .filter(|eid| eid.starts_with(&prefix))
            .collect()
    } else {
        vec![]
    };
    install_service_on(conn, &rt.session_id, &rt.host, ctx_id, id, CancellationToken::new(), &own, def)
        .await
        .map_err(|e| e.to_string())
}

/// How this connection answers contract callbacks: `callback.call` reverse requests carrying
/// `{registration_id, callback, session_id?, turn_id?, call_id?, arguments}` under the connection's
/// callback timeout (`Codex` app-server `external_auth.rs:42-68` / `dsh` `connection.ts:90-100`).
struct ConnCallbacks {
    conn: std::rc::Weak<Conn>,
    session_id: String,
    host: SyncWeak<Host>,
}

impl mare_kernel::CallbackChannel for ConnCallbacks {
    fn call(
        &self,
        registration_id: String,
        callback: String,
        call_id: Option<String>,
        arguments: J,
        update: Option<mpsc::Sender<J>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<J, mare_kernel::ServiceCallError>>>> {
        let (conn, sid, weak_host) = (self.conn.clone(), self.session_id.clone(), self.host.clone());
        Box::pin(async move {
            let Some(conn) = conn.upgrade() else {
                return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
            };
            if !conn.caps.borrow().callbacks || conn.closed.get() {
                return Err(mare_kernel::ServiceCallError::coded(
                    "unsupported",
                    "this connection no longer answers callback.call",
                ));
            }
            let cap_rev = conn.cap_revision.get();
            let host = weak_host.upgrade().unwrap_or_else(|| conn.host.clone());
            let session_id = match CALL_SESSION.try_with(Clone::clone) {
                Ok(id) => Some(id),
                Err(_) => match open_session(&host).await {
                    Some((id, _)) => Some(id),
                    None if !sid.is_empty() => Some(sid),
                    None => None,
                },
            };
            let turn_id = host.state().await.get("turn_id").and_then(J::as_str).map(str::to_owned);
            if conn.closed.get() || conn.cap_revision.get() != cap_rev || !conn.caps.borrow().callbacks {
                return Err(mare_kernel::ServiceCallError::coded(
                    "unsupported",
                    "this connection no longer answers callback.call",
                ));
            }
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id,
                callback,
                session_id,
                turn_id,
                call_id,
                caller_id: None,
                arguments,
            })
            .map_err(|error| mare_kernel::ServiceCallError::Result(error.to_string()))?;
            let out =
                conn.call_result_with_updates(methods::CALLBACK_CALL, params, Some(conn.timeout.get()), update).await?;
            if conn.closed.get() || conn.cap_revision.get() != cap_rev || !conn.caps.borrow().callbacks {
                return Err(mare_kernel::ServiceCallError::coded(
                    "unsupported",
                    "this connection no longer answers callback.call",
                ));
            }
            Ok(out)
        })
    }
}

/// Forward a `callback.update { id, partial }` client notification to the matching active
/// `callback.call` request (`Codex` `OutgoingMessageSender` pending request lookup by `RequestId`).
pub(super) fn handle_callback_update(conn: &Conn, params: proto::CallbackUpdateParams) {
    if conn.closed.get() || conn.shutdown.get() || conn.output_lost.get() || !conn.caps.borrow().callbacks {
        return;
    }
    let key = match &params.id {
        RequestId::String(s) => s.clone(),
        RequestId::Number(n) => n.to_string(),
    };
    let tx = {
        let pending = conn.pending.borrow();
        let Some(entry) = pending.get(&key) else {
            return;
        };
        if entry.method != methods::CALLBACK_CALL {
            return;
        }
        let Some(tx) = entry.update_tx.as_ref() else {
            return;
        };
        tx.clone()
    };
    if let Err(err) = tx.try_send(params.partial) {
        tracing::debug!("rpc: dropping callback.update for {key}: {err}");
    }
}

pub(super) fn callback_channel(conn: &Rc<Conn>, session_id: &str) -> Rc<dyn mare_kernel::CallbackChannel> {
    let host = conn
        .rpc
        .manager
        .session(session_id)
        .map(|rt| Arc::downgrade(&rt.host))
        .unwrap_or_else(|_| Arc::downgrade(&conn.host));
    Rc::new(ConnCallbacks { conn: Rc::downgrade(conn), session_id: session_id.to_owned(), host })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_provider_refuses_typed_methods_with_lua_callbacks() {
        let lua = mlua::Lua::new();
        for extra in
            ["callbacks = { sink = 'fun()' }, order = { '...' }", "lua = { sink = 'fun()' }, order = { 'sink' }"]
        {
            let declaration: Value = lua
                .load(format!(
                    "return {{ probe = {{ methods = {{ call = {{ params = {{type = 'object', properties = {{}}, \
                     additionalProperties = false}}, {extra} }} }} }} }}"
                ))
                .eval()
                .unwrap();
            let contracts = mare_kernel::contracts::parse_contracts(&lua, declaration).unwrap();
            let contract = &contracts["probe"];
            assert!(contract.methods["call"].typed);
            let error = remotely_implementable("probe", contract).expect_err("Lua callbacks have no wire form");
            assert!(error.contains("call"), "{error}");
        }
    }
}
