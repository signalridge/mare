//! Host tools registered on the connection ctx (tools service).

use std::rc::Weak;

use mare_binding::task::Token;

use super::*;

struct UpdateWorkerGuard {
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for UpdateWorkerGuard {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

fn spawn_update_worker(
    weak_conn: Weak<Conn>,
    lua: mlua::Lua,
    update: Function,
    cancel: Option<Token>,
    tool_name: String,
    mut rx: mpsc::Receiver<J>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        while let Some(raw) = rx.recv().await {
            let Some(conn) = weak_conn.upgrade() else { break };
            if conn.closed.get()
                || conn.shutdown.get()
                || conn.output_lost.get()
                || !conn.caps.borrow().callbacks
                || cancel.as_ref().is_some_and(|t| t.0.is_cancelled())
            {
                break;
            }
            let Ok(partial) = serde_json::from_value::<proto::ToolUpdatePartial>(raw) else { continue };
            let Ok(value) = serde_json::to_value(&partial) else { continue };
            match json_to_lua(&lua, &value) {
                Ok(lua_partial) => {
                    if let Err(err) = update.call_async::<()>(lua_partial).await {
                        tracing::debug!("rpc host tool `{tool_name}` update callback failed: {err}");
                    }
                }
                Err(err) => {
                    tracing::debug!("rpc host tool `{tool_name}` invalid update payload: {err}");
                }
            }
        }
    })
}

