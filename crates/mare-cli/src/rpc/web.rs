//! Public web service RPC. Backend code remains in the registered provider.
use super::*;

fn kind_name(kind: &proto::WebKind) -> &'static str {
    match kind {
        proto::WebKind::Search => "search",
        proto::WebKind::Fetch => "fetch",
    }
}

fn checked_result(kind: &proto::WebKind, result: J) -> Result<J> {
    anyhow::ensure!(serde_json::to_vec(&result)?.len() <= 2_000_000, "WEB_RESULT_TOO_LARGE");
    match kind {
        proto::WebKind::Search => {
            serde_json::from_value::<proto::WebSearchResult>(result.clone())?;
        }
        proto::WebKind::Fetch => {
            serde_json::from_value::<proto::WebFetchResult>(result.clone())?;
        }
    }
    Ok(result)
}

pub(super) async fn register(conn: &Rc<Conn>, params: proto::WebBackendParams) -> Result<String> {
    anyhow::ensure!(conn.caps.borrow().callbacks, "capabilities.callbacks is required");
    anyhow::ensure!(params.id.len() <= 64, "backend id exceeds 64 bytes");
    anyhow::ensure!(
        conn.host.kernel.owner_registrations_matching(conn.ctx_id, "web:").len() < 64,
        "connection registration limit exceeded"
    );
    let prefix = format!("web:{}:{}:", kind_name(&params.kind), params.id);
    anyhow::ensure!(
        conn.host.kernel.owner_registrations_matching(conn.ctx_id, &prefix).is_empty(),
        "WEB_DUPLICATE_PROVIDER"
    );
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let reg_id = format!("{prefix}{n}");
    let lua = conn.host.lua();
    let definition = lua.create_table()?;
    definition.set("id", params.id.clone())?;
    // A reverse callback runs outside the local sandbox: the registry refuses it under a policy.
    definition.set("unconfined", true)?;
    let available = Rc::downgrade(conn);
    definition.set(
        "available",
        lua.create_function(move |_, _: Value| {
            Ok(available.upgrade().is_some_and(|c| !c.closed.get() && c.caps.borrow().callbacks))
        })?,
    )?;
    let weak = Rc::downgrade(conn);
    let kind = params.kind.clone();
    let id = params.id;
    let reg_id_cb = reg_id.clone();
    definition.set(
        kind_name(&params.kind),
        lua.create_async_function(move |lua, (request, context): (Value, Table)| {
            let weak = weak.clone();
            let kind = kind.clone();
            let id = id.clone();
            let reg_id = reg_id_cb.clone();
            async move {
                let conn = weak.upgrade().ok_or_else(|| mlua::Error::runtime("WEB_DISCONNECTED"))?;
                if !conn.caps.borrow().callbacks {
                    return Err(mlua::Error::runtime("capabilities.callbacks is required"));
                }
                let token = context.get::<AnyUserData>("cancel")?.borrow::<mare_binding::task::Token>()?.0.clone();
                let session_id = super::services::open_session(&conn).await.map(|(sid, _)| sid);
                let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
                let cb_params = serde_json::to_value(proto::CallbackCallParams {
                    registration_id: reg_id,
                    callback: kind_name(&kind).into(),
                    session_id,
                    turn_id,
                    call_id: None,
                    caller_id: None,
                    arguments: json!({
                        "kind": kind.clone(),
                        "id": id,
                        "request": mare_shared::lua::strict_lua_to_json(&lua, request)?,
                    }),
                })
                .map_err(mlua::Error::external)?;
                let result = tokio::select! {
                    _ = token.cancelled() => return Err(mlua::Error::external(web_cancelled())),
                    response = conn.call_result(methods::CALLBACK_CALL, cb_params, Some(conn.timeout.get())) => {
                        response.map_err(|e| {
                            let code = match e {
                                mare_kernel::ServiceCallError::CallbackDisconnected => "DISCONNECTED",
                                mare_kernel::ServiceCallError::CallbackTimeout => "TIMEOUT",
                                _ => "ERROR",
                            };
                            mlua::Error::runtime(format!("WEB_CALLBACK_{code}"))
                        })?
                    }
                };
                let checked = checked_result(&kind, result).map_err(mlua::Error::external)?;
                mare_shared::lua::json_to_lua_lossless(&lua, &checked)
            }
        })?,
    )?;
    if conn.host.service_table("web").is_none() {
        anyhow::bail!("web service is unavailable");
    }
    // Access control already checked this RPC connection for `web.register`; call the Lua
    // registration method with host authority through the connection's ctx so the registration
    // stays owned by the connection fiber (CK-3) even for a permitted `--peer`.
    let method = format!("register_{}", kind_name(&params.kind));
    let out: mlua::Value =
        mare_shared::authority::act_for(None, tree_hooks::connection_call(conn, "web", &method, definition)).await?;
    let dispose = tree_hooks::release_fn(conn.host.lua(), out)?;
    conn.host.kernel.insert_connection_registration(
        conn.ctx_id,
        Some(reg_id.clone()),
        Value::Function(dispose),
        None,
    )?;
    Ok(reg_id)
}

/// A web call cancelled by its parent: `cancelled` for every caller.
fn web_cancelled() -> mare_shared::errors::Coded {
    mare_shared::errors::Coded { code: "cancelled", message: "WEB_CANCELLED".into() }
}
