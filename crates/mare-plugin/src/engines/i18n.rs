//! Core Lua translation engine loader (`i18n.lua`) and its `core.i18n` host callbacks: the
//! translation store of this VM's UI and the owner hooks that remove a plugin's dictionaries
//! with the plugin.

use std::collections::HashMap;
use std::sync::Arc;

use mare_shared::lua::{core, reg};
use mare_shared::ui::UiShared;
use mlua::{Lua, Table, Value};

/// Populate `core.i18n` and evaluate `preset/i18n.lua` with `(mare, core)`.
pub fn install(lua: &Lua, mare: &Table, ui: &Arc<UiShared>) -> mlua::Result<()> {
    let core_handle = core::ensure(lua)?;
    let i18n = core::i18n::handle(lua)?;
    i18n.set(
        "current_owner",
        reg::internal_sync_fn(lua, |lua, ()| Ok(mare_kernel::current_owner_info(lua).map(|(plugin, _)| plugin)))?,
    )?;
    i18n.set(
        "attach_disposer",
        reg::internal_sync_fn(lua, |lua, dispose: mlua::Function| mare_kernel::attach_owner_disposer(lua, dispose))?,
    )?;
    let s = ui.clone();
    i18n.set(
        "put",
        reg::internal_sync_fn(lua, move |_, (id, ns, code, dict): (u64, String, String, HashMap<String, String>)| {
            s.i18n.put(id, &ns, &code, dict);
            Ok(())
        })?,
    )?;
    let s = ui.clone();
    i18n.set(
        "remove",
        reg::internal_sync_fn(lua, move |_, id: u64| {
            s.i18n.remove(id);
            Ok(())
        })?,
    )?;
    let s = ui.clone();
    i18n.set(
        "set_chain",
        reg::internal_sync_fn(lua, move |_, chain: Vec<String>| {
            let prev = s.i18n.locale();
            s.i18n.set_chain(chain);
            if s.i18n.locale() != prev {
                s.send(mare_shared::ui::UiCmd::LocaleChanged);
            }
            Ok(())
        })?,
    )?;
    let s = ui.clone();
    i18n.set("locale", reg::internal_sync_fn(lua, move |_, ()| Ok(s.i18n.locale()))?)?;
    let s = ui.clone();
    i18n.set(
        "lookup",
        reg::internal_sync_fn(lua, move |_, (ns, text, vars): (String, String, Option<HashMap<String, Value>>)| {
            let Some(vars) = vars else { return Ok(s.i18n.tr(&ns, &text).into_owned()) };
            let vars = vars
                .into_iter()
                .map(|(name, value)| Ok((name, value.to_string()?)))
                .collect::<mlua::Result<Vec<_>>>()?;
            let vars: Vec<_> = vars.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
            Ok(s.i18n.trf(&ns, &text, &vars))
        })?,
    )?;
    lua.load(crate::i18n_chunk().as_ref()).set_name("@preset/i18n.lua").call::<()>((mare.clone(), core_handle))
}
