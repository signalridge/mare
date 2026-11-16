//! The configuration's runtime surface, installed after startup: `mare.on` subscriptions,
//! `option/changed`, `mare.reload_config` and the config sources / warnings (SPEC §9.1).

use std::sync::Arc;

use anyhow::Result;
use mlua::{Function, MultiValue, ObjectLike, Table, Value};

use crate::Host;

impl Host {
    /// After startup: register `mare.on` subscriptions from init.lua on the root ctx, make
    /// `mare.o.x = v` emit `option/changed`, and expose `mare.reload_config` / `config_sources` / `config_warnings` (SPEC §9.1).
    pub(crate) fn install_config_runtime(self: &Arc<Self>) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        mare.set("_layer", "runtime")?;
        mare.set("_layer_runtime", "runtime")?;
        let root = self.root.clone();
        let on_now = lua.create_function(move |_, (event, f, local_only): (String, Function, Option<bool>)| {
            let on: Function = root.get(if local_only.unwrap_or(false) { "on_local" } else { "on" })?;
            on.call::<Function>((root.clone(), event, f))
        })?;
        mare.set("_on_now", on_now.clone())?;
        let unsubs = lua.create_table()?;
        if let Ok(Value::Table(pending)) = mare.get::<Value>("_pending_on") {
            for e in pending.sequence_values::<Table>() {
                let e = e?;
                let off: Function =
                    on_now.call((e.get::<String>(1)?, e.get::<Function>(2)?, e.get::<Option<bool>>(3)?))?;
                unsubs.push(off)?;
            }
            mare.set("_pending_on", lua.create_table()?)?;
        }
        mare.set("_on_unsub", unsubs)?;
        let k = self.kernel.clone();
        mare.set(
            "_option_changed",
            lua.create_function(move |lua, (name, value): (String, Value)| {
                // keep the kernel's config copy current so plugins (re)started later see the
                // runtime value, not the one init.lua produced
                let mut cfg = k.config();
                if let Some(o) = cfg.as_object_mut() {
                    o.insert(name.clone(), mare_shared::lua::lua_to_json(lua, value.clone())?);
                    k.set_config(cfg);
                }
                let payload = lua.create_table()?;
                payload.set("name", name)?;
                payload.set("value", value)?;
                let k = k.clone();
                tokio::task::spawn_local(async move {
                    k.emit("option/changed", MultiValue::from_vec(vec![Value::Table(payload)])).await;
                });
                Ok(())
            })?,
        )?;
        // a runtime `mare.plugin` write (SPEC 5.8.2 第 6 条), in three steps the Lua side runs:
        // sync the committed values, let the owner apply them, then announce what took effect
        let k = self.kernel.clone();
        mare.set(
            "_plugin_sync",
            lua.create_function(move |lua, (name, keys, values, running): (String, Vec<String>, Table, Table)| {
                plugin_sync(&k, lua, &name, &keys, &values, &running)
            })?,
        )?;
        let k = self.kernel.clone();
        mare.set(
            "_plugin_apply",
            lua.create_async_function(move |lua, (name, t): (String, Table)| {
                let k = k.clone();
                async move {
                    for payload in leaf_payloads(&k, &lua, &name, &t)? {
                        k.emit_checked("option/apply", payload).await?;
                    }
                    Ok(())
                }
            })?,
        )?;
        let k = self.kernel.clone();
        mare.set(
            "_plugin_notify",
            lua.create_async_function(move |lua, (name, t): (String, Table)| {
                let k = k.clone();
                async move {
                    if !all_live(&k, &name, &t) && k.is_active(&name) {
                        let (k, name) = (k.clone(), name.clone());
                        tokio::task::spawn_local(async move {
                            if let Err(e) = k.reload(Some(&name)).await {
                                k.add_problem(format!("plugin {name} reload after a runtime option write failed: {e}"));
                            }
                        });
                    }
                    for payload in leaf_payloads(&k, &lua, &name, &t)? {
                        k.emit("option/changed", payload).await;
                    }
                    Ok(())
                }
            })?,
        )?;
        let weak = Arc::downgrade(self);
        // public config introspection used by /config and /reload config (SPEC §3.5.1: builtins
        // only use public API, so a replacement commands plugin can do the same)
        lua.load(
            r#"local mare = ...
            function mare.config_sources()
              if mare._config_old_sources and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
                return mare._config_old_sources
              end
              return mare._sources or {}
            end
            function mare.config_warnings() return rawget(mare, "_warnings") or {} end"#,
        )
        .set_name("=config_introspection")
        .call::<()>(mare.clone())?;
        let weak_all = Arc::downgrade(self);
        mare.set(
            "reload",
            lua.create_async_function(move |lua, ()| {
                let weak = weak_all.clone();
                async move {
                    let Some(h) = weak.upgrade() else { return Ok(Value::Nil) };
                    // detached: the reload disposes the plugin that asked for it (and its task)
                    let job = tokio::task::spawn_local(async move { h.reload_all().await });
                    let r = job.await.map_err(|e| mlua::Error::runtime(e.to_string()))?;
                    let r = r.map_err(|e| mlua::Error::runtime(format!("{e:#}")))?;
                    mare_shared::lua::json_to_lua(&lua, &r)
                }
            })?,
        )?;
        mare.set(
            "reload_config",
            lua.create_async_function(move |lua, ()| {
                let weak = weak.clone();
                async move {
                    let Some(h) = weak.upgrade() else { return Ok(Value::Nil) };
                    let r = h.reload_config().await.map_err(|e| mlua::Error::runtime(e.to_string()))?;
                    mare_shared::lua::json_to_lua(&lua, &r)
                }
            })?,
        )?;
        Ok(())
    }
}

