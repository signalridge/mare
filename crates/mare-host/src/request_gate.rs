//! The request gate's Lua side (SPEC §3.6 part five): `mare.request_lease()` hands a model
//! request the reload gate for as long as it is assembled and streamed, and
//! `mare.reload_version()` names the host's reload state, so cached decisions (tool approvals)
//! can tell a reload happened. Both are public (`types/mare.lua`); the old underscore names stay
//! one release as deprecated aliases.

use std::sync::{Arc, Weak};

use anyhow::Result;
use mlua::{MetaMethod, Table, UserData, UserDataMethods, Value};

use crate::Host;

/// The release in which the deprecated `mare._request_lease` / `mare._reload_version` go away.
const ALIASES_REMOVED_IN: &str = "0.2";

/// A held request lease: released by `:release()`, by closing its `<close>` variable, or when
/// it is collected.
struct RequestLease(Option<tokio::sync::OwnedMutexGuard<()>>);

impl UserData for RequestLease {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("release", |_, this, ()| {
            this.0.take();
            Ok(())
        });
        methods.add_meta_method_mut(MetaMethod::Close, |_, this, _: Value| {
            this.0.take();
            Ok(())
        });
    }
}

/// Register `mare.request_lease`, `mare.reload_version` and their deprecated aliases.
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> Result<()> {
    let lua = host.lua().clone();
    let weak: Weak<Host> = Arc::downgrade(host);
    mare.set(
        "reload_version",
        lua.create_function(move |_, ()| {
            let Some(host) = weak.upgrade() else { return Ok("closed".to_string()) };
            Ok(format!(
                "{}:{}:{}:{}:{:?}:{:?}",
                host.reload_epoch.get(),
                host.kernel.reload_generation(),
                host.reload_active.get(),
                host.reload_full_incomplete.get(),
                host.reload_pending.borrow(),
                host.kernel.reload_incomplete()
            ))
        })?,
    )?;
    let weak: Weak<Host> = Arc::downgrade(host);
    mare.set(
        "request_lease",
        lua.create_function(move |lua, ()| {
            let Some(host) = weak.upgrade() else {
                return Ok((None, Some("host is shutting down".to_string())));
            };
            if let Some(reason) = host.reload_reason() {
                return Ok((None, Some(reason)));
            }
            match host.reload_gate.clone().try_lock_owned() {
                Ok(guard) => Ok((Some(lua.create_userdata(RequestLease(Some(guard)))?), None)),
                Err(_) => Ok((None, Some("another request is in progress; retry afterwards".to_string()))),
            }
        })?,
    )?;
    // deprecated aliases (SPEC §3.3 part two, "Lua API 的兼容"): warn once per call site
    lua.load(
        r#"
        local mare, removed = ...
        for old, new in pairs({ _request_lease = "request_lease", _reload_version = "reload_version" }) do
            mare[old] = function(...)
                mare.deprecate("mare." .. old, "mare." .. new, removed)
                return mare[new](...)
            end
        end
        "#,
    )
    .set_name("@core/request_gate")
    .call::<()>((mare.clone(), ALIASES_REMOVED_IN))?;
    Ok(())
}
