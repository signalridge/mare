//! The row list the `loader` host plugin turns into the plugin tree (batch-10 §2.8; CK-2
//! interface §1). One row per merged definition in load order, then one disabled row per
//! definition the config turned off (known only by what it declares), so `--dump` lists them too.
//!
//! ```lua
//! { id, name, config, disabled = true|nil,
//!   origin, path, overrides }   -- kept on the entry for --dump; cordis.loader ignores them
//! ```
//!
//! A refused definition is never a row (fidelity review A5): a row's id is its plugin name, and
//! the loader's group keys entries by id, so a refused row could stand in for the running one.
//! Refusals are a separate list ([`Kernel::refused_definitions`], `prims.refused()`).

use std::collections::{HashMap, HashSet};

use mlua::{Function, Lua, Table, Value};

use super::provide_check;
use crate::{Kernel, KernelInner};

impl Kernel {
    /// The rows for the current definitions and config. A definition refused by the static provide
    /// check ([`provide_check`]) is left out (it is in [`Self::refused_definitions`]); its conflict
    /// is recorded as a problem once.
    pub(crate) fn plugin_rows(&self) -> mlua::Result<Table> {
        crate::lua_env::modules::ModuleScan::scope(|| self.plugin_rows_scanned())
    }

    fn plugin_rows_scanned(&self) -> mlua::Result<Table> {
        let lua = self.lua();
        let (defs, declared) = {
            let st = self.st();
            (st.defs.clone(), st.declared.clone())
        };
        // refused statically: a second provider of a service, a member of an inject cycle
        let refused = provide_check::refusals(&defs);
        let existing_problems: HashSet<String> = self.problems().into_iter().collect();
        for (_, msg, _) in &refused {
            if !existing_problems.contains(msg) {
                self.add_problem(msg.clone());
            }
        }
        let refused_names: HashSet<&str> = refused.iter().map(|(name, _, _)| name.as_str()).collect();
        let cache = self.row_cache()?;
        let failed = lua
            .globals()
            .get::<Option<Table>>("mare")?
            .and_then(|m| m.get::<Option<Table>>("_plugin_failed").ok().flatten());
        // `plugins.<name>.enabled = false` turns a definition off; at startup the host leaves it
        // out of the definitions, but a config reload keeps the definitions and only re-reads the
        // config, so the row is disabled here (CK-2 checkpoint g)
        let config = self.config();
        let plugins_cfg = config.get("plugins").and_then(|p| p.as_object());
        let off = |name: &str| {
            plugins_cfg.and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|e| e.as_bool())
                == Some(false)
        };
        let rows = lua.create_table()?;
        for d in defs.iter().filter(|d| !refused_names.contains(d.name.as_str())) {
            let row = lua.create_table()?;
            row.set("id", d.name.as_str())?;
            row.set("name", d.name.as_str())?;
            // R2: an invalid option fails this plugin only (the old path's apply did the same):
            // the row is not started, the failure is recorded once, the other rows go on
            let (config, print) = match self.row_state(d, &cache, failed.as_ref(), plugins_cfg) {
                Ok(state) => state,
                Err(e) => {
                    let msg = format!("plugin {} failed: {e}", d.name);
                    if !existing_problems.contains(&msg) {
                        tracing::warn!("{msg}");
                        self.add_problem(msg.clone());
                    }
                    row.set("origin", d.source.origin.as_str())?;
                    row.set("disabled", true)?;
                    row.set("config_error", e.to_string())?;
                    rows.push(row)?;
                    continue;
                }
            };
            row.set("config", config)?;
            row.set("origin", d.source.origin.as_str())?;
            if let Some(p) = &d.source.path {
                row.set("path", p.display().to_string())?;
            }
            if let Some(o) = d.replaced {
                row.set("overrides", o.as_str())?;
            }
            if off(&d.name) {
                row.set("disabled", true)?;
            }
            row.set("fingerprint", print)?;
            rows.push(row)?;
        }
        // turned off by the config (`plugins.<name>.enabled = false`, a builtins profile): the
        // last definition read under each name, once
        let mut seen: HashSet<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        for d in declared.iter().rev() {
            if !seen.insert(d.name.as_str()) {
                continue;
            }
            let row = lua.create_table()?;
            row.set("id", d.name.as_str())?;
            row.set("name", d.name.as_str())?;
            row.set("disabled", true)?;
            rows.push(row)?;
        }
        Ok(rows)
    }
}

