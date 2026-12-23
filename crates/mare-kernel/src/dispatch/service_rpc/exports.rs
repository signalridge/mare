//! What the kernel derives from a provider's contract: provide options, the lazily compiled
//! JSON/RPC adapter of each method, result validation, and the Lua proxy guards.
use std::collections::BTreeMap;
use std::{cell::RefCell, rc::Rc};

use mlua::{Function, Lua, Table, Value};
use serde_json::Value as Json;

use crate::ServiceContract;

use super::{ServiceCallError, callbacks::normalize_callable};

pub(super) fn validate_service_result(
    lua: &Lua,
    value: Value,
    response: &mare_shared::schema::Schema,
    result_schema: &Json,
    history_result: bool,
) -> Result<(Json, bool), String> {
    let node_limit = if history_result {
        mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES
    } else {
        mare_shared::lua::STRICT_JSON_MAX_NODES
    };
    let mut json = if matches!(value, Value::Nil) && super::contracts::allows_null(result_schema) {
        Json::Null
    } else {
        mare_shared::lua::strict_lua_to_json_bounded(lua, value, node_limit).map_err(|e| e.to_string())?
    };
    let reshaped = response.shape_and_validate_wrapped_result(&mut json, result_schema, node_limit)?;
    Ok((json, reshaped))
}

#[derive(Clone)]
pub(crate) struct ServiceMethod {
    pub(super) spec: std::sync::Arc<super::contracts::MethodSpec>,
    pub(super) arguments: mare_shared::schema::Schema,
    pub(super) response: mare_shared::schema::Schema,
    pub(super) handler: Function,
    pub(super) invoke: Function,
}

/// What the kernel derives from a provider's contract when it registers: JSON adapters and Lua
/// method guards are built lazily on first access for each method and cached for the lifetime of
/// the derived export entry.
pub(crate) struct ServiceExports {
    name: String,
    pub(super) contract: std::sync::Arc<ServiceContract>,
    pub(super) methods: RefCell<BTreeMap<String, ServiceMethod>>,
    pub(super) guards: RefCell<BTreeMap<String, Table>>,
}

pub(crate) struct ProvideOptions {
    pub contract: Option<ServiceContract>,
    /// A backend property, not part of the contract: the implementation runs outside local
    /// confinement (a remote connection), so active sandboxes refuse to call it.
    pub unconfined: bool,
}

fn invalid(message: impl ToString) -> mlua::Error {
    mlua::Error::runtime(message.to_string())
}

pub(crate) fn parse_options(lua: &mlua::Lua, name: &str, options: Option<Table>) -> mlua::Result<ProvideOptions> {
    let Some(options) = options else { return Ok(ProvideOptions { contract: None, unconfined: false }) };
    for key in options.clone().pairs::<String, Value>() {
        if !matches!(key?.0.as_str(), "contract" | "unconfined") {
            return Err(invalid("unknown service provide option"));
        }
    }
    let unconfined = options.get::<Option<bool>>("unconfined")?.unwrap_or(false);
    let contract = match options.get::<Option<Table>>("contract")? {
        None => None,
        Some(contract) => {
            let wrapper = lua.create_table()?;
            wrapper.set(name, contract)?;
            let parsed = super::contracts::parse_contracts(lua, Value::Table(wrapper))?.remove(name);
            if parsed.as_ref().is_some_and(|c| c.essential) {
                return Err(invalid(format!("service `{name}` runtime contract cannot be essential")));
            }
            if parsed.as_ref().is_some_and(|c| c.methods.values().any(super::contracts::MethodSpec::is_host)) {
                return Err(invalid(format!("service `{name}` runtime contract cannot declare host-provided methods")));
            }
            parsed
        }
    };
    Ok(ProvideOptions { contract, unconfined })
}

/// Compile a static Lua helper chunk once per VM and cache it in the named registry.
fn cached_lua_fn(lua: &Lua, key: &str, name: &str, source: &str) -> mlua::Result<Function> {
    if let Ok(func) = lua.named_registry_value::<Function>(key) {
        return Ok(func);
    }
    let func = lua.load(source).set_name(name).into_function()?;
    lua.set_named_registry_value(key, func.clone())?;
    Ok(func)
}

