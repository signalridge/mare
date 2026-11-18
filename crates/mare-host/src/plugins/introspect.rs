//! `mare.plugins` (SPEC §3.5.1): what any plugin can ask the host about the plugins — one
//! plugin's status, every defined plugin, what failed at startup or in the latest full
//! /reload, and which plugins declare a tag or a wire (turned-off ones included). The host
//! keeps those facts (failures, the blocking rule, explicit disables), so
//! Lua asks instead of guessing; built-ins use this public API like any third-party plugin.
//! dsh: `PluginInventoryEntry{enabled, fiberPhase, diagnostic}`
//! (`packages/host/plugin-inventory/src/types.ts:17-28`), `inactiveEntries`
//! (`packages/boot/app-boot/src/index.ts:1042`).

use std::sync::Arc;

use mlua::{Lua, Table};

use crate::Host;
use crate::plugins::plugin_disabled::disabled;
use crate::plugins::plugin_failures::{self, PluginFailure};

/// Install the public `mare.plugins` API on `mare`.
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
    // CK-2 §13: whether plugins with `startup = "deferred"` have not started yet, and a wait
    // for them (a command or a lookup that may belong to one of them)
    let weak = Arc::downgrade(host);
    let deferred = lua.create_function(move |_, ()| Ok(weak.upgrade().is_some_and(|h| h.kernel.deferred_pending())))?;
    let weak = Arc::downgrade(host);
    let wait_deferred = lua.create_async_function(move |_, ()| {
        let weak = weak.clone();
        async move {
            if let Some(h) = weak.upgrade() {
                h.kernel.await_deferred().await;
            }
            Ok(())
        }
    })?;
    // a model request's wait (the built-in agent calls it before preparing and voting on its
    // first request; CK-2 §13: the deferred rows postpone the first frame, never the first
    // request): starts them when nobody has (the TUI before ui/ready), joins the start under way
    // otherwise. False when `token` fires first: the turn stops waiting, the start runs on (its
    // own task, acting for the host as at startup, not for whoever sent the prompt) for the
    // requests after it.
    let weak = Arc::downgrade(host);
    let start_deferred =
        lua.create_async_function(move |_, token: Option<mlua::UserDataRef<mare_shared::lua::Token>>| {
            let weak = weak.clone();
            let cancel = token.map(|t| t.0.clone());
            async move {
                let Some(kernel) = weak.upgrade().map(|h| h.kernel.clone()) else { return Ok(true) };
                if !kernel.deferred_pending() {
                    return Ok(true);
                }
                let (done, started) = tokio::sync::oneshot::channel::<()>();
                mare_shared::authority::spawn_local(mare_shared::authority::act_for(None, async move {
                    if let Err(e) = kernel.start_deferred().await {
                        tracing::warn!("starting the deferred plugins for a request: {e}");
                    }
                    let _ = done.send(());
                }));
                Ok(match cancel {
                    Some(cancel) => tokio::select! {
                        _ = started => true,
                        () = cancel.cancelled() => false,
                    },
                    None => started.await.is_ok(),
                })
            }
        })?;
    plugins.set("deferred", deferred)?;
    plugins.set("wait_deferred", wait_deferred)?;
    plugins.set("start_deferred", start_deferred)?;
    plugins.set("status", status)?;
    plugins.set("list", list)?;
    plugins.set("failures", failures)?;
    plugins.set("declaring", declaring)?;
    mare.set("plugins", plugins)?;
    Ok(())
}

/// Turned off explicitly by the current config (`enabled = false`) and not running.
fn is_disabled_now(host: &Host, name: &str) -> bool {
    !host.kernel.plugin_active(name) && disabled(&host.kernel.config(), name)
}

/// `mare.PluginStatus` of plugin `name`: {name, defined, active, disabled, origin?, overrides?,
/// provide, tags, wires, sources, failure?}; `sources` lists every read definition of the name. An unknown name is `defined = false`; `tags` and `wires`
/// also come from a definition turned off by the config.
fn status_row(lua: &Lua, host: &Host, name: &str, failed: &[PluginFailure]) -> mlua::Result<Table> {
    let k = &host.kernel;
    let t = lua.create_table()?;
    t.set("name", name)?;
    let def = k.def(name);
    t.set("defined", def.is_some())?;
    t.set("active", k.plugin_active(name))?;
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
    let sources = lua.create_table()?;
    for (i, d) in k.declared_sources(name).into_iter().enumerate() {
        let row = lua.create_table()?;
        row.set("origin", d.origin)?;
        if let Some(path) = d.path {
            row.set("path", path.to_string_lossy().into_owned())?;
        }
        row.set("tags", lua.create_sequence_from(d.tags)?)?;
        row.set("wires", lua.create_sequence_from(d.wires)?)?;
        row.set("provide", lua.create_sequence_from(d.provide)?)?;
        row.set("override", d.overrides)?;
        sources.raw_set(i + 1, row)?;
    }
    t.set("sources", sources)?;
    if let Some(f) = failed.iter().rev().find(|f| f.plugin == name && f.phase != "config") {
        let row = plugin_failures::to_lua(lua, std::slice::from_ref(f))?;
        t.set("failure", row.get::<Table>(1)?)?;
    }
    Ok(t)
}
