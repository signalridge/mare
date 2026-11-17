//! Host tools and hooks registered on the connection ctx (tools service, kernel listeners).

use std::rc::Weak;

use mare_binding::task::Token;

use super::*;

pub(super) struct ActiveToolCall {
    id: u64,
    tx: mpsc::Sender<proto::ToolUpdatePartial>,
    cancel: Option<Token>,
}

struct ActiveCallGuard<'a> {
    conn: &'a Conn,
    call_id: String,
    id: u64,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveCallGuard<'_> {
    fn deactivate(&self) {
        let mut map = self.conn.active_tool_calls.borrow_mut();
        if map.get(&self.call_id).is_some_and(|e| e.id == self.id) {
            map.remove(&self.call_id);
        }
    }
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        self.deactivate();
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
    mut rx: mpsc::Receiver<proto::ToolUpdatePartial>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        while let Some(partial) = rx.recv().await {
            let Some(conn) = weak_conn.upgrade() else { break };
            if conn.closed.get()
                || conn.shutdown.get()
                || conn.output_lost.get()
                || !conn.caps.borrow().tools
                || cancel.as_ref().is_some_and(|t| t.0.is_cancelled())
            {
                break;
            }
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

/// Forward a validated `tool.update` notification to the active host tool's `tctx.update`.
pub(super) fn handle_tool_update(conn: &Conn, params: proto::ToolUpdateParams) {
    if conn.closed.get() || conn.shutdown.get() || conn.output_lost.get() || !conn.caps.borrow().tools {
        return;
    }
    let tx = {
        let mut map = conn.active_tool_calls.borrow_mut();
        let Some(entry) = map.get(&params.call_id) else {
            return;
        };
        if entry.cancel.as_ref().is_some_and(|t| t.0.is_cancelled()) {
            map.remove(&params.call_id);
            return;
        }
        entry.tx.clone()
    };
    if let Err(err) = tx.try_send(params.partial) {
        tracing::debug!("rpc: dropping tool.update for {}: {err}", params.call_id);
    }
}

/// Register a host tool through the tools service, owned by the connection ctx.
pub(super) async fn register_tool(conn: &Rc<Conn>, t: proto::ToolSpec) -> mlua::Result<Function> {
    let host = &conn.host;
    let lua = host.lua();
    let tools = host.service_table("tools").ok_or_else(|| mlua::Error::runtime("tools service not available"))?;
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
        async move {
            let Some(conn) = weak.upgrade() else {
                return err_result(&lua, "the RPC host disconnected");
            };
            if !conn.caps.borrow().tools {
                return err_result(&lua, "the RPC host does not handle tool callbacks (capabilities.tools)");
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
            let params = serde_json::to_value(proto::ToolCallParams {
                name: name.clone(),
                call_id: call_id.clone(),
                arguments: mare_shared::lua::strict_lua_to_json(&lua, args)?,
                idempotency_key,
                cwd,
            })
            .unwrap_or(J::Null);
            // abort (Esc / `abort`) cancels the wait
            let token = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<AnyUserData>>("cancel").ok().flatten())
                .and_then(|ud| ud.borrow::<Token>().ok().map(|t| t.clone()));
            let update_fn = tctx.as_ref().and_then(|t| t.get::<Option<Function>>("update").ok().flatten());
            let mut active_guard = update_fn.map(|update| {
                let (tx, rx) = mpsc::channel::<proto::ToolUpdatePartial>(1024);
                let worker =
                    spawn_update_worker(Rc::downgrade(&conn), lua.clone(), update, token.clone(), name.clone(), rx);
                conn.active_tool_calls
                    .borrow_mut()
                    .insert(call_id.clone(), ActiveToolCall { id: n, tx, cancel: token.clone() });
                ActiveCallGuard { conn: &conn, call_id: call_id.clone(), id: n, worker: Some(worker) }
            });
            let res = match &token {
                Some(tok) => tokio::select! {
                    r = conn.call_tool(methods::TOOL_CALL, call_id, params) => r,
                    _ = tok.0.cancelled() => return err_result(&lua, "aborted"),
                },
                None => conn.call_tool(methods::TOOL_CALL, call_id, params).await,
            };
            let Some(v) = res else {
                return err_result(&lua, &format!("host tool `{name}` did not respond"));
            };
            // Drain updates received before the tool.call response so `agent/tool-update` precedes
            // `agent/tool-end`, while dropping any updates arriving after completion.
            if let Some(mut guard) = active_guard.take() {
                guard.deactivate();
                if let Some(worker) = guard.worker.as_mut() {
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
                guard.worker = None;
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
    let register: Function = tools.get("register")?;
    register.call_async::<Function>((tools, conn.ctx.clone(), t.name, def)).await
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
) -> Result<Vec<String>, (i64, String)> {
    let mut seen = std::collections::HashSet::with_capacity(tools.len());
    for t in &tools {
        if t.name.trim().is_empty() {
            return Err((codes::INVALID_PARAMS, "tool name cannot be empty".into()));
        }
        if !seen.insert(t.name.as_str()) {
            return Err((codes::INVALID_PARAMS, format!("duplicate tool `{}` in tools.register batch", t.name)));
        }
    }
    if conn.host.service_table("tools").is_none() {
        return Err((codes::INTERNAL_ERROR, "tools service not available".into()));
    }
    let mut registered: Vec<(String, Function)> = Vec::with_capacity(tools.len());
    for t in tools {
        match register_tool(conn, t).await {
            Ok(remove) => registered.push((alloc_reg_id(conn, "tool"), remove)),
            Err(err) => {
                for (_, remove) in registered.into_iter().rev() {
                    let _ = remove.call_async::<()>(()).await;
                }
                return Err((codes::INVALID_PARAMS, err.to_string()));
            }
        }
    }
    let mut ids = Vec::with_capacity(registered.len());
    let mut map = conn.tool_registrations.borrow_mut();
    for (id, remove) in registered {
        ids.push(id.clone());
        map.insert(id, remove);
    }
    Ok(ids)
}

/// Unregister connection-owned host tools by registration ID.
pub(super) async fn unregister_tools(conn: &Rc<Conn>, ids: Vec<String>) -> Result<Vec<String>, (i64, String)> {
    let entries: Vec<(String, Function)> = {
        let mut map = conn.tool_registrations.borrow_mut();
        ids.into_iter().filter_map(|id| map.remove(&id).map(|remove| (id, remove))).collect()
    };
    let mut removed = Vec::with_capacity(entries.len());
    for (id, remove) in entries {
        remove.call_async::<()>(()).await.map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?;
        removed.push(id);
    }
    Ok(removed)
}

fn err_result(lua: &mlua::Lua, msg: &str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("content", msg)?;
    t.set("is_error", true)?;
    Ok(t)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DispatchCategory {
    Observer,
    Checked,
    Policy,
}

/// Subscribe a host hook as a kernel listener on the connection ctx.
pub(super) fn subscribe_hook(conn: &Rc<Conn>, h: proto::HookSpec) -> mlua::Result<u64> {
    let observer = hook_callback(conn, &h, DispatchCategory::Observer)?;
    let checked = hook_callback(conn, &h, DispatchCategory::Checked)?;
    let policy = hook_callback(conn, &h, DispatchCategory::Policy)?;
    conn.host.kernel.on_dispatch(conn.ctx_id, &h.event, observer, checked, policy, h.priority)
}

/// Atomically subscribe a batch of host hooks, rolling back prior listeners if any item fails.
pub(super) fn subscribe_hooks_batch(
    conn: &Rc<Conn>,
    hooks: Vec<proto::HookSpec>,
) -> Result<Vec<String>, (i64, String)> {
    if !conn.caps.borrow().hooks {
        return Err((codes::INVALID_PARAMS, "hook subscription requires capabilities.hooks".into()));
    }
    for h in &hooks {
        if h.event.trim().is_empty() {
            return Err((codes::INVALID_PARAMS, "hook event cannot be empty".into()));
        }
        if conn.host.kernel.is_local_event(&h.event) {
            return Err((codes::INVALID_PARAMS, format!("private process-local hook: {}", h.event)));
        }
        // A peer hooks only public events, the same set its event stream may carry.
        if !conn.primary && !proto::headless::is_public_with(&h.event, &crate::headless::public_extra(&conn.host)) {
            return Err((codes::INVALID_PARAMS, format!("not a public event for a peer hook: {}", h.event)));
        }
    }
    // the cordis tree: a remote hook is a listener on the connection's fiber (policy mode keeps the
    // Rust engine until the policy service replaces it)
    if mare_kernel::Kernel::cordis_tree() {
        let mut tree: Vec<(String, mlua::Value)> = vec![];
        let engine: Vec<(String, u64)> = vec![];
        let undo = |tree: Vec<(String, mlua::Value)>, engine: Vec<(String, u64)>| {
            for (_, disposer) in tree.into_iter().rev() {
                super::tree_hooks::dispose(conn, disposer);
            }
            for (_, listener_id) in engine.into_iter().rev() {
                conn.host.kernel.off(listener_id);
            }
        };
        for h in hooks {
            let id = alloc_reg_id(conn, "hook");
            if h.mode == proto::HookMode::Policy {
                // a voter of the policy service, from the connection's fiber (batch-10 §2.4.3)
                match super::tree_hooks::subscribe_policy(conn, &id, &h) {
                    Ok(dispose) => tree.push((id, dispose)),
                    Err(err) => {
                        undo(tree, engine);
                        return Err(err);
                    }
                }
            } else {
                match super::tree_hooks::subscribe(conn, &id, &h) {
                    Ok(dispose) => tree.push((id, dispose)),
                    Err(err) => {
                        undo(tree, engine);
                        return Err(err);
                    }
                }
            }
        }
        let mut ids = vec![];
        for (id, dispose) in tree {
            ids.push(id.clone());
            conn.tree_hooks.borrow_mut().insert(id, dispose);
        }
        for (id, listener_id) in engine {
            ids.push(id.clone());
            conn.hook_registrations.borrow_mut().insert(id, listener_id);
        }
        return Ok(ids);
    }
    if let Some(h) = hooks.iter().find(|h| matches!(h.mode, proto::HookMode::Parallel | proto::HookMode::Serial)) {
        return Err((codes::INVALID_PARAMS, format!("`{}`: parallel and serial hooks need the cordis tree", h.event)));
    }
    let mut subscribed: Vec<(String, u64)> = Vec::with_capacity(hooks.len());
    for h in hooks {
        match subscribe_hook(conn, h) {
            Ok(listener_id) => subscribed.push((alloc_reg_id(conn, "hook"), listener_id)),
            Err(err) => {
                for (_, listener_id) in subscribed.into_iter().rev() {
                    conn.host.kernel.off(listener_id);
                }
                return Err((codes::INTERNAL_ERROR, err.to_string()));
            }
        }
    }
    let mut ids = Vec::with_capacity(subscribed.len());
    let mut map = conn.hook_registrations.borrow_mut();
    for (id, listener_id) in subscribed {
        ids.push(id.clone());
        map.insert(id, listener_id);
    }
    Ok(ids)
}

/// Unsubscribe connection-owned host hooks by registration ID.
pub(super) fn unsubscribe_hooks(conn: &Conn, ids: Vec<String>) -> Vec<String> {
    let mut map = conn.hook_registrations.borrow_mut();
    let mut removed = Vec::new();
    for id in ids {
        let tree = conn.tree_hooks.borrow_mut().remove(&id);
        if let Some(disposer) = tree {
            super::tree_hooks::dispose(conn, disposer);
            removed.push(id);
            continue;
        }
        if let Some(listener_id) = map.remove(&id) {
            conn.host.kernel.off(listener_id);
            removed.push(id);
        }
    }
    removed
}

/// Why a peer may no longer receive `event` through a hook it registered, or None while the
/// session still grants it: the event must still be public and `hooks.subscribe` still granted.
fn peer_hook_revoked(conn: &Conn, event: &str) -> Option<&'static str> {
    if conn.primary {
        return None;
    }
    if !conn.allowed(methods::HOOKS_SUBSCRIBE) {
        return Some("hooks.subscribe is no longer granted to this peer");
    }
    if !proto::headless::is_public_with(event, &crate::headless::public_extra(&conn.host)) {
        return Some("the event is no longer public");
    }
    None
}

fn hook_callback(conn: &Rc<Conn>, h: &proto::HookSpec, category: DispatchCategory) -> mlua::Result<Function> {
    let lua = conn.host.lua();
    let weak = Rc::downgrade(conn);
    let event = h.event.clone();
    let policy = category == DispatchCategory::Policy;
    let mode = if policy { proto::HookMode::Policy } else { h.mode };
    lua.create_async_function(move |lua, args: MultiValue| {
        let weak = weak.clone();
        let event = event.clone();
        // read before the first await: what the producer is dispatching (waterfall or not)
        let replaces = mare_kernel::dispatch_replaces();
        async move {
            let deny = |lua: &mlua::Lua, why: &str| -> mlua::Result<Value> {
                let t = lua.create_table()?;
                t.set("decision", "deny")?;
                t.set("reason", format!("RPC host hook: {why}"))?;
                Ok(Value::Table(t))
            };
            let Some(conn) = weak.upgrade() else {
                return if policy {
                    deny(&lua, "disconnected")
                } else {
                    Err(mlua::Error::runtime(format!("RPC host hook {event} disconnected")))
                };
            };
            if !policy && mode == proto::HookMode::Policy {
                return Err(mlua::Error::runtime(format!(
                    "RPC host hook {event} subscribed in policy mode cannot handle non-policy dispatch"
                )));
            }
            if !conn.caps.borrow().hooks {
                return match category {
                    DispatchCategory::Policy => deny(&lua, "capabilities.hooks is required"),
                    DispatchCategory::Checked => Err(mlua::Error::runtime(format!(
                        "RPC host hook {event} failed: capabilities.hooks is required"
                    ))),
                    DispatchCategory::Observer => Ok(Value::Nil),
                };
            }
            // The session may withdraw what it granted while the hook stays registered: a
            // peer's hook is checked again on every delivery (as its event stream is).
            if let Some(why) = peer_hook_revoked(&conn, &event) {
                return if policy { deny(&lua, why) } else { Ok(Value::Nil) };
            }
            let projected = match mare_kernel::project_event_args(&lua, &event, args) {
                Ok(projected) => projected,
                Err(why) => {
                    return if policy {
                        deny(&lua, &format!("argument conversion failed: {why}"))
                    } else {
                        Err(mlua::Error::runtime(format!("RPC host hook {event} argument conversion failed: {why}")))
                    };
                }
            };
            let params = match serde_json::to_value(proto::HookCallParams {
                event: event.clone(),
                mode,
                args: projected.json_args.clone(),
                hook: None,
                next_id: None,
            }) {
                Ok(params) => params,
                Err(why) => {
                    return if policy {
                        deny(&lua, &format!("hook params serialization failed: {why}"))
                    } else {
                        Err(mlua::Error::runtime(format!("RPC host hook {event} params serialization failed: {why}")))
                    };
                }
            };
            let Some(v) = conn.call(methods::HOOK_CALL, params).await else {
                // timeout / disconnect / error reply
                return if policy {
                    deny(&lua, "no answer (timeout or disconnect)")
                } else {
                    Err(mlua::Error::runtime(format!(
                        "RPC host hook {event} failed: no answer (timeout, disconnect, or error)"
                    )))
                };
            };
            let r: proto::HookCallResult = match serde_json::from_value(v) {
                Ok(r) => r,
                Err(e) if policy => return deny(&lua, &format!("invalid answer: {e}")),
                Err(e) => return Err(mlua::Error::runtime(format!("RPC host hook {event} invalid answer: {e}"))),
            };
            match (mode, r.value) {
                (proto::HookMode::Policy, None | Some(J::Null))
                | (proto::HookMode::Emit, _)
                | (_, None)
                | (_, Some(J::Null)) => Ok(Value::Nil),
                // a vote is its own value: it need not carry the (projected) argument back
                (proto::HookMode::Policy, Some(v)) => match mare_kernel::answer_to_lua(&lua, &v) {
                    Ok(value) => Ok(value),
                    Err(e) => deny(&lua, &format!("invalid answer: {e}")),
                },
                // only a waterfall's answer replaces the argument and must restore it; a bail
                // result is its own value (by what the producer dispatched, not the subscription)
                (_, Some(v)) if replaces => mare_kernel::restore_event_result(&lua, &projected, &v),
                (_, Some(v)) => mare_kernel::answer_to_lua(&lua, &v),
            }
        }
    })
}
