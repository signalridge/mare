//! `mare.plugins` (SPEC §3.5.1): what any plugin can ask the host about the plugins — one
//! plugin's status, every defined plugin, what failed at startup or in the latest full
//! /reload, and which plugins declare a tag or a wire (turned-off ones included). The host
//! keeps those facts (failures, the blocking rule, explicit disables), so
//! Lua asks instead of guessing; built-ins use this public API like any third-party plugin.
//! dsh: `PluginInventoryEntry{enabled, fiberPhase, diagnostic}`
//! (`packages/host/plugin-inventory/src/types.ts:17-28`), `inactiveEntries`
//! (`packages/boot/app-boot/src/index.ts:1042`).
//!
//! `mare._plugin_failures()` and `mare._plugin_disabled(name)`, the earlier private names, stay
//! as aliases of `mare.plugins.failures` and of `mare.plugins.status(name).disabled`.

use std::sync::Arc;

use mlua::{Lua, Table};

use crate::Host;
use crate::plugins::plugin_disabled::disabled;
use crate::plugins::plugin_failures::{self, PluginFailure};

/// Install `mare.plugins` and the old private names on `mare`.
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> mlua::Result<()> {
    let lua = host.lua();
    let plugins = lua.create_table()?;
    let weak = Arc::downgrade(host);
    let failures = lua.create_function(move |lua, ()| match weak.upgrade() {
        Some(host) => plugin_failures::to_lua(lua, &host.failures()),
        None => lua.create_table(),
    })?;
    let weak = Arc::downgrade(host);
    let status = lua.create_function(move |lua, name: String| match weak.upgrade() {
        Some(host) => status_row(lua, &host, &name, &host.failures()),
        None => lua.create_table(),
    })?;
    let weak = Arc::downgrade(host);
    let list = lua.create_function(move |lua, ()| {
        let out = lua.create_table()?;
        if let Some(host) = weak.upgrade() {
            let failed = host.failures();
            for name in host.kernel.def_names() {
                out.push(status_row(lua, &host, &name, &failed)?)?;
            }
        }
        Ok(out)
    })?;
    let weak = Arc::downgrade(host);
    let declaring = lua.create_function(move |lua, (field, value): (String, String)| {
        let names = weak.upgrade().map(|h| h.kernel.declaring(&field, &value)).unwrap_or_default();
        lua.create_sequence_from(names)
    })?;
    // the old private name answers exactly `status(name).disabled`
    let weak = Arc::downgrade(host);
    let is_disabled =
        lua.create_function(move |_, name: String| Ok(weak.upgrade().is_some_and(|h| is_disabled_now(&h, &name))))?;
    plugins.set("status", status)?;
    plugins.set("list", list)?;
    plugins.set("failures", failures.clone())?;
    plugins.set("declaring", declaring)?;
    mare.set("plugins", plugins)?;
    // kept working, without a warning: a deprecation notice would be a visible change
    mare.set("_plugin_failures", failures)?;
    mare.set("_plugin_disabled", is_disabled)?;
    Ok(())
}

/// Turned off by the current config (`enabled = false`, `mare.builtins.disable`) and not running.
fn is_disabled_now(host: &Host, name: &str) -> bool {
    !host.kernel.is_active(name) && disabled(&host.kernel.config(), name)
}

/// `mare.PluginStatus` of plugin `name`: {name, defined, active, disabled, origin?, overrides?,
/// provide, tags, wires, failure?}. An unknown name is `defined = false`; `tags` and `wires`
/// also come from a definition turned off by the config.
fn status_row(lua: &Lua, host: &Host, name: &str, failed: &[PluginFailure]) -> mlua::Result<Table> {
    let k = &host.kernel;
    let t = lua.create_table()?;
    t.set("name", name)?;
    let def = k.def(name);
    t.set("defined", def.is_some())?;
    t.set("active", k.is_active(name))?;
    t.set("disabled", is_disabled_now(host, name))?;
    if let Some(d) = &def {
        t.set("origin", d.source.origin.as_str())?;
        if let Some(o) = d.replaced {
            t.set("overrides", o.as_str())?;
        }
    }
    t.set("provide", lua.create_sequence_from(def.map(|d| d.provide).unwrap_or_default())?)?;
    let declared = k.declared(name).unwrap_or_default();
    t.set("tags", lua.create_sequence_from(declared.tags)?)?;
    t.set("wires", lua.create_sequence_from(declared.wires)?)?;
    if let Some(f) = failed.iter().rev().find(|f| f.plugin == name && f.phase != "config") {
        let row = plugin_failures::to_lua(lua, std::slice::from_ref(f))?;
        t.set("failure", row.get::<Table>(1)?)?;
    }
    Ok(t)
}
