//! `prims.rpc` (CK-E, SPEC 5.8.3 parts four and seven; review/ck/cke-rust-plan.md): what the `rpc`
//! host plugin needs from Rust. The kernel does not know the transport: a frontend sets, per
//! connection, the channel its reverse requests go through, and the table of events a remote
//! participant may attach to (mare-protocol `REMOTE_HOOKS`, one source for both faces).
//!
//!   prims.rpc.remote_mode(event) -> mode | nil
//!   prims.rpc.request(conn, method, params) -> result      a reverse request; waits for the answer
//!   prims.rpc.notify(conn, method, params)                  one-way, nothing awaited
//!   prims.rpc.call_hook(conn, params, ...) -> reply          `hook.call` with the event's arguments
//!                                                           projected as for every remote hook
//!                                                           (runtime-only fields out, SPEC 5.8.1);
//!                                                           a waterfall answer's `value` restored
//!                                                           onto the original (functions kept)
//!   prims.rpc.notify_hook(conn, params, ...)                `hook.notify`, the arguments projected
//!   prims.rpc.revoked(conn, event) -> reason | nil          the grant this delivery needs is gone

use std::cell::RefCell;
use std::collections::HashMap;
use std::pin::Pin;
use std::rc::Rc;

use mlua::{Lua, MultiValue, Table, Value};
use serde_json::Value as Json;

use crate::{Kernel, KernelInner, ServiceCallError};

/// One connection's reverse direction, set by its frontend.
pub trait RemoteChannel {
    fn request(
        &self,
        method: &str,
        params: Json,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Json, ServiceCallError>>>>;
    fn notify(&self, method: &str, params: Json);
    /// Why the connection's hooks on `event` are no longer delivered to (what the session granted
    /// is checked again on every delivery: a peer's grant or the event's publicity withdrawn), or
    /// None.
    fn revoked(&self, _event: &str) -> Option<String> {
        None
    }
}

#[derive(Default)]
struct Remote {
    channels: HashMap<u64, Rc<dyn RemoteChannel>>,
    hooks: Vec<(String, String)>,
}

thread_local! {
    // keyed by kernel (one VM per kernel, all on its thread)
    static REMOTE: RefCell<HashMap<usize, Remote>> = RefCell::new(HashMap::new());
}

fn key(kernel: &std::sync::Weak<KernelInner>) -> usize {
    kernel.as_ptr() as usize
}

impl Kernel {
    /// Set (or clear) the channel connection `conn` answers reverse requests on.
    pub fn set_remote_channel(&self, conn: u64, channel: Option<Rc<dyn RemoteChannel>>) {
        let k = key(&self.weak());
        REMOTE.with(|remote| {
            let mut remote = remote.borrow_mut();
            let entry = remote.entry(k).or_default();
            match channel {
                Some(channel) => {
                    entry.channels.insert(conn, channel);
                }
                None => {
                    entry.channels.remove(&conn);
                }
            }
        });
    }

    /// The events a remote participant may attach to, with their modes (mare-protocol
    /// `REMOTE_HOOKS`); set once by the host.
    pub fn set_remote_hooks(&self, hooks: &[(&str, &str)]) {
        let k = key(&self.weak());
        REMOTE.with(|remote| {
            remote.borrow_mut().entry(k).or_default().hooks =
                hooks.iter().map(|(event, mode)| ((*event).to_owned(), (*mode).to_owned())).collect();
        });
    }
}

fn channel(kernel: &std::sync::Weak<KernelInner>, conn: u64) -> Option<Rc<dyn RemoteChannel>> {
    REMOTE.with(|remote| remote.borrow().get(&key(kernel)).and_then(|r| r.channels.get(&conn).cloned()))
}

fn params_json(lua: &Lua, params: Value) -> mlua::Result<Json> {
    // strict: a value that cannot be encoded fails the dispatch (SPEC 5.8.1 "转换严格")
    mare_shared::lua::strict_lua_to_json(lua, params)
}

/// `params` (hook, event, mode, next_id) with `args` = the projected event arguments.
fn hook_params(
    lua: &Lua,
    params: Table,
    args: MultiValue,
) -> mlua::Result<(Json, crate::dispatch::runtime_fields::ProjectedEventArgs)> {
    let event: String = params.get("event")?;
    let projected = crate::project_event_args(lua, &event, args)
        .map_err(|e| mlua::Error::runtime(format!("`{event}` remote hook: argument conversion failed: {e}")))?;
    let mut json = params_json(lua, Value::Table(params))?;
    json["args"] = Json::Array(projected.json_args.clone());
    Ok((json, projected))
}

pub(crate) fn rpc_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let k = kernel.clone();
    t.set(
        "revoked",
        lua.create_function(move |_, (conn, event): (u64, String)| {
            Ok(channel(&k, conn).and_then(|c| c.revoked(&event)))
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "notify_hook",
        lua.create_function(move |lua, (conn, params, args): (u64, Table, MultiValue)| {
            let (json, _) = hook_params(lua, params, args)?;
            if let Some(channel) = channel(&k, conn) {
                channel.notify("hook.notify", json);
            }
            Ok(())
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "call_hook",
        lua.create_async_function(move |lua, (conn, params, args): (u64, Table, MultiValue)| {
            let k = k.clone();
            async move {
                let waterfall = params.get::<Option<String>>("mode")?.as_deref() == Some("waterfall");
                let (json, projected) = hook_params(&lua, params, args)?;
                let channel =
                    channel(&k, conn).ok_or_else(|| mlua::Error::external(ServiceCallError::CallbackDisconnected))?;
                let reply = channel.request("hook.call", json).await.map_err(mlua::Error::external)?;
                let out = mare_shared::lua::json_to_lua_lossless(&lua, &reply)?;
                if let (Value::Table(t), Some(value)) = (&out, reply.get("value")) {
                    if value.is_null() {
                        // a null answer is no answer (no objection, keep the value), never the
                        // JSON-null sentinel
                        t.raw_set("value", Value::Nil)?;
                    } else if waterfall {
                        t.set("value", crate::restore_event_result(&lua, &projected, value)?)?;
                    }
                }
                Ok(out)
            }
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "remote_mode",
        lua.create_function(move |_, event: String| {
            Ok(REMOTE.with(|remote| {
                remote
                    .borrow()
                    .get(&key(&k))
                    .and_then(|r| r.hooks.iter().find(|(name, _)| *name == event).map(|(_, mode)| mode.clone()))
            }))
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "notify",
        lua.create_function(move |lua, (conn, method, params): (u64, String, Value)| {
            let params = params_json(lua, params)?;
            if let Some(channel) = channel(&k, conn) {
                channel.notify(&method, params);
            }
            Ok(())
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "request",
        lua.create_async_function(move |lua, (conn, method, params): (u64, String, Value)| {
            let k = k.clone();
            async move {
                let params = params_json(&lua, params)?;
                let channel =
                    channel(&k, conn).ok_or_else(|| mlua::Error::external(ServiceCallError::CallbackDisconnected))?;
                let reply = channel.request(&method, params).await.map_err(mlua::Error::external)?;
                mare_shared::lua::json_to_lua_lossless(&lua, &reply)
            }
        })?,
    )?;
    Ok(t)
}
