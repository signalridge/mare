//! The `ctx` userdata a plugin receives: listeners, services, timers, tasks and disposers.

use mlua::{AnyUserData, Function, IntoLua, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value};

use super::prims::{parse_policy_options, subscribe};
use crate::{Ctx, CtxState, Kernel};

fn args_from(lua: &Lua, rest: MultiValue) -> MultiValue {
    let _ = lua;
    rest
}

/// ctx:call_service without the raise: `(true, value)` or `(false, mare.Error value)`.
async fn call_service_raw(
    lua: Lua,
    (caller, name, method, arguments, options): (AnyUserData, String, String, Value, Option<Table>),
) -> mlua::Result<(bool, Value)> {
    {
        let kernel = {
            let ctx = caller.borrow::<Ctx>()?;
            ctx.k()?
        };
        if let Some(options) = &options {
            for key in options.clone().pairs::<String, Value>() {
                if key?.0 != "cancel" {
                    let error = crate::ServiceCallError::Arguments("unknown service call option".into());
                    return Ok((false, crate::dispatch::service_rpc::error_value(&lua, &error)?));
                }
            }
        }
        let cancel =
            match options.and_then(|options| options.get::<Option<AnyUserData>>("cancel").transpose()).transpose()? {
                Some(token) => token.borrow::<mare_shared::lua::Token>()?.0.clone(),
                None => tokio_util::sync::CancellationToken::new(),
            };
        let arguments = if arguments.is_nil() {
            serde_json::json!({})
        } else {
            match mare_shared::lua::strict_lua_to_json(&lua, arguments) {
                Ok(mut arguments) => {
                    // a Lua caller's empty tables take the shape the parameters declare
                    if let Some(spec) = kernel.service_method(&name, &method) {
                        mare_shared::schema::shape_empty(&mut arguments, &spec.params);
                    }
                    arguments
                }
                Err(error) => {
                    let error = crate::ServiceCallError::Arguments(error.to_string());
                    return Ok((false, crate::dispatch::service_rpc::error_value(&lua, &error)?));
                }
            }
        };
        match kernel.call_service_export(caller, None, &name, &method, arguments, cancel).await {
            Ok(value) => Ok((true, mare_shared::lua::json_to_lua_lossless(&lua, &value)?)),
            Err(error) => Ok((false, crate::dispatch::service_rpc::error_value(&lua, &error)?)),
        }
    }
}

/// `ctx:call_service(...)`: raises the call's mare.Error value itself (SPEC 5.8.1: the same
/// value a proxy caller catches), which only a Lua function can raise.
const CALL_SERVICE: &str = r#"
local raw = ...
return function(self, ...)
  local ok, value = raw(self, ...)
  if not ok then error(value, 2) end
  return value
end
"#;

impl UserData for Ctx {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_field_function_get("call_service", |lua, this| {
            if let Ok(wrapper) = lua.named_registry_value::<Function>("mare.ctx.call_service") {
                return Ok(wrapper);
            }
            let _ = this;
            let raw = lua.create_async_function(call_service_raw)?;
            let wrapper: Function = lua.load(CALL_SERVICE).set_name("=ctx:call_service").call(raw)?;
            lua.set_named_registry_value("mare.ctx.call_service", &wrapper)?;
            Ok(wrapper)
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        add_subscription_methods(m);
        add_dispatch_methods(m);
        add_service_methods(m);
        add_meta_methods(m);
    }
}

fn add_subscription_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    // ctx:on(event, fn [, {priority = n}]) -> unsubscribe()
    // ctx:on(event, fn [, {priority = n, timeout_ms = n, slot = s, once = true}]) -> unsubscribe()
    // timeout_ms applies to policy / rewrite / checked dispatch: absent = the default
    // (`policy_timeout_ms`, 30 s), `0` or `false` = none (a listener that waits for a person)
    m.add_method("on", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
        let k = this.k()?;
        subscribe(lua, (&k, this.id), &event, func, opts.as_ref(), false, false)
    });
    m.add_method("declare_local", |_, this, event: String| {
        this.k()?.declare_local_event(this.id, &event);
        Ok(())
    });
    m.add_method("on_local", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
        let k = this.k()?;
        let unsubscribe = subscribe(lua, (&k, this.id), &event, func, opts.as_ref(), false, true)?;
        Ok(unsubscribe)
    });
    // ctx:once(event, fn [, opts]) -> unsubscribe(): the listener is removed before its first call
    m.add_method("once", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
        let k = this.k()?;
        subscribe(lua, (&k, this.id), &event, func, opts.as_ref(), true, false)
    });
    m.add_method("has_listeners", |_, this, event: String| Ok(this.k()?.listener_count(&event) > 0));
    m.add_method("has_local_listeners", |_, this, event: String| Ok(this.k()?.local_listener_count(&event) > 0));
    m.add_method("policy_epoch", |_, this, ()| Ok(this.k()?.policy_epoch()));
}