impl Kernel {
    /// The definitions refused by the static provide check, for `--dump` / `/plugins` (A5):
    /// `{ { id, origin, path, refused }, ... }`. Same-name refusals (C9 `override`) are not
    /// definitions in the merged set; they stay in [`Kernel::problems`].
    pub(crate) fn refused_definitions(&self) -> mlua::Result<Table> {
        // read under the borrow, copying out only the strings (every loader dump asks: cloning the
        // definitions, contracts and Lua tables included, was most of a dump's cost)
        let refused: Vec<(String, String, Option<String>, String)> = {
            let st = self.st();
            let by_name: HashMap<&str, &crate::PluginDef> = st.defs.iter().map(|d| (d.name.as_str(), d)).collect();
            let mut refused = vec![];
            for (name, _, reason) in provide_check::refusals(&st.defs) {
                let Some(d) = by_name.get(name.as_str()).copied() else { continue };
                refused.push((d.name.clone(), d.source.origin.as_str().to_string(), path_of(&d.source.path), reason));
            }
            // a definition refused by the same-name rule (no `override = true`): declared but not
            // the effective one while a same-name definition runs. The kernel's problem carries the
            // full warning; `--dump` / `mare plugins` list it too (flip diagnostics, checklist §7.4)
            for d in st.declared.iter().filter(|d| !d.effective) {
                let Some(kept) = by_name.get(d.name.as_str()).copied() else { continue };
                if kept.source.path.is_some() && kept.source.path == d.path {
                    continue;
                }
                let reason = format!(
                    "name collides with the {} `{}`; add `override = true` to replace it, or rename it",
                    if kept.source.origin.as_str() == "builtin" { "built-in" } else { kept.source.origin.as_str() },
                    d.name
                );
                refused.push((d.name.clone(), d.origin.as_str().to_string(), path_of(&d.path), reason));
            }
            refused
        };
        let lua = self.lua();
        let out = lua.create_table()?;
        for (id, origin, path, reason) in refused {
            let item = lua.create_table()?;
            item.set("id", id)?;
            item.set("origin", origin)?;
            if let Some(path) = path {
                item.set("path", path)?;
            }
            item.set("refused", reason)?;
            out.push(item)?;
        }
        Ok(out)
    }
}

fn path_of(path: &Option<std::path::PathBuf>) -> Option<String> {
    path.as_ref().map(|p| p.display().to_string())
}

impl Kernel {
    /// The cordis tree follows the current rows (boot.lua `booted.reload()` → `loader:apply_rows`):
    /// rows whose config changed update their fiber with the new config, rows turned off are
    /// disposed, rows turned on start, the others are left alone. `/reload config` uses it in
    /// tree mode (CK-2 checkpoints b, c, g); a per-name reload would replace the definition and
    /// keep the fiber's old config.
    pub async fn apply_rows_report(&self) -> anyhow::Result<crate::ReloadReport> {
        // the same transaction as a reload: a new generation, tool calls wait while it runs, and
        // it stays "incomplete" if it is cancelled midway
        const TARGET: &str = "<rows>";
        self.0.reload_incomplete.lock().unwrap().insert(TARGET.to_string());
        self.0.reload_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _hold = self.reload_hold();
        let result = self.apply_rows_inner().await;
        self.0.reload_incomplete.lock().unwrap().remove(TARGET);
        result
    }

