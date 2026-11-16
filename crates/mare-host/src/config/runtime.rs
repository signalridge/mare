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
            lua.create_async_function(move |lua, (name, t): (String, Table)| {
                let k = k.clone();
                async move { plugin_changed(&k, &lua, &name, &t).await }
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

/// A runtime `mare.plugin(name, t)` write, already validated and committed by the Lua side: update
/// the kernel's copy and the running plugin (or reload it), then emit `option/changed` per leaf and
/// wait for it. The owner applies the change there and may refuse it (a failed save): the write
/// then fails and the kernel copy and the running cfg go back to what they were (SPEC 5.8.2 第 6 条).
/// `apply = "live"`/`"next_op"` on every changed option updates the running `cfg` in place;
/// otherwise the plugin reloads (the generic reload; the core never branches on a plugin's name).
async fn plugin_changed(k: &mare_kernel::Kernel, lua: &mlua::Lua, name: &str, t: &Table) -> mlua::Result<()> {
    let schema = k.def(name).and_then(|d| d.table.get::<Option<Table>>("config_schema").ok().flatten());
    let entry_of = |key: &Value| schema.as_ref().and_then(|s| s.get::<Option<Table>>(key.clone()).ok().flatten());
    // a union or a list is one value: replaced, never merged into the old one
    let whole = |key: &Value| {
        entry_of(key)
            .and_then(|e| e.get::<Option<String>>("type").ok().flatten())
            .is_some_and(|ty| ty == "union" || ty == "list")
    };
    let patch = mare_shared::lua::config_to_json(lua, Value::Table(t.clone()))?;
    let before = k.config();
    let mut cfg = before.clone();
    if let Some(root) = cfg.as_object_mut() {
        let plugins = root.entry("plugins").or_insert_with(|| serde_json::json!({}));
        if let Some(plugins) = plugins.as_object_mut() {
            let own = plugins.entry(name.to_string()).or_insert_with(|| serde_json::json!({}));
            mare_config::merge_json(own, patch.clone());
            if let (Some(own), Some(p)) = (own.as_object_mut(), patch.as_object()) {
                for (key, v) in p {
                    if whole(&Value::String(lua.create_string(key)?)) {
                        own.insert(key.clone(), v.clone());
                    }
                }
            }
        }
        k.set_config(cfg);
    }
    let live = schema.is_some()
        && t.pairs::<Value, Value>().flatten().all(|(key, _)| {
            entry_of(&key)
                .and_then(|entry| entry.get::<Option<String>>("apply").ok().flatten())
                .is_some_and(|apply| apply == "live" || apply == "next_op")
        });
    // (key, old running value) to put back when the owner refuses the change
    let mut undo: Vec<(Value, Value)> = vec![];
    let running = if live { k.plugin_cfg(name) } else { None };
    if let Some(running) = &running {
        for pair in t.pairs::<Value, Value>() {
            let (key, v) = pair?;
            let old: Value = running.raw_get(key.clone())?;
            let json = mare_shared::lua::config_to_json(lua, old)?;
            undo.push((key.clone(), mare_shared::lua::config_to_lua(lua, &json)?));
            if whole(&key) {
                let json = mare_shared::lua::config_to_json(lua, v)?;
                running.raw_set(key, mare_shared::lua::config_to_lua(lua, &json)?)?;
            } else {
                let one = lua.create_table()?;
                one.raw_set(key, v)?;
                merge_into(lua, running, &one)?;
            }
        }
    } else if !live && k.is_active(name) {
        let k = k.clone();
        let name = name.to_string();
        tokio::task::spawn_local(async move {
            if let Err(e) = k.reload(Some(&name)).await {
                k.add_problem(format!("plugin {name} reload after a runtime option write failed: {e}"));
            }
        });
    }
    // one option/changed per leaf (a list or a union is one value)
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
    let mut changed = vec![];
    if let Some(p) = patch.as_object() {
        for (key, v) in p {
            let w = whole(&Value::String(lua.create_string(key)?));
            leaves(format!("plugins.{name}.{key}"), v, w, &mut changed);
        }
    }
    let payload = |path: &str, value: Value| -> mlua::Result<MultiValue> {
        let t = lua.create_table()?;
        t.set("name", path)?;
        t.set("value", value)?;
        Ok(MultiValue::from_vec(vec![Value::Table(t)]))
    };
    for (i, (path, value)) in changed.iter().enumerate() {
        let new = mare_shared::lua::config_to_lua(lua, value)?;
        let Err(e) = k.emit_checked("option/changed", payload(path, new)?).await else { continue };
        k.set_config(before.clone());
        if let Some(running) = &running {
            for (key, old) in undo {
                running.raw_set(key, old)?;
            }
        }
        // Whoever already saw a refused value (an earlier listener, the RPC event stream) is told
        // the one in effect again: change events end on what took effect.
        for (path, _) in &changed[..=i] {
            let old = restored_value(lua, running.as_ref(), &before, path)?;
            k.emit("option/changed", payload(path, old)?).await;
        }
        return Err(e);
    }
    Ok(())
}

/// The value now in effect at `plugins.<p>.<path>` after a rollback: the running plugin's cfg
/// (defaults included) when there is one, else the restored config.
fn restored_value(
    lua: &mlua::Lua,
    running: Option<&Table>,
    before: &serde_json::Value,
    path: &str,
) -> mlua::Result<Value> {
    let mut parts = path.split('.').skip(2);
    if let Some(running) = running {
        let mut v = Value::Table(running.clone());
        for part in parts.by_ref() {
            v = match v {
                Value::Table(t) => t.raw_get(part)?,
                _ => Value::Nil,
            };
        }
        let json = mare_shared::lua::config_to_json(lua, v)?;
        return mare_shared::lua::config_to_lua(lua, &json);
    }
    let mut v = before;
    for part in path.split('.') {
        v = v.get(part).unwrap_or(&serde_json::Value::Null);
    }
    mare_shared::lua::config_to_lua(lua, v)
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