/// Register a host tool on one `(session_id, host)` via its connection owner ctx.
async fn register_tool_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    ctx_id: u64,
    reg_id: String,
    t: proto::ToolSpec,
) -> mlua::Result<Function> {
    let lua = host.lua();
    if host.service_table("tools").is_none() {
        return Err(mlua::Error::runtime("tools service not available"));
    }
    let def = lua.create_table()?;
    def.set("description", t.description.clone())?;
    let schema = mare_shared::lua::json_to_lua_lossless(lua, &t.parameters)
        .map_err(|e| mlua::Error::runtime(format!("tool {} schema at $: {e}", t.name)))?;
    def.set("parameters", schema)?;
    def.set("readonly", t.readonly)?;
    if let Some(s) = &t.snippet {
        def.set("snippet", s.clone())?;
    }
    if let Some(access) = t.access.clone() {
        let declaration = lua.create_function(move |lua, (args, _ctx): (Table, Table)| {
            let result = lua.create_table()?;
            for (index, item) in access.iter().enumerate() {
                let path: String = args.get(item.path_arg.as_str())?;
                let entry = lua.create_table()?;
                entry.set("kind", "file")?;
                entry.set("op", item.op.as_str())?;
                entry.set("path", path)?;
                entry.set("recursive", false)?;
                result.set(index + 1, entry)?;
            }
            Ok(result)
        })?;
        def.set("access", declaration)?;
    }
    // the tools service enforces this; give the host its full callback window
    def.set("timeout_ms", conn.timeout.get().as_millis() as u64 + 5_000)?;
    let weak = Rc::downgrade(conn);
    let name = t.name.clone();
    let session_id_for_exec = session_id.to_owned();
    let weak_host = Arc::downgrade(host);
    let execute = lua.create_async_function(move |lua, (args, tctx): (Value, Option<Table>)| {
        let weak = weak.clone();
        let weak_host = weak_host.clone();
        let session_id_for_exec = session_id_for_exec.clone();
        let name = name.clone();
        let reg_id = reg_id.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return err_result(&lua, "the RPC host disconnected");
            };
            if !conn.caps.borrow().callbacks {
                return err_result(&lua, "the RPC host does not handle callback.call (capabilities.callbacks)");
            }
            let cap_rev = conn.cap_revision.get();
            let n = conn.next_id.get();
            let call_id = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("call_id").ok().flatten())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("call-{n}"));
            let idempotency_key = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("idempotency_key").ok().flatten())
                .filter(|id| !id.is_empty())
                .or_else(|| Some(call_id.clone()));
            let cwd = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("cwd").ok().flatten())
                .filter(|s| !s.is_empty())
                .or_else(|| weak_host.upgrade().map(|h| h.cwd.to_string_lossy().into_owned()));
            let session_id = Some(session_id_for_exec.clone());
            let turn_id = match weak_host.upgrade() {
                Some(h) => h.state().await.get("turn_id").and_then(J::as_str).map(str::to_string),
                None => None,
            };
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id: reg_id,
                callback: "execute".into(),
                session_id,
                turn_id,
                call_id: Some(call_id.clone()),
                caller_id: None,
                arguments: json!({
                    "name": name.clone(),
                    "call_id": call_id,
                    "arguments": mare_shared::lua::strict_lua_to_json(&lua, args)?,
                    "idempotency_key": idempotency_key,
                    "cwd": cwd,
                }),
            })
            .unwrap_or(J::Null);
            // abort (Esc / `abort`) cancels the wait
            let token = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<AnyUserData>>("cancel").ok().flatten())
                .and_then(|ud| ud.borrow::<Token>().ok().map(|t| t.clone()));
            let update_fn = tctx.as_ref().and_then(|t| t.get::<Option<Function>>("update").ok().flatten());
            let (update_tx, mut active_guard) = match update_fn {
                Some(update) => {
                    let (tx, rx) = mpsc::channel::<J>(1024);
                    let worker =
                        spawn_update_worker(Rc::downgrade(&conn), lua.clone(), update, token.clone(), name.clone(), rx);
                    (Some(tx), Some(UpdateWorkerGuard { worker: Some(worker) }))
                }
                None => (None, None),
            };
            let call_fut =
                conn.call_result_with_updates(methods::CALLBACK_CALL, params, Some(conn.timeout.get()), update_tx);
            let res = match &token {
                Some(tok) => tokio::select! {
                    r = call_fut => r.ok(),
                    _ = tok.0.cancelled() => return err_result(&lua, "aborted"),
                },
                None => call_fut.await.ok(),
            };
            let Some(v) = res else {
                return err_result(&lua, &format!("host tool `{name}` did not respond"));
            };
            if conn.closed.get() || conn.cap_revision.get() != cap_rev || !conn.caps.borrow().callbacks {
                return err_result(&lua, "this connection no longer answers callback.call");
            }
            // Drain updates received before the callback.call response so `tool_output` precedes
            // completion, while dropping any updates arriving after completion.
            if let Some(mut guard) = active_guard.take()
                && let Some(worker) = guard.worker.take()
            {
                match &token {
                    Some(tok) => tokio::select! {
                        _ = worker => {}
                        _ = tok.0.cancelled() => return err_result(&lua, "aborted"),
                    },
                    None => {
                        let _ = worker.await;
                    }
                }
            }
            let r: proto::ToolCallResult = match serde_json::from_value(v) {
                Ok(r) => r,
                Err(e) => return err_result(&lua, &format!("RPC host tool `{name}` returned an invalid result: {e}")),
            };
            let out = lua.create_table()?;
            match r.content {
                proto::ToolResultContent::Text(s) => out.set("content", s)?,
                proto::ToolResultContent::Blocks(blocks) => {
                    let value = serde_json::to_value(blocks).map_err(mlua::Error::external)?;
                    out.set("content", json_to_lua(&lua, &value)?)?;
                }
            }
            out.set("is_error", r.is_error)?;
            if r.terminate {
                out.set("terminate", true)?;
            }
            Ok(out)
        }
    })?;
    def.set("execute", execute)?;
    // runs in the host process: not confined by the local sandbox (SPEC §3.6) — declared so
    // the permissions layer requires approval under safe/auto and says so
    def.set("unconfined", true)?;
    def.set("side_effect", if t.readonly { "read" } else { "external" })?;
    // the connection is the caller: the tool is an effect of its fiber (CK-3)
    let out: mlua::Value =
        tree_hooks::connection_call_on(host, ctx_id, "tools", "register", (t.name.clone(), def)).await?;
    let remove = tree_hooks::release_fn(host.lua(), out)?;
    Ok(remove)
}

fn alloc_reg_id(conn: &Conn, prefix: &str) -> String {
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    format!("{prefix}-{}-{n}", conn.ctx_id)
}