    async fn apply_rows_inner(&self) -> anyhow::Result<crate::ReloadReport> {
        let booted = self.cordis_boot().map_err(|e| anyhow::anyhow!("cordis boot failed: {e}"))?;
        let reload: Function = booted.get("reload")?;
        let report: Table = mare_shared::lua::call_async(self.lua(), &reload, mlua::Value::Nil).await?;
        let applied = report.get::<Option<Vec<String>>>("applied")?.unwrap_or_default();
        // waiting for a service nobody provides (Cordis PENDING): reported, not a failure
        let pending = report.get::<Option<Vec<String>>>("pending")?.unwrap_or_default();
        // a plugin whose new definition failed runs on its previous one again: its definition
        // and row go back too, so the next `/reload config` sees the change and applies it again
        // (otherwise the new definition's fingerprint would read as "unchanged")
        let prior = std::mem::take(&mut self.st().rows_prior);
        let cache = self.row_cache().ok();
        for n in report.get::<Option<Vec<String>>>("restored")?.unwrap_or_default() {
            if let Some(old) = prior.get(&n)
                && let Some(slot) = self.st().defs.iter_mut().find(|x| x.name == n)
            {
                *slot = old.clone();
            }
            if let Some(cache) = &cache {
                let _ = cache.raw_remove(n.as_str());
            }
            self.add_problem(format!("plugin {n} re-enabled on its previous definition"));
        }
        self.sync_plugin_flags();
        let mut failures = vec![];
        for msg in report.get::<Option<Vec<String>>>("failures")?.unwrap_or_default() {
            self.add_problem(msg.clone());
            failures.push(msg);
        }
        Ok(crate::ReloadReport { applied, failures, pending })
    }
}

/// `prims.refused()` for boot.lua: [`Kernel::refused_definitions`].
pub(crate) fn refused_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| {
        Kernel::from_weak(&kernel).ok_or_else(|| mlua::Error::runtime("kernel is gone"))?.refused_definitions()
    })
}

/// `prims.rows()` for boot.lua (CK-2 interface §7): the current rows of this kernel.
pub(crate) fn rows_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| {
        Kernel::from_weak(&kernel).ok_or_else(|| mlua::Error::runtime("kernel is gone"))?.plugin_rows()
    })
}

/// What a full reload compares to tell whether a plugin's definition changed: its origin and
/// source (the file's bytes; embedded code by address and size) and the modules its `require`
/// can load ([`Kernel::hash_modules`]). A row whose fingerprint changed is rebuilt by
/// `loader:apply_rows`; the others are left alone (CK-2).
fn fingerprint(d: &crate::PluginDef) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    d.source.origin.as_str().hash(&mut h);
    d.source.path.hash(&mut h);
    match d.source.file() {
        Some(f) => std::fs::read(f).unwrap_or_default().hash(&mut h),
        None => d.source.code.map(|c| (c.as_ptr() as usize, c.len())).hash(&mut h),
    }
    Kernel::hash_modules(d, &mut h);
    format!("{:016x}", h.finish())
}

/// Per plugin, what the last rows gave the loader: `{ json, config, fingerprint, def, held }`
/// (Lua registry, `mare.rows`).
const ROW_CACHE: &str = "mare.rows";

impl Kernel {
    fn row_cache(&self) -> mlua::Result<Table> {
        let lua = self.lua();
        if let Ok(t) = lua.named_registry_value::<Table>(ROW_CACHE) {
            return Ok(t);
        }
        let t = lua.create_table()?;
        lua.set_named_registry_value(ROW_CACHE, &t)?;
        Ok(t)
    }

