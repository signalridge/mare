//! Host tools and hooks registered on the connection ctx (tools service, kernel listeners).

use super::*;

/// Register a host tool through the tools service, owned by the connection ctx.
pub(super) async fn register_tool(conn: &Rc<Conn>, t: proto::ToolSpec) -> mlua::Result<()> {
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
            let call_id = format!("call-{n}");
            let params = serde_json::to_value(proto::ToolCallParams {
                name: name.clone(),
                call_id,
                arguments: mare_shared::lua::strict_lua_to_json(&lua, args)?,
            })
            .unwrap_or(J::Null);
            // abort (Esc / `abort`) cancels the wait
            let token = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<AnyUserData>>("cancel").ok().flatten())
                .and_then(|ud| ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()));
            let res = match token {
                Some(tok) => tokio::select! {
                    r = conn.call(methods::TOOL_CALL, params) => r,
                    _ = tok.cancelled() => return err_result(&lua, "aborted"),
                },
                None => conn.call(methods::TOOL_CALL, params).await,
            };
            let Some(v) = res else {
                return err_result(&lua, &format!("host tool `{name}` did not respond"));
            };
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
            Ok(out)
        }
    })?;
    def.set("execute", execute)?;
    // runs in the host process: not confined by the local sandbox (SPEC §3.6) — declared so
    // the permissions layer requires approval under safe/auto and says so
    def.set("unconfined", true)?;
    def.set("side_effect", if t.readonly { "read" } else { "external" })?;
    let register: Function = tools.get("register")?;
    register.call_async::<()>((tools, conn.ctx.clone(), t.name, def)).await
}

fn err_result(lua: &mlua::Lua, msg: &str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("content", msg)?;
    t.set("is_error", true)?;
    Ok(t)
}

pub(super) fn is_policy_hook(mode: proto::HookMode) -> bool {
    mode == proto::HookMode::Policy
}

/// Subscribe a host hook as a kernel listener on the connection ctx.
pub(super) fn subscribe_hook(conn: &Rc<Conn>, h: proto::HookSpec) -> mlua::Result<()> {
    let observer = hook_callback(conn, &h, is_policy_hook(h.mode))?;
    let policy = hook_callback(conn, &h, true)?;
    conn.host.kernel.on_dispatch(conn.ctx_id, &h.event, observer, policy, h.priority)?;
    Ok(())
}

fn hook_callback(conn: &Rc<Conn>, h: &proto::HookSpec, policy: bool) -> mlua::Result<Function> {
    let lua = conn.host.lua();
    let weak = Rc::downgrade(conn);
    let event = h.event.clone();
    let mode = if policy { proto::HookMode::Policy } else { h.mode };
    lua.create_async_function(move |lua, args: MultiValue| {
        let weak = weak.clone();
        let event = event.clone();
        async move {
            let deny = |lua: &mlua::Lua, why: &str| -> mlua::Result<Value> {
                let t = lua.create_table()?;
                t.set("decision", "deny")?;
                t.set("reason", format!("RPC host hook: {why}"))?;
                Ok(Value::Table(t))
            };
            let Some(conn) = weak.upgrade() else {
                return if policy { deny(&lua, "disconnected") } else { Ok(Value::Nil) };
            };
            if !conn.caps.borrow().hooks {
                return if policy { deny(&lua, "capabilities.hooks is required") } else { Ok(Value::Nil) };
            }
            let mut jargs = vec![];
            for a in args {
                jargs.push(lua_to_json(&lua, a).unwrap_or(J::Null));
            }
            let params = serde_json::to_value(proto::HookCallParams { event: event.clone(), mode, args: jargs })
                .unwrap_or(J::Null);
            let Some(v) = conn.call(methods::HOOK_CALL, params).await else {
                // timeout / disconnect / error reply
                return if policy { deny(&lua, "no answer (timeout or disconnect)") } else { Ok(Value::Nil) };
            };
            let r: proto::HookCallResult = match serde_json::from_value(v) {
                Ok(r) => r,
                Err(e) if policy => return deny(&lua, &format!("invalid answer: {e}")),
                Err(_) => proto::HookCallResult::default(),
            };
            match (mode, r.value) {
                (proto::HookMode::Policy, None | Some(J::Null)) if event == "net/approval" => {
                    deny(&lua, "network approval requires an explicit decision")
                }
                (proto::HookMode::Policy, None | Some(J::Null)) => Ok(Value::Nil),
                (proto::HookMode::Emit, _) | (_, None) | (_, Some(J::Null)) => Ok(Value::Nil),
                (_, Some(v)) => json_to_lua(&lua, &v),
            }
        }
    })
}
