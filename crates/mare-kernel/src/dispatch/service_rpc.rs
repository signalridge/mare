//! JSON exports live on the existing service entry, never on a parallel RPC registry.
use std::collections::BTreeMap;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use mlua::{Function, Lua, Table, Thread, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::{Kernel, ServiceContract};

fn validate_service_result(
    lua: &Lua,
    value: Value,
    response: &mare_shared::schema::Schema,
    result_schema: &Json,
    history_result: bool,
) -> Result<Json, String> {
    let node_limit = if history_result {
        mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES
    } else {
        mare_shared::lua::STRICT_JSON_MAX_NODES
    };
    let mut json = mare_shared::lua::strict_lua_to_json_bounded(lua, value, node_limit).map_err(|e| e.to_string())?;
    mare_shared::schema::shape_empty(&mut json, result_schema);
    response.validate_with_node_limit(&json!({"value": json}), node_limit)?;
    Ok(json)
}

// A connection may hold registrations in several independent Host kernels, and release is
// routed to all of them. Per-kernel counters would let one release remove another Host's entry.
fn next_registration_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("registration id space exhausted");
    format!("registration-{id}")
}

#[derive(Default)]
struct ExportCallState {
    target: Option<(String, String)>,
    allow_provider_reload: Rc<Cell<bool>>,
}

tokio::task_local! {
    /// The target of the JSON export running now (Kernel::call_service_export): `(service,
    /// method)`, until that method's wrapper takes it, and whether it requested a full reload.
    /// A mare.Service's remote-only method answers only with it (service.lua); a Lua caller,
    /// and anything the method itself calls, is refused.
    static EXPORT_CALL: RefCell<ExportCallState>;
    /// Caller context id (`conn.ctx_id`) of the currently running JSON export; preserved across
    /// `take_export` so host-internal services (`baseline.read`) remain scoped to the caller.
    static EXPORT_CALLER: u64;
    /// Set once a service export crosses its durable commit point so client disconnect no longer
    /// aborts post-commit publication or cleanup.
    static CALL_COMMITTED: Rc<Cell<bool>>;
}

/// Caller context id of the currently running JSON export (`conn.ctx_id`), if any.
pub(crate) fn export_caller() -> Option<u64> {
    EXPORT_CALLER.try_with(|caller| *caller).ok()
}

/// Caller context id of the currently running JSON export (`conn.ctx_id`), if any.
pub fn current_export_caller() -> Option<u64> {
    export_caller()
}

/// Per-operation connection authorizer `(service, method, access) -> bool`.
pub type CallerAuthorizer = Rc<dyn Fn(&str, &str, &str) -> bool>;

/// Connection-level access profile attached to an RPC connection's kernel `ctx_id`.
#[derive(Clone)]
pub struct CallerAccess {
    pub is_peer: bool,
    pub allows: CallerAuthorizer,
}

/// Mark the running service export call as past its commit boundary.
pub fn mark_service_call_committed() {
    let _ = CALL_COMMITTED.try_with(|c| c.set(true));
}

/// Take the export permit for `service.method`: true once, for the export's own target.
pub(crate) fn take_export(service: &str, method: &str) -> bool {
    EXPORT_CALL
        .try_with(|slot| {
            let mut slot = slot.borrow_mut();
            let hit = slot.target.as_ref().is_some_and(|(s, m)| s == service && m == method);
            if hit {
                slot.target = None;
            }
            hit
        })
        .unwrap_or(false)
}

/// RAII guard restoring the running export call's `allow_provider_reload` flag on drop.
pub struct ProviderReloadGuard(Option<(Rc<Cell<bool>>, bool)>);

impl Drop for ProviderReloadGuard {
    fn drop(&mut self) {
        if let Some((cell, prev)) = self.0.take() {
            cell.set(prev);
        }
    }
}

/// Mark the running export call as having initiated a full reload (`mare.reload()`), so
/// restarting the provider fiber as part of that reload does not abort the call with
/// `Unavailable`. Caller disposal and explicit request cancellation still abort it.
pub fn allow_provider_reload() -> ProviderReloadGuard {
    let inner = EXPORT_CALL
        .try_with(|slot| {
            let cell = slot.borrow().allow_provider_reload.clone();
            let prev = cell.replace(true);
            (cell, prev)
        })
        .ok();
    ProviderReloadGuard(inner)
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
            let parsed = super::contracts::parse_contracts(lua, Value::Table(wrapper))?.remove(name);
            if parsed.as_ref().is_some_and(|c| c.essential) {
                return Err(invalid(format!("service `{name}` runtime contract cannot be essential")));
            }
            parsed
        }
    };
    Ok(ProvideOptions { contract, unconfined })
}

