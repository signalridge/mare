//! Re-running the configuration for a reload, with the managed registrations rolled back when
//! it fails.

use std::sync::Arc;

use anyhow::Result;
use mlua::{Function, Table, Value};

use crate::Host;
use crate::config::eval::evaluate_config;

/// Restore the previous managed configuration when evaluation errors or its future is dropped.
/// This covers registrations managed here, not arbitrary effects performed by executable Lua.
struct ConfigEvalRollback {
    lua: mlua::Lua,
    mare: Table,
    saved: Vec<(&'static str, Value)>,
    previous_keymaps: Value,
    restore_keymaps: Function,
    keymap_snapshot: Value,
    old_keymaps_removed: bool,
    previous_contexts: Value,
    rollback_contexts: Function,
    previous_components: Value,
    undo: Table,
    functions_snapshot: Table,
    flags_snapshot: std::collections::BTreeMap<String, mare_shared::flags::FlagSpec>,
    previous_slots: Value,
    committed: bool,
}

impl Drop for ConfigEvalRollback {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let report = |step: &str, result: mlua::Result<()>| {
            if let Err(error) = result {
                tracing::error!("config reload rollback ({step}): {error}");
            }
        };
        report(
            "keymaps",
            (|| {
                let current: Value = self.mare.get("_config_keymaps")?;
                if current != self.previous_keymaps {
                    let saved = if self.old_keymaps_removed { self.keymap_snapshot.clone() } else { Value::Nil };
                    self.restore_keymaps.call::<()>((saved, current))?;
                }
                Ok(())
            })(),
        );
        report(
            "contexts",
            (|| {
                let current: Value = self.mare.get("_config_contexts")?;
                if current != self.previous_contexts {
                    self.rollback_contexts.call::<()>(current)?;
                }
                Ok(())
            })(),
        );
        report(
            "components",
            (|| {
                if let Value::Table(components) = self.mare.get::<Value>("_config_components")?
                    && Value::Table(components.clone()) != self.previous_components
                {
                    for remove in components.sequence_values::<Function>() {
                        remove?.call::<()>(())?;
                    }
                }
                Ok(())
            })(),
        );
        for index in (1..=self.undo.raw_len()).rev() {
            report(
                "plugin config API",
                (|| {
                    let entry: Table = self.undo.raw_get(index)?;
                    let target: Table = entry.get("target")?;
                    target.set(entry.get::<Value>("key")?, entry.get::<Value>("old")?)
                })(),
            );
        }
        for (key, value) in &self.saved {
            report(key, self.mare.raw_set(*key, value.clone()));
        }
        if let Ok(pkg) = self.lua.globals().get::<Table>("package")
            && let Ok(loaded) = pkg.get::<Table>("loaded")
        {
            report("plugin_slots", loaded.set("mare.plugin_slots", self.previous_slots.clone()));
        }
        report(
            "function registry",
            mare_shared::lua::restore_config_fn_registry(&self.lua, self.functions_snapshot.clone()),
        );
        mare_shared::flags::FlagStore::of(&self.lua).restore_specs(std::mem::take(&mut self.flags_snapshot));
    }
}