fn add_dispatch_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    m.add_async_method("emit", |lua, this, (event, rest): (String, MultiValue)| async move {
        let k = this.k()?;
        k.emit(&event, args_from(&lua, rest)).await;
        Ok(())
    });
    m.add_async_method("emit_local", |lua, this, (event, rest): (String, MultiValue)| async move {
        let k = this.k()?;
        k.emit_local(&event, args_from(&lua, rest)).await;
        Ok(())
    });
    m.add_async_method("emit_checked", |lua, this, (event, rest): (String, MultiValue)| async move {
        this.k()?.emit_checked(&event, args_from(&lua, rest)).await
    });
    m.add_async_method("emit_checked_local", |lua, this, (event, rest): (String, MultiValue)| async move {
        this.k()?.emit_checked_local(&event, args_from(&lua, rest)).await
    });
    m.add_async_method("bail", |lua, this, (event, rest): (String, MultiValue)| async move {
        let k = this.k()?;
        Ok(k.bail(&event, args_from(&lua, rest)).await)
    });
    m.add_async_method("bail_local", |lua, this, (event, rest): (String, MultiValue)| async move {
        let k = this.k()?;
        Ok(k.bail_local(&event, args_from(&lua, rest)).await)
    });
    // ctx:policy(event, ...) -> {decision, reason, reasons} (fail-closed security dispatch)
    m.add_async_method("policy", |lua, this, (event, rest): (String, MultiValue)| async move {
        let k = this.k()?;
        k.policy(&event, args_from(&lua, rest)).await
    });
    // ctx:policy_with(event, opts, ...) -> {decision, reason, reasons}
    m.add_async_method(
        "policy_with",
        |lua, this, (event, opts, rest): (String, Option<Table>, MultiValue)| async move {
            let k = this.k()?;
            let options = parse_policy_options(opts.as_ref())?;
            k.policy_with(&event, args_from(&lua, rest), options).await
        },
    );
    // ctx:rewrite(event, call) -> arguments | nil, error (strict chain, see Kernel::rewrite)
    m.add_async_method("rewrite", |_, this, (event, call): (String, Table)| async move {
        let k = this.k()?;
        Ok(match k.rewrite(&event, call).await? {
            Ok(v) => (v, Value::Nil),
            Err(e) => (Value::Nil, Value::String(k.lua().create_string(&e)?)),
        })
    });
    m.add_async_method("waterfall", |_, this, (event, value, rest): (String, Value, MultiValue)| async move {
        let k = this.k()?;
        Ok(k.waterfall(&event, value, rest).await)
    });
    m.add_async_method("waterfall_local", |_, this, (event, value, rest): (String, Value, MultiValue)| async move {
        let k = this.k()?;
        Ok(k.waterfall_local(&event, value, rest).await)
    });
    m.add_async_method("waterfall_checked", |_, this, (event, value, rest): (String, Value, MultiValue)| async move {
        this.k()?.waterfall_checked(&event, value, rest).await
    });
    m.add_async_method(
        "waterfall_checked_local",
        |_, this, (event, value, rest): (String, Value, MultiValue)| async move {
            this.k()?.waterfall_checked_local(&event, value, rest).await
        },
    );
}