/// How a JSON caller answers contract callbacks: its frontend sends `callback.call
/// {registration_id, callback, session_id?, turn_id?, call_id?, arguments}` and returns the
/// result (`SPEC.md` §5.8.1 "回调"), optionally streaming partial updates via `callback.update
/// {id, partial}` into `update`. Dropping the future cancels the request (`$/cancelRequest`).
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

/// `(implementation, name, reader) -> receiver`: see `export_receiver`.
const EXPORT_RECEIVER: &str = r#"
local impl, name, reader = ...
if reader == nil then return impl end
return reader:get(name)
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
            let arguments = mare_shared::schema::Schema::compile_contract(spec.params.clone()).map_err(invalid)?;
            let response =
                mare_shared::schema::Schema::compile_contract(super::contracts::result_wrapper(&spec.result))
                    .map_err(invalid)?;
            let order = lua.create_sequence_from(spec.order.iter().map(String::as_str))?;
            let handler: Function = lua.load(super::contracts::ADAPTER).set_name("=service-adapter").call((
                method.as_str(),
                order,
                spec.rest,
                super::contracts::allows_null(&spec.result),
                settle.clone(),
            ))?;
            // pcall keeps the raised value itself (a coded table) for settle_error
            let invoke = lua
                .load("local bind,handler,implementation,arguments=...;bind();return pcall(handler,implementation,arguments)")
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

/// The `mare.Error` value of `error`, for a Lua caller of the export surface (the tests' harness,
/// Kernel::call_export_from_lua).
#[cfg(feature = "test-support")]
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

