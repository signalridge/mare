//! JSON exports live on the existing service entry, never on a parallel RPC registry.
use std::collections::BTreeMap;
use std::{cell::RefCell, rc::Rc};

use mlua::{Function, Lua, Table, Thread, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::{Kernel, ServiceContract};

tokio::task_local! {
    /// The target of the JSON export running now (Kernel::call_service_export): `(service,
    /// method)`, until that method's wrapper takes it. A mare.Service's remote-only method answers
    /// only with it (service.lua); a Lua caller, and anything the method itself calls, is refused.
    static EXPORT_CALL: RefCell<Option<(String, String)>>;
}

/// Take the export permit for `service.method`: true once, for the export's own target.
pub(crate) fn take_export(service: &str, method: &str) -> bool {
    EXPORT_CALL
        .try_with(|slot| {
            let mut slot = slot.borrow_mut();
            let hit = slot.as_ref().is_some_and(|(s, m)| s == service && m == method);
            if hit {
                *slot = None;
            }
            hit
        })
        .unwrap_or(false)
}

pub use super::contracts::SERVICE_SCHEMA_MAX_BYTES;

#[derive(Clone)]
pub(crate) struct ServiceMethod {
    spec: super::contracts::MethodSpec,
    arguments: mare_shared::schema::Schema,
    response: mare_shared::schema::Schema,
    handler: Function,
    invoke: Function,
}

/// What the kernel derives from a provider's contract when it registers: the JSON adapter of
/// every typed method, and the Lua proxy's guard of every method.
pub(crate) struct ServiceExports {
    methods: BTreeMap<String, ServiceMethod>,
    pub(crate) guards: BTreeMap<String, Table>,
}

pub(crate) struct ProvideOptions {
    pub contract: Option<ServiceContract>,
    /// A backend property, not part of the contract: the implementation runs outside local
    /// confinement (a remote connection), so active sandboxes refuse to call it.
    pub unconfined: bool,
}

// Function::call_async terminates its suspended Rust future on cancellation. Keep the
// captured execution context bound through that termination and any Lua __close scopes,
// then clear it before the recycled thread can be used by an unrelated call.
struct CallBinding {
    lua: Lua,
    thread: Rc<RefCell<Option<Thread>>>,
}
impl Drop for CallBinding {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.borrow_mut().take() {
            let _ = mare_shared::exec_ctx::bind(&self.lua, &thread, None);
        }
    }
}

pub use super::service_error::{ErrorValue, ServiceCallError, internal as internal_error};

fn invalid(message: impl ToString) -> mlua::Error {
    mlua::Error::runtime(message.to_string())
}

/// Call a registration's disposer and wait until the withdrawal is done (CK-2 §14.x: on the tree
/// the disposer returns a Future that settles once the effect's cleanup, asynchronous parts
/// included, has run). A plain function's return value is ignored.
pub async fn release_disposer(lua: &Lua, disposer: impl mlua::IntoLua) -> mlua::Result<()> {
    let settle = lua
        .load(
            r#"local d = ...
local r = d()
local ok, cordis = pcall(require, "cordis")
if ok and cordis.future.isThenable(r) then cordis.await(r) end"#,
        )
        .set_name("=release")
        .into_function()?;
    let disposer = disposer.into_lua(lua)?;
    mare_shared::lua::call_async::<()>(lua, &settle, disposer).await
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
            super::contracts::parse_contracts(lua, Value::Table(wrapper))?.remove(name)
        }
    };
    Ok(ProvideOptions { contract, unconfined })
}

/// `(implementation, name, reader) -> is_service, receiver`: see `export_receiver`.
const EXPORT_RECEIVER: &str = r#"
local impl, name, reader = ...
local ok, cordis = pcall(require, "cordis")
if not (ok and cordis.Service.is(impl)) then return false, nil end
if reader == nil then return true, impl end
return true, reader:get(name)
"#;

