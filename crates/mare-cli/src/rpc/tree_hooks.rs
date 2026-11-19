//! Connection fiber & remote-hook authorization probe on the cordis tree (CK-E / API6 B16, SPEC 5.8.3).
//! Every connection is a fiber of the `rpc` host plugin (`mare_kernel/plugins/rpc.lua`), and
//! services/hooks invoked through [`connection_ctx`] or `service_rpc` belong to that connection's
//! lifetime.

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
    fn revoked(&self, event: &str) -> Option<String> {
        let conn = self.0.upgrade()?;
        if conn.is_owner() {
            return None;
        }
        if !conn.allowed("hooks.subscribe") {
            return Some("hooks.subscribe is no longer granted to this peer".into());
        }
        if !conn.host.kernel.is_public_declared_event(event)
            && !proto::headless::is_public_with(event, &crate::headless::public_extra(&conn.host))
        {
            return Some("the event is no longer public".into());
        }
        None
    }

    fn callbacks_active(&self) -> bool {
        self.0.upgrade().is_some_and(|conn| conn.caps.borrow().callbacks)
    }

    fn subscribe_refused(&self, event: &str) -> Option<String> {
        let conn = self.0.upgrade()?;
        if conn.host.kernel.is_spi_event(event) {
            return Some(format!("`{event}` is `expose = \"spi\"` and cannot be subscribed remotely"));
        }
        if !conn.is_owner()
            && !conn.host.kernel.is_public_declared_event(event)
            && !proto::headless::is_public_with(event, &crate::headless::public_extra(&conn.host))
        {
            return Some(format!("not a public event for a peer hook: {event}"));
        }
        None
    }
}

/// On the tree: the connection's fiber and its remote-hook probe. No-op on the Rust engine.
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

/// The connection is gone: its fiber (and every hook on it) and its probe.
pub(super) async fn disconnect(conn: &Rc<Conn>) {
    if let Some(rpc) = rpc_service(conn)
        && let Ok(invoke) = invoker(conn)
        && let Err(error) = invoke.call_async::<mlua::Value>((rpc, "disconnect", conn.ctx_id)).await
    {
        tracing::warn!("rpc connection fiber dispose: {error}");
    }
    conn.host.kernel.set_remote_channel(conn.ctx_id, None);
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
