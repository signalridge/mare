//! Host-owned slash command registration, listing, and invocation (`commands.*`).

use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct Registration {
    remove: Function,
    cancel: CancellationToken,
}

fn valid_command_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b))
}

pub(super) async fn withdraw_all(conn: &Rc<Conn>) {
    let entries = std::mem::take(&mut *conn.command_registrations.borrow_mut());
    for registration in entries.values() {
        registration.cancel.cancel();
    }
    for (_, registration) in entries {
        if let Err(error) = mare_kernel::release_disposer(conn.host.lua(), registration.remove).await {
            tracing::warn!("RPC command cleanup: {error}");
        }
    }
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, (i64, String)> {
    let invalid = |message: String| (codes::INVALID_PARAMS, message);
    match method {
        methods::COMMANDS_LIST => {
            let _: proto::EmptyParams = super::params(params).map_err(invalid)?;
            list(conn).await.map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))
        }
        methods::COMMANDS_REGISTER => {
            let def: proto::CommandRegisterParams = params_req(params).map_err(invalid)?;
            register(conn, def).await.map_err(|e| (codes::INVALID_PARAMS, e.to_string()))
        }
        methods::COMMANDS_UNREGISTER => {
            let req: proto::CommandUnregisterParams = params_req(params).map_err(invalid)?;
            let registration = conn.command_registrations.borrow_mut().remove(&req.id);
            let removed = if let Some(registration) = registration {
                registration.cancel.cancel();
                // `removed` is whether this connection's registration existed (§14.x: the Lua release
                // itself answers nothing)
                mare_kernel::release_disposer(conn.host.lua(), registration.remove)
                    .await
                    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?;
                true
            } else {
                false
            };
            Ok(json!({ "removed": removed }))
        }
        _ => Err((codes::METHOD_NOT_FOUND, "unknown command operation".into())),
    }
}

async fn list(conn: &Rc<Conn>) -> mlua::Result<J> {
    let svc =
        conn.host.service_table("commands").ok_or_else(|| mlua::Error::runtime("commands service is not available"))?;
    let list_fn: Function = svc.get("list")?;
    let entries: Table = list_fn.call_async(svc).await?;
    let mut out = Vec::new();
    for pair in entries.sequence_values::<Table>() {
        let t = pair?;
        let name: String = t.get("name")?;
        let description: Option<String> = t.get("description")?;
        let availability = match t.get::<Value>("availability")? {
            Value::Nil => Vec::new(),
            Value::String(s) => vec![s.to_str()?.to_string()],
            Value::Table(arr) => {
                let mut items = Vec::new();
                for v in arr.sequence_values::<String>() {
                    items.push(v?);
                }
                items
            }
            _ => Vec::new(),
        };
        out.push(proto::CommandInfo { name, description, availability });
    }
    Ok(serde_json::to_value(out).unwrap_or(J::Null))
}

async fn register(conn: &Rc<Conn>, def: proto::CommandRegisterParams) -> mlua::Result<J> {
    if !conn.caps.borrow().commands {
        return Err(mlua::Error::runtime("commands callback capability is required"));
    }
    if !valid_command_name(&def.name) {
        return Err(mlua::Error::runtime("invalid command name"));
    }
    if !conn.allowed(&format!("command-register:{}", def.name)) {
        return Err(mlua::Error::runtime("command registration is not allowed on this connection"));
    }
    if conn.command_registrations.borrow().len() >= 64 {
        return Err(mlua::Error::runtime("command registration limit exceeded"));
    }
    let svc =
        conn.host.service_table("commands").ok_or_else(|| mlua::Error::runtime("commands service is not available"))?;
    if !def.replace {
        let get_fn: Function = svc.get("get")?;
        let existing: Value = get_fn.call_async((svc.clone(), def.name.clone())).await?;
        if !existing.is_nil() {
            return Err(mlua::Error::runtime("command already registered; replacement must be explicit"));
        }
    }

    let lua = conn.host.lua();
    let table = lua.create_table()?;
    table.set("description", def.description.clone().unwrap_or_default())?;
    if let Some(avail) = &def.availability {
        let arr = lua.create_table()?;
        for item in avail {
            if !matches!(item.as_str(), "always" | "idle" | "session" | "main") {
                return Err(mlua::Error::runtime(format!("invalid command availability `{item}`")));
            }
            arr.raw_push(item.as_str())?;
        }
        table.set("availability", arr)?;
    }

    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("command-{}-{n}", conn.ctx_id);
    let cancel = CancellationToken::new();

    let weak = Rc::downgrade(conn);
    let reg_id = id.clone();
    let cmd_name = def.name.clone();
    let reg_cancel = cancel.clone();
    let run_fn = lua.create_async_function(move |lua, args: Option<String>| {
        let weak = weak.clone();
        let reg_id = reg_id.clone();
        let cmd_name = cmd_name.clone();
        let reg_cancel = reg_cancel.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return Err(mlua::Error::runtime("RPC host disconnected"));
            };
            if reg_cancel.is_cancelled() || !conn.caps.borrow().commands || conn.closed.get() {
                return Err(mlua::Error::runtime("command registration is no longer active"));
            }
            let params = serde_json::to_value(proto::CommandCallParams {
                registration_id: reg_id,
                name: cmd_name,
                args: args.unwrap_or_default(),
            })
            .map_err(mlua::Error::external)?;
            let req_cancel = super::request_cancel();
            let result = tokio::select! {
                biased;
                _ = reg_cancel.cancelled() => return Err(mlua::Error::runtime("command unregistered")),
                _ = req_cancel.cancelled() => return Err(mlua::Error::runtime("command cancelled")),
                res = conn.call_result(methods::COMMAND_CALL, params, Some(conn.timeout.get())) => res,
            };
            match result {
                Ok(v) => mare_shared::lua::json_to_lua(&lua, &v),
                Err(e) => Err(mlua::Error::external(e)),
            }
        }
    })?;
    table.set("run", run_fn)?;

    // the connection is the caller (CK-3): on the cordis tree the service is read through the
    // connection fiber's ctx, so the registration is an effect of that fiber, withdrawn when the
    // connection ends
    // (without a connection ctx the service itself is called); the release is wrapped as a plain
    // function: the effect disposer is a callable table
    let target: Value = match super::tree_hooks::connection_ctx(conn) {
        Some(cctx) => {
            lua.load("local c, n = ... return c:get(n)").set_name("=rpc/commands.service").call((cctx, "commands"))?
        }
        None => Value::Table(svc),
    };
    let call: Function = lua
        .load("local s, name, def = ... local r = s:register(name, def) return function() r() end")
        .set_name("=rpc/commands.register")
        .into_function()?;
    let remove: Function = call.call_async((target, def.name.clone(), table)).await?;
    conn.command_registrations.borrow_mut().insert(id.clone(), Registration { remove, cancel });
    Ok(json!({ "id": id, "name": def.name }))
}