const SERVICE_INVOKE: &str = "local bind,handler,implementation,arguments,registration_ctx=...;bind();return pcall(handler,implementation,arguments,registration_ctx)";

/// Weak-keyed map (`coroutine -> registration_ctx`) populated around `ADAPTER` invocations so
/// `service.lua` `guarded` wrappers distinguish RPC-injected `registration_ctx` from Lua calls.
fn rpc_registration_slots(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "mare.rpc_registration_ctx";
    if let Ok(t) = lua.named_registry_value::<Table>(KEY) {
        return Ok(t);
    }
    let t = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.set("__mode", "k")?;
    t.set_metatable(Some(mt))?;
    lua.set_named_registry_value(KEY, &t)?;
    Ok(t)
}

impl ServiceExports {
    /// Prepare lazy export and guard derivation for a contract. The schemas were validated when
    /// the contract was parsed; nothing here reads the provider implementation or compiles
    /// per-method schemas/guards until a method is actually called or validated.
    pub(crate) fn derive(
        _lua: &Lua,
        name: &str,
        contract: &std::sync::Arc<ServiceContract>,
    ) -> mlua::Result<Option<Self>> {
        if contract.owner.is_some() {
            return Ok(None);
        }
        Ok(Some(Self {
            name: name.to_owned(),
            contract: std::sync::Arc::clone(contract),
            methods: RefCell::new(BTreeMap::new()),
            guards: RefCell::new(BTreeMap::new()),
        }))
    }

    /// Lazily compile and cache the JSON/RPC adapter for `method`.
    pub(crate) fn method(&self, lua: &Lua, method: &str) -> mlua::Result<Option<ServiceMethod>> {
        if let Some(hit) = self.methods.borrow().get(method).cloned() {
            return Ok(Some(hit));
        }
        let Some(spec) = self.contract.methods.get(method) else {
            return Ok(None);
        };
        let settle = cached_lua_fn(lua, "mare.service_settle", "=service-settle", super::contracts::SETTLE)?;
        let adapter_factory =
            cached_lua_fn(lua, "mare.service_adapter", "=service-adapter", super::contracts::ADAPTER)?;
        let invoke = cached_lua_fn(lua, "mare.service_invoke", "=service-invoke", SERVICE_INVOKE)?;
        let arguments = mare_shared::schema::Schema::compile_contract(spec.params.clone()).map_err(invalid)?;
        let response = mare_shared::schema::Schema::compile_contract(super::contracts::result_wrapper(&spec.result))
            .map_err(invalid)?;
        let order = lua.create_sequence_from(spec.order.iter().map(String::as_str))?;
        let rpc_reg_slots = rpc_registration_slots(lua)?;
        let handler: Function = adapter_factory.call((
            method,
            order,
            spec.rest,
            super::contracts::allows_null(&spec.result),
            settle,
            rpc_reg_slots,
        ))?;
        let built = ServiceMethod { spec: std::sync::Arc::new(spec.clone()), arguments, response, handler, invoke };
        let mut cache = self.methods.borrow_mut();
        Ok(Some(cache.entry(method.to_owned()).or_insert_with(|| built).clone()))
    }

    /// Lazily construct and cache the Lua proxy guard table for `method`.
    pub(crate) fn guard(&self, lua: &Lua, method: &str) -> mlua::Result<Option<Table>> {
        if let Some(hit) = self.guards.borrow().get(method).cloned() {
            return Ok(Some(hit));
        }
        let Some(spec) = self.contract.methods.get(method) else {
            return Ok(None);
        };
        let (spec_arc, schemas) = if spec.lua_unchecked {
            (std::sync::Arc::new(spec.clone()), None)
        } else if let Some(cached) = self.methods.borrow().get(method) {
            (std::sync::Arc::clone(&cached.spec), Some((cached.arguments.clone(), cached.response.clone())))
        } else {
            let arguments = mare_shared::schema::Schema::compile_contract(spec.params.clone()).map_err(invalid)?;
            let response =
                mare_shared::schema::Schema::compile_contract(super::contracts::result_wrapper(&spec.result))
                    .map_err(invalid)?;
            (std::sync::Arc::new(spec.clone()), Some((arguments, response)))
        };
        let failure = failure_metatable(lua)?;
        let built = guard(lua, &self.name, method, &self.contract, &spec_arc, schemas, &failure)?;
        let mut cache = self.guards.borrow_mut();
        Ok(Some(cache.entry(method.to_owned()).or_insert_with(|| built).clone()))
    }
}

