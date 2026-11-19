//! Remote hooks on the cordis tree (CK-E, SPEC 5.8.3 parts four and seven; fidelity A3). Every
//! connection is a fiber of the `rpc` host plugin (mare_kernel/plugins/rpc.lua); a hook is an
//! ordinary listener on it whose body is one reverse request through this connection's
//! [`mare_kernel::RemoteChannel`]. Remote participants attach to asynchronous dispatch only: an
//! event the protocol does not list for remote participants (mare-protocol `REMOTE_HOOKS`), or a
//! synchronous mode, is refused with `invalid_arguments`. A policy-mode hook is a voter of the
//! `policy` service.

use super::*;

/// The `rpc` host plugin's service, once the tree is booted.
fn rpc_service(conn: &Conn) -> Option<Table> {
    match conn.host.kernel.service("rpc") {
        Some(mlua::Value::Table(t)) => Some(t),
        _ => None,
    }
}

/// `svc[m](svc, ...)`: the service is cordis's traceable proxy, whose methods are callable tables;
/// settle any returned Cordis Future so disconnect awaits async effect cleanups.
fn invoker(conn: &Conn) -> mlua::Result<Function> {
    conn.host
        .lua()
        .load(
            r#"local svc, m = ...
local r = svc[m](svc, select(3, ...))
local ok, cordis = pcall(require, "cordis")
if ok and cordis.future.isThenable(r) then cordis.await(r) end
return r"#,
        )
        .set_name("=rpc-invoke")
        .into_function()
}

struct ConnRemote(std::rc::Weak<Conn>);

