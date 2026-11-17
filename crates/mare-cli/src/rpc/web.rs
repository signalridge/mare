//! Public web service RPC. Backend code remains in the registered provider.
use super::*;

fn kind_name(kind: &proto::WebKind) -> &'static str {
    match kind {
        proto::WebKind::Search => "search",
        proto::WebKind::Fetch => "fetch",
    }
}

pub(super) async fn inspect(conn: &Rc<Conn>, method: &str, kind: proto::WebKind) -> Result<J> {
    let lua = conn.host.lua();
    let args = MultiValue::from_vec(vec![Value::String(lua.create_string(kind_name(&kind))?)]);
    let result = conn.host.call_service("web", method, args).await.map_err(|e| map_web_error(lua, e))?;
    Ok(lua_to_json(lua, result.into_iter().next().unwrap_or(Value::Nil))?)
}

pub(super) async fn invoke(conn: &Rc<Conn>, kind: proto::WebKind, request: J, timeout: Option<u64>) -> Result<J> {
    let timeout = timeout.unwrap_or(30_000);
    anyhow::ensure!((1..=300_000).contains(&timeout), "timeoutMs must be in 1..=300000");
    let lua = conn.host.lua();
    let parent = request_cancel();
    if parent.is_cancelled() {
        return Err(anyhow::Error::new(web_cancelled()));
    }
    let cancel = parent.child_token();
    let context = lua.create_table()?;
    context.set("cancel", lua.create_userdata(mare_binding::task::Token(cancel.clone()))?)?;
    context.set("cwd", conn.host.cwd.to_string_lossy().as_ref())?;
    let args = MultiValue::from_vec(vec![json_to_lua(lua, &request)?, Value::Table(context)]);
    let call = conn.host.call_service_confined("web", kind_name(&kind), args);
    tokio::pin!(call);
    let interrupted = tokio::select! {
        value = &mut call => {
            let value = value.map_err(|e| map_web_error(lua, e))?;
            return checked_result(&kind, lua_to_json(lua, value.into_iter().next().unwrap_or(Value::Nil))?)
                .map_err(|e| map_web_error(lua, e));
        }
        _ = parent.cancelled() => ("cancelled", "WEB_CANCELLED"),
        _ = tokio::time::sleep(Duration::from_millis(timeout)) => ("timed_out", "WEB_TIMEOUT"),
    };
    cancel.cancel();
    // The registry's cancellation branch must settle and remove its active-call lease.
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut call).await;
    Err(anyhow::Error::new(mare_shared::errors::Coded { code: interrupted.0, message: interrupted.1.into() }))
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