/// Errors a guard raises are values `{code, message, data?}` that print as
/// `code: message`.
pub(crate) fn failure_metatable(lua: &Lua) -> mlua::Result<Table> {
    mare_shared::lua_error::error_metatable(lua)
}

fn failure(lua: &Lua, meta: &Table, code: &str, message: String) -> mlua::Result<Value> {
    let error = lua.create_table()?;
    error.set("code", code)?;
    error.set(mare_shared::MESSAGE_KEY, message)?;
    error.set_metatable(Some(meta.clone()))?;
    Ok(Value::Table(error))
}

/// The Lua proxy's view of one contract method: `enter(...)` checks the arguments and
/// `leave(packed)` settles and checks the result. Both return an error value
/// instead of raising, so the proxy raises it as a table. `lua_unchecked` methods omit
/// `enter` and `leave` (`passthrough = true`) so they skip schema compilation and FFI checks.
fn guard(
    lua: &Lua,
    service: &str,
    method: &str,
    contract: &ServiceContract,
    spec: &std::sync::Arc<super::contracts::MethodSpec>,
    schemas: Option<(mare_shared::schema::Schema, mare_shared::schema::Schema)>,
    meta: &Table,
) -> mlua::Result<Table> {
    let guard = lua.create_table()?;
    // Registration methods must always run `leave` so disposer validation and callable-table
    // normalization apply even when `lua_unchecked = true` skips parameter/result JSON schemas.
    guard.set("passthrough", spec.lua_unchecked && !spec.registration)?;
    let unchecked_registration = spec.lua_unchecked && spec.registration;
    if unchecked_registration {
        guard.set("keep_extra", true)?;
    }
    if spec.lua_sync {
        guard.set("lua_sync", true)?;
    }
    if spec.registration && spec.registration_context {
        guard.set("registration_context", true)?;
        guard.set("registration_arg_index", spec.order.len() + usize::from(spec.rest) + 1)?;
        guard.set("rpc_reg_slots", rpc_registration_slots(lua)?)?;
    }
    let label = format!("{service}.{method}");
    let errors = Rc::new(super::contracts::method_errors(contract, method));
    {
        // the error a Lua caller catches for a raised value: core and declared
        // codes keep their data, anything else is a bounded `internal`
        let (service, method_name, lua_kind_errors, errors, meta) =
            (service.to_owned(), method.to_owned(), spec.lua_kind_errors, Rc::clone(&errors), meta.clone());
        guard.set(
            "fail",
            mare_shared::lua::reg::internal_sync_fn(lua, move |lua, raised: Value| {
                // Lua-only methods that declare `lua_kind_errors = true` pass raised tables
                // carrying a string `kind` field straight through to in-process Lua callers
                // instead of settling them into `internal`.
                if lua_kind_errors
                    && let Value::Table(table) = &raised
                    && matches!(table.raw_get::<Value>("kind"), Ok(Value::String(_)))
                {
                    return Ok(raised);
                }
                let error = super::service_error::settle_error(lua, &service, &method_name, &errors, raised);
                super::service_error::lua_error(lua, &meta, &error)
            })?,
        )?;
    }
    let response_schema = if let Some((arguments, response)) = schemas {
        let (enter_spec, enter_meta, enter_label) = (std::sync::Arc::clone(spec), meta.clone(), label.clone());
        guard.set(
            "enter",
            mare_shared::lua::reg::internal_sync_fn(lua, move |lua, args: mlua::MultiValue| {
                let given = args.clone();
                let checked = super::contracts::positional_object(lua, &enter_spec, args)
                    .map_err(|e| e.to_string())
                    .and_then(|mut object| {
                        // an empty table is the container the parameter schema declares, and
                        // the provider gets the tables so marked
                        let reshaped = arguments.shape_and_validate(&mut object)?;
                        if reshaped {
                            super::contracts::mark_arguments(lua, &enter_spec, &given, &object)
                                .map_err(|e| e.to_string())?;
                        }
                        Ok(())
                    });
                if let Err(error) = checked {
                    return failure(
                        lua,
                        &enter_meta,
                        "invalid_arguments",
                        format!("{enter_label}: invalid arguments: {error}"),
                    );
                }
                Ok(Value::Nil)
            })?,
        )?;
        Some(response)
    } else {
        None
    };
    if response_schema.is_some() || spec.registration {
        let (registration, history_result, meta) = (spec.registration, spec.history_result, meta.clone());
        let spec = std::sync::Arc::clone(spec);
        let nullable = !registration && super::contracts::allows_null(&spec.result);
        let (service, method_name) = (service.to_owned(), method.to_owned());
        guard.set(
            "leave",
            mare_shared::lua::reg::internal_sync_fn(lua, move |lua, packed: Table| {
                // what SETTLE does for JSON callers, keeping a raised error value as it is
                let value = if packed.get::<i64>("n")? == 0 {
                    if nullable {
                        return Ok((Value::Nil, Value::Nil));
                    }
                    if registration { Value::Nil } else { Value::Table(lua.create_table()?) }
                } else {
                    match (packed.get::<Value>(1)?, packed.get::<Value>(2)?) {
                        (Value::Nil, Value::Nil) if nullable => {
                            return Ok((Value::Nil, Value::Nil));
                        }
                        (Value::Nil, Value::Nil) if registration => Value::Nil,
                        (Value::Nil, Value::Nil) => {
                            let error = ServiceCallError::coded("invalid_result", format!("{label}: returned nil"));
                            return Ok((Value::Nil, super::service_error::lua_error(lua, &meta, &error)?));
                        }
                        (Value::Nil, raised) if unchecked_registration && !raised.is_nil() => {
                            // Unchecked Lua registrations (e.g. `llm:register_provider`) may
                            // soft-fail by returning `(nil, err)` without raising; preserve both
                            // return values while still rejecting bare `nil` or non-disposers.
                            return Ok((Value::Nil, Value::Nil));
                        }
                        (Value::Nil, raised) => {
                            let error =
                                super::service_error::settle_error(lua, &service, &method_name, &errors, raised);
                            return Ok((Value::Nil, super::service_error::lua_error(lua, &meta, &error)?));
                        }
                        (value, _) => value,
                    }
                };
                if registration {
                    // a cordis EffectDisposer is a callable table: normalized here, once, to the
                    // function every later consumer (the Lua release, the JSON hold) expects. A Lua
                    // closure, so a cleanup that waits (I/O) can yield through it
                    let value = normalize_callable(lua, value)?;
                    return match value {
                        Value::Function(_) => Ok((value, Value::Nil)),
                        _ => Ok((
                            Value::Nil,
                            failure(
                                lua,
                                &meta,
                                "invalid_result",
                                format!("{label}: registration did not return a disposer"),
                            )?,
                        )),
                    };
                }
                let response = response_schema.as_ref().expect("non-registration leave has response schema");
                let checked = validate_service_result(lua, value.clone(), response, &spec.result, history_result)
                    .and_then(|(json, reshaped)| {
                        if reshaped {
                            mare_shared::lua::apply_shape(lua, &value, &json).map_err(|e| e.to_string())
                        } else {
                            Ok(())
                        }
                    });
                match checked {
                    Ok(()) => Ok((value, Value::Nil)),
                    Err(error) => Ok((
                        Value::Nil,
                        failure(lua, &meta, "invalid_result", format!("{label}: invalid result: {error}"))?,
                    )),
                }
            })?,
        )?;
    }
    Ok(guard)
}
