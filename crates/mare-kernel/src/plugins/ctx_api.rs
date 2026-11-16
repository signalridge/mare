//! The `ctx` userdata a plugin receives: listeners, services, timers, tasks and disposers.

use mlua::{AnyUserData, Function, IntoLua, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value};

use crate::{Ctx, CtxState, Kernel};

fn args_from(lua: &Lua, rest: MultiValue) -> MultiValue {
    let _ = lua;
    rest
}

fn parse_policy_options(opts: Option<&Table>) -> mlua::Result<crate::PolicyOptions> {
    let mut out = crate::PolicyOptions::default();
    let Some(t) = opts else { return Ok(out) };
    if t.metatable().is_some() {
        return Err(mlua::Error::runtime("policy_with options table cannot have a metatable"));
    }
    for pair in t.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let Value::String(key) = k else {
            return Err(mlua::Error::runtime("policy_with options keys must be strings"));
        };
        match key.to_str()?.as_ref() {
            "require_explicit_approval" => {
                let Value::Boolean(b) = v else {
                    return Err(mlua::Error::runtime(
                        "policy_with option `require_explicit_approval` must be a boolean",
                    ));
                };
                out.require_explicit_approval = b;
            }
            other => {
                return Err(mlua::Error::runtime(format!("unknown policy_with option `{other}`")));
            }
        }
    }
    Ok(out)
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
        match kernel.call_service_export(caller, &name, &method, arguments, cancel).await {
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
        add_lifecycle_methods(m);
        add_service_methods(m);
        add_introspection_methods(m);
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

fn add_lifecycle_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    // ctx:after(ms, fn) / ctx:every(ms, fn) -> task: timers owned by the plugin (cancelled on
    // dispose, Cordis `timer`); `every` stops when fn returns false; errors are shown in the UI
    m.add_method("after", |lua, this, (ms, f): (f64, Function)| timer(lua, this, ms, f, false));
    m.add_method("every", |lua, this, (ms, f): (f64, Function)| timer(lua, this, ms, f, true));
    // ctx:reload_barrier(): wait until no plugin reload is in progress
    m.add_async_method("reload_barrier", |_, this, ()| async move {
        this.k()?.reload_barrier().await;
        Ok(())
    });
    m.add_method("on_dispose", |_, this, f: Function| this.k()?.add_disposer(this.id, f));
    // ctx:spawn(fn, ...) — background task cancelled when the plugin is disposed
    m.add_method("spawn", |lua, this, (f, args): (Function, MultiValue)| spawn_task(lua, this, f, args));
    m.add_method("log", |_, this, (level, msg): (String, String)| {
        let plugin = this.k()?.ctx_plugin(this.id).unwrap_or_default();
        match level.as_str() {
            "error" => tracing::error!(target: "plugin", "[{plugin}] {msg}"),
            "warn" => tracing::warn!(target: "plugin", "[{plugin}] {msg}"),
            "debug" => tracing::debug!(target: "plugin", "[{plugin}] {msg}"),
            _ => tracing::info!(target: "plugin", "[{plugin}] {msg}"),
        }
        Ok(())
    });
    m.add_async_method("reload", |_, this, name: Option<String>| async move {
        let k = this.k()?;
        // run detached: reloading may dispose the caller itself
        let h = mare_shared::authority::spawn_local(async move { k.reload(name.as_deref()).await });
        match h.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(mlua::Error::runtime(e.to_string())),
            Err(e) => Err(mlua::Error::runtime(e.to_string())),
        }
    });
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
    // ctx:inject(name) -> proxy | nil  (also available as ctx.<name>)
    m.add_function("inject", |_, (ud, name): (AnyUserData, String)| {
        let this = ud.borrow::<Ctx>()?;
        let k = this.k()?;
        drop(this);
        k.service_proxy(&name, Value::UserData(ud))
    });
    // ctx:with_service(name, fn(svc, scope)) -> stop(): run fn now if the service is available
    // and again for each new provider; what fn registers through svc / scope is withdrawn
    // when that provider goes away, and with the caller (Cordis `ctx.inject`)
    m.add_method("with_service", |lua, this, (name, func): (String, Function)| {
        let k = this.k()?;
        let id = k.with_service(this.id, &name, func)?;
        let w = k.weak();
        lua.create_function(move |_, ()| {
            if let Some(k) = Kernel::from_weak(&w) {
                k.watcher_stop(id);
            }
            Ok(())
        })
    });
    // Provider-specific service (no caller binding); agent methods retain the host barrier.
    // ctx:permitted(service, method) -> whether the caller this work runs for may call it
    m.add_method("permitted", |_, this, (name, method): (String, String)| Ok(this.k()?.permitted(&name, &method)));
    // ctx:validate(service, method, value) -> true, or raises `invalid_result: ...`
    m.add_method("validate", |_, this, (name, method, value): (String, String, Value)| {
        this.k()?.validate_result(&name, &method, value).map(|()| true).map_err(mlua::Error::runtime)
    });
    // ctx:provides(name) -> whether the selected provider of `name` is this ctx's
    m.add_function("provides", |_, (ud, name): (AnyUserData, String)| {
        let kernel = ud.borrow::<Ctx>()?.k()?;
        Ok(kernel.provides(&name, &ud))
    });
    m.add_function("service", |_, (ud, name): (AnyUserData, String)| {
        let kernel = ud.borrow::<Ctx>()?.k()?;
        kernel.service_view(&name, Some(ud))
    });
}