impl Host {
    /// Run init.lua (+ the trusted project's) again: returns (old config, new config, changed
    /// core option names). Plugins are not touched.
    pub(crate) async fn reevaluate(self: &Arc<Self>) -> Result<(serde_json::Value, serde_json::Value, Vec<String>)> {
        if !self.reload.load_init {
            anyhow::bail!("config reload is unavailable (started without user config)");
        }
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        let old = self.kernel.config();
        // Keep table identities and raw entries, including cycles and function values. Lua code
        // can retain a direct reference to the committed config across a yielding evaluation;
        // abort the replacement if such a reference was mutated instead of losing that update.
        let unchanged: Function = lua
            .load(r#"local root, options = ...
              local records = {}
              local pending = { root, options }
              while #pending > 0 do
                local t = table.remove(pending)
                if type(t) == 'table' and not records[t] then
                  local entries = {}
                  records[t] = { entries = entries, mt = getmetatable(t) }
                  for k, v in next, t do
                    entries[k] = v
                    if type(k) == 'table' then pending[#pending+1] = k end
                    if type(v) == 'table' then pending[#pending+1] = v end
                  end
                end
              end
              return function()
                for t, snapshot in pairs(records) do
                  if not rawequal(getmetatable(t), snapshot.mt) then return false end
                  local seen = 0
                  for k, v in next, t do
                    local old = snapshot.entries[k]
                    if not rawequal(v, old) and not (type(v) == 'number' and type(old) == 'number' and v ~= v and old ~= old) then return false end
                    seen = seen + 1
                  end
                  local count = 0
                  for _ in next, snapshot.entries do count = count + 1 end
                  if seen ~= count then return false end
                end
                return true
              end"#)
            .set_name("@core/config_conflict_snapshot")
            .call((mare.get::<Value>("config")?, mare.get::<Value>("options")?))?;
        // Preserve the live config API and subscriptions until the replacement has evaluated.
        // Plugin config APIs may install functions in nested namespaces; their assignments are
        // recorded separately so a failed evaluation can restore those namespaces too.
        let fields = [
            "config",
            "_sources",
            "_warnings",
            "_plugin_failed",
            "_plugin_error",
            "_layer",
            "_on_now",
            "_layer_runtime",
            "_option_changed",
            "_pending_on",
            "_on_unsub",
            "_config_keymaps",
            "_config_contexts",
            "_config_components",
            "_in_config",
            "_config_coroutine",
            "_plugin_defaults",
            "_plugin_schemas",
            "_closest",
            "_warn",
            "_check_config",
            "_check_deferred_plugins",
            "_merge",
            "_deepcopy",
            "setup",
            "plugin",
            "packages",
            "_finalize_packages",
            "o",
            "on",
            "on_local",
            "config_sensitive",
            "config_sensitive_paths",
            "_config_api_undo",
            "_config_stage",
            "_config_previous_keymaps",
            "_config_previous_contexts",
            "_config_old_sources",
            "_config_current_view",
        ];
        let saved: Vec<(&str, Value)> =
            fields.iter().map(|key| Ok((*key, mare.raw_get::<Value>(*key)?))).collect::<mlua::Result<_>>()?;
        let previous_keymaps: Value = mare.get("_config_keymaps")?;
        let previous_contexts: Value = mare.get("_config_contexts")?;
        let keymap: Table = mare.get("keymap")?;
        let snapshot: Function = keymap.get("_config_snapshot")?;
        let keymap_snapshot: Value = snapshot.call(previous_keymaps.clone())?;
        let functions_snapshot = mare_shared::lua::snapshot_config_fns(&lua)?;
        let flags_store = mare_shared::flags::FlagStore::of(&lua);
        let flags_snapshot = flags_store.snapshot_specs();
        let old_unsubs: Value = mare.get("_on_unsub")?;
        let old_components: Value = mare.get("_config_components")?;
        let undo = lua.create_table()?;
        let loaded_tbl = lua.globals().get::<Table>("package").ok().and_then(|p| p.get::<Table>("loaded").ok());
        let previous_slots =
            loaded_tbl.as_ref().and_then(|l| l.get::<Value>("mare.plugin_slots").ok()).unwrap_or(Value::Nil);
        let mut rollback = ConfigEvalRollback {
            lua: lua.clone(),
            mare: mare.clone(),
            saved,
            previous_keymaps,
            restore_keymaps: keymap.get("_config_restore")?,
            keymap_snapshot,
            old_keymaps_removed: false,
            previous_contexts: previous_contexts.clone(),
            rollback_contexts: keymap.get("_config_rollback_contexts")?,
            previous_components: old_components.clone(),
            undo: undo.clone(),
            functions_snapshot,
            flags_snapshot,
            previous_slots,
            committed: false,
        };
        flags_store.clear_source_prefix("config:");
        for k in ["_layer_runtime", "_option_changed"] {
            mare.set(k, Value::Nil)?;
        }
        mare.set("_warnings", lua.create_table()?)?;
        mare.set("_plugin_failed", lua.create_table()?)?;
        mare.set("_plugin_error", lua.create_table()?)?;
        mare.set("_pending_on", lua.create_table()?)?;
        mare.set("_plugin_defaults", lua.create_table()?)?;
        mare.set("_plugin_schemas", lua.create_table()?)?;
        if let Some(loaded) = loaded_tbl {
            loaded.set("mare.plugin_slots", lua.create_table()?)?;
        }
        mare.set("_config_api_undo", undo)?;
        mare.set("_config_old_sources", mare.get::<Value>("_sources")?)?;
        mare.set("_config_stage", lua.create_table()?)?;
        mare.set("_config_previous_keymaps", rollback.previous_keymaps.clone())?;
        mare.set("_config_previous_contexts", rollback.previous_contexts.clone())?;
        let mut new =
            evaluate_config(&lua, &mare, &self.cwd, self.workspace.is_trusted(), &self.reload.cli, None).await?;
        if !unchanged.call::<bool>(())? {
            anyhow::bail!("config changed during reload; retry after concurrent updates finish");
        }
        // SPEC 5.8.2 #3: an invalid `on_invalid = "error"` option fails before taking effect and
        // preserves the plugin's running configuration.
        if let Some(errors) = mare.get::<Option<Table>>("_plugin_error")? {
            let old_lua_cfg =
                rollback.saved.iter().find(|(k, _)| *k == "config").and_then(|(_, v)| v.as_table().cloned());
            let new_lua_cfg: Option<Table> = mare.get("config").ok();
            for kv in errors.pairs::<String, Value>() {
                let (plugin, _) = kv?;
                match old.get("plugins").and_then(|p| p.get(&plugin)) {
                    Some(prev) => {
                        if let Some(root) = new.as_object_mut() {
                            let plugins = root.entry("plugins").or_insert_with(|| serde_json::json!({}));
                            if let Some(map) = plugins.as_object_mut() {
                                map.insert(plugin.clone(), prev.clone());
                            }
                        }
                    }
                    None => {
                        if let Some(map) = new.get_mut("plugins").and_then(|p| p.as_object_mut()) {
                            map.remove(&plugin);
                        }
                    }
                }
                if let Some(new_cfg) = &new_lua_cfg {
                    let prev_lua = old_lua_cfg
                        .as_ref()
                        .and_then(|c| c.get::<Option<Table>>("plugins").ok().flatten())
                        .and_then(|p| p.get::<Value>(plugin.as_str()).ok())
                        .unwrap_or(Value::Nil);
                    let plugins_tbl: Table = match new_cfg.get::<Option<Table>>("plugins")? {
                        Some(t) => t,
                        None => {
                            let t = lua.create_table()?;
                            new_cfg.set("plugins", t.clone())?;
                            t
                        }
                    };
                    plugins_tbl.set(plugin.as_str(), prev_lua)?;
                }
            }
        }
        mare.set("_config_old_sources", Value::Nil)?;
        mare.set("_config_api_undo", Value::Nil)?;
        let stage: Table = mare.get("_config_stage")?;
        for entry in stage.sequence_values::<Table>() {
            let entry = entry?;
            if let Some(validate) = entry.get::<Option<Function>>("validate")? {
                validate.call::<()>(())?;
            }
        }
        rollback.old_keymaps_removed = true;
        if let Value::Table(previous) = &rollback.previous_keymaps {
            let remove: Function = keymap.get("remove")?;
            for handle in previous.sequence_values::<Value>() {
                remove.call::<()>(handle?)?;
            }
        }
        let current_contexts: Value = mare.get("_config_contexts")?;
        let commit_contexts: Function = keymap.get("_config_commit_contexts")?;
        commit_contexts.call::<()>((rollback.previous_contexts.clone(), current_contexts))?;
        mare.set("_config_previous_contexts", Value::Nil)?;
        mare.set("_config_stage", Value::Nil)?;
        for entry in stage.sequence_values::<Table>() {
            entry?.get::<Function>("commit")?.call::<()>(())?;
        }
        mare.set("_config_previous_keymaps", Value::Nil)?;
        if let Some(view) = mare.get::<Option<Table>>("_config_current_view")? {
            let update: Function = lua
                .load(
                    r#"return function(mare, view)
              local views = rawget(mare, '_config_views')
              if not views then views = setmetatable({}, { __mode = 'k' }); rawset(mare, '_config_views', views) end
              views[view] = true
              for v in pairs(views) do rawset(v, 'config', mare.config) end
            end"#,
                )
                .eval()?;
            update.call::<()>((mare.clone(), view))?;
            mare.set("_config_current_view", Value::Nil)?;
        }
        // There are no suspension points between committing and removing the old registrations.
        rollback.committed = true;
        if let Value::Table(components) = old_components {
            for remove in components.sequence_values::<Function>().flatten() {
                let _ = remove.call::<()>(());
            }
        }
        if let Value::Table(unsubs) = old_unsubs {
            for f in unsubs.sequence_values::<Function>().flatten() {
                let _ = f.call::<()>(());
            }
        }
        super::commit_kernel_config(&self.kernel, &self.workspace, new.clone());
        // Publish config subscriptions in the same non-yielding commit as the other managed
        // registrations; plugin reloads below may suspend for an arbitrary amount of time.
        self.install_config_runtime()?;
        let mut changed = vec![];
        let keys: std::collections::BTreeSet<&String> = old
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
            .chain(new.as_object().into_iter().flat_map(|o| o.keys()))
            .collect();
        for k in keys {
            if k != "plugins" && old.get(k) != new.get(k) {
                changed.push(k.clone());
            }
        }
        Ok((old, new, changed))
    }

    /// After [`Self::reevaluate`], report changed core options (theme next frame, prompt
    /// sections next request) and return the config warnings.
    pub(crate) fn finish_reevaluate(
        self: &Arc<Self>,
        new: &serde_json::Value,
        changed: &[String],
    ) -> Result<Vec<String>> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        if let Ok(f) = mare.get::<Function>("_option_changed") {
            for k in changed {
                if !k.starts_with("plugins.") {
                    let v = mare_shared::lua::json_to_lua(&lua, new.get(k).unwrap_or(&serde_json::Value::Null))?;
                    let _ = f.call::<()>((k.clone(), v));
                }
            }
        }
        mare_shared::lua::retire_config_fns(&lua)?;
        Ok(mare.get::<Option<Vec<String>>>("_warnings")?.unwrap_or_default())
    }
}
