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

/// Lua → JSON. Functions/userdata are skipped. Object keys come out sorted, except JSON-schema
/// `properties` next to an `x-mare-order` list, which follow that order (the hint is removed):
/// models read parameters in schema order (e.g. bash's `description` before `command`).
pub fn lua_to_json(lua: &Lua, v: Value) -> mlua::Result<serde_json::Value> {
    let mut j = match v {
        Value::Nil => return Ok(serde_json::Value::Null),
        Value::LightUserData(ud) if ud == lua.null().as_light_userdata().unwrap_or(ud) && ud.0.is_null() => {
            return Ok(serde_json::Value::Null);
        }
        v => lua.from_value_with(v, de_opts())?,
    };
    apply_property_order(&mut j);
    Ok(j)
}

const ORDER_HINT: &str = "x-mare-order";

fn apply_property_order(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            // Lua table iteration order is arbitrary and serde_json keeps insertion order
            // (`preserve_order`), so sort: identical tables must give identical bytes (session
            // records, index lines, hashes, provider request prefixes for prompt caching)
            m.sort_keys();
            let mut ordered = false;
            if let Some(serde_json::Value::Array(order)) = m.remove(ORDER_HINT)
                && let Some(serde_json::Value::Object(props)) = m.get_mut("properties")
            {
                props.sort_keys();
                let mut sorted = serde_json::Map::new();
                for k in order.iter().filter_map(|k| k.as_str()) {
                    if let Some(p) = props.remove(k) {
                        sorted.insert(k.to_string(), p);
                    }
                }
                sorted.append(props);
                *props = sorted;
                ordered = true;
            }
            for (k, v) in m.iter_mut() {
                match v {
                    // keep the explicit order: recurse into each property, not the map itself
                    serde_json::Value::Object(props) if ordered && k == "properties" => {
                        props.values_mut().for_each(apply_property_order)
                    }
                    v => apply_property_order(v),
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(apply_property_order),
        _ => {}
    }
}

// ---- functions inside config ------------------------------------------------------------------
// Config travels as JSON (layering, diffing, /config), which cannot hold Lua functions. Values like
// `mare.plugin("x", { on_done = function() end })` are swapped for a sentinel string that points
// into a registry in the Lua state, and swapped back wherever config becomes Lua again.

const FN_SENTINEL: &str = "\u{1}mare-fn:";
const FN_REGISTRY: &str = "mare.config_fns";

fn fn_registry(lua: &Lua) -> mlua::Result<Table> {
    match lua.named_registry_value::<Value>(FN_REGISTRY)? {
        Value::Table(t) => Ok(t),
        _ => {
            let t = lua.create_table()?;
            lua.set_named_registry_value(FN_REGISTRY, t.clone())?;
            Ok(t)
        }
    }
}

/// Start a config evaluation: sentinel ids restart, so the same definition site gets the same id
/// on every evaluation (a `/reload config` without edits then shows no spurious changes).
pub fn begin_config_eval(lua: &Lua) -> mlua::Result<()> {
    fn_registry(lua)?.raw_set("__seen", lua.create_table()?)
}

fn stash_fns(lua: &Lua, reg: &Table, v: Value, depth: usize) -> mlua::Result<Value> {
    Ok(match v {
        Value::Function(f) => {
            // id = definition site + occurrence index within this evaluation
            let info = f.info();
            let site = format!("{}:{}", info.source.as_deref().unwrap_or("?"), info.line_defined.unwrap_or(0));
            let seen: Table = match reg.raw_get::<Value>("__seen")? {
                Value::Table(t) => t,
                _ => {
                    let t = lua.create_table()?;
                    reg.raw_set("__seen", t.clone())?;
                    t
                }
            };
            // the same function value reused in several places keeps one id
            let id = match seen.raw_get::<Option<String>>(f.clone())? {
                Some(id) => id,
                None => {
                    let n = seen.raw_get::<Option<i64>>(site.clone())?.unwrap_or(0) + 1;
                    seen.raw_set(site.clone(), n)?;
                    let id = format!("{site}#{n}");
                    seen.raw_set(f.clone(), id.clone())?;
                    id
                }
            };
            reg.raw_set(id.clone(), f)?;
            Value::String(lua.create_string(format!("{FN_SENTINEL}{id}"))?)
        }
        Value::Table(t) if depth < 32 => {
            // copy only when the table holds a function somewhere; plain data passes through
            let out = lua.create_table()?;
            let mut changed = false;
            for kv in t.pairs::<Value, Value>() {
                let (k, val) = kv?;
                let nv = stash_fns(lua, reg, val.clone(), depth + 1)?;
                changed |= nv != val;
                out.raw_set(k, nv)?;
            }
            if changed {
                if let Some(mt) = t.metatable() {
                    out.set_metatable(Some(mt))?;
                }
                Value::Table(out)
            } else {
                Value::Table(t)
            }
        }
        v => v,
    })
}

/// Lua → JSON for config: like [`lua_to_json`], but functions survive as registry sentinels
/// (restore them with [`restore_config_fns`]).
pub fn config_to_json(lua: &Lua, v: Value) -> mlua::Result<serde_json::Value> {
    let reg = fn_registry(lua)?;
    lua_to_json(lua, stash_fns(lua, &reg, v, 0)?)
}

/// Replace function sentinels (from [`config_to_json`]) inside `v` with the functions, in place.
pub fn restore_config_fns(lua: &Lua, v: Value) -> mlua::Result<Value> {
    fn walk(reg: &Table, v: Value, depth: usize) -> mlua::Result<Value> {
        Ok(match v {
            Value::String(s) => match s.to_str().ok().and_then(|x| x.strip_prefix(FN_SENTINEL).map(str::to_string)) {
                Some(id) => match reg.raw_get::<Value>(id)? {
                    Value::Nil => Value::String(s),
                    f => f,
                },
                None => Value::String(s),
            },
            Value::Table(t) if depth < 32 => {
                for kv in t.clone().pairs::<Value, Value>() {
                    let (k, val) = kv?;
                    if matches!(val, Value::String(_) | Value::Table(_)) {
                        let nv = walk(reg, val.clone(), depth + 1)?;
                        if nv != val {
                            t.raw_set(k, nv)?;
                        }
                    }
                }
                Value::Table(t)
            }
            v => v,
        })
    }
    walk(&fn_registry(lua)?, v, 0)
}

/// JSON → Lua for config, restoring functions stashed by [`config_to_json`].
pub fn config_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    restore_config_fns(lua, json_to_lua(lua, v)?)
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
        // work spawned from a tool call stays inside its execution context (SPEC §3.6)
        let inherited = match crate::exec_ctx::current(lua) {
            Some(_) => Some(crate::exec_ctx::inherit_thread(lua, f.clone())?),
            None => None,
        };
        let h = tokio::task::spawn_local(async move {
            let r = match inherited {
                Some(th) => match th.into_async::<MultiValue>(args) {
                    Ok(fut) => fut.await,
                    Err(e) => Err(e),
                },
                None => f.call_async::<MultiValue>(args).await,
            };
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

#[cfg(test)]
mod tests {
    #[test]
    fn lua_tables_encode_with_sorted_keys_except_ordered_properties() {
        let lua = mlua::Lua::new();
        let v: mlua::Value = lua
            .load(r#"return { zeta = 1, alpha = { y = 2, b = 3 }, schema = { ["x-mare-order"] = { "z", "a" }, properties = { a = 1, z = 2 } } }"#)
            .eval()
            .unwrap();
        let j = super::lua_to_json(&lua, v).unwrap();
        assert_eq!(
            serde_json::to_string(&j).unwrap(),
            r#"{"alpha":{"b":3,"y":2},"schema":{"properties":{"z":2,"a":1}},"zeta":1}"#
        );
    }
}
