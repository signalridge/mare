//! Connection fiber & remote-hook authorization probe on the cordis tree (CK-E / API6 B16, SPEC 5.8.3).
//! Every connection is a fiber of the `rpc` host plugin (`mare_kernel/plugins/rpc.lua`), and
//! services/hooks invoked through [`connection_ctx`] or `service_rpc` belong to that connection's
//! lifetime.

use super::*;

/// The `rpc` host plugin's service, once the tree is booted.
fn rpc_service(host: &Host) -> Option<Table> {
    match host.kernel.service("rpc") {
        Some(mlua::Value::Table(t)) => Some(t),
        _ => None,
    }
}

/// `svc[m](svc, ...)`: the service is cordis's traceable proxy, whose methods are callable tables;
/// settle any returned Cordis Future so disconnect awaits async effect cleanups.
fn invoker(host: &Host) -> mlua::Result<Function> {
    host.lua()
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

struct ConnRemote {
    conn: std::rc::Weak<Conn>,
    host: std::sync::Weak<Host>,
}

impl mare_kernel::RemoteChannel for ConnRemote {
    fn revoked(&self, event: &str) -> Option<String> {
        let conn = self.conn.upgrade()?;
        if conn.is_owner() {
            return None;
        }
        let fallback = conn.rpc.anchor_host();
        let host = self.host.upgrade();
        let host = host.as_deref().or(fallback.as_deref()).unwrap_or(&conn.host);
        if !super::services::permits_on(&conn, host, "hooks", "subscribe") {
            return Some("hooks.subscribe is no longer granted to this peer".into());
        }
        if !host.kernel.is_public_declared_event(event) {
            return Some("the event is no longer public".into());
        }
        None
    }

    fn callbacks_active(&self) -> bool {
        self.conn.upgrade().is_some_and(|conn| conn.caps.borrow().callbacks)
    }

    fn subscribe_refused(&self, event: &str) -> Option<String> {
        let conn = self.conn.upgrade()?;
        let fallback = conn.rpc.anchor_host();
        let host = self.host.upgrade();
        let host = host.as_deref().or(fallback.as_deref()).unwrap_or(&conn.host);
        if host.kernel.is_spi_event(event) {
            return Some(format!("`{event}` is `expose = \"spi\"` and cannot be subscribed remotely"));
        }
        if !conn.is_owner() && !host.kernel.is_public_declared_event(event) {
            return Some(format!("not a public event for a peer hook: {event}"));
        }
        None
    }
}

/// On the tree: the connection's fiber and its remote-hook probe on `host`. No-op on the Rust engine.
pub(super) async fn connect_host(conn: &Rc<Conn>, _session_id: &str, host: &Arc<Host>, ctx_id: u64) {
    let kernel = &host.kernel;
    kernel.set_remote_channel(
        ctx_id,
        Some(Rc::new(ConnRemote { conn: Rc::downgrade(conn), host: Arc::downgrade(host) })),
    );
    if let Some(rpc) = rpc_service(host)
        && let Ok(invoke) = invoker(host)
    {
        match invoke.call_async::<mlua::Value>((rpc, "connect", ctx_id)).await {
            Ok(mlua::Value::Table(fiber)) => {
                if conn.fiber_uid.get().is_none()
                    && let Ok(uid) = fiber.get::<u64>("uid")
                {
                    conn.fiber_uid.set(Some(uid));
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("rpc connection fiber: {error}"),
        }
    }
}

/// The connection is gone from `host`: dispose its fiber (and every hook on it) and its probe.
pub(super) async fn disconnect_host(host: &Arc<Host>, ctx_id: u64) {
    if let Some(rpc) = rpc_service(host)
        && let Ok(invoke) = invoker(host)
        && let Err(error) = invoke.call_async::<mlua::Value>((rpc, "disconnect", ctx_id)).await
    {
        tracing::warn!("rpc connection fiber dispose: {error}");
    }
    host.kernel.set_remote_channel(ctx_id, None);
}

/// The connection fiber's cordis ctx on `host` (`rpc:context(id)`), or None.
pub(super) fn connection_ctx_on(host: &Host, ctx_id: u64) -> Option<mlua::Value> {
    let rpc = rpc_service(host)?;
    match invoker(host).ok()?.call::<mlua::Value>((rpc, "context", ctx_id)) {
        Ok(mlua::Value::Nil) | Err(_) => None,
        Ok(ctx) => Some(ctx),
    }
}

/// [`connection_ctx_on`] as the table a host registration takes (`Kernel::host_on` / `host_voter`):
/// an error once the connection is closed.
pub(super) fn connection_table_on(host: &Host, ctx_id: u64) -> mlua::Result<Table> {
    connection_ctx_on(host, ctx_id)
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

/// `name:method(...)` as the connection on `host`: the service is read through the connection's fiber.
pub(super) async fn connection_call_on<R: mlua::FromLuaMulti>(
    host: &Host,
    ctx_id: u64,
    name: &str,
    method: &str,
    args: impl mlua::IntoLuaMulti,
) -> mlua::Result<R> {
    let unavailable = || mlua::Error::runtime(format!("service `{name}` is not available"));
    let ctx = connection_ctx_on(host, ctx_id).ok_or_else(unavailable)?;
    // compiled once per VM; a traced method is a callable table, so the call is made in Lua
    const KEY: &str = "mare.rpc_connection_call";
    let lua = host.lua();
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

/// `services.register` on the tree for `host`/`ctx_id`.
pub(super) async fn provide_on(
    host: &Host,
    ctx_id: u64,
    name: &str,
    implementation: mlua::Value,
    options: Table,
) -> mlua::Result<mlua::Value> {
    let rpc = rpc_service(host).ok_or_else(|| mlua::Error::runtime("the rpc host plugin is not running"))?;
    mare_shared::lua::call_async(
        host.lua(),
        &invoker(host)?,
        (rpc, "provide", ctx_id, name.to_string(), implementation, options),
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
