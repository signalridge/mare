//! `prims.contracts` (CK-2 interface §7 and §10, mare-api): what the `contracts` host plugin needs
//! from Rust. Admission and the registry half of a provide are separate so the host plugin can run
//! them inside one cordis effect; `permitted` / `validate` back the public `mare.contracts.*`.
//!
//!   prims.contracts.admit(name, value, options?) -> handle   contract selection + admission, for
//!                                                         the running owner; raises when refused
//!   prims.contracts.export(handle, value) -> seq            register what was admitted (JSON
//!                                                         export, catalog, permitted/validate)
//!   prims.contracts.withdraw(owner, seq) -> bool            remove that registration (idempotent)
//!   prims.contracts.permitted(service, method) -> bool
//!   prims.contracts.validate(service, method, value) -> true, or raises `invalid_result: ...`

use std::cell::RefCell;

use mlua::{AnyUserData, Lua, Table, UserData, Value};

use super::services::Admitted;
use crate::{Kernel, KernelInner};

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
        "admit",
        lua.create_function(move |lua, (name, value, options): (String, Value, Option<Table>)| {
            let kernel = Kernel::from_weak(&k).ok_or_else(gone)?;
            let owner = crate::plugins::prims::current_owner()
                .ok_or_else(|| mlua::Error::runtime("prims.contracts.admit: no owner is running"))?;
            let admitted = kernel.admit_service(owner, &name, &value, options)?;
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
    let k = kernel.clone();
    t.set(
        "withdraw",
        lua.create_async_function(move |_, (owner, seq): (u64, u64)| {
            let k = k.clone();
            async move {
                match Kernel::from_weak(&k) {
                    Some(kernel) => kernel.remove_service(owner, seq).await,
                    None => Ok(false),
                }
            }
        })?,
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
                prims.contracts.withdraw(id, seq)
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
}