impl ServiceExports {
    /// Derive one JSON adapter per remote contract method. The schemas were validated when the
    /// contract was parsed; nothing here reads the provider implementation.
    pub(crate) fn derive(lua: &Lua, name: &str, contract: &ServiceContract) -> mlua::Result<Option<Self>> {
        if !contract.full {
            return Ok(None);
        }
        let mut methods = BTreeMap::new();
        let settle: Function = lua.load(super::contracts::SETTLE).set_name("=service-settle").into_function()?;
        for (method, spec) in contract.methods.iter().filter(|(_, spec)| spec.typed) {
            let arguments = mare_shared::schema::Schema::compile(spec.params.clone()).map_err(invalid)?;
            let response = mare_shared::schema::Schema::compile(super::contracts::result_wrapper(&spec.result))
                .map_err(invalid)?;
            let order = lua.create_sequence_from(spec.order.iter().map(String::as_str))?;
            let handler: Function = lua.load(super::contracts::ADAPTER).set_name("=service-adapter").call((
                method.as_str(),
                order,
                spec.rest,
                settle.clone(),
            ))?;
            // pcall keeps the raised value itself (a coded table) for settle_error
            let invoke = lua
                .load("local bind,handler,implementation,caller,arguments=...;bind();return pcall(handler,implementation,caller,arguments)")
                .into_function()?;
            methods.insert(method.clone(), ServiceMethod { spec: spec.clone(), arguments, response, handler, invoke });
        }
        let failure = failure_metatable(lua)?;
        let mut guards = BTreeMap::new();
        for method in contract.methods.keys() {
            guards.insert(method.clone(), guard(lua, name, method, contract, methods.get(method), &failure)?);
        }
        Ok(Some(Self { methods, guards }))
    }
}

/// The `mare.Error` value of `error`, for a Lua caller of a bridge (ctx:call_service).
pub(crate) fn error_value(lua: &Lua, error: &ServiceCallError) -> mlua::Result<Value> {
    super::service_error::lua_error(lua, &failure_metatable(lua)?, error)
}

/// Does the provider implement `method`? An optional contract method may be absent; it is then
/// neither listed nor callable. The set was read at registration exactly as validation reads
/// the provider (metatable `__index` included), so Lua and JSON callers see the same methods.
fn implemented(entry: &crate::ServiceEntry, method: &str) -> bool {
    entry.implemented.contains(method)
}

/// Errors a guard raises are values `{code, message, data?}` (SPEC 5.8.1) that print as
/// `code: message`.
pub(crate) fn failure_metatable(lua: &Lua) -> mlua::Result<Table> {
    mare_shared::lua_error::error_metatable(lua)
}

fn failure(lua: &Lua, meta: &Table, code: &str, message: String) -> mlua::Result<Value> {
    let error = lua.create_table()?;
    error.set("code", code)?;
    error.set("message", message)?;
    error.set_metatable(Some(meta.clone()))?;
    Ok(Value::Table(error))
}

