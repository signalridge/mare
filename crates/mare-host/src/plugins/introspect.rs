//! `mare.plugins` (SPEC §3.5.1): what any plugin can ask the host about the plugins — one
//! plugin's status, every defined plugin, what failed at startup or in the latest full
//! /reload, and which plugins declare a tag or a wire (turned-off ones included). The host
//! keeps those facts (failures, the blocking rule, explicit disables), so
//! Lua asks instead of guessing; built-ins use this public API like any third-party plugin.
//! dsh: `PluginInventoryEntry{enabled, fiberPhase, diagnostic}`
//! (`packages/host/plugin-inventory/src/types.ts:17-28`), `inactiveEntries`
//! (`packages/boot/app-boot/src/index.ts:1042`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use mlua::{Lua, LuaSerdeExt, Table};

use crate::Host;
use crate::plugins::plugin_disabled::disabled;
use crate::plugins::plugin_failures::{self, PluginFailure};

struct IntrospectHost(Rc<RefCell<Weak<Host>>>);

/// Install the public `mare.plugins` API on `mare` before `kernel.start()` so plugins can inspect
/// declarations and report/clear declaration problems inside `apply()`.
pub(crate) fn install_early(kernel: &mare_kernel::Kernel, mare: &Table) -> mlua::Result<()> {
    let lua = kernel.lua();
    if lua.app_data_ref::<IntrospectHost>().is_some() && mare.get::<mlua::Value>("plugins")?.is_table() {
        return Ok(());
    }
    let host_slot: Rc<RefCell<Weak<Host>>> = Rc::new(RefCell::new(Weak::new()));
    let _ = lua.set_app_data(IntrospectHost(Rc::clone(&host_slot)));
    let plugins = lua.create_table()?;

    let slot = Rc::clone(&host_slot);
    let failures = lua.create_function(move |lua, ()| match slot.borrow().upgrade() {
        Some(host) => plugin_failures::to_lua(lua, &host.failures()),
        None => lua.create_table(),
    })?;

    let k = kernel.clone();
    let slot = Rc::clone(&host_slot);
    let status = lua.create_function(move |lua, name: String| {
        let tree = k.plugin_tree().unwrap_or_default();
        let host = slot.borrow().upgrade();
        let failed = host.as_ref().map(|h| h.failures_in(&tree)).unwrap_or_default();
        status_row(lua, &k, &name, &failed, &tree)
    })?;

    let k = kernel.clone();
    let slot = Rc::clone(&host_slot);
    let list = lua.create_function(move |lua, ()| {
        let out = lua.create_table()?;
        let tree = k.plugin_tree().unwrap_or_default();
        let host = slot.borrow().upgrade();
        let failed = host.as_ref().map(|h| h.failures_in(&tree)).unwrap_or_default();
        for name in k.def_names() {
            out.push(status_row(lua, &k, &name, &failed, &tree)?)?;
        }
        Ok(out)
    })?;

    let k = kernel.clone();
    let declaring = lua.create_function(move |lua, (field, value): (String, String)| {
        let names = k.declaring(&field, &value);
        lua.create_sequence_from(names)
    })?;

    let k = kernel.clone();
    let report_problem = lua.create_function(move |_, (plugin, key, message): (String, String, String)| {
        if plugin.is_empty() {
            return Err(mlua::Error::runtime("mare.plugins.report_problem needs a plugin name"));
        }
        if key.is_empty() {
            return Err(mlua::Error::runtime("mare.plugins.report_problem needs a problem key"));
        }
        k.report_declaration_problem(&plugin, &key, &message);
        Ok(())
    })?;

    let k = kernel.clone();
    let clear_problem = lua.create_function(move |_, (plugin, key): (String, String)| {
        k.clear_declaration_problem(&plugin, &key);
        Ok(())
    })?;

    plugins.set("status", status)?;
    plugins.set("list", list)?;
    plugins.set("failures", failures)?;
    plugins.set("declaring", declaring)?;
    plugins.set("report_problem", report_problem)?;
    plugins.set("clear_problem", clear_problem)?;
    mare.set("plugins", plugins)?;
    Ok(())
}

/// Bind `host` to `mare.plugins` (installing first if `install_early` did not run).
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> mlua::Result<()> {
    install_early(&host.kernel, mare)?;
    if let Some(slot) = host.lua().app_data_ref::<IntrospectHost>() {
        *slot.0.borrow_mut() = Arc::downgrade(host);
    }
    Ok(())
}

/// Turned off explicitly by the current config (`enabled = false`) and not running.
fn is_disabled_now(k: &mare_kernel::Kernel, name: &str, active: bool) -> bool {
    !active && disabled(&k.config(), name)
}

/// `mare.PluginStatus` of plugin `name`: {name, defined, active, disabled, origin?, overrides?,
/// provide, tags, wires, providers, sources, problems, failure?}; `sources` lists every read definition of the name. An unknown name is `defined = false`; `tags`, `wires`, and `providers`
/// also come from a definition turned off by the config.
fn status_row(
    lua: &Lua,
    k: &mare_kernel::Kernel,
    name: &str,
    failed: &[PluginFailure],
    tree: &[mare_kernel::PluginTreeRow],
) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", name)?;
    let def = k.def(name);
    t.set("defined", def.is_some())?;
    let active = mare_kernel::Kernel::active_in(tree, name);
    t.set("active", active)?;
    t.set("disabled", is_disabled_now(k, name, active))?;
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
    t.set("providers", lua.create_sequence_from(declared.providers)?)?;
    let sources = lua.create_table()?;
    for (i, d) in k.declared_sources(name).into_iter().enumerate() {
        let row = lua.create_table()?;
        row.set("origin", d.origin)?;
        if let Some(path) = d.path {
            row.set("path", path.to_string_lossy().into_owned())?;
        }
        row.set("tags", lua.create_sequence_from(d.tags)?)?;
        row.set("wires", lua.create_sequence_from(d.wires)?)?;
        row.set("providers", lua.create_sequence_from(d.providers)?)?;
        row.set("provide", lua.create_sequence_from(d.provide)?)?;
        row.set("override", d.overrides)?;
        sources.raw_set(i + 1, row)?;
    }
    t.set("sources", sources)?;
    let problems = lua.create_table()?;
    problems.set_metatable(Some(lua.array_metatable()))?;
    for (i, (plugin, reporter, key, kind, message)) in k.declaration_problems_for(name).into_iter().enumerate() {
        let row = lua.create_table()?;
        row.set("plugin", plugin)?;
        row.set("reporter", reporter)?;
        row.set("key", key)?;
        row.set("kind", kind)?;
        row.set("message", message)?;
        problems.raw_set(i + 1, row)?;
    }
    t.set("problems", problems)?;
    if let Some(f) = failed.iter().rev().find(|f| f.plugin == name && f.phase != "config") {
        let row = plugin_failures::to_lua(lua, std::slice::from_ref(f))?;
        t.set("failure", row.get::<Table>(1)?)?;
    }
    Ok(t)
}
