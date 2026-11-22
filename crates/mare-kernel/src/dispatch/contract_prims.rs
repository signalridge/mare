//! `prims.contracts` (CK-2 interface §7 and §10, mare-api): what mare.Service (mare_kernel/service.lua)
//! needs from Rust. Admission and the registry half of a provide are separate so the service can run
//! them inside one cordis effect; `permitted` / `validate` back the public `mare.contracts.*`.
//!
//!   prims.contracts.admit(name, value, options?) -> handle   contract selection + admission, for
//!                                                         the running owner; raises when refused
//!   prims.contracts.declared(name) -> bool                 a built-in contract or any definition
//!                                                         declares the name
//!   prims.contracts.export(handle, value) -> seq            register what was admitted (JSON
//!                                                         export, catalog, permitted/validate)
//!   prims.contracts.registrations(handle) -> {method...}   the contract's `registration = true` methods
//!   prims.contracts.methods(handle) -> {method...}         the methods declared for Lua callers
//!   prims.contracts.method_guard(handle, method) -> guard?  {typed, registration, enter(...) -> err?,
//!                                                         leave(packed) -> value, err, fail(err) -> err}
//!                                                         (mare.Service wraps with it, §11; a
//!                                                         registration's disposer is returned as is)
//!   prims.contracts.full(handle) -> bool                   whether the contract is a full one (guarded)
//!   prims.contracts.withdraw(owner, seq) -> bool            remove that registration (idempotent,
//!                                                         synchronous: it runs in effect cleanups)
//!   prims.contracts.permitted(service, method, caller?) -> bool
//!   prims.contracts.validate(service, method, value) -> true, or raises `invalid_result: ...`

use std::cell::RefCell;

use mlua::{AnyUserData, Lua, Table, UserData, Value};

use super::services::Admitted;
use crate::{Kernel, KernelInner};

/// The registry key of mare.Service's class table (`prims.contracts.base`).
pub(crate) const SERVICE_BASE: &str = "mare.service_base";

/// What `admit` admitted, for one `export`.
struct Handle {
    owner: u64,
    name: String,
    admitted: RefCell<Option<Admitted>>,
}

impl UserData for Handle {}

