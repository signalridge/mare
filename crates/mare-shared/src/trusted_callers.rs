//! Trusted built-in Lua chunk registry for sensitive approval primitives.

use std::collections::HashSet;
use std::sync::Mutex;

use mlua::Lua;

#[derive(Default)]
struct TrustedCallers(Mutex<TrustedCallersInner>);

#[derive(Default)]
struct TrustedCallersInner {
    snapshot_callers: HashSet<String>,
    consume_callers: HashSet<String>,
}

pub fn allow_snapshot_caller(lua: &Lua, chunk_name: &str) {
    if lua.app_data_ref::<TrustedCallers>().is_none() {
        lua.set_app_data(TrustedCallers::default());
    }
    let callers = lua.app_data_ref::<TrustedCallers>().expect("installed above");
    callers.0.lock().unwrap_or_else(|e| e.into_inner()).snapshot_callers.insert(chunk_name.to_owned());
}

pub fn allow_consume_caller(lua: &Lua, chunk_name: &str) {
    if lua.app_data_ref::<TrustedCallers>().is_none() {
        lua.set_app_data(TrustedCallers::default());
    }
    let callers = lua.app_data_ref::<TrustedCallers>().expect("installed above");
    callers.0.lock().unwrap_or_else(|e| e.into_inner()).consume_callers.insert(chunk_name.to_owned());
}

pub fn is_reserved_chunk_name(lua: &Lua, chunk_name: &str) -> bool {
    if chunk_name.starts_with("@builtin/") || chunk_name.starts_with("builtin/") {
        return true;
    }
    let Some(callers) = lua.app_data_ref::<TrustedCallers>() else {
        return false;
    };
    let guard = callers.0.lock().unwrap_or_else(|e| e.into_inner());
    let with_at = if chunk_name.starts_with('@') { chunk_name.to_owned() } else { format!("@{chunk_name}") };
    guard.snapshot_callers.contains(chunk_name)
        || guard.consume_callers.contains(chunk_name)
        || guard.snapshot_callers.contains(&with_at)
        || guard.consume_callers.contains(&with_at)
}

fn immediate_lua_caller(lua: &Lua) -> Option<String> {
    lua.inspect_stack(1, |debug| debug.source().source.map(|s| s.into_owned())).flatten()
}

pub fn is_trusted_snapshot_caller(lua: &Lua) -> bool {
    let Some(caller) = immediate_lua_caller(lua) else { return false };
    let Some(callers) = lua.app_data_ref::<TrustedCallers>() else { return false };
    callers.0.lock().unwrap_or_else(|e| e.into_inner()).snapshot_callers.contains(&caller)
}

pub fn is_trusted_consume_caller(lua: &Lua) -> bool {
    let Some(caller) = immediate_lua_caller(lua) else { return false };
    let Some(callers) = lua.app_data_ref::<TrustedCallers>() else { return false };
    callers.0.lock().unwrap_or_else(|e| e.into_inner()).consume_callers.contains(&caller)
}