impl mare_kernel::RemoteChannel for ConnRemote {
    fn request(
        &self,
        method: &str,
        params: J,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<J, mare_kernel::ServiceCallError>>>> {
        let (conn, method) = (self.0.clone(), method.to_owned());
        Box::pin(async move {
            let Some(conn) = conn.upgrade() else { return Err(mare_kernel::ServiceCallError::CallbackDisconnected) };
            // a hook registered while the client had capabilities.hooks is not asked once it
            // withdrew them: a voter's call fails (a deny), a waterfall step fails closed
            if method.starts_with("hook.") && !conn.caps.borrow().hooks {
                return Err(mare_kernel::ServiceCallError::coded(
                    "denied",
                    "the client withdrew capabilities.hooks: its hooks are not asked",
                ));
            }
            let hook = if method == "hook.call" {
                let field = |name| {
                    params.get(name).and_then(J::as_str).map(str::to_owned).ok_or_else(|| {
                        mare_kernel::ServiceCallError::coded("denied", "remote hook has no registration or event")
                    })
                };
                Some((field("hook")?, field("event")?))
            } else {
                None
            };
            let reply = conn.call_result(&method, params, Some(conn.timeout.get())).await?;
            if let Some((hook, event)) = hook {
                if !conn.tree_hooks.borrow().contains_key(&hook) {
                    return Err(mare_kernel::ServiceCallError::coded("denied", "the hook was unsubscribed"));
                }
                if !conn.caps.borrow().hooks {
                    return Err(mare_kernel::ServiceCallError::coded(
                        "denied",
                        "the client withdrew capabilities.hooks",
                    ));
                }
                if let Some(reason) = Self(Rc::downgrade(&conn)).revoked(&event) {
                    return Err(mare_kernel::ServiceCallError::coded("denied", reason));
                }
            }
            Ok(reply)
        })
    }
    fn revoked(&self, event: &str) -> Option<String> {
        let conn = self.0.upgrade()?;
        if conn.is_owner() {
            return None;
        }
        if !conn.allowed(methods::HOOKS_SUBSCRIBE) {
            return Some("hooks.subscribe is no longer granted to this peer".into());
        }
        if !proto::headless::is_public_with(event, &crate::headless::public_extra(&conn.host)) {
            return Some("the event is no longer public".into());
        }
        None
    }
    fn notify(&self, method: &str, params: J) {
        if let Some(conn) = self.0.upgrade()
            && (!method.starts_with("hook.") || conn.caps.borrow().hooks)
        {
            conn.notify(method, params);
        }
    }
}

/// On the tree: the connection's fiber and its reverse channel. No-op on the Rust engine.
pub(super) async fn connect(conn: &Rc<Conn>) {
    let kernel = &conn.host.kernel;
    kernel.set_remote_hooks(proto::headless::REMOTE_HOOKS);
    kernel.set_remote_channel(conn.ctx_id, Some(Rc::new(ConnRemote(Rc::downgrade(conn)))));
    if let Some(rpc) = rpc_service(conn)
        && let Ok(invoke) = invoker(conn)
    {
        match invoke.call_async::<mlua::Value>((rpc, "connect", conn.ctx_id)).await {
            Ok(mlua::Value::Table(fiber)) => {
                if let Ok(uid) = fiber.get::<u64>("uid") {
                    conn.fiber_uid.set(Some(uid));
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("rpc connection fiber: {error}"),
        }
    }
}

/// The connection is gone: its fiber (and every hook on it) and its channel.
pub(super) async fn disconnect(conn: &Rc<Conn>) {
    if let Some(rpc) = rpc_service(conn)
        && let Ok(invoke) = invoker(conn)
        && let Err(error) = invoke.call_async::<mlua::Value>((rpc, "disconnect", conn.ctx_id)).await
    {
        tracing::warn!("rpc connection fiber dispose: {error}");
    }
    conn.host.kernel.set_remote_channel(conn.ctx_id, None);
}

fn mode_name(mode: proto::HookMode) -> Option<&'static str> {
    match mode {
        proto::HookMode::Emit => Some("emit"),
        proto::HookMode::Parallel => Some("parallel"),
        proto::HookMode::Serial => Some("serial"),
        proto::HookMode::Waterfall => Some("waterfall"),
        // synchronous on the tree (fidelity A3): never remote
        proto::HookMode::Bail | proto::HookMode::Policy => None,
    }
}

/// The connection fiber's cordis ctx on the tree (`rpc:context(id)`), or None (the Rust engine,
/// or the connection is closed). Calling a service with it makes the connection the caller; what a
/// call registers is an effect of the connection's fiber, withdrawn when the connection ends.
pub(super) fn connection_ctx(conn: &Rc<Conn>) -> Option<mlua::Value> {
    let rpc = rpc_service(conn)?;
    match invoker(conn).ok()?.call::<mlua::Value>((rpc, "context", conn.ctx_id)) {
        Ok(mlua::Value::Nil) | Err(_) => None,
        Ok(ctx) => Some(ctx),
    }
}

/// [`connection_ctx`] as the table a host registration takes (`Kernel::host_on` / `host_voter`):
/// an error once the connection is closed.
pub(super) fn connection_table(conn: &Rc<Conn>) -> mlua::Result<Table> {
    connection_ctx(conn)
        .and_then(|v| v.as_table().cloned())
        .ok_or_else(|| mlua::Error::runtime("the connection is closed"))
}

/// A registration's release as a plain function: the Lua release of a tree registration is the
/// effect's disposer, a callable table (ck2-interface §14.x), which Rust keeps and calls later.
pub(super) fn release_fn(lua: &mlua::Lua, release: mlua::Value) -> mlua::Result<Function> {
    match release {
        mlua::Value::Function(f) => Ok(f),
        mlua::Value::Nil => Err(mlua::Error::runtime("the registration returned no release")),
        other => lua.load("local r = ... return function() return r() end").set_name("=release").call(other),
    }
}

/// `name:method(...)` as the connection: the service is read through the connection's fiber
/// (`ctx:get(name)`), so a mare.Service method's caller (`self.ctx`) is the connection and what it
/// registers is withdrawn with the connection (CK-3). An error off the tree, after the connection
/// closed, or while the service is down.
pub(super) async fn connection_call<R: mlua::FromLuaMulti>(
    conn: &Rc<Conn>,
    name: &str,
    method: &str,
    args: impl mlua::IntoLuaMulti,
) -> mlua::Result<R> {
    let unavailable = || mlua::Error::runtime(format!("service `{name}` is not available"));
    let ctx = connection_ctx(conn).ok_or_else(unavailable)?;
    // compiled once per VM; a traced method is a callable table, so the call is made in Lua
    const KEY: &str = "mare.rpc_connection_call";
    let lua = conn.host.lua();
    let call: Function = match lua.named_registry_value::<Function>(KEY) {
        Ok(f) => f,
        Err(_) => {
            let f = lua.load(CONNECTION_CALL).set_name("=rpc-connection-call").into_function()?;
            lua.set_named_registry_value(KEY, f.clone())?;
            f
        }
    };
    let mut call_args = args.into_lua_multi(lua)?;
    call_args.push_front(mlua::Value::String(lua.create_string(method)?));
    call_args.push_front(mlua::Value::String(lua.create_string(name)?));
    call_args.push_front(ctx);
    call.call_async(call_args).await
}

const CONNECTION_CALL: &str = r#"
local ctx, name, method = ...
local service = ctx:get(name)
if service == nil then error(("service `%s` is not available"):format(name), 0) end
return service[method](service, select(4, ...))
"#;

/// `services.register` on the tree: `rpc:provide(...)` from the connection's fiber, returning the
/// provision's disposer (released with [`mare_kernel::release_disposer`]). Async: the service's
/// fiber is started and waited for (a refused admission is this error).
pub(super) async fn provide(
    conn: &Rc<Conn>,
    name: &str,
    implementation: mlua::Value,
    options: Table,
) -> mlua::Result<mlua::Value> {
    let rpc = rpc_service(conn).ok_or_else(|| mlua::Error::runtime("the rpc host plugin is not running"))?;
    mare_shared::lua::call_async(
        conn.host.lua(),
        &invoker(conn)?,
        (rpc, "provide", conn.ctx_id, name.to_string(), implementation, options),
    )
    .await
}

/// The connection withdrew capabilities.hooks: every continuation it holds (`hooks.next`) is
/// invalidated at once, as for any other revocation (`rpc:invalidate`).
pub(super) async fn withdraw_continuations(conn: &Conn) {
    if let Some(rpc) = rpc_service(conn)
        && let Ok(invoke) = invoker(conn)
        && let Err(error) = invoke
            .call_async::<mlua::Value>((
                rpc,
                "invalidate",
                conn.ctx_id,
                mlua::Value::Nil,
                "the client withdrew capabilities.hooks",
            ))
            .await
    {
        tracing::warn!("rpc continuation invalidate: {error}");
    }
}

/// Withdraw a hook (cordis's effect disposer), its cleanup done before this returns.
pub(super) async fn dispose(conn: &Conn, disposer: mlua::Value) {
    if let Err(error) = mare_kernel::release_disposer(conn.host.lua(), disposer).await {
        tracing::warn!("rpc hook dispose: {error}");
    }
}

/// One remote hook on the tree, returning its dispose: `rpc:voter` for a policy-mode hook (a voter
/// of the policy service), else `rpc:hook` (a listener on the connection's fiber, or a rewriter on
/// a rewrite point).
///
/// The protocol layer has authorized it (capabilities.hooks; for a peer, its `hooks.subscribe`
/// grant and the event's publicity), so it is registered under the rpc layer's own identity, not
/// the restricted grant a peer's request runs under: the policy contract refuses a voter or a
/// rewriter from any restricted work (contracts::admits), as it must for a tool's sandboxed code.
/// What it registers is still the connection's: an effect of its fiber under its owner id,
/// withdrawn with the connection or by `hooks.unsubscribe`, and every delivery checks the grant
/// again ([`ConnRemote::revoked`]).
pub(super) async fn subscribe(
    conn: &Rc<Conn>,
    id: &str,
    hook: &proto::HookSpec,
) -> Result<mlua::Value, proto::RpcError> {
    use mlua::IntoLuaMulti;
    let internal = |error: mlua::Error| proto::RpcError::coded("internal", error.to_string());
    let lua = conn.host.lua();
    let rpc =
        rpc_service(conn).ok_or_else(|| proto::RpcError::coded("internal", "the rpc host plugin is not running"))?;
    let call = invoker(conn).map_err(internal)?;
    let event = hook.event.as_str();
    let (method, args) = if hook.mode == proto::HookMode::Policy {
        ("voter", (call, rpc, "voter", conn.ctx_id, id, event, hook.prepend).into_lua_multi(lua))
    } else {
        let mode = mode_name(hook.mode).ok_or_else(|| {
            proto::RpcError::coded(
                "invalid_arguments",
                format!(
                    "`{event}`: a remote hook attaches to asynchronous dispatch only (emit, parallel, serial, waterfall)"
                ),
            )
        })?;
        ("hook", (call, rpc, "hook", conn.ctx_id, id, event, mode, hook.prepend).into_lua_multi(lua))
    };
    // the plugin raises coded values ({code, message}): read the code off the value, never the text
    let pcall: Function = lua.globals().get("pcall").map_err(internal)?;
    let (ok, value): (bool, mlua::Value) =
        mare_shared::authority::act_for(None, pcall.call_async(args.map_err(internal)?)).await.map_err(internal)?;
    match (ok, value) {
        (true, disposer @ (mlua::Value::Function(_) | mlua::Value::Table(_))) => Ok(disposer),
        (false, mlua::Value::Table(error)) => {
            let code: String = error.get("code").unwrap_or_default();
            let message: String = error.get("message").unwrap_or_default();
            Err(proto::RpcError::coded(&code, message))
        }
        (false, error) => Err(proto::RpcError::coded("internal", error.to_string().unwrap_or_default())),
        (true, other) => {
            Err(proto::RpcError::coded("internal", format!("rpc:{method} returned {}", other.type_name())))
        }
    }
}

/// `hooks.next { nextId }`: the inner value of this connection's remote waterfall step, projected
/// for the wire as the step's own arguments were (runtime-only fields such as a request's `cancel`
/// stay in the process; the answer's `value` is restored onto the original by `hook.call`).
pub(super) async fn next(conn: &Rc<Conn>, params: proto::HooksNextParams) -> Result<J, proto::RpcError> {
    let internal = |message: String| services::error(mare_kernel::internal_error("hooks.next", &message));
    let lua = conn.host.lua();
    let rpc = rpc_service(conn).ok_or_else(|| internal("the rpc host plugin is not running".into()))?;
    let invoke = invoker(conn).map_err(|e| internal(e.to_string()))?;
    // Catch coded Lua errors before crossing into Rust, where their tables become strings.
    let pcall: Function = lua.globals().get("pcall").map_err(|e| internal(e.to_string()))?;
    let (ok, value, event) = pcall
        .call_async::<(bool, mlua::Value, Option<String>)>((invoke, rpc, "next", conn.ctx_id, params.next_id))
        .await
        .map_err(|error| services::error(error.into()))?;
    if !ok {
        if let mlua::Value::Table(error) = &value
            && let (Ok(code), Ok(message)) = (error.get::<String>("code"), error.get::<String>("message"))
        {
            return Err(proto::RpcError::coded(&code, message));
        }
        return Err(match value {
            mlua::Value::Error(error) => services::error((*error).into()),
            other => internal(other.to_string().unwrap_or_default()),
        });
    }
    let projected = mare_kernel::project_event_args(
        conn.host.lua(),
        event.as_deref().unwrap_or_default(),
        mlua::MultiValue::from_vec(vec![value]),
    )
    .map_err(|error| internal(error.to_string()))?;
    let value = projected.json_args.into_iter().next().unwrap_or(J::Null);
    Ok(serde_json::to_value(proto::HooksNextResult { value: Some(value) }).unwrap_or(J::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn release_fn_preserves_a_callable_disposers_future() {
        let lua = mlua::Lua::new();
        let disposer: mlua::Value = lua
            .load(
                r#"
                CLEANED = false
                package.loaded.cordis = {
                    future = { isThenable = function(v) return type(v) == 'table' and v.await ~= nil end },
                    await = function(v) v:await() end,
                }
                return setmetatable({}, { __call = function()
                    return { await = function() CLEANED = true end }
                end })
            "#,
            )
            .eval()
            .unwrap();
        let release = release_fn(&lua, disposer).unwrap();
        mare_kernel::release_disposer(&lua, release).await.unwrap();
        assert!(lua.globals().get::<bool>("CLEANED").unwrap(), "the disposer future was not awaited");
    }
}
