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

use mlua::{Function, Lua, Table};

use super::provide_check;
use crate::{Kernel, KernelInner};

impl Kernel {
    /// The rows for the current definitions and config. A definition refused by the static provide
    /// check ([`provide_check`]) is left out (it is in [`Self::refused_definitions`]); its conflict
    /// is recorded as a problem once.
    pub(crate) fn plugin_rows(&self) -> mlua::Result<Table> {
        let lua = self.lua();
        let (defs, declared) = {
            let st = self.st();
            (st.defs.clone(), st.declared.clone())
        };
        let conflicts = provide_check::check(&defs);
        for c in &conflicts {
            let msg = c.message();
            if !self.problems().contains(&msg) {
                self.add_problem(msg);
            }
        }
        // `plugins.<name>.enabled = false` turns a definition off; at startup the host leaves it
        // out of the definitions, but a config reload keeps the definitions and only re-reads the
        // config, so the row is disabled here (CK-2 checkpoint g)
        let config = self.config();
        let off = |name: &str| {
            config.get("plugins").and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|e| e.as_bool())
                == Some(false)
        };
        let rows = lua.create_table()?;
        for d in defs.iter().filter(|d| !conflicts.iter().any(|c| c.refused == d.name)) {
            let row = lua.create_table()?;
            row.set("id", d.name.as_str())?;
            row.set("name", d.name.as_str())?;
            row.set("config", self.plugin_config(d)?)?;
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
            row.set("fingerprint", fingerprint(d))?;
            rows.push(row)?;
        }
        // turned off by the config (`plugins.<name>.enabled = false`, a builtins profile): the
        // last definition read under each name, once
        let mut seen: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        for d in declared.iter().rev() {
            if seen.contains(&d.name.as_str()) {
                continue;
            }
            seen.push(&d.name);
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
        let lua = self.lua();
        let defs = self.st().defs.clone();
        let out = lua.create_table()?;
        for c in provide_check::check(&defs) {
            let Some(d) = defs.iter().find(|d| d.name == c.refused) else { continue };
            let item = lua.create_table()?;
            item.set("id", d.name.as_str())?;
            item.set("origin", d.source.origin.as_str())?;
            if let Some(p) = &d.source.path {
                item.set("path", p.display().to_string())?;
            }
            item.set("refused", c.reason())?;
            out.push(item)?;
        }
        Ok(out)
    }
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
        self.0.reloading.send_modify(|n| *n += 1);
        struct Done<'a>(&'a tokio::sync::watch::Sender<u32>);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.send_modify(|n| *n = n.saturating_sub(1));
            }
        }
        let _done = Done(&self.0.reloading);
        let result = self.apply_rows_inner().await;
        self.0.reload_incomplete.lock().unwrap().remove(TARGET);
        result
    }

    async fn apply_rows_inner(&self) -> anyhow::Result<crate::ReloadReport> {
        let booted = self.cordis_boot().map_err(|e| anyhow::anyhow!("cordis boot failed: {e}"))?;
        let reload: Function = booted.get("reload")?;
        let report: Table = mare_shared::lua::call_async(self.lua(), &reload, mlua::Value::Nil).await?;
        let applied = report.get::<Option<Vec<String>>>("applied")?.unwrap_or_default();
        let mut failures = vec![];
        for msg in report.get::<Option<Vec<String>>>("failures")?.unwrap_or_default() {
            self.add_problem(msg.clone());
            failures.push(msg);
        }
        Ok(crate::ReloadReport { applied, failures })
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
