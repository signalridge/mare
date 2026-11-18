//! `prims.contracts` (CK-2 interface §7 and §10, mare-api): what the `contracts` host plugin needs
//! from Rust. Admission and the registry half of a provide are separate so the host plugin can run
//! them inside one cordis effect; `permitted` / `validate` back the public `mare.contracts.*`.
//!
//!   prims.contracts.admit(name, value, options?) -> handle   contract selection + admission, for
//!                                                         the running owner; raises when refused
//!   prims.contracts.export(handle, value) -> seq            register what was admitted (JSON
//!                                                         export, catalog, permitted/validate)
//!   prims.contracts.registrations(handle) -> {method...}   the contract's `registration = true` methods
//!   prims.contracts.methods(handle) -> {method...}         the methods declared for Lua callers
//!   prims.contracts.method_guard(handle, method) -> guard?  {typed, registration, enter(...) -> err?,
//!                                                         leave(packed) -> value, err, fail(err) -> err}
//!                                                         (mare.Service wraps with it, §11; a
//!                                                         registration's disposer is returned as is)
//!   prims.contracts.full(handle) -> bool                   whether the contract is a full one (guarded)
//!   prims.contracts.view(name, impl, seq) -> view           the guarded view of that registration
//!                                                         (contract guards; refused once withdrawn)
//!   prims.contracts.withdraw(owner, seq) -> bool            remove that registration (idempotent,
//!                                                         synchronous: it runs in effect cleanups)
//!   prims.contracts.caller(owner) -> ctx                    the caller `owner` as a Ctx: its
//!                                                         `call_service` is `ctx:call_service`
//!   prims.contracts.permitted(service, method) -> bool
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
        "view",
        lua.create_function(move |_, (name, implementation, seq): (String, Table, u64)| {
            let kernel = Kernel::from_weak(&k).ok_or_else(gone)?;
            kernel.0.pinned_view.call::<Value>((name, implementation, seq))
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
    // owner_of(plugin): the active owner of a plugin row, nil if it is not running (a native
    // caller's identity, resolved from its fiber's plugin, CK-3 kernel contracts item 6)
    let k = kernel.clone();
    t.set(
        "owner_of",
        lua.create_function(move |_, name: Option<String>| {
            let Some(kernel) = Kernel::from_weak(&k) else { return Ok(None) };
            Ok(name.and_then(|name| kernel.st().active.get(&name).copied()))
        })?,
    )?;
    // ctx:call_service for the transition layer: the caller `owner` as a Ctx, whose `call_service`
    // is the JSON-shaped call by name (same arguments, access and structured errors)
    let k = kernel.clone();
    t.set(
        "caller",
        lua.create_function(move |lua, owner: u64| lua.create_userdata(crate::Ctx { id: owner, kernel: k.clone() }))?,
    )?;
    let k = kernel.clone();
    t.set(
        "permitted",
        lua.create_function(move |_, (service, method): (String, String)| {
            Ok(Kernel::from_weak(&k).ok_or_else(gone)?.permitted(&service, &method))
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
        let mut st = self.st();
        let mut found = false;
        for entries in st.services.values_mut() {
            entries.retain(|entry| {
                let hit = entry.ctx == owner && entry.seq == seq;
                if hit {
                    entry.lifetime.cancel();
                    found = true;
                }
                !hit
            });
        }
        found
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
