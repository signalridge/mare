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

/// Register a host tool through the tools service, owned by the connection ctx.
pub(super) async fn register_tool(conn: &Rc<Conn>, reg_id: String, t: proto::ToolSpec) -> mlua::Result<Function> {
    let host = &conn.host;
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
    // the tools service enforces this; give the host its full callback window
    def.set("timeout_ms", conn.timeout.get().as_millis() as u64 + 5_000)?;
    let name = t.name.clone();
    let weak = Rc::downgrade(conn);
    let execute = lua.create_async_function(move |lua, (args, tctx): (Value, Option<Table>)| {
        let weak = weak.clone();
        let name = name.clone();
        let reg_id = reg_id.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return err_result(&lua, "the RPC host disconnected");
            };
            if !conn.caps.borrow().callbacks {
                return err_result(&lua, "the RPC host does not handle callback.call (capabilities.callbacks)");
            }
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
                .or_else(|| Some(conn.host.cwd.to_string_lossy().into_owned()));
            let session_id = super::services::open_session(&conn).await.map(|(sid, _)| sid);
            let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id: reg_id,
                callback: "execute".into(),
                session_id,
                turn_id,
                call_id: Some(call_id.clone()),
                caller_id: None,
                arguments: json!({
                    "name": name.clone(),
                    "callId": call_id,
                    "arguments": mare_shared::lua::strict_lua_to_json(&lua, args)?,
                    "idempotencyKey": idempotency_key,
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
    let out: mlua::Value = tree_hooks::connection_call(conn, "tools", "register", (t.name, def)).await?;
    tree_hooks::release_fn(conn.host.lua(), out)
}

fn alloc_reg_id(conn: &Conn, prefix: &str) -> String {
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    format!("{prefix}-{}-{n}", conn.ctx_id)
}

/// Atomically register a batch of host tools, rolling back any prior registrations if any item fails.
pub(super) async fn register_tools_batch(
    conn: &Rc<Conn>,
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
    }
    if conn.host.service_table("tools").is_none() {
        return Err(proto::RpcError::core(proto::ErrorCode::Internal, "tools service not available"));
    }
    let mut ids: Vec<String> = Vec::with_capacity(tools.len());
    for t in tools {
        let reg_id = alloc_reg_id(conn, "tool");
        match register_tool(conn, reg_id.clone(), t).await {
            Ok(remove) => {
                if let Err(err) = conn.host.kernel.insert_connection_registration(
                    conn.ctx_id,
                    Some(reg_id.clone()),
                    Value::Function(remove),
                    None,
                ) {
                    for prev_id in ids.into_iter().rev() {
                        let _ = conn.host.kernel.release_registration(conn.ctx_id, &prev_id).await;
                    }
                    return Err(proto::RpcError::core(proto::ErrorCode::Internal, err.to_string()));
                }
                ids.push(reg_id);
            }
            Err(err) => {
                for prev_id in ids.into_iter().rev() {
                    let _ = conn.host.kernel.release_registration(conn.ctx_id, &prev_id).await;
                }
                return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, err.to_string()));
            }
        }
    }
    Ok(ids)
}

fn err_result(lua: &mlua::Lua, msg: &str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("content", msg)?;
    t.set("is_error", true)?;
    Ok(t)
}
