//! Primitives of the runtime config write transaction (`mare-config/preset/config_txn.lua`, SPEC
//! 5.8.2 第 6 条; the states and their owners are listed there). The Lua side holds the order:
//! lock → base → validate → snapshot → commit → apply per leaf → compensate or notify → unlock.
//! The core never branches on a plugin's name.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{MultiValue, Table, Value};
use tokio::sync::{Mutex, OwnedMutexGuard};

use mare_kernel::Kernel;

fn payload(lua: &mlua::Lua, path: &str, value: Value) -> mlua::Result<MultiValue> {
    let t = lua.create_table()?;
    t.set("name", path)?;
    t.set("value", value)?;
    Ok(MultiValue::from_vec(vec![Value::Table(t)]))
}

pub(super) fn install(lua: &mlua::Lua, mare: &Table, kernel: &Kernel) -> mlua::Result<()> {
    // One writer at a time, first come first served (tokio's Mutex is fair): a transaction that
    // fails never restores over a later one that succeeded.
    let lock = Arc::new(Mutex::new(()));
    let held: Rc<RefCell<HashMap<i64, OwnedMutexGuard<()>>>> = Rc::default();
    let next = Rc::new(RefCell::new(0i64));
    {
        let (lock, held, next) = (lock.clone(), held.clone(), next.clone());
        mare.set(
            "_config_lock",
            lua.create_async_function(move |_, ()| {
                let (lock, held, next) = (lock.clone(), held.clone(), next.clone());
                async move {
                    let guard = lock.lock_owned().await;
                    let id = {
                        let mut n = next.borrow_mut();
                        *n += 1;
                        *n
                    };
                    held.borrow_mut().insert(id, guard);
                    Ok(id)
                }
            })?,
        )?;
    }
    mare.set(
        "_config_unlock",
        lua.create_function(move |_, id: i64| {
            held.borrow_mut().remove(&id);
            Ok(())
        })?,
    )?;
    // the owner's live value of an option (`option/current`, bail): a service's state can differ
    // from the configured value (a policy set with `/approval`); nil when the owner keeps none
    let k = kernel.clone();
    mare.set(
        "_option_current",
        lua.create_async_function(move |lua, path: String| {
            let k = k.clone();
            async move { Ok(k.bail("option/current", payload(&lua, &path, Value::Nil)?).await) }
        })?,
    )?;
    // the owner applies one leaf and may refuse it (an error: a failed save)
    let k = kernel.clone();
    mare.set(
        "_option_apply",
        lua.create_async_function(move |lua, (path, value): (String, Value)| {
            let k = k.clone();
            async move { k.emit_checked("option/apply", payload(&lua, &path, value)?).await }
        })?,
    )?;
    // a leaf that took effect, announced
    let k = kernel.clone();
    mare.set(
        "_option_notify",
        lua.create_async_function(move |lua, (path, value): (String, Value)| {
            let k = k.clone();
            async move {
                k.emit("option/changed", payload(&lua, &path, value)?).await;
                Ok(())
            }
        })?,
    )?;
    // the running plugin's own `cfg` table (the transaction writes it in place), nil if not running
    let k = kernel.clone();
    mare.set("_plugin_running", lua.create_function(move |_, name: String| Ok(k.plugin_cfg(&name)))?)?;
    // the kernel's config copy of `plugins.<name>.<key>` for `keys` (absent ones removed): what a
    // plugin (re)started later receives
    let k = kernel.clone();
    mare.set(
        "_plugin_kernel_sync",
        lua.create_function(move |lua, (name, keys, values): (String, Vec<String>, Table)| {
            let mut cfg = k.config();
            if let Some(root) = cfg.as_object_mut() {
                let plugins = root.entry("plugins").or_insert_with(|| serde_json::json!({}));
                let own = plugins
                    .as_object_mut()
                    .map(|p| p.entry(name.clone()).or_insert_with(|| serde_json::json!({})))
                    .and_then(|own| own.as_object_mut());
                if let Some(own) = own {
                    for key in &keys {
                        match values.raw_get::<Value>(key.as_str())? {
                            Value::Nil => own.remove(key),
                            v => own.insert(key.clone(), mare_shared::lua::config_to_json(lua, v)?),
                        };
                    }
                }
                k.set_config(cfg);
            }
            Ok(())
        })?,
    )?;
    // a plugin whose changed options are not all `live`/`next_op` restarts with the committed values
    let k = kernel.clone();
    mare.set(
        "_plugin_reload_later",
        lua.create_function(move |_, name: String| {
            if k.is_active(&name) {
                let k = k.clone();
                tokio::task::spawn_local(async move {
                    if let Err(e) = k.reload(Some(&name)).await {
                        k.add_problem(format!("plugin {name} reload after a runtime option write failed: {e}"));
                    }
                });
            }
            Ok(())
        })?,
    )?;
    Ok(())
}