pub(crate) fn contracts_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let gone = || mlua::Error::runtime("kernel is gone");
    let k = kernel.clone();
    t.set(
        "declared",
        lua.create_function(move |_, name: String| {
            let kernel = Kernel::from_weak(&k).ok_or_else(gone)?;
            let st = kernel.st();
            Ok(st.contracts.contains_key(&name)
                || st.defs.iter().any(|def| def.provide.contains(&name) || def.contracts.contains_key(&name))
                || st.declared.iter().any(|def| def.provide.contains(&name) || def.contracts.contains(&name)))
        })?,
    )?;
    // base(class): mare.Service's class table, once (service.lua): admission's walk over a
    // provider's class chain stops at it, by identity
    t.set("base", lua.create_function(|lua, class: Table| lua.set_named_registry_value(SERVICE_BASE, class))?)?;
    let k = kernel.clone();
    t.set(
        "admit",
        lua.create_function(move |lua, (name, value, options): (String, Value, Option<Table>)| {
            let kernel = Kernel::from_weak(&k).ok_or_else(gone)?;
            let owner = crate::plugins::prims::current_owner()
                .ok_or_else(|| mlua::Error::runtime("prims.contracts.admit: no owner is running"))?;
            let admitted = kernel.admit_service(owner, &name, &value, options, false)?;
            lua.create_userdata(Handle { owner, name, admitted: RefCell::new(Some(admitted)) })
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "export",
        lua.create_function(move |_, (handle, value): (AnyUserData, Value)| {
            let kernel = Kernel::from_weak(&k).ok_or_else(gone)?;
            let handle = handle.borrow::<Handle>()?;
            let admitted =
                handle.admitted.borrow_mut().take().ok_or_else(|| {
                    mlua::Error::runtime("prims.contracts.export: this admission was already exported")
                })?;
            kernel.register_admitted(handle.owner, &handle.name, value, admitted)
        })?,
    )?;
    t.set(
        "registrations",
        lua.create_function(move |lua, handle: AnyUserData| {
            let handle = handle.borrow::<Handle>()?;
            let admitted = handle.admitted.borrow();
            let admitted = admitted
                .as_ref()
                .ok_or_else(|| mlua::Error::runtime("prims.contracts.registrations: already exported"))?;
            lua.create_sequence_from(admitted.registrations())
        })?,
    )?;
    t.set(
        "methods",
        lua.create_function(move |lua, handle: AnyUserData| {
            let handle = handle.borrow::<Handle>()?;
            let admitted = handle.admitted.borrow();
            let admitted =
                admitted.as_ref().ok_or_else(|| mlua::Error::runtime("prims.contracts.methods: already exported"))?;
            lua.create_sequence_from(admitted.lua_methods())
        })?,
    )?;
    // remote_methods(handle): the methods a Lua caller is refused (expose = "remote")
    t.set(
        "remote_methods",
        lua.create_function(move |lua, handle: AnyUserData| {
            let handle = handle.borrow::<Handle>()?;
            let admitted = handle.admitted.borrow();
            let admitted = admitted
                .as_ref()
                .ok_or_else(|| mlua::Error::runtime("prims.contracts.remote_methods: already exported"))?;
            lua.create_sequence_from(admitted.remote_methods())
        })?,
    )?;
    // take_export(service, method): the running JSON export's permit for this target, taken once
    t.set(
        "take_export",
        lua.create_function(|_, (service, method): (String, String)| {
            Ok(super::service_rpc::take_export(&service, &method))
        })?,
    )?;
    t.set(
        "method_guard",
        lua.create_function(move |_, (handle, method): (AnyUserData, String)| {
            let handle = handle.borrow::<Handle>()?;
            let admitted = handle.admitted.borrow();
            let admitted = admitted
                .as_ref()
                .ok_or_else(|| mlua::Error::runtime("prims.contracts.method_guard: already exported"))?;
            Ok(admitted.method_guard(&method))
        })?,
    )?;
    t.set(
        "full",
        lua.create_function(move |_, handle: AnyUserData| {
            let handle = handle.borrow::<Handle>()?;
            let admitted = handle.admitted.borrow();
            Ok(admitted.as_ref().is_some_and(|admitted| admitted.full()))
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "withdraw",
        lua.create_function(move |_, (owner, seq): (u64, u64)| match Kernel::from_weak(&k) {
            Some(kernel) => Ok(kernel.withdraw_now(owner, seq)),
            None => Ok(false),
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "permitted",
        lua.create_function(move |_, (service, method, caller): (String, String, Option<u64>)| {
            Ok(Kernel::from_weak(&k).ok_or_else(gone)?.permitted_for_caller(caller, &service, &method))
        })?,
    )?;
    t.set(
        "validate",
        lua.create_function(move |_, (service, method, value): (String, String, Value)| {
            Kernel::from_weak(&kernel)
                .ok_or_else(gone)?
                .validate_result(&service, &method, value)
                .map(|()| true)
                .map_err(mlua::Error::runtime)
        })?,
    )?;
    Ok(t)
}

impl Kernel {
    /// Remove one registration at once: its lifetime ends (in-flight JSON calls see `unavailable`)
    /// and it leaves the registry. In the cordis tree nothing follows a provider through the
    /// kernel's watchers, so nothing is awaited.
    pub(crate) fn withdraw_now(&self, owner: u64, seq: u64) -> bool {
        let reloading = *self.0.reloading.borrow() > 0;
        let mut st = self.st();
        let mut withdrawn = None;
        st.services.retain(|name, entry| {
            let hit = entry.ctx == owner && entry.seq == seq;
            if hit {
                entry.lifetime.cancel();
                withdrawn = Some(name.clone());
            }
            !hit
        });
        // a name nobody provides any more drops its derived exports (a connection's services come
        // and go by name); during a reload the restart provides it again, and what stays orphaned
        // is swept when the reload ends (ReloadHold)
        if let Some(name) = &withdrawn
            && !reloading
            && !st.services.get(name).is_some_and(|entry| !entry.lifetime.is_cancelled())
        {
            st.derived.remove(name);
        }
        withdrawn.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel_with_prims() -> Kernel {
        let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let t = k.lua().create_table().unwrap();
        crate::plugins::prims::add_prims(k.lua(), &t, k.weak()).unwrap();
        t.set("contracts", contracts_prim(k.lua(), k.weak()).unwrap()).unwrap();
        k.lua().globals().set("prims", t).unwrap();
        k
    }

    const CONTRACT: &str = r#"{ contract = { methods = {
        echo = { doc = "echo", expose = "both", params = { type = "object",
            properties = { text = { type = "string" } }, required = { "text" }, additionalProperties = false },
            order = { "text" }, result = { type = "string" } } } } }"#;

    /// Admission refuses a value that does not implement its contract and registers nothing; an
    /// admitted value is registered only when exported, and is gone once withdrawn.
    #[tokio::test]
    async fn admission_is_separate_from_the_registry_and_permitted_validate_follow_it() {
        let k = kernel_with_prims();
        let seen: String = k
            .lua()
            .load(format!(
                r#"
                local id = prims.owner.open("probe", "user")
                local opts = {CONTRACT}
                local refused = select(2, pcall(prims.owner.enter, id, prims.contracts.admit, "probe-svc", {{}}, opts))
                return tostring(refused)
                "#
            ))
            .eval_async()
            .await
            .unwrap_or_else(|e| e.to_string());
        assert!(seen.contains("requires method `echo`"), "{seen}");
        let (before, after_export, ok, bad, withdrawn): (String, bool, bool, String, String) = k
            .lua()
            .load(format!(
                r#"
                local id = prims.owner.open("probe2", "user")
                local opts = {CONTRACT}
                local impl = {{ echo = function(_, _, text) return text end }}
                local handle = prims.owner.enter(id, prims.contracts.admit, "probe-svc", impl, opts)
                -- admitted only: nothing is registered yet
                local before = select(2, pcall(prims.contracts.validate, "probe-svc", "echo", "x"))
                local seq = prims.contracts.export(handle, impl)
                local after_export = prims.contracts.permitted("probe-svc", "echo")
                local ok = prims.contracts.validate("probe-svc", "echo", "x")
                local bad = select(2, pcall(prims.contracts.validate, "probe-svc", "echo", 42))
                assert(prims.contracts.withdraw(id, seq) and not prims.contracts.withdraw(id, seq))
                local withdrawn = select(2, pcall(prims.contracts.validate, "probe-svc", "echo", "x"))
                return tostring(before), after_export, ok, tostring(bad), tostring(withdrawn)
                "#
            ))
            .eval_async()
            .await
            .unwrap();
        assert!(before.contains("unavailable"), "{before}");
        assert!(after_export && ok, "permitted and validate see the exported contract");
        assert!(bad.contains("invalid_result"), "{bad}");
        assert!(withdrawn.contains("unavailable"), "{withdrawn}");
    }

    /// `methods` lists what the contract declares for Lua callers; `method_guard` checks one
    /// method's arguments and settles its result, for mare.Service's per-method wrappers (§11).
    #[tokio::test]
    async fn the_per_method_guard_checks_arguments_and_results() {
        let k = kernel_with_prims();
        let seen: String = k
            .lua()
            .load(format!(
                r#"
                local id = prims.owner.open("probe3", "user")
                local impl = {{ echo = function(_, _, text) return text end }}
                local handle = prims.owner.enter(id, prims.contracts.admit, "probe-svc3", impl, {CONTRACT})
                local g = prims.contracts.method_guard(handle, "echo")
                local refused = g.enter(42)
                local value, err = g.leave(table.pack("ok"))
                local bad_value, bad = g.leave(table.pack(7))
                return table.concat({{ table.concat(prims.contracts.methods(handle), ","), tostring(g.typed),
                    tostring(g.enter("hi")), tostring(refused.code), tostring(value), tostring(err), tostring(bad.code),
                    tostring(prims.contracts.method_guard(handle, "nope")) }}, "|")
                "#
            ))
            .eval_async()
            .await
            .unwrap();
        assert_eq!(seen, "echo|true|nil|invalid_arguments|ok|nil|invalid_result|nil");
    }
}