fn add_service_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    m.add_method("provide", |lua, this, (name, value, options): (String, Value, Option<Table>)| {
        let kernel = this.k()?;
        let owner = this.id;
        let weak = kernel.weak();
        let registration = std::rc::Rc::new(std::cell::Cell::new(None));
        let registered = registration.clone();
        let remove = lua.create_async_function(move |_, ()| {
            let weak = weak.clone();
            let id = registered.take();
            async move {
                match (Kernel::from_weak(&weak), id) {
                    (Some(kernel), Some(id)) => kernel.remove_service(owner, id).await,
                    _ => Ok(false),
                }
            }
        })?;
        let id = kernel.provide_options(this.id, &name, value, options)?;
        registration.set(Some(id));
        Ok(remove)
    });
    // ctx:inject(name) -> proxy | nil  (also available as ctx.<name>). The Cordis form
    // ctx:inject({ name }, fn) is a plugin's (its cordis ctx); a kernel-held ctx only reads.
    m.add_function("inject", |_, (ud, name): (AnyUserData, String)| {
        let k = ud.borrow::<Ctx>()?.k()?;
        k.service_proxy(&name, Value::UserData(ud))
    });
    // Provider-specific service (no caller binding); agent methods retain the host barrier.
    // ctx:permitted(service, method) -> whether the caller this work runs for may call it
    // A kernel-held ctx (an RPC connection, the root) calls registering service methods as a
    // caller too, so what it registers is released with it: ctx:on_dispose(fn), and the Cordis
    // form ctx:effect(execute, label?) -> dispose (execute returns the cleanup; dispose runs it
    // once, early or when the ctx goes).
    m.add_method("on_dispose", |_, this, f: Function| this.k()?.add_disposer(this.id, f));
    m.add_method("effect", |lua, this, (execute, _label): (Function, Option<String>)| {
        let k = this.k()?;
        k.ctx_live(this.id)?;
        let Some(cleanup) = execute.call::<Option<Function>>(())? else {
            return lua.create_function(|_, ()| Ok(()));
        };
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let once = lua.create_function(move |_, ()| {
            if done.replace(true) {
                return Ok(());
            }
            cleanup.call::<()>(())
        })?;
        k.add_disposer(this.id, once.clone())?;
        Ok(once)
    });
    m.add_method("permitted", |_, this, (name, method): (String, String)| Ok(this.k()?.permitted(&name, &method)));
    // ctx:validate(service, method, value) -> true, or raises `invalid_result: ...`
    m.add_method("validate", |_, this, (name, method, value): (String, String, Value)| {
        this.k()?.validate_result(&name, &method, value).map(|()| true).map_err(mlua::Error::runtime)
    });
}

fn add_meta_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    m.add_meta_function(MetaMethod::Index, |lua, (ud, key): (AnyUserData, String)| {
        let this = ud.borrow::<Ctx>()?;
        let k = this.k()?;
        let id = this.id;
        drop(this);
        match key.as_str() {
            "name" => k.ctx_plugin(id).into_lua(lua),
            "id" => Ok(Value::Integer(id as i64)),
            "config" => Ok(k.ctx_config(id).map(Value::Table).unwrap_or(Value::Nil)),
            _ => k.service_proxy(&key, Value::UserData(ud)),
        }
    });
    m.add_meta_method(MetaMethod::ToString, |_, this, ()| {
        Ok(format!("ctx<{}>", this.k().ok().and_then(|k| k.ctx_plugin(this.id)).unwrap_or_default()))
    });
}

/// Install a root ctx (not owned by a plugin) — used by Rust frontends that need to call into Lua
/// with a ctx (e.g. tests).
/// The tests' root ctx (`C`): on the cordis tree the transition layer's ctx over the cordis root
/// (boot.lua `booted.test_ctx`), so service reads follow the tree's calling convention and events
/// reach the engine the plugins listen on; on the old path [`root_ctx`]. Test support only.
pub fn test_ctx(k: &Kernel) -> mlua::Result<mlua::Value> {
    if Kernel::cordis_tree() {
        let booted = k.cordis_boot()?;
        let f: mlua::Function = booted.get("test_ctx")?;
        return f.call(());
    }
    Ok(mlua::Value::UserData(root_ctx(k)?))
}

pub fn root_ctx(k: &Kernel) -> mlua::Result<AnyUserData> {
    let id = {
        let mut st = k.st();
        let id = st.next_id;
        st.next_id += 1;
        st.ctxs.insert(
            id,
            CtxState {
                plugin: "<root>".into(),
                rank: (u8::MAX, usize::MAX),
                disposers: vec![],
                tasks: vec![],
                disposed: false,
                cancel: tokio_util::sync::CancellationToken::new(),
                config: None,
                registrations: Default::default(),
            },
        );
        id
    };
    k.lua().create_userdata(Ctx { id, kernel: k.weak() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn policy_with_rejects_metatable_options_and_enforces_explicit_approval() {
        let lua = Lua::new();
        let k = Kernel::new(lua, serde_json::json!({})).unwrap();
        let ctx = root_ctx(&k).unwrap();
        k.lua().globals().set("test_ctx", ctx).unwrap();

        let mt_err = k
            .lua()
            .load(
                r#"
                return test_ctx:policy_with(
                    "custom/policy",
                    setmetatable({}, { __index = { require_explicit_approval = true } }),
                    {}
                )
                "#,
            )
            .eval_async::<Table>()
            .await
            .unwrap_err();
        assert!(mt_err.to_string().contains("metatable"), "{mt_err}");

        let explicit_no_listeners: String = k
            .lua()
            .load(
                r#"
                local v = test_ctx:policy_with("custom/policy", { require_explicit_approval = true }, {})
                return v.decision
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(explicit_no_listeners, "deny");

        let default_no_listeners: String = k
            .lua()
            .load(
                r#"
                local v = test_ctx:policy_with("custom/policy", { require_explicit_approval = false }, {})
                return v.decision
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(default_no_listeners, "allow");
    }
}