/// The Lua proxy's view of one contract method: `enter(...)` checks the arguments and
/// `leave(packed)` settles and checks the result (typed methods only). Both return an error value
/// instead of raising, so the proxy raises it as a table.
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
    guard.set("passthrough", spec.lua_unchecked)?;
    let label = format!("{service}.{method}");
    let remote_only = spec.expose == super::contracts::Expose::Remote;
    let check = if spec.lua_unchecked {
        None
    } else {
        typed.map(|definition| (definition.spec.clone(), definition.arguments.clone()))
    };
    let (enter_meta, enter_label) = (meta.clone(), label.clone());
    guard.set(
        "enter",
        lua.create_function(move |lua, args: mlua::MultiValue| {
            if remote_only {
                return failure(lua, &enter_meta, "method_not_found", format!("{enter_label} is remote only"));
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
        let (registration, history_result, response, meta) =
            (definition.spec.registration, definition.spec.history_result, definition.response.clone(), meta.clone());
        let result_schema = definition.spec.result.clone();
        let nullable = super::contracts::allows_null(&result_schema);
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
                        (Value::Nil, Value::Nil) if nullable => {
                            return Ok((Value::Nil, Value::Nil));
                        }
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
                    let bind_id = match &value {
                        Value::Table(table) => table.get::<Option<Function>>("_bind_id").ok().flatten(),
                        _ => None,
                    };
                    let value = normalize_callable(lua, value)?;
                    if let (Some(bind_id), Value::Function(func)) = (bind_id, &value) {
                        store_bind_id(lua, func, bind_id)?;
                    }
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
                let checked = validate_service_result(lua, value.clone(), &response, &result_schema, history_result)
                    .and_then(|json| mare_shared::lua::apply_shape(lua, &value, &json).map_err(|e| e.to_string()));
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
        for (name, entry) in &state.services {
            if entry.lifetime.is_cancelled() {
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

    /// Test support (feature `test-support`, enabled by mare-cli's dev-dependencies only; no
    /// product caller): a Lua caller of the JSON export surface, as `owner` — the arguments
    /// converted strictly (a Lua caller's empty tables take the shape the parameters declare),
    /// `options` = { cancel? }, and the outcome as `(true, value)` or `(false, mare.Error value)`
    /// (the caller raises it). Product callers use [`Kernel::call_service_export`].
    #[cfg(feature = "test-support")]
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
    /// Validate export arguments and return requested callback names without invoking the provider.
    pub fn validate_export_call(
        &self,
        name: &str,
        method: &str,
        mut arguments: Json,
    ) -> Result<Vec<String>, ServiceCallError> {
        let state = self.st();
        let entry = state.live_service(name).ok_or(ServiceCallError::Unavailable)?;
        let definition = entry
            .exports
            .as_ref()
            .and_then(|exports| exports.methods.get(method))
            .filter(|definition| definition.spec.remote() && implemented(entry, method))
            .ok_or(ServiceCallError::MethodUnavailable)?;
        let wanted = take_callbacks(&mut arguments, &definition.spec)?;
        definition.arguments.validate(&arguments).map_err(ServiceCallError::Arguments)?;
        Ok(wanted)
    }

    pub async fn call_service_export(
        &self,
        caller: u64,
        reader: Option<Value>,
        name: &str,
        method: &str,
        arguments: Json,
        cancel: CancellationToken,
    ) -> Result<Json, ServiceCallError> {
        self.call_service_export_with_id(caller, reader, name, method, arguments, cancel, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call_service_export_with_id(
        &self,
        caller: u64,
        reader: Option<Value>,
        name: &str,
        method: &str,
        arguments: Json,
        cancel: CancellationToken,
        registration_id: Option<String>,
    ) -> Result<Json, ServiceCallError> {
        if let Err(err) = mare_shared::session_barrier::check_unpoisoned(self.lua())
            && !self.allows_when_poisoned(name, method)
        {
            return Err(err.into());
        }
        let (_, caller_cancel) = self.service_caller(caller)?;
        let (implementation, definition, provider_cancel, unconfined, errors) = {
            let state = self.st();
            let entry = state.live_service(name).ok_or(ServiceCallError::Unavailable)?;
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
        if !self.permitted_for_caller(Some(caller), name, method) {
            return Err(ServiceCallError::Denied);
        }
        let mut arguments = arguments;
        let wanted = take_callbacks(&mut arguments, &definition.spec)?;
        // checked as it was sent: a Lua caller (ctx:call_service) shaped its empty tables already
        definition.arguments.validate(&arguments).map_err(ServiceCallError::Arguments)?;
        let implementation = self.export_receiver(name, implementation, reader)?;
        let arguments = mare_shared::lua::json_to_lua_lossless(self.lua(), &arguments)?;
        let mut lifetime = None;
        // A call that does not end in a held registration cancels its callbacks' lifetime on exit.
        let mut lifetime_guard = CancelOnDrop(None);
        if !wanted.is_empty() {
            let channel = self.st().callback_channels.get(&caller).cloned().ok_or_else(|| {
                ServiceCallError::coded("unsupported", "this connection does not answer callback.call")
            })?;
            let id = registration_id.clone().unwrap_or_else(next_registration_id);
            // Decouple from `caller_cancel` once held so `dispose_ctx_inner` cancels this only
            // after `release_all` finishes running the registration's disposer.
            let token = CancellationToken::new();
            lifetime_guard.0 = Some(token.clone());
            if let Value::Table(object) = &arguments {
                for cb_name in &wanted {
                    let spec = definition.spec.remote_callbacks[cb_name].clone();
                    let function = self.remote_callback(&channel, &id, cb_name, spec, token.clone())?;
                    object.set(cb_name.as_str(), function)?;
                }
            }
            lifetime = Some((id, token));
        }
        let context = mare_shared::exec_ctx::current(self.lua());
        let thread = Rc::new(RefCell::new(None));
        let _binding = CallBinding { lua: self.lua().clone(), thread: thread.clone() };
        let bind = self.lua().create_function(move |lua, ()| {
            let current = lua.current_thread();
            mare_shared::exec_ctx::bind(lua, &current, context.clone())?;
            *thread.borrow_mut() = Some(current);
            Ok(())
        })?;
        let reloading = Rc::new(Cell::new(false));
        let reloaded_provider = Rc::new(Cell::new(false));
        let committed = Rc::new(Cell::new(false));
        if cancel.is_cancelled() {
            return Err(ServiceCallError::Cancelled);
        }
        let mut honor_cancel = true;
        let call_fut = EXPORT_CALLER.scope(
            caller,
            EXPORT_CALL.scope(
                RefCell::new(ExportCallState {
                    target: Some((name.to_string(), method.to_string())),
                    allow_provider_reload: reloading.clone(),
                }),
                CALL_COMMITTED.scope(
                    committed.clone(),
                    mare_shared::lua::call_async::<(bool, Value)>(
                        self.lua(),
                        &definition.invoke,
                        (bind, definition.handler, implementation, arguments),
                    ),
                ),
            ),
        );
        tokio::pin!(call_fut);
        let result = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if honor_cancel => {
                    if committed.get() {
                        honor_cancel = false;
                    } else {
                        return Err(ServiceCallError::Cancelled);
                    }
                }
                _ = caller_cancel.cancelled() => return Err(ServiceCallError::CallerDisposed),
                _ = async {
                    provider_cancel.cancelled().await;
                    if reloading.get() {
                        reloaded_provider.set(true);
                        std::future::pending::<()>().await;
                    }
                } => return Err(ServiceCallError::Unavailable),
                result = &mut call_fut => break result?,
            }
        };
        let result = match result {
            (true, value) => value,
            (false, raised) => {
                return Err(super::service_error::settle_error(self.lua(), name, method, &errors, raised));
            }
        };
        let cancelled = if cancel.is_cancelled() && !committed.get() {
            Some(ServiceCallError::Cancelled)
        } else if caller_cancel.is_cancelled() {
            Some(ServiceCallError::CallerDisposed)
        } else if provider_cancel.is_cancelled() && !reloading.get() && !reloaded_provider.get() {
            Some(ServiceCallError::Unavailable)
        } else {
            None
        };
        if let Some(err) = cancelled {
            self.release_undelivered_registration(name, definition.spec.registration, result).await;
            return Err(err);
        }
        let result = if definition.spec.registration {
            let reg_id = lifetime.as_ref().map(|(id, _)| id.clone()).or(registration_id);
            let held = self.hold_registration(caller, name, result, reg_id).await?;
            lifetime_guard.0 = None;
            if let Some((id, token)) = &lifetime {
                self.st().callback_lifetimes.insert(id.clone(), token.clone());
            }
            held
        } else {
            let mut json = mare_shared::lua::strict_lua_to_json(self.lua(), result)
                .map_err(|error| ServiceCallError::Result(error.to_string()))?;
            mare_shared::schema::shape_empty(&mut json, &definition.spec.result);
            json
        };
        definition.response.validate(&json!({"value": result})).map_err(ServiceCallError::Result)?;
        Ok(result)
    }

    /// The receiver of an export call: the mare.Service read through `reader` (traced, `self.ctx` =
    /// the caller), or the provider itself for a caller without a ctx.
    fn export_receiver(
        &self,
        name: &str,
        implementation: Value,
        reader: Option<Value>,
    ) -> Result<Value, ServiceCallError> {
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
        match receiver.call::<Value>((implementation, name, reader))? {
            // the provider is no longer visible from the caller's ctx
            Value::Nil => Err(ServiceCallError::Unavailable),
            traced => Ok(traced),
        }
    }

    /// The contract entry of a method the selected provider exports to JSON callers.
    pub fn service_method(&self, name: &str, method: &str) -> Option<super::contracts::MethodSpec> {
        let state = self.st();
        let entry = state.live_service(name)?;
        entry
            .exports
            .as_ref()?
            .methods
            .get(method)
            .filter(|definition| definition.spec.remote() && implemented(entry, method))
            .map(|definition| definition.spec.clone())
    }

    /// Register or clear the connection-level [`CallerAccess`] policy for `ctx_id`.
    pub fn set_caller_access(&self, ctx: u64, access: Option<CallerAccess>) {
        let mut st = self.st();
        match access {
            Some(access) => {
                st.caller_access.insert(ctx, access);
            }
            None => {
                st.caller_access.remove(&ctx);
            }
        }
    }

    /// Whether `caller` is a registered restricted peer connection `ctx_id`.
    pub fn is_peer_caller(&self, caller: Option<u64>) -> bool {
        caller.and_then(|id| self.st().caller_access.get(&id).map(|access| access.is_peer)).unwrap_or(false)
    }

    /// May `caller` (an RPC connection `ctx_id`, or `None` for unrestricted in-process work)
    /// access `name.method`? Services without a full contract carry no access rules and are allowed.
    pub fn permitted_for_caller(&self, caller: Option<u64>, name: &str, method: &str) -> bool {
        let Some(caller_id) = caller else {
            return true;
        };
        let (access, remote, spec_access) = {
            let state = self.st();
            let Some(access) = state.caller_access.get(&caller_id).cloned() else {
                return true;
            };
            let (remote, spec_access) = match state.live_service(name) {
                Some(entry) if entry.contract.full => match entry.contract.methods.get(method) {
                    Some(spec) => (spec.remote(), spec.access_name().to_owned()),
                    None => return false,
                },
                _ => return true,
            };
            (access, remote, spec_access)
        };
        !remote || (access.allows)(name, method, &spec_access)
    }

    /// Check `value` against the result contract of `name.method` without calling anything, so
    /// a provider can validate a result before it commits a change.
    pub fn validate_result(&self, name: &str, method: &str, value: Value) -> Result<(), String> {
        let response = {
            let state = self.st();
            let entry =
                state.live_service(name).ok_or_else(|| format!("unavailable: service `{name}` has no provider"))?;
            let definition = entry
                .exports
                .as_ref()
                .and_then(|exports| exports.methods.get(method))
                .ok_or_else(|| format!("method_not_found: `{name}.{method}` declares no result"))?;
            (definition.response.clone(), definition.spec.result.clone(), definition.spec.history_result)
        };
        let (response, result_schema, history_result) = response;
        validate_service_result(self.lua(), value, &response, &result_schema, history_result)
            .map(|_| ())
            .map_err(|e| format!("invalid_result: {name}.{method}: {e}"))
    }

    async fn release_undelivered_registration(&self, plugin: &str, registration: bool, value: Value) {
        if !registration {
            return;
        }
        match normalize_callable(self.lua(), value) {
            Ok(Value::Function(dispose)) => {
                if let Err(error) = release_disposer(self.lua(), dispose).await {
                    self.notify_error(plugin, "registration release", &error.to_string());
                }
            }
            Ok(_) => {}
            Err(error) => self.notify_error(plugin, "registration release", &error.to_string()),
        }
    }

    /// A JSON caller keeps a Lua disposer by id. It belongs to the caller's ctx: the kernel
    /// calls every disposer it still holds when that ctx is disposed (connection close). If the
    /// caller already disappeared before insertion, the disposer is released immediately.
    async fn hold_registration(
        &self,
        caller: u64,
        plugin: &str,
        value: Value,
        id: Option<String>,
    ) -> Result<Json, ServiceCallError> {
        let mut bind_id: Option<Function> = match &value {
            Value::Table(table) => table.get("_bind_id").ok().flatten(),
            _ => None,
        };
        let value = normalize_callable(self.lua(), value).map_err(|e| ServiceCallError::Result(e.to_string()))?;
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        if bind_id.is_none() {
            bind_id = take_bind_id(self.lua(), &dispose).ok().flatten();
        }
        match self.insert_registration(caller, id, dispose.clone()) {
            Ok(id) => {
                if let Some(bind) = bind_id
                    && let Err(bind_err) = bind.call_async::<()>(id.clone()).await
                {
                    let _ = self.release_registration(caller, &id).await;
                    return Err(ServiceCallError::Result(bind_err.to_string()));
                }
                Ok(json!({ "registration_id": id }))
            }
            Err(err) => {
                if let Err(release_err) = release_disposer(self.lua(), dispose).await {
                    self.notify_error(plugin, "registration release", &release_err.to_string());
                }
                Err(err)
            }
        }
    }

    /// Register a connection-owned disposer in the kernel's unified registration table so
    /// `registrations.release { registration_id }` and `dispose_ctx` release it uniformly.
    pub fn insert_connection_registration(
        &self,
        caller: u64,
        id: Option<String>,
        dispose: Value,
        cancel: Option<CancellationToken>,
    ) -> Result<String, ServiceCallError> {
        let value = normalize_callable(self.lua(), dispose).map_err(|e| ServiceCallError::Result(e.to_string()))?;
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        let id = self.insert_registration(caller, id, dispose)?;
        if let Some(token) = cancel {
            self.st().callback_lifetimes.insert(id.clone(), token);
        }
        Ok(id)
    }

    /// IDs of registrations currently held for `caller`'s owner matching `prefix`.
    pub fn owner_registrations_matching(&self, caller: u64, prefix: &str) -> Vec<String> {
        let Ok((owner, _)) = self.service_caller(caller) else {
            return Vec::new();
        };
        self.st()
            .ctxs
            .get(&owner)
            .map(|ctx| ctx.registrations.keys().filter(|k| k.starts_with(prefix)).cloned().collect())
            .unwrap_or_default()
    }

    fn insert_registration(
        &self,
        caller: u64,
        id: Option<String>,
        dispose: Function,
    ) -> Result<String, ServiceCallError> {
        let mut state = self.st();
        if !state.ctxs.get(&caller).is_some_and(|context| !context.disposed) {
            return Err(ServiceCallError::CallerDisposed);
        }
        let id = id.unwrap_or_else(next_registration_id);
        let context = state.ctxs.get_mut(&caller).expect("checked non-disposed caller above");
        context.registrations.insert(id.clone(), std::rc::Rc::new(tokio::sync::Mutex::new(Some(dispose))));
        Ok(id)
    }

    /// Release one registration held for `caller`. Unknown, foreign or already released ids
    /// return false. Releases of one registration are serialized (with each other and with the
    /// owner's disposal); the disposer is dropped only after it succeeded, so a failed release
    /// can be retried and a concurrent one never runs it twice.
    pub async fn release_registration(&self, caller: u64, id: &str) -> Result<bool, ServiceCallError> {
        let (owner, _) = self.service_caller(caller)?;
        let handle = self.st().ctxs.get(&owner).and_then(|context| context.registrations.get(id).cloned());
        let Some(handle) = handle else { return Ok(false) };
        self.end_callbacks(id);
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
}

fn normalize_callable(lua: &Lua, value: Value) -> mlua::Result<Value> {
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

fn bind_id_table(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "mare.registration_bind_ids";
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

fn store_bind_id(lua: &Lua, dispose: &Function, bind_id: Function) -> mlua::Result<()> {
    bind_id_table(lua)?.set(dispose.clone(), bind_id)
}

fn take_bind_id(lua: &Lua, dispose: &Function) -> mlua::Result<Option<Function>> {
    let t = bind_id_table(lua)?;
    let bind: Option<Function> = t.get(dispose.clone())?;
    t.set(dispose.clone(), Value::Nil)?;
    Ok(bind)
}

/// Cancels a callbacks lifetime unless forgotten when the registration is held.
struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = &self.0 {
            token.cancel();
        }
    }
}

/// The callbacks a JSON caller says it implements (`callbacks: [...]`), removed from the
/// arguments: only declared ones, each once, every required one present.
fn take_callbacks(arguments: &mut Json, spec: &super::contracts::MethodSpec) -> Result<Vec<String>, ServiceCallError> {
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
    fn remote_callback(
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
        self.lua()
            .create_async_function(move |lua, args: mlua::MultiValue| {
                let (channel, id, name, meta, label) =
                    (channel.clone(), id.clone(), name.clone(), meta.clone(), label.clone());
                let (spec, arguments, response, update_schema, lifetime) =
                    (spec.clone(), arguments.clone(), response.clone(), update_schema.clone(), lifetime.clone());
                let call_id = mare_shared::exec_ctx::current(&lua)
                    .and_then(|t| t.get::<Option<String>>("call_id").ok().flatten());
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
                    mare_shared::schema::shape_empty(&mut params, &spec.params);
                    if let Err(error) = arguments.validate(&params) {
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
                    async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
                        match cancel {
                            Some(token) => token.cancelled().await,
                            None => std::future::pending().await,
                        }
                    }
                    let reply = tokio::select! {
                        biased;
                        _ = lifetime.cancelled() => {
                            return raise(ServiceCallError::coded("cancelled", format!("{label} ended with its registration")));
                        }
                        _ = cancelled_or_pending(call_cancel.as_ref()) => {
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
                            _ = cancelled_or_pending(call_cancel.as_ref()) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hold_registration_releases_callable_table_and_reports_failing_disposer_for_disposed_owner() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let owner = k.open_owner("gone-caller", "user").unwrap();
                k.dispose_ctx(owner).await;

                // Missing/disposed owner runs the callable-table disposer immediately instead of keeping it.
                let disposer: Value = k
                    .lua()
                    .load("RELEASED = 0; return setmetatable({}, { __call = function() RELEASED = RELEASED + 1 end })")
                    .eval()
                    .unwrap();
                let err = k.hold_registration(owner, "svc", disposer, None).await.unwrap_err();
                assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
                assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 1);

                // Disposer failure on undelivered cleanup is reported via notify_error, not swallowed.
                let failing: Value = k.lua().load("return function() error('UNDELIVERED-BOOM') end").eval().unwrap();
                let err = k.hold_registration(owner, "svc", failing, None).await.unwrap_err();
                assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
                let problems = k.problems().join("\n");
                assert!(problems.contains("UNDELIVERED-BOOM"), "{problems}");
            })
            .await;
    }

    #[tokio::test]
    async fn caller_and_provider_cancel_during_registration_export_release_disposer() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let caller = k.open_owner("caller", "user").unwrap();
                let caller_cancel = k.st().ctxs.get(&caller).unwrap().cancel.clone();
                let provider = k.open_owner("provider", "user").unwrap();
                let cancel_fn = k
                    .lua()
                    .create_function(move |_, ()| {
                        caller_cancel.cancel();
                        Ok(())
                    })
                    .unwrap();
                k.lua().globals().set("CANCEL_CALLER", cancel_fn).unwrap();
                let k_prov = k.clone();
                let cancel_provider_fn = k
                    .lua()
                    .create_function(move |_, ()| {
                        k_prov.st().services.get("cancel-svc").unwrap().lifetime.cancel();
                        Ok(())
                    })
                    .unwrap();
                k.lua().globals().set("CANCEL_PROVIDER", cancel_provider_fn).unwrap();
                let value: Table = k
                    .lua()
                    .load(
                        r#"RELEASED = 0
                           local d = setmetatable({}, { __call = function() RELEASED = RELEASED + 1 end })
                           return {
                               reg_caller = function() CANCEL_CALLER(); return d end,
                               reg_provider = function() CANCEL_PROVIDER(); return d end,
                           }"#,
                    )
                    .eval()
                    .unwrap();
                let options: Table = k
                    .lua()
                    .load(
                        "{ contract = { methods = { reg_caller = { doc = 'r', expose = 'both', registration = true }, \
                         reg_provider = { doc = 'p', expose = 'both', registration = true } } } }",
                    )
                    .eval()
                    .unwrap();
                let admitted = k
                    .admit_service(provider, "cancel-svc", &Value::Table(value.clone()), Some(options), false)
                    .unwrap();
                let _seq = k.register_admitted(provider, "cancel-svc", Value::Table(value), admitted).unwrap();

                let err = k
                    .call_service_export(caller, None, "cancel-svc", "reg_caller", json!({}), CancellationToken::new())
                    .await
                    .unwrap_err();
                assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
                assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 1);

                let caller2 = k.open_owner("caller2", "user").unwrap();
                let err = k
                    .call_service_export(
                        caller2,
                        None,
                        "cancel-svc",
                        "reg_provider",
                        json!({}),
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap_err();
                assert!(matches!(err, ServiceCallError::Unavailable), "{err}");
                assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 2);
            })
            .await;
    }

    #[tokio::test]
    async fn call_service_export_validates_and_returns_raw_result_for_transport_projection() {
        use std::sync::{Arc, atomic::AtomicBool};

        struct NoopByteStream;
        impl mare_shared::wire_projection::ByteStreamProjector for NoopByteStream {
            fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
                chunk.to_vec()
            }
            fn finish(&mut self) -> Vec<u8> {
                Vec::new()
            }
        }

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let flag = Arc::new(AtomicBool::new(true));
                let marker = "[[mare-value:00000000-0000-4000-8000-000000000001]]";
                mare_shared::wire_projection::install(
                    k.lua(),
                    mare_shared::wire_projection::WireProjector::new(
                        flag,
                        Arc::new(move |val| {
                            if let Some(s) = val.get("text").and_then(serde_json::Value::as_str) {
                                val["text"] = serde_json::Value::String(s.replace("S4", marker));
                            }
                        }),
                        Arc::new(move |s| s.replace("S4", marker)),
                        Arc::new(|b| b.to_vec()),
                        Arc::new(|| Box::new(NoopByteStream)),
                    ),
                );
                let caller = k.open_owner("caller", "user").unwrap();
                let provider = k.open_owner("provider", "user").unwrap();
                let value: Table = k
                    .lua()
                    .load(
                        r#"return {
                            short_ok = function() return { text = "S4" } end,
                            too_long = function() return { text = "WRONG" } end,
                        }"#,
                    )
                    .eval()
                    .unwrap();
                let options: Table = k
                    .lua()
                    .load(
                        r#"{ contract = { methods = {
                            short_ok = {
                                doc = "short",
                                expose = "both",
                                result = {
                                    type = "object",
                                    properties = { text = { type = "string", enum = { "S4" } } },
                                    required = { "text" },
                                    additionalProperties = false,
                                },
                            },
                            too_long = {
                                doc = "long",
                                expose = "both",
                                result = {
                                    type = "object",
                                    properties = { text = { type = "string", enum = { "S4" } } },
                                    required = { "text" },
                                    additionalProperties = false,
                                },
                            },
                        } } }"#,
                    )
                    .eval()
                    .unwrap();
                let admitted = k
                    .admit_service(provider, "bounded-svc", &Value::Table(value.clone()), Some(options), false)
                    .unwrap();
                let _seq = k.register_admitted(provider, "bounded-svc", Value::Table(value), admitted).unwrap();

                // Raw value "S4" is validated here; its transport owns the wire projection.
                let out = k
                    .call_service_export(caller, None, "bounded-svc", "short_ok", json!({}), CancellationToken::new())
                    .await
                    .expect("valid raw result must not fail maxLength schema after projection");
                assert_eq!(out["text"], "S4");

                // Genuinely oversized raw value still fails result validation.
                let err = k
                    .call_service_export(caller, None, "bounded-svc", "too_long", json!({}), CancellationToken::new())
                    .await
                    .unwrap_err();
                assert!(matches!(err, ServiceCallError::Result(_)), "{err}");
            })
            .await;
    }

    #[tokio::test]
    async fn allow_provider_reload_guard_resets_flag_on_drop() {
        let cell = Rc::new(Cell::new(false));
        let state = RefCell::new(ExportCallState { target: None, allow_provider_reload: cell.clone() });
        EXPORT_CALL
            .scope(state, async {
                assert!(!cell.get());
                {
                    let _guard = allow_provider_reload();
                    assert!(cell.get(), "guard must set allow_provider_reload = true inside scope");
                }
                assert!(!cell.get(), "guard must reset allow_provider_reload = false on drop");
            })
            .await;
    }

    #[tokio::test]
    async fn call_service_export_with_id_and_per_call_token_cancellation_and_update_drain() {
        use std::cell::RefCell;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                let caller = k.open_owner("caller", "user").unwrap();
                let provider = k.open_owner("provider", "user").unwrap();
                let work_fn: RefCell<Option<Function>> = RefCell::new(None);
                let holder = Rc::new(work_fn);
                let holder_for_reg = holder.clone();
                let reg_fn = k
                    .lua()
                    .create_function(move |lua, (_self, opts): (Value, Table)| {
                        let cb: Function = opts.get("cb")?;
                        *holder_for_reg.borrow_mut() = Some(cb);
                        lua.create_function(|_, ()| Ok(()))
                    })
                    .unwrap();
                let value = k.lua().create_table().unwrap();
                value.set("reg", reg_fn).unwrap();
                let options: Table = k
                    .lua()
                    .load(
                        r#"{ contract = { methods = {
                            reg = {
                                doc = "register cb",
                                expose = "both",
                                registration = true,
                                order = { "..." },
                                callbacks = {
                                    cb = {
                                        type = "fun(v: string): { ok: boolean }",
                                        params = { type = "object", properties = { v = { type = "string" } }, required = { "v" }, additionalProperties = false },
                                        order = { "v" },
                                        result = { type = "object", properties = { ok = { type = "boolean" } }, required = { "ok" }, additionalProperties = false },
                                        update = { type = "object", properties = { chunk = { type = "string" } }, required = { "chunk" }, additionalProperties = false },
                                    },
                                },
                            },
                        } } }"#,
                    )
                    .eval()
                    .unwrap();
                let admitted = k.admit_service(provider, "cb-svc", &Value::Table(value.clone()), Some(options), false).unwrap();
                let _seq = k.register_admitted(provider, "cb-svc", Value::Table(value), admitted).unwrap();

                #[derive(Default)]
                struct MockChannel {
                    seen_reg: RefCell<Option<String>>,
                    drop_hang: std::rc::Rc<std::cell::Cell<bool>>,
                }
                struct DropFlag(std::rc::Rc<std::cell::Cell<bool>>);
                impl Drop for DropFlag {
                    fn drop(&mut self) {
                        self.0.set(true);
                    }
                }
                impl CallbackChannel for MockChannel {
                    fn call(
                        &self,
                        registration_id: String,
                        _callback: String,
                        _call_id: Option<String>,
                        arguments: Json,
                        update: Option<tokio::sync::mpsc::Sender<Json>>,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Json, ServiceCallError>>>> {
                        *self.seen_reg.borrow_mut() = Some(registration_id);
                        let v = arguments.get("v").and_then(Json::as_str).unwrap_or_default().to_owned();
                        let drop_hang = self.drop_hang.clone();
                        Box::pin(async move {
                            if v == "hang" {
                                let _guard = DropFlag(drop_hang);
                                std::future::pending::<Result<Json, ServiceCallError>>().await
                            } else {
                                if let Some(tx) = update {
                                    let _ = tx.send(json!({ "chunk": "u1" })).await;
                                    let _ = tx.send(json!({ "chunk": "u2" })).await;
                                }
                                Ok(json!({ "ok": true }))
                            }
                        })
                    }
                }
                let ch = Rc::new(MockChannel::default());
                k.set_callback_channel(caller, Some(ch.clone()));

                let out = k
                    .call_service_export_with_id(
                        caller,
                        None,
                        "cb-svc",
                        "reg",
                        json!({ "callbacks": ["cb"] }),
                        CancellationToken::new(),
                        Some("logical-42".into()),
                    )
                    .await
                    .unwrap();
                assert_eq!(out["registration_id"], "logical-42");

                let cb = holder.borrow().clone().unwrap();
                let seen_updates = Rc::new(RefCell::new(Vec::<String>::new()));
                let seen_updates_fn = seen_updates.clone();
                let on_update = k
                    .lua()
                    .create_function(move |_, partial: Table| {
                        seen_updates_fn.borrow_mut().push(partial.get::<String>("chunk")?);
                        Ok(())
                    })
                    .unwrap();
                let token = mare_shared::lua::Token(CancellationToken::new());
                let res: Table = cb.call_async(("run", on_update.clone(), token.clone())).await.unwrap();
                assert!(res.get::<bool>("ok").unwrap());
                assert_eq!(*seen_updates.borrow(), vec!["u1", "u2"]);
                assert_eq!(ch.seen_reg.borrow().as_deref(), Some("logical-42"));

                // Per-call Token cancels an in-flight callback cleanly without cancelling registration.
                let call_cancel = CancellationToken::new();
                let call_token = mare_shared::lua::Token(call_cancel.clone());
                let fut = cb.call_async::<Table>(("hang", on_update, call_token));
                tokio::pin!(fut);
                let wake = tokio::time::sleep(std::time::Duration::from_millis(20));
                tokio::pin!(wake);
                tokio::select! {
                    _ = &mut fut => panic!("hang callback should still be pending"),
                    _ = &mut wake => {}
                }
                call_cancel.cancel();
                let err = fut.await.unwrap_err();
                assert!(err.to_string().contains("cancelled"), "{err}");
                assert!(ch.drop_hang.get(), "cancelled callback future must drop promptly");

                // Registration remains alive for a subsequent call (including trailing nil optional args).
                let res2: Table = cb.call_async(("after", Value::Nil, Value::Nil)).await.unwrap();
                assert!(res2.get::<bool>("ok").unwrap());
            })
            .await;
    }
}
