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
        let k = self.kernel.clone();
        mare.set(
            "_plugin_changed",
            lua.create_function(move |lua, (name, t): (String, Table)| plugin_changed(&k, lua, &name, &t))?,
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

/// A runtime `mare.plugin(name, t)` write, already validated and committed to the config table
/// (SPEC 5.8.2 第 6 条): keep the kernel's config copy current, emit `option/changed` per leaf, and
/// apply it as the declaration says — every changed option `apply = "live"`/`"next_op"` updates
/// the running plugin's `cfg` in place; otherwise the plugin reloads with the new values (the
/// generic plugin reload; the core never branches on a plugin's name).
fn plugin_changed(k: &mare_kernel::Kernel, lua: &mlua::Lua, name: &str, t: &Table) -> mlua::Result<()> {
    let patch = mare_shared::lua::config_to_json(lua, Value::Table(t.clone()))?;
    let mut cfg = k.config();
    if let Some(root) = cfg.as_object_mut() {
        let plugins = root.entry("plugins").or_insert_with(|| serde_json::json!({}));
        if let Some(plugins) = plugins.as_object_mut() {
            let own = plugins.entry(name.to_string()).or_insert_with(|| serde_json::json!({}));
            mare_config::merge_json(own, patch.clone());
        }
        k.set_config(cfg);
    }
    let live =
        k.def(name).and_then(|d| d.table.get::<Option<Table>>("config_schema").ok().flatten()).is_some_and(|schema| {
            t.pairs::<Value, Value>().flatten().all(|(key, _)| {
                schema
                    .get::<Option<Table>>(key)
                    .ok()
                    .flatten()
                    .and_then(|entry| entry.get::<Option<String>>("apply").ok().flatten())
                    .is_some_and(|apply| apply == "live" || apply == "next_op")
            })
        });
    if live {
        if let Some(running) = k.plugin_cfg(name) {
            merge_into(lua, &running, t)?;
        }
    } else if k.is_active(name) {
        let k = k.clone();
        let name = name.to_string();
        tokio::task::spawn_local(async move {
            if let Err(e) = k.reload(Some(&name)).await {
                k.add_problem(format!("plugin {name} reload after a runtime option write failed: {e}"));
            }
        });
    }
    // one option/changed per leaf (a list is one value)
    fn leaves(prefix: String, v: &serde_json::Value, out: &mut Vec<(String, serde_json::Value)>) {
        match v.as_object() {
            Some(obj) if !obj.is_empty() => {
                for (key, x) in obj {
                    leaves(format!("{prefix}.{key}"), x, out);
                }
            }
            _ => out.push((prefix, v.clone())),
        }
    }
    let mut changed = vec![];
    leaves(format!("plugins.{name}"), &patch, &mut changed);
    let mut payloads = vec![];
    for (path, value) in changed {
        let payload = lua.create_table()?;
        payload.set("name", path)?;
        payload.set("value", mare_shared::lua::config_to_lua(lua, &value)?)?;
        payloads.push(payload);
    }
    let k = k.clone();
    tokio::task::spawn_local(async move {
        for payload in payloads {
            k.emit("option/changed", MultiValue::from_vec(vec![Value::Table(payload)])).await;
        }
    });
    Ok(())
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
