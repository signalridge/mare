//! The configuration's runtime surface, installed after startup: `mare.on` subscriptions,
//! `option/changed`, `mare.reload_config` and the config sources / warnings (SPEC §9.1).

use std::sync::Arc;

use anyhow::Result;
use mlua::{Function, Table, Value};

use crate::Host;

impl Host {
    /// After startup: register `mare.on` subscriptions from init.lua on the root ctx, make
    /// `mare.o.x = v` emit `option/changed`, and expose `mare.reload_config` / `config_sources` / `config_warnings` (SPEC §9.1).
    pub(crate) fn install_config_runtime(self: &Arc<Self>) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        mare.set("_layer", "runtime")?;
        mare.set("_layer_runtime", "runtime")?;
        // init.lua's `mare.on` / `mare.policy.voter`: native registrations on the host's fiber
        // (CK-3), a voter when it comes with its options
        let k = self.kernel.clone();
        let on_now = lua.create_function(move |_, (event, f, voter): (String, Function, Option<Table>)| {
            let (ctx, owner) = (k.host_ctx()?, k.host_owner()?);
            match voter {
                None => k.host_on(&ctx, owner, &event, f, mare_kernel::HostOn::default()),
                Some(o) => {
                    let opts = mare_kernel::HostVoter {
                        prepend: false,
                        timeout: o
                            .get::<Option<f64>>("timeout_ms")?
                            .map(|ms| std::time::Duration::from_millis(ms.max(0.0) as u64)),
                    };
                    k.host_voter(&ctx, owner, &event, f, opts)
                }
            }
        })?;
        mare.set("_on_now", on_now.clone())?;
        // every release made is kept (the next reload withdraws them) even when a later entry fails
        let unsubs = lua.create_table()?;
        let mut failed = None;
        if let Ok(Value::Table(pending)) = mare.get::<Value>("_pending_on") {
            for e in pending.sequence_values::<Table>() {
                let installed = e.and_then(|e| {
                    on_now.call::<Function>((e.get::<String>(1)?, e.get::<Function>(2)?, e.get::<Option<Table>>(3)?))
                });
                match installed {
                    Ok(off) => unsubs.push(off)?,
                    Err(error) => failed = failed.or(Some(error)),
                }
            }
            mare.set("_pending_on", lua.create_table()?)?;
        }
        mare.set("_on_unsub", unsubs)?;
        if let Some(error) = failed {
            return Err(error.into());
        }
        // the runtime config writer: one queue, a worker and a notifier (`txn.rs`, SPEC 5.8.2 第
        // 6 条); `option/changed` is emitted only by the notifier
        let notifier = super::txn::install(self, &lua, &mare)?;
        lua.load(mare_config::CONFIG_TXN).set_name("@core/config_txn").call::<()>(mare.clone())?;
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
                // announced through the one redactor; the kernel copy above keeps the real value
                let redact: Function = lua.globals().get::<Table>("mare")?.get("config_redact")?;
                let (safe, redacted): (Value, bool) = redact.call((name.as_str(), value))?;
                let payload = lua.create_table()?;
                payload.set("name", name)?;
                payload.set("value", safe)?;
                if redacted {
                    payload.set("redacted", true)?;
                }
                notifier.announce(payload);
                Ok(())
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