    /// A row's config and fingerprint. The config stays the same table while the plugin's merged
    /// options (JSON, what `/reload config` compares) are unchanged: cordis.loader compares
    /// configs with a strict deepEqual, under which a table with a metatable never equals a fresh
    /// copy, so a rebuilt table would restart the plugin. A plugin whose new definition failed to
    /// load in a config reload ([`Self::prepare_changed_defs`]) is held: its row stays what the
    /// loader runs (old config, old fingerprint) while it still has that definition.
    fn row_state(
        &self,
        d: &crate::PluginDef,
        cache: &Table,
        failed: Option<&Table>,
        plugins_cfg: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> mlua::Result<(Table, String)> {
        let prev: Option<Table> = cache.get(d.name.as_str())?;
        let def_ptr = d.table.to_pointer() as usize as i64;
        if let Some(prev) = &prev
            && prev.get::<Option<bool>>("held")?.unwrap_or(false)
        {
            if prev.get::<i64>("def")? == def_ptr {
                return Ok((prev.get("config")?, prev.get("fingerprint")?));
            }
            prev.set("held", false)?;
        }
        let merged = self.plugin_config_json_with(d, failed, plugins_cfg)?;
        let empty = merged.as_object().is_some_and(|m| m.is_empty());
        let json =
            if empty { "{}".to_string() } else { serde_json::to_string(&merged).map_err(mlua::Error::external)? };
        let lua = self.lua();
        let config: Table = match &prev {
            Some(p) if p.get::<Option<String>>("json")?.as_deref() == Some(json.as_str()) => p.get("config")?,
            _ if empty => lua.create_table()?,
            _ => match mare_shared::lua::config_to_lua(lua, &merged)? {
                Value::Table(t) => t,
                _ => lua.create_table()?,
            },
        };
        let print = fingerprint(d);
        let entry = lua.create_table()?;
        entry.set("json", json)?;
        entry.set("config", &config)?;
        entry.set("fingerprint", print.as_str())?;
        entry.set("def", def_ptr)?;
        cache.set(d.name.as_str(), entry)?;
        Ok((config, print))
    }

    /// The `cfg` table the running plugin `name` received (recorded by the loader's mark_active),
    /// which a runtime write of an `apply = "live"`/`"next_op"` option updates in
    /// place (SPEC 5.8.2 第 6 条); `None` when it is not running.
    pub fn plugin_cfg(&self, name: &str) -> Option<Table> {
        if !self.plugin_active(name) {
            return None;
        }
        self.st().cfgs.get(name).cloned()
    }

    /// `/reload config` on the cordis tree, step one: the changed plugins' definitions are read
    /// again (as the per-plugin reload did). A definition that loads replaces the registered one
    /// (its fingerprint changes when its file did, so apply_rows rebuilds it); one that fails is
    /// reported, its plugin keeps running as it is (its row is held), and it is retried by the
    /// next config reload. Returns `(plugin, message)` per failure.
    pub async fn prepare_changed_defs(&self, names: &[String]) -> Vec<(String, String)> {
        let mut failures = vec![];
        let cache = self.row_cache().ok();
        for n in names {
            let Some(d) = self.def(n) else { continue };
            let loaded = self.load_def(&d.source).and_then(|nd| {
                if nd.name != d.name {
                    anyhow::bail!("plugin {} renamed itself to `{}` on reload", d.name, nd.name);
                }
                match nd.table.get::<mlua::Value>("apply")? {
                    mlua::Value::Function(_) | mlua::Value::Nil => Ok(nd),
                    _ => anyhow::bail!("plugin {}: `apply` must be a function", d.name),
                }
            });
            match loaded {
                Ok(mut nd) => {
                    nd.replaced = d.replaced;
                    nd.replaced_provide = d.replaced_provide.clone();
                    let mut st = self.st();
                    if let Some(slot) = st.defs.iter_mut().find(|x| x.name == *n) {
                        let old = std::mem::replace(slot, nd);
                        st.rows_prior.insert(n.clone(), old);
                    }
                }
                Err(e) => {
                    let message = format!("{e} (keeping the running definition)");
                    self.add_problem(message.clone());
                    failures.push((n.clone(), message));
                    if let Some(prev) = cache.as_ref().and_then(|c| c.get::<Option<Table>>(n.as_str()).ok().flatten()) {
                        let _ = prev.set("held", true);
                    }
                }
            }
        }
        self.sync_plugin_flags();
        failures
    }
}

/// `prims.profile_record(label, ms)` for the loader host plugin: one entry of the startup profile
/// (`/profile`, `--startuptime`), as the old path records `plugin <name> (<origin>)` per apply.
pub(crate) fn profile_prim(lua: &Lua) -> mlua::Result<Function> {
    lua.create_function(|_, (label, ms): (String, f64)| {
        mare_shared::profile::record(&label, std::time::Duration::from_secs_f64(ms.max(0.0) / 1000.0));
        Ok(())
    })
}

impl Kernel {
    /// A plugin still PENDING on a required service no one provides is reported as the old path
    /// reported it (`plugin <name> not started: required service `X` is not available`), so the
    /// startup failures and notices name the missing service instead of "unknown error". Called
    /// after start; each message is recorded once.
    pub(crate) async fn report_pending(&self) -> anyhow::Result<()> {
        let booted = self.cordis_boot().map_err(|e| anyhow::anyhow!("cordis boot failed: {e}"))?;
        let call: Function = self
            .lua()
            .load(
                r#"local booted = ...
                local out = {}
                for _, item in ipairs(booted.loader():dump()) do
                    if item.state == "PENDING" and item.missing and item.missing[1] then
                        out[#out + 1] = "plugin " .. item.id .. " not started: required service `"
                            .. item.missing[1] .. "` is not available"
                    end
                end
                return out"#,
            )
            .set_name("=pending plugins")
            .into_function()?;
        let messages: Vec<String> = mare_shared::lua::call_async(self.lua(), &call, booted).await?;
        for msg in messages {
            if !self.problems().contains(&msg) {
                tracing::warn!("{msg}");
                self.add_problem(msg);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Kernel, Origin, PluginSource};
    use mlua::{Lua, Table};

    fn load_plugin(k: &Kernel, name: &str, code: &'static str) {
        let src =
            PluginSource { name_hint: name.to_string(), origin: Origin::User, path: None, code: Some(code.as_bytes()) };
        let def = k.load_def(&src).unwrap();
        k.st().defs.push(def);
    }

    #[test]
    fn plugin_rows_reuses_unchanged_config_tables_and_merges_schema_defaults() {
        let cfg = serde_json::json!({
            "plugins": {
                "with-schema": { "mode": "custom" },
                "plain": { "flag": true }
            }
        });
        let k = Kernel::new(Lua::new(), cfg).unwrap();
        load_plugin(
            &k,
            "with-schema",
            r#"return {
                name = "with-schema",
                config_schema = {
                    mode = { type = "string", default = "auto" },
                    count = { type = "integer", default = 3 },
                },
            }"#,
        );
        load_plugin(&k, "plain", r#"return { name = "plain" }"#);
        load_plugin(&k, "empty", r#"return { name = "empty" }"#);

        let rows1 = k.plugin_rows().unwrap();
        let row1: Table = rows1.get(1).unwrap();
        let row2: Table = rows1.get(2).unwrap();
        let row3: Table = rows1.get(3).unwrap();
        let c1: Table = row1.get("config").unwrap();
        let c2: Table = row2.get("config").unwrap();
        let c3: Table = row3.get("config").unwrap();
        assert_eq!(c1.get::<String>("mode").unwrap(), "custom");
        assert_eq!(c1.get::<i64>("count").unwrap(), 3);
        assert!(c2.get::<bool>("flag").unwrap());
        assert_eq!(c3.raw_len(), 0);

        let rows2 = k.plugin_rows().unwrap();
        let r1_again: Table = rows2.get(1).unwrap();
        let c1_again: Table = r1_again.get("config").unwrap();
        assert_eq!(c1.to_pointer(), c1_again.to_pointer(), "unchanged config keeps table identity");

        k.set_config(serde_json::json!({
            "plugins": {
                "with-schema": { "mode": "updated" },
                "plain": { "flag": true }
            }
        }));
        let rows3 = k.plugin_rows().unwrap();
        let r1_upd: Table = rows3.get(1).unwrap();
        let c1_upd: Table = r1_upd.get("config").unwrap();
        assert_ne!(c1.to_pointer(), c1_upd.to_pointer(), "changed config creates updated table");
        assert_eq!(c1_upd.get::<String>("mode").unwrap(), "updated");
        assert_eq!(c1_upd.get::<i64>("count").unwrap(), 3);
    }
}