fn schema_entry(k: &mare_kernel::Kernel, name: &str, key: &str) -> Option<Table> {
    let schema = k.def(name).and_then(|d| d.table.get::<Option<Table>>("config_schema").ok().flatten())?;
    schema.get::<Option<Table>>(key).ok().flatten()
}

/// A union or a list is one value: replaced, never merged, and announced as one leaf.
fn whole(k: &mare_kernel::Kernel, name: &str, key: &str) -> bool {
    schema_entry(k, name, key)
        .and_then(|e| e.get::<Option<String>>("type").ok().flatten())
        .is_some_and(|ty| ty == "union" || ty == "list")
}

/// Every option the write touches declares `apply = "live"`/`"next_op"`: the running `cfg` changes
/// in place; otherwise the plugin reloads (the generic reload; the core never branches on a name).
fn all_live(k: &mare_kernel::Kernel, name: &str, t: &Table) -> bool {
    t.pairs::<String, Value>().flatten().all(|(key, _)| {
        schema_entry(k, name, &key)
            .and_then(|e| e.get::<Option<String>>("apply").ok().flatten())
            .is_some_and(|apply| apply == "live" || apply == "next_op")
    })
}

/// The committed values of `keys` (absent ones removed) into the kernel's config copy and, when
/// they all apply live, the values in effect (an absent key's declared default) into the running
/// plugin's `cfg`. Only these keys: a concurrent write to another
/// key is never overwritten from a stale snapshot.
fn plugin_sync(
    k: &mare_kernel::Kernel,
    lua: &mlua::Lua,
    name: &str,
    keys: &[String],
    values: &Table,
    effective: &Table,
) -> mlua::Result<()> {
    let mut cfg = k.config();
    if let Some(root) = cfg.as_object_mut() {
        let plugins = root.entry("plugins").or_insert_with(|| serde_json::json!({}));
        let own = plugins
            .as_object_mut()
            .map(|p| p.entry(name.to_string()).or_insert_with(|| serde_json::json!({})))
            .and_then(|own| own.as_object_mut());
        if let Some(own) = own {
            for key in keys {
                match values.raw_get::<Value>(key.as_str())? {
                    Value::Nil => own.remove(key),
                    v => own.insert(key.clone(), mare_shared::lua::config_to_json(lua, v)?),
                };
            }
        }
        k.set_config(cfg);
    }
    let live = keys.iter().all(|key| {
        schema_entry(k, name, key)
            .and_then(|e| e.get::<Option<String>>("apply").ok().flatten())
            .is_some_and(|apply| apply == "live" || apply == "next_op")
    });
    if let (true, Some(running)) = (live, k.plugin_cfg(name)) {
        for key in keys {
            match effective.raw_get::<Value>(key.as_str())? {
                Value::Table(v) if !whole(k, name, key) => {
                    let one = lua.create_table()?;
                    one.raw_set(key.as_str(), v)?;
                    merge_into(lua, &running, &one)?;
                }
                Value::Nil => running.raw_set(key.as_str(), Value::Nil)?,
                v => {
                    let json = mare_shared::lua::config_to_json(lua, v)?;
                    running.raw_set(key.as_str(), mare_shared::lua::config_to_lua(lua, &json)?)?;
                }
            }
        }
    }
    Ok(())
}

/// `{ name = "plugins.<p>.<path>", value }` per leaf of `t` (a list or a union is one leaf).
fn leaf_payloads(k: &mare_kernel::Kernel, lua: &mlua::Lua, name: &str, t: &Table) -> mlua::Result<Vec<MultiValue>> {
    fn leaves(prefix: String, v: &serde_json::Value, whole: bool, out: &mut Vec<(String, serde_json::Value)>) {
        match v.as_object() {
            Some(obj) if !obj.is_empty() && !whole => {
                for (key, x) in obj {
                    leaves(format!("{prefix}.{key}"), x, false, out);
                }
            }
            _ => out.push((prefix, v.clone())),
        }
    }
    let patch = mare_shared::lua::config_to_json(lua, Value::Table(t.clone()))?;
    let mut changed = vec![];
    if let Some(p) = patch.as_object() {
        for (key, v) in p {
            leaves(format!("plugins.{name}.{key}"), v, whole(k, name, key), &mut changed);
        }
    }
    changed
        .into_iter()
        .map(|(path, value)| {
            let t = lua.create_table()?;
            t.set("name", path)?;
            t.set("value", mare_shared::lua::config_to_lua(lua, &value)?)?;
            Ok(MultiValue::from_vec(vec![Value::Table(t)]))
        })
        .collect()
}

/// Merge `patch` into `target` in place: tables by key, a list or any other value replaced
/// (a copy: the running plugin never shares the config's tables).
fn merge_into(lua: &mlua::Lua, target: &Table, patch: &Table) -> mlua::Result<()> {
    for pair in patch.pairs::<Value, Value>() {
        let (key, v) = pair?;
        match (&v, target.raw_get::<Value>(key.clone())?) {
            (Value::Table(p), Value::Table(existing)) if p.raw_len() == 0 && existing.raw_len() == 0 => {
                merge_into(lua, &existing, p)?;
            }
            _ => {
                let json = mare_shared::lua::config_to_json(lua, v)?;
                target.raw_set(key, mare_shared::lua::config_to_lua(lua, &json)?)?;
            }
        }
    }
    Ok(())
}