pub(super) async fn register(conn: &Rc<Conn>, params: proto::WebBackendParams) -> Result<()> {
    anyhow::ensure!(conn.caps.borrow().web, "capabilities.web is required");
    anyhow::ensure!(params.id.len() <= 64, "backend id exceeds 64 bytes");
    anyhow::ensure!(conn.owned_disposers.borrow().len() < 64, "connection registration limit exceeded");
    let key = format!("web:{}:{}", kind_name(&params.kind), params.id);
    anyhow::ensure!(!conn.owned_disposers.borrow().contains_key(&key), "WEB_DUPLICATE_PROVIDER");
    let lua = conn.host.lua();
    let definition = lua.create_table()?;
    definition.set("id", params.id.clone())?;
    // A reverse callback runs outside the local sandbox: the registry refuses it under a policy.
    definition.set("unconfined", true)?;
    let available = Rc::downgrade(conn);
    definition.set(
        "available",
        lua.create_function(move |_, _: Value| {
            Ok(available.upgrade().is_some_and(|c| !c.closed.get() && c.caps.borrow().web))
        })?,
    )?;
    let weak = Rc::downgrade(conn);
    let kind = params.kind.clone();
    let id = params.id;
    definition.set(
        kind_name(&params.kind),
        lua.create_async_function(move |lua, (request, context): (Value, Table)| {
            let weak = weak.clone();
            let kind = kind.clone();
            let id = id.clone();
            async move {
                let conn = weak.upgrade().ok_or_else(|| mlua::Error::runtime("WEB_DISCONNECTED"))?;
                if !conn.caps.borrow().web {
                    return Err(mlua::Error::runtime("capabilities.web is required"));
                }
                let token = context.get::<AnyUserData>("cancel")?.borrow::<mare_binding::task::Token>()?.0.clone();
                let params = serde_json::to_value(proto::WebCallbackParams {
                    kind: kind.clone(),
                    id,
                    request: mare_shared::lua::strict_lua_to_json(&lua, request)?,
                })
                .map_err(mlua::Error::external)?;
                let result = tokio::select! {
                    _ = token.cancelled() => return Err(mlua::Error::external(web_cancelled())),
                    response = conn.call_result(methods::WEB_CALL, params, Some(conn.timeout.get())) => {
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
    // the connection is the caller: the backend is an effect of its fiber (CK-3)
    let method = format!("register_{}", kind_name(&params.kind));
    let out =
        tree_hooks::call_as(conn, "web", &method, mlua::IntoLuaMulti::into_lua_multi(definition, conn.host.lua())?)
            .await?;
    let Some(mlua::Value::Function(dispose)) = out.into_iter().next() else {
        anyhow::bail!("web.{method} returned no disposer");
    };
    conn.owned_disposers.borrow_mut().insert(key, dispose);
    Ok(())
}

pub(super) async fn unregister(conn: &Rc<Conn>, params: proto::WebBackendParams) -> Result<()> {
    let key = format!("web:{}:{}", kind_name(&params.kind), params.id);
    let dispose = conn.owned_disposers.borrow_mut().remove(&key);
    if let Some(dispose) = dispose {
        dispose.call_async::<()>(()).await?;
    }
    Ok(())
}

/// A web call cancelled by its parent: `cancelled` for every caller.
fn web_cancelled() -> mare_shared::errors::Coded {
    mare_shared::errors::Coded { code: "cancelled", message: "WEB_CANCELLED".into() }
}

/// Map `WEB_*` domain errors from the `web` service to SPEC 5.8.1 core codes so their structured
/// `WEB_*` message is preserved across RPC instead of being masked as `internal`.
fn map_web_error(lua: &mlua::Lua, err: anyhow::Error) -> anyhow::Error {
    if err.chain().any(|c| {
        c.is::<mare_kernel::ServiceCallError>()
            || c.is::<mare_shared::errors::Coded>()
            || c.downcast_ref::<mlua::Error>().is_some_and(|l| l.downcast_ref::<mare_shared::errors::Coded>().is_some())
    }) {
        return err;
    }
    let err = super::coded(lua, err);
    if err.chain().any(|c| c.is::<mare_kernel::ServiceCallError>()) {
        return err;
    }
    let msg = mare_shared::errors::internal_message(&err.to_string());
    let code = if msg.starts_with("WEB_BLOCKED_URL") || msg.starts_with("WEB_DENIED") {
        "denied"
    } else if msg.starts_with("WEB_CANCELLED") || msg.starts_with("WEB_ABORTED") {
        "cancelled"
    } else if msg.starts_with("WEB_TIMEOUT")
        || msg.starts_with("WEB_CALLBACK_TIMEOUT")
        || msg.starts_with("WEB_FETCH_TIMEOUT")
    {
        "timed_out"
    } else if msg.starts_with("WEB_INVALID_") || msg.starts_with("WEB_DUPLICATE_PROVIDER") {
        "invalid_arguments"
    } else if msg.starts_with("WEB_UNSUPPORTED_") {
        "unsupported"
    } else if msg.starts_with("WEB_DECODE_ERROR")
        || msg.starts_with("WEB_HTML_ERROR")
        || msg.starts_with("WEB_RESPONSE_TOO_LARGE")
        || msg.starts_with("WEB_RESULT_TOO_LARGE")
    {
        "invalid_result"
    } else if msg.starts_with("WEB_") {
        "unavailable"
    } else {
        return err;
    };
    anyhow::Error::new(mare_shared::errors::Coded { code, message: msg })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_web_error_maps_web_fetch_timeout_to_timed_out() {
        let lua = mlua::Lua::new();
        let err = anyhow::Error::new(mlua::Error::runtime("WEB_FETCH_TIMEOUT: request timed out"));
        let mapped = map_web_error(&lua, err);
        let coded = mapped.downcast_ref::<mare_shared::errors::Coded>().expect("expected Coded error");
        assert_eq!(coded.code, "timed_out");
        assert!(coded.message.starts_with("WEB_FETCH_TIMEOUT"), "{}", coded.message);
    }
}
