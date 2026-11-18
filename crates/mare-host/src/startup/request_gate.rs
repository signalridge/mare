//! The request gate's Lua side (SPEC §3.6 parts five and six): the host's readiness vote, the
//! first in the readiness contract's order; `mare.request_lease()` hands a model
//! request the reload gate for as long as it is assembled and streamed, and
//! `mare.reload_version()` names the host's reload state, so cached decisions (tool approvals)
//! can tell a reload happened. Both are public (`types/mare/loader.lua`); the old underscore names stay
//! one release as deprecated aliases.

use std::sync::{Arc, Weak};

use anyhow::Result;
use mlua::{MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value};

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

/// Register `mare.request_lease`, `mare.reload_version` and their deprecated aliases, and the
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
    mare.set(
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
