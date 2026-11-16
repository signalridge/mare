//! The row list the `loader` host plugin turns into the plugin tree (batch-10 §2.8; CK-2
//! interface §1). One row per merged definition in load order, then one disabled row per
//! definition the config turned off (known only by what it declares), so `--dump` lists them too.
//!
//! ```lua
//! { id, name, config, disabled = true|nil,
//!   origin, path, overrides, refused }   -- kept on the entry for --dump; cordis.loader ignores them
//! ```

use mlua::{Function, Lua, Table};

use super::provide_check;
use crate::{Kernel, KernelInner};

impl Kernel {
    /// The rows for the current definitions and config. A definition refused by the static provide
    /// check ([`provide_check`]) stays a row with `disabled = true` and `refused`; its conflict is
    /// recorded as a problem once.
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
        let rows = lua.create_table()?;
        for d in &defs {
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
            if let Some(c) = conflicts.iter().find(|c| c.refused == d.name) {
                row.set("disabled", true)?;
                row.set("refused", c.reason())?;
            }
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

/// `prims.rows()` for boot.lua (CK-2 interface §7): the current rows of this kernel.
pub(crate) fn rows_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| {
        Kernel::from_weak(&kernel).ok_or_else(|| mlua::Error::runtime("kernel is gone"))?.plugin_rows()
    })
}