/// The Lua proxy's view of one contract method: `enter(...)` authorizes the work's caller and
/// checks the arguments, `leave(packed)` settles and checks the result (typed methods only).
/// Both return an error value instead of raising, so the proxy raises it as a table.
fn guard(
    lua: &Lua,
    service: &str,
    method: &str,
    contract: &ServiceContract,
    typed: Option<&ServiceMethod>,
    meta: &Table,
) -> mlua::Result<Table> {
    let spec = &contract.methods[method];
    let guard = lua.create_table()?;
    guard.set("typed", typed.is_some())?;
    let label = format!("{service}.{method}");
    let (name_owned, method_owned, contract_owned) = (service.to_owned(), method.to_owned(), contract.clone());
    let remote_only = spec.expose == super::contracts::Expose::Remote;
    let check = typed.map(|definition| (definition.spec.clone(), definition.arguments.clone()));
    let (enter_meta, enter_label) = (meta.clone(), label.clone());
    guard.set(
        "enter",
        lua.create_function(move |lua, args: mlua::MultiValue| {
            if remote_only {
                return failure(lua, &enter_meta, "method_not_found", format!("{enter_label} is remote only"));
            }
            // work done for a peer: default deny (SPEC 5.8.1 part six)
            if !super::contracts::admits(&name_owned, &contract_owned, &method_owned) {
                let message = format!("{enter_label} is not allowed for the connection this runs for");
                return failure(lua, &enter_meta, "denied", message);
            }
            if let Some((spec, arguments)) = &check {
                let given = args.clone();
                let checked = super::contracts::positional_object(lua, spec, args).map_err(|e| e.to_string()).and_then(
                    |mut object| {
                        // an empty table is the container the parameter schema declares, and
                        // the provider gets the tables so marked
                        mare_shared::schema::shape_empty(&mut object, &spec.params);
                        arguments.validate(&object)?;
                        super::contracts::mark_arguments(lua, spec, &given, &object).map_err(|e| e.to_string())
                    },
                );
                if let Err(error) = checked {
                    return failure(
                        lua,
                        &enter_meta,
                        "invalid_arguments",
                        format!("{enter_label}: invalid arguments: {error}"),
                    );
                }
            }
            Ok(Value::Nil)
        })?,
    )?;
    {
        // the error a Lua caller catches for a raised value (SPEC 5.8.1): core and declared
        // codes keep their data, anything else is a bounded `internal`
        let (service, method_name, errors, meta) =
            (service.to_owned(), method.to_owned(), super::contracts::method_errors(contract, method), meta.clone());
        guard.set(
            "fail",
            lua.create_function(move |lua, raised: Value| {
                // the one coordinated exception (until API6 declares its codes): llm.stream's
                // provider error tables {kind, status, code?, ...} -- `code` there is the
                // provider's own (context_length_exceeded) -- reach in-process callers (the agent,
                // retries, compaction) as they are; JSON callers get `internal`
                if service == "llm"
                    && method_name == "stream"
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
    if let Some(definition) = typed {
        let (registration, response, meta) = (definition.spec.registration, definition.response.clone(), meta.clone());
        let result_schema = definition.spec.result.clone();
        let (service, method_name, errors) =
            (service.to_owned(), method.to_owned(), super::contracts::method_errors(contract, method));
        guard.set(
            "leave",
            lua.create_function(move |lua, packed: Table| {
                // what SETTLE does for JSON callers, keeping a raised error value as it is
                let value = if packed.get::<i64>("n")? == 0 {
                    Value::Table(lua.create_table()?)
                } else {
                    match (packed.get::<Value>(1)?, packed.get::<Value>(2)?) {
                        (Value::Nil, Value::Nil) => {
                            let error = ServiceCallError::coded("invalid_result", format!("{label}: returned nil"));
                            return Ok((Value::Nil, super::service_error::lua_error(lua, &meta, &error)?));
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
                    let value = match value {
                        Value::Table(table)
                            if table.metatable().is_some_and(|m| m.contains_key("__call").unwrap_or(false)) =>
                        {
                            Value::Function(forward_callable(lua)?.call::<Function>(table)?)
                        }
                        other => other,
                    };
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
                let checked = mare_shared::lua::strict_lua_to_json(lua, value.clone())
                    .map_err(|e| e.to_string())
                    .and_then(|mut json| {
                        // an empty table is the container the result schema declares, and the
                        // caller gets the tables so marked
                        mare_shared::schema::shape_empty(&mut json, &result_schema);
                        response.validate(&json!({"value": json}))?;
                        mare_shared::lua::apply_shape(lua, &value, &json).map_err(|e| e.to_string())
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

impl Kernel {
    /// Remote code is never relabeled confined by a local wrapper or a JSON flag.
    pub fn check_service_scope(&self, unconfined: bool) -> Result<(), ServiceCallError> {
        if unconfined && mare_shared::exec_ctx::is_active(self.lua())? {
            return Err(ServiceCallError::Unconfined);
        }
        Ok(())
    }
    /// The caller `owner`'s lifecycle (an owner record of this kernel: a plugin's, the host's, an
    /// RPC connection's), never an id supplied in JSON: refused once it is disposed (CK-3 step 3:
    /// an owner id, not an old Ctx userdata).
    pub fn service_caller(&self, owner: u64) -> Result<(u64, CancellationToken), ServiceCallError> {
        let state = self.st();
        let context =
            state.ctxs.get(&owner).filter(|context| !context.disposed).ok_or(ServiceCallError::CallerDisposed)?;
        Ok((owner, context.cancel.clone()))
    }
    /// Fresh JSON descriptions of explicitly exported methods on the selected providers.
    /// This never executes provider code or infers an interface from implementation fields.
    pub fn service_exports(&self) -> Vec<Json> {
        // The catalog is the contract itself; the adapters were derived from it.
        let state = self.st();
        let mut services = BTreeMap::new();
        for (name, entries) in &state.services {
            let Some(entry) = entries.iter().rev().find(|entry| !entry.lifetime.is_cancelled()) else { continue };
            if !state.ctxs.get(&entry.ctx).is_some_and(|context| !context.disposed) {
                continue;
            }
            let Some(exports) = &entry.exports else { continue };
            let entry_name = name.clone();
            let methods: BTreeMap<_, _> = exports
                .methods
                .iter()
                .filter(|(name, method)| method.spec.remote() && implemented(entry, name))
                .map(|(name, method)| {
                    let mut item = method.spec.describe();
                    item["unconfined"] = json!(entry.unconfined);
                    let errors: Vec<String> = super::contracts::method_errors(&entry.contract, name)
                        .keys()
                        .map(|error| mare_shared::errors::domain_code(&entry_name, error))
                        .collect();
                    if !errors.is_empty() {
                        item["errors"] = json!(errors);
                    }
                    (name.clone(), item)
                })
                .collect();
            let mut service = json!({"name":name,"methods":methods});
            if let Some(doc) = &entry.contract.doc {
                service["doc"] = json!(doc);
            }
            if !entry.contract.errors.is_empty() {
                service["errors"] = json!(super::contracts::declared_errors(name, &entry.contract));
            }
            services.insert(name.clone(), service);
        }
        services.into_values().collect()
    }

    /// A Lua caller of the JSON export surface, as `owner`: the arguments converted strictly (a
    /// Lua caller's empty tables take the shape the parameters declare), `options` = { cancel? },
    /// and the outcome as `(true, value)` or `(false, mare.Error value)` (the caller raises it).
    /// One conversion for every Lua-side caller (the old Ctx's call_service, the tests' harness).
    pub async fn call_export_from_lua(
        &self,
        owner: u64,
        name: &str,
        method: &str,
        arguments: Value,
        options: Option<Table>,
    ) -> mlua::Result<(bool, Value)> {
        let lua = self.lua().clone();
        if let Some(options) = &options {
            for key in options.clone().pairs::<String, Value>() {
                if key?.0 != "cancel" {
                    let error = ServiceCallError::Arguments("unknown service call option".into());
                    return Ok((false, error_value(&lua, &error)?));
                }
            }
        }
        let cancel = match options
            .and_then(|options| options.get::<Option<mlua::AnyUserData>>("cancel").transpose())
            .transpose()?
        {
            Some(token) => token.borrow::<mare_shared::lua::Token>()?.0.clone(),
            None => CancellationToken::new(),
        };
        let arguments = if arguments.is_nil() {
            json!({})
        } else {
            match mare_shared::lua::strict_lua_to_json(&lua, arguments) {
                Ok(mut arguments) => {
                    if let Some(spec) = self.service_method(name, method) {
                        mare_shared::schema::shape_empty(&mut arguments, &spec.params);
                    }
                    arguments
                }
                Err(error) => {
                    let error = ServiceCallError::Arguments(error.to_string());
                    return Ok((false, error_value(&lua, &error)?));
                }
            }
        };
        match self.call_service_export(owner, None, name, method, arguments, cancel).await {
            Ok(value) => Ok((true, mare_shared::lua::json_to_lua_lossless(&lua, &value)?)),
            Err(error) => Ok((false, error_value(&lua, &error)?)),
        }
    }

    /// Invoke one JSON export with the same caller identity for Lua and RPC.
    /// Dropping/cancelling the call closes its Lua thread with the inherited execution context.
    /// `reader` is the caller's cordis ctx on the tree: a mare.Service provider is called on the
    /// service as `reader:get(name)` returns it, so `self.ctx` in the method is the caller (CK-3).
    /// Without one (a Ctx userdata caller), a mare.Service method runs on the published instance,
    /// `self.ctx` being the provider.
    pub async fn call_service_export(
        &self,
        caller: u64,
        reader: Option<Value>,
        name: &str,
        method: &str,
        arguments: Json,
        cancel: CancellationToken,
    ) -> Result<Json, ServiceCallError> {
        mare_shared::session_barrier::check_unpoisoned(self.lua())?;
        let (_, caller_cancel) = self.service_caller(caller)?;
        let (implementation, definition, provider_cancel, unconfined, errors) = {
            let state = self.st();
            let entry = state
                .services
                .get(name)
                .and_then(|entries| entries.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
                .ok_or(ServiceCallError::Unavailable)?;
            let definition = entry
                .exports
                .as_ref()
                .and_then(|exports| exports.methods.get(method))
                .filter(|definition| definition.spec.remote() && implemented(entry, method))
                .ok_or(ServiceCallError::MethodUnavailable)?;
            (
                entry.value.clone(),
                definition.clone(),
                entry.lifetime.clone(),
                entry.unconfined,
                super::contracts::method_errors(&entry.contract, method),
            )
        };
        self.check_service_scope(unconfined)?;
        if !mare_shared::authority::permits(name, method, definition.spec.access_name()) {
            return Err(ServiceCallError::Denied);
        }
        // checked as it was sent: a Lua caller (ctx:call_service) shaped its empty tables already
        definition.arguments.validate(&arguments).map_err(ServiceCallError::Arguments)?;
        let (implementation, caller_argument) = self.export_receiver(name, implementation, reader, caller)?;
        let arguments = mare_shared::lua::json_to_lua_lossless(self.lua(), &arguments)?;
        let context = mare_shared::exec_ctx::current(self.lua());
        let thread = Rc::new(RefCell::new(None));
        let _binding = CallBinding { lua: self.lua().clone(), thread: thread.clone() };
        let bind = self.lua().create_function(move |lua, ()| {
            let current = lua.current_thread();
            mare_shared::exec_ctx::bind(lua, &current, context.clone())?;
            *thread.borrow_mut() = Some(current);
            Ok(())
        })?;
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ServiceCallError::Cancelled),
            _ = caller_cancel.cancelled() => return Err(ServiceCallError::CallerDisposed),
            _ = provider_cancel.cancelled() => return Err(ServiceCallError::Unavailable),
            result = EXPORT_CALL.scope(RefCell::new(Some((name.to_string(), method.to_string()))), mare_shared::lua::call_async::<(bool, Value)>(self.lua(), &definition.invoke, (bind,definition.handler,implementation,caller_argument,arguments))) => result?,
        };
        let result = match result {
            (true, value) => value,
            (false, raised) => {
                return Err(super::service_error::settle_error(self.lua(), name, method, &errors, raised));
            }
        };
        if cancel.is_cancelled() || caller_cancel.is_cancelled() || provider_cancel.is_cancelled() {
            return Err(ServiceCallError::Cancelled);
        }
        let result = if definition.spec.registration {
            self.hold_registration(caller, result)?
        } else {
            let mut json = mare_shared::lua::strict_lua_to_json(self.lua(), result)
                .map_err(|error| ServiceCallError::Result(error.to_string()))?;
            mare_shared::schema::shape_empty(&mut json, &definition.spec.result);
            json
        };
        definition.response.validate(&json!({"value":result})).map_err(ServiceCallError::Result)?;
        Ok(result)
    }

    /// The receiver of an export call and the caller argument its adapter passes: a mare.Service
    /// is read through `reader` (traced, `self.ctx` = the caller) and takes no caller argument;
    /// any other provider keeps `impl.method(impl, caller, ...)`.
    fn export_receiver(
        &self,
        name: &str,
        implementation: Value,
        reader: Option<Value>,
        caller: u64,
    ) -> Result<(Value, Value), ServiceCallError> {
        // compiled once per VM
        const KEY: &str = "mare.service_export_receiver";
        let lua = self.lua();
        let receiver: Function = match lua.named_registry_value::<Function>(KEY) {
            Ok(f) => f,
            Err(_) => {
                let f = lua.load(EXPORT_RECEIVER).set_name("=service-export-receiver").into_function()?;
                lua.set_named_registry_value(KEY, f.clone())?;
                f
            }
        };
        let (service, traced): (bool, Value) = receiver.call((implementation.clone(), name, reader))?;
        if !service {
            // a plain-table provider takes the caller argument in the old Ctx shape (step 7 deletes
            // it with those providers)
            return Ok((implementation, Value::UserData(crate::plugins::ctx_api::legacy_ctx(self, caller)?)));
        }
        match traced {
            // the provider is no longer visible from the caller's ctx
            Value::Nil => Err(ServiceCallError::Unavailable),
            traced => Ok((traced, Value::Nil)),
        }
    }

    /// The contract entry of a method the selected provider exports to JSON callers.
    pub fn service_method(&self, name: &str, method: &str) -> Option<super::contracts::MethodSpec> {
        let state = self.st();
        let entry = state.services.get(name)?.iter().rev().find(|entry| !entry.lifetime.is_cancelled())?;
        entry
            .exports
            .as_ref()?
            .methods
            .get(method)
            .filter(|definition| definition.spec.remote() && implemented(entry, method))
            .map(|definition| definition.spec.clone())
    }

    /// The guard of `method` for the provider the proxy calls: the current one, or the one a
    /// pinned view holds (`implementation`). Nil for a service without a full contract.
    pub(crate) fn contract_guard(&self, name: &str, method: &str, implementation: Option<Value>) -> Value {
        let state = self.st();
        let Some(entries) = state.services.get(name) else { return Value::Nil };
        let entry = match &implementation {
            // a pinned view names its registration (seq), never just its table
            Some(Value::Integer(seq)) => {
                entries.iter().rev().find(|e| !e.lifetime.is_cancelled() && e.seq as i64 == *seq)
            }
            Some(_) => None,
            None => entries.iter().rev().find(|e| !e.lifetime.is_cancelled()),
        };
        // nil: no full contract (or a withdrawn pinned provider); false: a full contract that
        // does not declare `method`; "absent": an optional method this registration does not
        // implement (read once at registration, as JSON callers see it)
        let Some(entry) = entry else { return Value::Nil };
        match &entry.exports {
            Some(exports) => match exports.guards.get(method) {
                Some(_)
                    if entry.contract.methods.get(method).is_some_and(|spec| spec.optional)
                        && !implemented(entry, method) =>
                {
                    Value::String(self.lua().create_string("absent").expect("a short string"))
                }
                Some(guard) => Value::Table(guard.clone()),
                None => Value::Boolean(false),
            },
            None => Value::Nil,
        }
    }

    /// Would work done now be allowed to call `name.method`? Services without a full contract
    /// carry no access rules and are allowed.
    pub fn permitted(&self, name: &str, method: &str) -> bool {
        let contract = {
            let state = self.st();
            match state.services.get(name).and_then(|v| v.iter().rev().find(|e| !e.lifetime.is_cancelled())) {
                Some(entry) if entry.contract.full => entry.contract.clone(),
                _ => return true,
            }
        };
        super::contracts::admits(name, &contract, method)
    }

    /// Check `value` against the result contract of `name.method` without calling anything, so
    /// a provider can validate a result before it commits a change.
    pub fn validate_result(&self, name: &str, method: &str, value: Value) -> Result<(), String> {
        let response = {
            let state = self.st();
            let entry = state
                .services
                .get(name)
                .and_then(|v| v.iter().rev().find(|e| !e.lifetime.is_cancelled()))
                .ok_or_else(|| format!("unavailable: service `{name}` has no provider"))?;
            let definition = entry
                .exports
                .as_ref()
                .and_then(|exports| exports.methods.get(method))
                .ok_or_else(|| format!("method_not_found: `{name}.{method}` declares no result"))?;
            (definition.response.clone(), definition.spec.result.clone())
        };
        let (response, result_schema) = response;
        let mut json = mare_shared::lua::strict_lua_to_json(self.lua(), value)
            .map_err(|e| format!("invalid_result: {name}.{method}: {e}"))?;
        mare_shared::schema::shape_empty(&mut json, &result_schema);
        response.validate(&json!({"value": json})).map_err(|e| format!("invalid_result: {name}.{method}: {e}"))
    }

    /// A JSON caller keeps a Lua disposer by id. It belongs to the caller's ctx: the kernel
    /// calls every disposer it still holds when that ctx is disposed (connection close).
    fn hold_registration(&self, caller: u64, value: Value) -> Result<Json, ServiceCallError> {
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        let (owner, _) = self.service_caller(caller)?;
        let mut state = self.st();
        let id = format!("registration-{}", state.next_id);
        state.next_id += 1;
        let context = state.ctxs.get_mut(&owner).ok_or(ServiceCallError::CallerDisposed)?;
        context.registrations.insert(id.clone(), std::rc::Rc::new(tokio::sync::Mutex::new(Some(dispose))));
        Ok(json!({"registration_id": id}))
    }

    /// Release one registration held for `caller`. Unknown, foreign or already released ids
    /// return false. Releases of one registration are serialized (with each other and with the
    /// owner's disposal); the disposer is dropped only after it succeeded, so a failed release
    /// can be retried and a concurrent one never runs it twice.
    pub async fn release_registration(&self, caller: u64, id: &str) -> Result<bool, ServiceCallError> {
        let (owner, _) = self.service_caller(caller)?;
        let handle = self.st().ctxs.get(&owner).and_then(|context| context.registrations.get(id).cloned());
        let Some(handle) = handle else { return Ok(false) };
        let mut held = handle.lock().await;
        let Some(dispose) = held.clone() else { return Ok(false) };
        release_disposer(self.lua(), dispose).await?;
        *held = None;
        drop(held);
        if let Some(context) = self.st().ctxs.get_mut(&owner) {
            context.registrations.remove(id);
        }
        Ok(true)
    }

    /// Release every registration a disposed ctx still holds, each under its lock. A disposer
    /// that fails keeps its handle in the kernel's pending list, retried by
    /// [`Kernel::retry_releases`] (each later disposal, and shutdown).
    /// Release `held` for `plugin`. Every handle is queued first and leaves the queue only once
    /// released, so a release cancelled midway (a shutdown deadline) loses none: the next
    /// retry_releases picks them up.
    pub(crate) async fn release_all(&self, plugin: &str, held: Vec<crate::Registration>) {
        self.st().pending_releases.extend(held.into_iter().map(|handle| (plugin.to_owned(), handle)));
        self.retry_releases().await;
    }

    async fn release_held(&self, handle: &crate::Registration) -> mlua::Result<()> {
        let mut held = handle.lock().await;
        if let Some(dispose) = held.clone() {
            release_disposer(self.lua(), dispose).await?;
            *held = None;
        }
        Ok(())
    }

    /// Retry the releases that failed when their owners were disposed; returns how many are
    /// still pending.
    pub async fn retry_releases(&self) -> usize {
        // a snapshot to walk; each handle stays queued until its release succeeds
        let pending: Vec<(String, crate::Registration)> = self.st().pending_releases.clone();
        for (plugin, handle) in pending {
            match self.release_held(&handle).await {
                Ok(()) => self.st().pending_releases.retain(|(_, queued)| !std::rc::Rc::ptr_eq(queued, &handle)),
                Err(error) => self.notify_error(&plugin, "registration release", &error.to_string()),
            }
        }
        self.st().pending_releases.len()
    }

    /// Remove exactly one owned provide registration. An older disposer cannot remove its
    /// replacement. Dependents close before they attach to the next provider in the stack.
    pub async fn remove_service(&self, owner: u64, registration: u64) -> mlua::Result<bool> {
        let exists = {
            let state = self.st();
            state
                .services
                .values()
                .flatten()
                .find(|entry| entry.ctx == owner && entry.seq == registration)
                .map(|entry| {
                    entry.lifetime.cancel();
                    true
                })
                .unwrap_or(false)
        };
        if !exists {
            return Ok(false);
        }
        for entries in self.st().services.values_mut() {
            entries.retain(|entry| !(entry.ctx == owner && entry.seq == registration));
        }
        Ok(true)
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