fn add_introspection_methods<M: UserDataMethods<Ctx>>(m: &mut M) {
    m.add_method("plugins", |lua, this, ()| {
        let k = this.k()?;
        let t = lua.create_table()?;
        let overrides = k.plugin_overrides();
        for (i, (name, origin, active)) in k.plugin_status().into_iter().enumerate() {
            let e = lua.create_table()?;
            e.set("name", name.as_str())?;
            e.set("origin", origin)?;
            e.set("active", active)?;
            if let Some((_, o)) = overrides.iter().find(|(n, _)| *n == name) {
                e.set("overrides", o.as_str())?;
            }
            t.set(i + 1, e)?;
        }
        Ok(t)
    });
    m.add_method("problems", |_, this, ()| Ok(this.k()?.problems()));
    m.add_method("is_builtin", |_, this, ()| Ok(this.k()?.ctx_is_builtin(this.id)));
    // profile() -> { {at=ms, took=ms, label=}, ... } startup timeline + plugin load times
    // ctx:profile_mark(label): add a point to the /profile timeline (e.g. a cache invalidation)
    m.add_method("profile_mark", |_, _, label: String| {
        mare_shared::profile::mark(&label);
        Ok(())
    });
    m.add_method("profile", |lua, _, ()| {
        let t = lua.create_table()?;
        for (i, e) in mare_shared::profile::entries().into_iter().enumerate() {
            let r = lua.create_table()?;
            r.set("at", e.at.as_secs_f64() * 1000.0)?;
            r.set("took", e.took.as_secs_f64() * 1000.0)?;
            r.set("label", e.label)?;
            t.set(i + 1, r)?;
        }
        Ok(t)
    });
    // slow_callbacks() -> { {at_ms, ms, plugin, event}, ... } callbacks over slow_callback_record_ms, newest last (128 kept)
    m.add_method("slow_callbacks", |lua, _, ()| {
        let t = lua.create_table()?;
        for (i, cb) in mare_shared::profile::slow_callbacks().into_iter().enumerate() {
            let r = lua.create_table()?;
            r.set("at_ms", cb.at_ms)?;
            r.set("ms", cb.ms)?;
            r.set("plugin", cb.plugin)?;
            r.set("event", cb.event)?;
            t.set(i + 1, r)?;
        }
        Ok(t)
    });
    // callback_timings(limit?) -> { {plugin, event, count, total_ms, max_ms}, ... }
    m.add_method("callback_timings", |lua, this, limit: Option<usize>| {
        let limit = limit.unwrap_or_else(|| this.k().ok().map(|k| k.slow_callback_table_rows()).unwrap_or(100));
        let t = lua.create_table()?;
        for (i, row) in mare_shared::profile::callback_timings(limit).into_iter().enumerate() {
            let r = lua.create_table()?;
            r.set("plugin", row.plugin)?;
            r.set("event", row.event)?;
            r.set("count", row.count)?;
            r.set("total_ms", row.total_ms)?;
            r.set("max_ms", row.max_ms)?;
            t.set(i + 1, r)?;
        }
        Ok(t)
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

fn spawn_task(lua: &Lua, this: &Ctx, f: Function, args: MultiValue) -> mlua::Result<AnyUserData> {
    let k = this.k()?;
    let plugin = k.ctx_plugin(this.id).unwrap_or_default();
    // a task spawned inside a tool call keeps its execution context (SPEC §3.6)
    let inherited = match mare_shared::exec_ctx::current(lua) {
        Some(_) => Some(mare_shared::exec_ctx::inherit_thread(lua, f.clone())?),
        None => None,
    };
    let w = k.weak();
    let task_lua = lua.clone();
    let h = mare_shared::authority::spawn_local(async move {
        let r = match inherited {
            Some(th) => match mare_shared::exec_ctx::ThreadGuard::new(&task_lua, th.clone()) {
                Ok(_guard) => match th.into_async::<()>(args) {
                    Ok(fut) => fut.await,
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            },
            None => f.call_async::<()>(args).await,
        };
        if let Err(e) = r {
            // SPEC §3.2: shown in the UI, not only logged
            if let Some(k) = Kernel::from_weak(&w) {
                k.notify_error(&plugin, "task", &e.to_string());
            }
        }
    });
    k.add_task(this.id, h.abort_handle())?;
    mare_shared::lua::TaskHandle::wrap(lua, h)
}

/// Default answer time for a policy / rewrite listener that didn't set `timeout_ms` (SPEC §3.2:
/// a listener that never answers must still end in `deny`); `policy_timeout_ms` overrides it.
pub const DEFAULT_POLICY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn subscribe(
    lua: &Lua,
    owner: (&Kernel, u64),
    event: &str,
    func: Function,
    opts: Option<&Table>,
    once: bool,
    local_only: bool,
) -> mlua::Result<Function> {
    let (k, ctx) = owner;
    let prio = opts.and_then(|o| o.get::<Option<i64>>("priority").ok().flatten()).unwrap_or(0);
    let timeout = match opts.map(|o| o.get::<Value>("timeout_ms")).transpose()? {
        None | Some(Value::Nil) => Some(
            k.config()
                .get("policy_timeout_ms")
                .and_then(|v| v.as_u64())
                .map(std::time::Duration::from_millis)
                .unwrap_or(DEFAULT_POLICY_TIMEOUT),
        ),
        Some(Value::Boolean(false)) => None,
        Some(Value::Integer(n)) if n <= 0 => None,
        Some(Value::Number(n)) if n <= 0.0 => None,
        Some(Value::Integer(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(Value::Number(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "timeout_ms must be a number of milliseconds or false, got {}",
                other.type_name()
            )));
        }
    };
    let id = k.on_with(ctx, event, func, prio, timeout)?;
    if let Some(slot) = opts.and_then(|o| o.get::<Option<String>>("slot").ok().flatten()) {
        k.set_listener_slot(id, &slot);
    }
    if local_only {
        k.set_listener_local(id);
    }
    if once || opts.and_then(|o| o.get::<Option<bool>>("once").ok().flatten()).unwrap_or(false) {
        k.set_listener_once(id);
    }
    let w = k.weak();
    lua.create_function(move |_, ()| {
        if let Some(k) = Kernel::from_weak(&w) {
            k.off(id);
        }
        Ok(())
    })
}

fn timer(lua: &Lua, this: &Ctx, ms: f64, f: Function, repeat: bool) -> mlua::Result<AnyUserData> {
    let k = this.k()?;
    k.ctx_live(this.id)?;
    let plugin = k.ctx_plugin(this.id).unwrap_or_default();
    let every = std::time::Duration::from_millis(ms.max(if repeat { 1.0 } else { 0.0 }) as u64);
    let w = k.weak();
    let h = mare_shared::authority::spawn_local(async move {
        let what = if repeat { "timer (every)" } else { "timer (after)" };
        loop {
            tokio::time::sleep(every).await;
            match f.call_async::<Value>(()).await {
                Ok(Value::Boolean(false)) if repeat => break,
                Ok(_) => {}
                Err(e) => {
                    if let Some(k) = Kernel::from_weak(&w) {
                        k.notify_error(&plugin, what, &e.to_string());
                    }
                    if !repeat {
                        break;
                    }
                }
            }
            if !repeat {
                break;
            }
        }
    });
    k.add_task(this.id, h.abort_handle())?;
    mare_shared::lua::TaskHandle::wrap(lua, h)
}

/// Install a root ctx (not owned by a plugin) — used by Rust frontends that need to call into Lua
/// with a ctx (e.g. tests).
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
