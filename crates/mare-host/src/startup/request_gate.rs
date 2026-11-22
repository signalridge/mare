//! The request gate's Lua side (SPEC §3.6 parts five and six): the host's readiness vote, the
//! first in the readiness contract's order; `mare.reload_version()` names the host's reload
//! state (public in `types/mare/loader.lua`), while privileged host-internal operations
//! (`request_lease`, `set_session_identity`) live in the kernel's `prims` host-internal registry
//! and are handed only to built-in `agent` and `session` plugins (never exposed on global `mare`).

use std::sync::{Arc, Weak};

use anyhow::Result;
use mlua::{MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value};

use crate::Host;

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

/// Register `mare.request_lease` and `mare.reload_version`, and the
/// host's readiness vote: a config error, unavailable packages or failed package hooks, a
/// blocking plugin failure (essential, `required`, a package's — a failed replacement of an
/// essential service included), or a reload in progress or left incomplete refuses with its
/// reason ([`Host::reload_reason`]).
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> Result<()> {
    let lua = host.lua().clone();
    // Delegation may require safety services independently of the chosen provider plugin.
    // Capture once; a child's config can replace a provider but cannot remove the contract.
    let required_services =
        mare.get::<Table>("args")?.get::<Option<Vec<String>>>("required_services")?.unwrap_or_default();
    let weak: Weak<Host> = Arc::downgrade(host);
    let vote = lua.create_function(move |lua, _: MultiValue| {
        let Some(host) = weak.upgrade() else {
            return Err(mlua::Error::runtime("host is shutting down"));
        };
        match mare_binding::exec_gate::poison_reason(lua).or_else(|| host.reload_reason()).or_else(|| {
            required_services
                .iter()
                .find(|name| host.kernel.service(name).is_none())
                .map(|name| format!("delegated required service `{name}` is unavailable"))
        }) {
            Some(reason) => {
                let result = lua.create_table()?;
                result.set("decision", "deny")?;
                result.set("reason", reason)?;
                Ok(Value::Table(result))
            }
            None => Ok(Value::Nil),
        }
    })?;
    // the host's place in the readiness contract (SPEC §3.6 part six): a voter of the host's fiber
    // votes in the policy service's front segment, before llm's readiness voter and every other
    // plugin's (CK-3 step 4)
    let (ctx, owner) = (host.kernel.host_ctx()?, host.kernel.host_owner()?);
    for point in ["request/ready", "tool/before"] {
        host.kernel.host_voter(&ctx, owner, point, vote.clone(), mare_kernel::HostVoter::default())?;
    }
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
    host.kernel.register_host_internal(
        "request_lease",
        lua.create_function(move |lua, ()| {
            let Some(host) = weak.upgrade() else {
                return Ok((None, Some("host is shutting down".to_string())));
            };
            if let Some(reason) = mare_binding::exec_gate::poison_reason(lua).or_else(|| host.reload_reason()) {
                return Ok((None, Some(reason)));
            }
            match host.reload_gate.clone().try_lock_owned() {
                Ok(guard) => Ok((Some(lua.create_userdata(RequestLease(Some(guard)))?), None)),
                Err(_) => Ok((None, Some("another request is in progress; retry afterwards".to_string()))),
            }
        })?,
    )?;
    let weak: Weak<Host> = Arc::downgrade(host);
    host.kernel.register_host_internal(
        "set_session_identity",
        lua.create_function(move |lua, id: Option<String>| {
            if let Some(host) = weak.upgrade() {
                mare_binding::peers::session_cell(lua).set(id.clone());
                let epoch = host.kernel.switch_session_identity(id);
                host.sync_net_origin();
                return Ok(Some(epoch));
            }
            Ok(None)
        })?,
    )?;
    host.kernel.register_host_internal(
        "mark_committed",
        lua.create_function(|_, ()| {
            mare_kernel::mark_service_call_committed();
            Ok(())
        })?,
    )?;
    host.kernel.register_host_internal(
        "caller_owner",
        lua.create_function(|_, ()| {
            Ok(mare_shared::txn_scope::current_caller_owner().unwrap_or_else(|| "host".to_string()))
        })?,
    )?;
    host.kernel.register_host_internal(
        "loaded_sessions",
        lua.create_function(|lua, ()| {
            let Some(mut entries) = crate::current_loaded_sessions() else {
                return Ok(Value::Nil);
            };
            entries.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            let tbl = lua.create_table_with_capacity(entries.len(), 0)?;
            for (i, entry) in entries.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("session_id", entry.session_id)?;
                if let Some(epoch) = entry.session_epoch {
                    row.set("session_epoch", epoch)?;
                }
                tbl.set(i + 1, row)?;
            }
            Ok(Value::Table(tbl))
        })?,
    )?;
    let weak: Weak<Host> = Arc::downgrade(host);
    host.kernel.register_host_internal(
        "validate_workspace_root",
        lua.create_function(move |lua, path: String| {
            let Some(host) = weak.upgrade() else {
                return Ok((None, Some("host is shutting down".to_string())));
            };
            match mare_binding::workspace::validate_workspace_root_in_lua(lua, &host.cwd, &path) {
                Ok(canon) => Ok((Some(canon.to_string_lossy().into_owned()), None)),
                Err(e) => Ok((None, Some(e))),
            }
        })?,
    )?;
    host.kernel.register_host_internal(
        "replace_workspace_dirs",
        lua.create_function(|lua, dirs: Vec<String>| {
            let updated =
                mare_binding::workspace::replace(lua, dirs.into_iter().map(std::path::PathBuf::from).collect());
            Ok(updated.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())
        })?,
    )?;
    let weak: Weak<Host> = Arc::downgrade(host);
    host.kernel.register_host_internal(
        "check_sandbox_set",
        lua.create_function(move |lua, spec: Value| {
            let Some(host) = weak.upgrade() else {
                return Err(mlua::Error::runtime("host is shutting down"));
            };
            let p = mare_binding::ossandbox::Policy::from_lua(lua, &spec, &host.cwd)?;
            let _ = mare_binding::ossandbox::check_set_current(lua, p)?;
            Ok(true)
        })?,
    )?;
    let weak: Weak<Host> = Arc::downgrade(host);
    host.kernel.register_host_internal(
        "run_query",
        lua.create_async_function(move |lua, (func, args): (mlua::Function, MultiValue)| {
            let cwd = weak.upgrade().map(|host| host.cwd.clone());
            let active = mare_shared::exec_ctx::current(&lua);
            async move {
                if active.is_some() {
                    return mare_shared::exec_ctx::call_in(&lua, active, func, args).await;
                }
                let Some(cwd) = cwd else {
                    return Err(mlua::Error::runtime("host is shutting down"));
                };
                mare_binding::exec_ctx::run_host_query(&lua, &cwd, func, args).await
            }
        })?,
    )?;
    Ok(())
}