/// Atomically register a batch of host tools on `scope`, rolling back prior items on failure.
pub(super) async fn register_tools_batch(
    conn: &Rc<Conn>,
    scope: &ResolvedRegistrationScope,
    tools: Vec<proto::ToolSpec>,
) -> Result<Vec<String>, proto::RpcError> {
    let mut seen = std::collections::HashSet::with_capacity(tools.len());
    for t in &tools {
        if t.name.trim().is_empty() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "tool name cannot be empty"));
        }
        if !seen.insert(t.name.as_str()) {
            return Err(proto::RpcError::core(
                proto::ErrorCode::InvalidArguments,
                format!("duplicate tool `{}` in tools.register batch", t.name),
            ));
        }
        if let Some(access) = &t.access {
            if access.len() > mare_shared::lua::STRICT_JSON_MAX_NODES {
                return Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "tool access exceeds JSON budget",
                ));
            }
            for item in access {
                let property = t.parameters.get("properties").and_then(|p| p.get(&item.path_arg));
                let required = t
                    .parameters
                    .get("required")
                    .and_then(J::as_array)
                    .is_some_and(|r| r.iter().any(|v| v.as_str() == Some(item.path_arg.as_str())));
                if item.path_arg.is_empty()
                    || item.recursive
                    || !required
                    || property.and_then(|p| p.get("type")).and_then(J::as_str) != Some("string")
                {
                    return Err(proto::RpcError::core(
                        proto::ErrorCode::InvalidArguments,
                        "tool access requires a non-recursive required string path_arg",
                    ));
                }
            }
        }
    }
    let targets = resolve_registration_targets(conn, scope)?;
    let mut target_ctxs = Vec::with_capacity(targets.len());
    for rt in &targets {
        if rt.host.service_table("tools").is_none() {
            return Err(proto::RpcError::core(proto::ErrorCode::Internal, "tools service not available"));
        }
        let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
        target_ctxs.push((rt.session_id.clone(), rt.host.clone(), ctx_id));
    }
    let mut ids: Vec<String> = Vec::with_capacity(tools.len());
    let mut global_specs: Vec<(String, proto::ToolSpec)> = Vec::new();
    let rollback = |target_ctxs: &[(String, Arc<Host>, u64)], reg_ids: &[String]| {
        let pairs: Vec<(Arc<Host>, u64)> = target_ctxs.iter().map(|(_, h, cid)| (h.clone(), *cid)).collect();
        let ids_copy: Vec<String> = reg_ids.to_vec();
        async move {
            for prev_id in ids_copy.into_iter().rev() {
                for (h, cid) in &pairs {
                    let _ = h.kernel.release_registration(*cid, &prev_id).await;
                }
            }
        }
    };
    for t in tools {
        let reg_id = alloc_reg_id(conn, "tool");
        for (sid, host, ctx_id) in &target_ctxs {
            match register_tool_on(conn, sid, host, *ctx_id, reg_id.clone(), t.clone()).await {
                Ok(remove) => {
                    if let Err(err) = host.kernel.insert_connection_registration(
                        *ctx_id,
                        Some(reg_id.clone()),
                        Value::Function(remove),
                        None,
                    ) {
                        let _ = host.kernel.release_registration(*ctx_id, &reg_id).await;
                        for (_, h, cid) in &target_ctxs {
                            if *cid != *ctx_id || !Arc::ptr_eq(h, host) {
                                let _ = h.kernel.release_registration(*cid, &reg_id).await;
                            }
                        }
                        rollback(&target_ctxs, &ids).await;
                        return Err(proto::RpcError::core(proto::ErrorCode::Internal, err.to_string()));
                    }
                }
                Err(err) => {
                    for (_, h, cid) in &target_ctxs {
                        let _ = h.kernel.release_registration(*cid, &reg_id).await;
                    }
                    rollback(&target_ctxs, &ids).await;
                    return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, err.to_string()));
                }
            }
        }
        ids.push(reg_id.clone());
        if matches!(scope, ResolvedRegistrationScope::All) {
            global_specs.push((reg_id, t));
        }
    }
    if !global_specs.is_empty() {
        conn.global_registrations.borrow_mut().tools.extend(global_specs);
    }
    Ok(ids)
}

pub(super) async fn inject_globals_for_session(conn: &Rc<Conn>, rt: &Rc<SessionRuntime>) {
    let tools = conn.global_registrations.borrow().tools.clone();
    if tools.is_empty() || rt.host.service_table("tools").is_none() {
        return;
    }
    let Ok(ctx_id) = conn.ensure_session_ctx(&rt.session_id, &rt.host).await else {
        return;
    };
    for (id, spec) in tools {
        match register_tool_on(conn, &rt.session_id, &rt.host, ctx_id, id.clone(), spec).await {
            Ok(remove) => {
                if let Err(err) = rt.host.kernel.insert_connection_registration(
                    ctx_id,
                    Some(id.clone()),
                    Value::Function(remove),
                    None,
                ) {
                    tracing::warn!("rpc global tool track into {}: {err}", rt.session_id);
                }
            }
            Err(e) => tracing::warn!("rpc global tool inject into {}: {e}", rt.session_id),
        }
    }
}

fn err_result(lua: &mlua::Lua, msg: &str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("content", msg)?;
    t.set("is_error", true)?;
    Ok(t)
}
