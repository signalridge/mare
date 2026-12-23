//! Contract callbacks: callable-table forwarding, the callbacks a JSON caller lists, and the
//! Lua functions that forward a JSON-implemented callback over the caller's channel.
use std::rc::Rc;

use mlua::{Function, Lua, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::Kernel;

use super::{ServiceCallError, exports::failure_metatable};

/// How a JSON caller answers contract callbacks: its frontend sends `callback.call
/// {registration_id, callback, session_id?, turn_id?, tool_call_id?, arguments}` and returns the
/// result, optionally streaming partial updates via `callback.update
/// {id, partial}` into `update`. Dropping the future cancels the request (`$/cancel_request`).
pub trait CallbackChannel {
    fn call(
        &self,
        registration_id: String,
        callback: String,
        call_id: Option<String>,
        arguments: Json,
        update: Option<tokio::sync::mpsc::Sender<Json>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Json, ServiceCallError>>>>;
}

pub(super) fn normalize_callable(lua: &Lua, value: Value) -> mlua::Result<Value> {
    match value {
        Value::Table(table) if table.metatable().is_some_and(|m| m.contains_key("__call").unwrap_or(false)) => {
            Ok(Value::Function(forward_callable(lua)?.call::<Function>(table)?))
        }
        other => Ok(other),
    }
}

/// `forward(callable) -> function(...) return callable(...) end`, compiled once per Lua state: a
/// Lua closure (not a Rust one), so the call it forwards may yield.
fn forward_callable(lua: &Lua) -> mlua::Result<Function> {
    const KEY: &str = "mare.forward_callable";
    if let Ok(f) = lua.named_registry_value::<Function>(KEY) {
        return Ok(f);
    }
    let f: Function = lua
        .load("return function(callable) return function(...) return callable(...) end end")
        .set_name("=forward_callable")
        .eval()?;
    lua.set_named_registry_value(KEY, &f)?;
    Ok(f)
}

/// The callbacks a JSON caller says it implements (`callbacks: [...]`), removed from the
/// arguments: only declared ones, each once, every required one present.
pub(super) fn take_callbacks(
    arguments: &mut Json,
    spec: &super::contracts::MethodSpec,
) -> Result<Vec<String>, ServiceCallError> {
    if spec.remote_callbacks.is_empty() {
        return Ok(vec![]);
    }
    let listed = arguments.as_object_mut().and_then(|object| object.remove("callbacks"));
    let mut wanted: Vec<String> = vec![];
    match listed {
        None | Some(Json::Null) => {}
        Some(Json::Array(names)) => {
            for name in names {
                let Json::String(name) = name else {
                    return Err(ServiceCallError::Arguments("callbacks lists callback names".into()));
                };
                if !spec.remote_callbacks.contains_key(&name) || wanted.contains(&name) {
                    return Err(ServiceCallError::Arguments(format!(
                        "`{name}` is not a callback of this method, or listed twice"
                    )));
                }
                wanted.push(name);
            }
        }
        Some(_) => return Err(ServiceCallError::Arguments("callbacks lists callback names".into())),
    }
    if let Some((name, _)) = spec.remote_callbacks.iter().find(|(name, cb)| !cb.optional && !wanted.contains(name)) {
        return Err(ServiceCallError::Arguments(format!("callback `{name}` is required")));
    }
    Ok(wanted)
}

impl Kernel {
    /// Set (or clear) how `ctx` answers contract callbacks (`callback.call`); cleared with the ctx.
    pub fn set_callback_channel(&self, ctx: u64, channel: Option<Rc<dyn CallbackChannel>>) {
        let mut state = self.st();
        match channel {
            Some(channel) => {
                state.callback_channels.insert(ctx, channel);
            }
            None => {
                state.callback_channels.remove(&ctx);
            }
        }
    }

    /// The registration is gone: its callbacks stop, and calls in flight are cancelled.
    pub(crate) fn end_callbacks(&self, id: &str) {
        if let Some(token) = self.st().callback_lifetimes.remove(id) {
            token.cancel();
        }
    }

    /// Build the Lua function representing one JSON-implemented callback: positional arguments map
    /// via `order` and are checked against `params`, `callback.call` waits cleanly across yield,
    /// incremental `callback.update` partials stream to an optional trailing `on_update` callback
    /// when `update` schema is declared, and the client's reply is checked against `result`.
    pub(super) fn remote_callback(
        &self,
        channel: &Rc<dyn CallbackChannel>,
        id: &str,
        name: &str,
        spec: super::contracts::CallbackSpec,
        lifetime: CancellationToken,
    ) -> mlua::Result<Function> {
        const UPDATE_CHANNEL_CAPACITY: usize = 1024;
        struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }

        let label = format!("callback `{name}`");
        let arguments =
            mare_shared::schema::Schema::compile_contract(spec.params.clone()).map_err(mlua::Error::runtime)?;
        let response = mare_shared::schema::Schema::compile_contract(super::contracts::result_wrapper(&spec.result))
            .map_err(mlua::Error::runtime)?;
        let update_schema = spec
            .update
            .as_ref()
            .map(|schema| mare_shared::schema::Schema::compile_contract(super::contracts::result_wrapper(schema)))
            .transpose()
            .map_err(mlua::Error::runtime)?
            .map(Rc::new);
        let (channel, id, name) = (channel.clone(), id.to_owned(), name.to_owned());
        let meta = failure_metatable(self.lua())?;
        let spec = Rc::new(spec);
        let (arguments, response) = (Rc::new(arguments), Rc::new(response));
        mare_shared::lua::reg::internal_async_fn(self.lua(), move |lua, args: mlua::MultiValue| {
                let (channel, id, name, meta, label) =
                    (channel.clone(), id.clone(), name.clone(), meta.clone(), label.clone());
                let (spec, arguments, response, update_schema, lifetime) =
                    (spec.clone(), arguments.clone(), response.clone(), update_schema.clone(), lifetime.clone());
                let call_id = mare_shared::exec_ctx::current(&lua)
                    .and_then(|t| t.get::<Option<String>>("tool_call_id").ok().flatten());
                async move {
                    let raise = |error: ServiceCallError| -> mlua::Result<(bool, Value)> {
                        Ok((false, super::service_error::lua_error(&lua, &meta, &error)?))
                    };
                    if lifetime.is_cancelled() {
                        return raise(ServiceCallError::coded(
                            "cancelled",
                            format!("{label} ended with its registration"),
                        ));
                    }
                    let mut raw_args: Vec<Value> = args.into_iter().collect();
                    let mut on_update: Option<Function> = None;
                    let mut call_cancel: Option<CancellationToken> = None;
                    while raw_args.len() > spec.order.len() {
                        match raw_args.last() {
                            Some(Value::Nil) => {
                                raw_args.pop();
                            }
                            Some(Value::Function(_)) if on_update.is_none() => {
                                if let Some(Value::Function(f)) = raw_args.pop() {
                                    on_update = Some(f);
                                }
                            }
                            Some(Value::UserData(ud)) if call_cancel.is_none() => {
                                if let Ok(tok) = ud.borrow::<mare_shared::lua::Token>() {
                                    call_cancel = Some(tok.0.clone());
                                    raw_args.pop();
                                } else {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    if let Some(cancel) = &call_cancel
                        && cancel.is_cancelled()
                    {
                        return raise(ServiceCallError::Cancelled);
                    }
                    if on_update.is_some() && update_schema.is_none() {
                        return raise(ServiceCallError::Arguments(format!(
                            "{label}: update callback passed, but contract does not declare `update`"
                        )));
                    }
                    let mut params = match super::contracts::positional_fields(
                        &lua,
                        &spec.order,
                        false,
                        &std::collections::BTreeMap::new(),
                        &std::collections::BTreeSet::new(),
                        mlua::MultiValue::from_vec(raw_args),
                    ) {
                        Ok(params) => params,
                        Err(err) => return raise(ServiceCallError::Arguments(format!("{label}: {err}"))),
                    };
                    if let Err(error) = arguments.shape_and_validate(&mut params) {
                        return raise(ServiceCallError::Arguments(format!("{label}: {error}")));
                    }
                    let (update_tx, mut worker) = if let (Some(on_update), Some(schema)) = (on_update, update_schema)
                    {
                        let (tx, mut rx) = tokio::sync::mpsc::channel::<Json>(UPDATE_CHANNEL_CAPACITY);
                        let worker_lua = lua.clone();
                        let worker_label = label.clone();
                        let handle = tokio::task::spawn_local(async move {
                            while let Some(partial) = rx.recv().await {
                                if let Err(error) = schema.validate(&json!({"value": partial})) {
                                    tracing::debug!("{worker_label} ignoring invalid callback.update partial: {error}");
                                    continue;
                                }
                                match mare_shared::lua::json_to_lua_lossless(&worker_lua, &partial) {
                                    Ok(lua_partial) => {
                                        if let Err(err) = on_update.call_async::<()>(lua_partial).await {
                                            tracing::debug!("{worker_label} update callback failed: {err}");
                                        }
                                    }
                                    Err(err) => {
                                        tracing::debug!("{worker_label} invalid callback.update payload: {err}");
                                    }
                                }
                            }
                        });
                        (Some(tx), AbortOnDrop(Some(handle)))
                    } else {
                        (None, AbortOnDrop(None))
                    };
                    let reply = tokio::select! {
                        biased;
                        _ = lifetime.cancelled() => {
                            return raise(ServiceCallError::coded("cancelled", format!("{label} ended with its registration")));
                        }
                        _ = mare_shared::cancel::cancel_or_pending(call_cancel.as_ref()) => {
                            return raise(ServiceCallError::Cancelled);
                        }
                        reply = channel.call(id, name, call_id, params, update_tx) => reply,
                    };
                    if let Some(mut handle) = worker.0.take() {
                        tokio::select! {
                            biased;
                            _ = lifetime.cancelled() => {
                                handle.abort();
                                return raise(ServiceCallError::coded("cancelled", format!("{label} ended with its registration")));
                            }
                            _ = mare_shared::cancel::cancel_or_pending(call_cancel.as_ref()) => {
                                handle.abort();
                                return raise(ServiceCallError::Cancelled);
                            }
                            _ = &mut handle => {}
                        }
                    }
                    let value = match reply {
                        Ok(value) => value,
                        Err(ServiceCallError::Coded(ev)) if !mare_shared::errors::is_core(&ev.code) => {
                            return raise(super::service_error::internal(
                                &label,
                                &format!("{}: {}", ev.code, ev.message),
                            ));
                        }
                        Err(error) => return raise(error),
                    };
                    if let Err(error) = response.validate(&json!({"value": value})) {
                        return raise(ServiceCallError::Result(format!("{label}: {error}")));
                    }
                    match mare_shared::lua::json_to_lua_lossless(&lua, &value) {
                        Ok(val) => Ok((true, val)),
                        Err(error) => raise(ServiceCallError::Result(format!("{label}: {error}"))),
                    }
                }
            })
            .and_then(|call| {
                self.lua()
                    .load("local call = ...; return function(...) local ok, v = call(...) if not ok then error(v, 2) end return v end")
                    .set_name("=callback")
                    .call::<Function>(call)
            })
    }
}
