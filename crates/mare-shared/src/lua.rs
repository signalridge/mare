use mlua::serde::{DeserializeOptions, SerializeOptions};
use mlua::{AnyUserData, Function, Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

fn ser_opts() -> SerializeOptions {
    SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false)
}

fn de_opts() -> DeserializeOptions {
    DeserializeOptions::new().deny_unsupported_types(false).deny_recursive_tables(false)
}

/// JSON → Lua. `null` becomes nil (inside objects the key is simply absent); arrays keep
/// the array metatable so they re-encode as arrays even when empty.
pub fn json_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    lua.to_value_with(v, ser_opts())
}

/// Lua → JSON. Functions/userdata are skipped.
pub fn lua_to_json(lua: &Lua, v: Value) -> mlua::Result<serde_json::Value> {
    match v {
        Value::Nil => Ok(serde_json::Value::Null),
        Value::LightUserData(ud) if ud == lua.null().as_light_userdata().unwrap_or(ud) && ud.0.is_null() => {
            Ok(serde_json::Value::Null)
        }
        v => lua.from_value_with(v, de_opts()),
    }
}

pub fn table_or_empty(lua: &Lua, t: Option<Table>) -> mlua::Result<Table> {
    match t {
        Some(t) => Ok(t),
        None => lua.create_table(),
    }
}

pub fn rt_err(msg: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(msg.to_string())
}

/// Return `(nil, err)` pair convention helper.
pub fn nil_err(lua: &Lua, e: impl std::fmt::Display) -> mlua::Result<mlua::MultiValue> {
    let _ = lua;
    Ok(mlua::MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(e.to_string())?)]))
}

/// A fresh environment for a plugin chunk or init.lua: globals written there stay there
/// (`_G` points at the env itself); reads fall back to the shared globals. The standard library
/// tables are frozen (see `freeze_stdlib`), so plugins cannot patch them for everyone.
pub fn isolated_env(lua: &Lua) -> mlua::Result<Table> {
    let env = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))?;
    env.set("_G", env.clone())?;
    Ok(env)
}

pub struct TaskHandle {
    handle: AsyncMutex<Option<JoinHandle<()>>>,
    abort: tokio::task::AbortHandle,
    result: std::sync::Mutex<Option<mlua::Result<MultiValue>>>,
    result_rx: AsyncMutex<Option<tokio::sync::oneshot::Receiver<mlua::Result<MultiValue>>>>,
}

impl TaskHandle {
    pub fn wrap(lua: &Lua, h: JoinHandle<()>) -> mlua::Result<AnyUserData> {
        let abort = h.abort_handle();
        lua.create_userdata(Self {
            handle: AsyncMutex::new(Some(h)),
            abort,
            result: std::sync::Mutex::new(None),
            result_rx: AsyncMutex::new(None),
        })
    }

    pub fn spawn(lua: &Lua, f: Function, args: MultiValue) -> mlua::Result<AnyUserData> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h = tokio::task::spawn_local(async move {
            let r = f.call_async::<MultiValue>(args).await;
            if let Err(e) = &r {
                tracing::debug!("task error: {e}");
            }
            let _ = tx.send(r);
        });
        let abort = h.abort_handle();
        lua.create_userdata(Self {
            handle: AsyncMutex::new(Some(h)),
            abort,
            result: std::sync::Mutex::new(None),
            result_rx: AsyncMutex::new(Some(rx)),
        })
    }
}

impl UserData for TaskHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // task:wait() -> results... (raises the task's error)
        m.add_async_method("wait", |_, this, ()| async move {
            if let Some(rx) = this.result_rx.lock().await.take() {
                let r = rx.await.unwrap_or_else(|_| Err(mlua::Error::runtime("task cancelled")));
                *this.result.lock().unwrap() = Some(r);
            } else if let Some(h) = this.handle.lock().await.take() {
                let _ = h.await;
                return Ok(MultiValue::new());
            }
            match this.result.lock().unwrap().as_ref() {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(MultiValue::new()),
            }
        });
        m.add_method("abort", |_, this, ()| {
            this.abort.abort();
            Ok(())
        });
        m.add_method("done", |_, this, ()| Ok(this.abort.is_finished()));
    }
}
