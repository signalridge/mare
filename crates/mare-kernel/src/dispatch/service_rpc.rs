//! JSON exports live on the existing service entry, never on a parallel RPC registry.
use std::collections::BTreeMap;
use std::{cell::RefCell, rc::Rc};

use mlua::{AnyUserData, Function, Lua, Table, Thread, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::{Kernel, ServiceContract};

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
    guards: BTreeMap<String, Table>,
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

#[derive(Clone, Debug)]
pub enum ServiceCallError {
    Unavailable,
    MethodUnavailable,
    CallerDisposed,
    Cancelled,
    Arguments(String),
    Result(String),
    Handler(String),
    CallbackTimeout,
    CallbackDisconnected,
    CallbackRejected(String),
    Unconfined,
    /// The connection this work acts for may not perform the operation.
    Denied,
    /// An error value `{code, message}` raised by a contract guard below this call.
    Coded(&'static str, String),
}

/// The error vocabulary (SPEC 5.8.1 part two): `error.data.code` over RPC, `code` of a Lua
/// error value.
pub const ERROR_CODES: &[&str] = &[
    "invalid_arguments",
    "invalid_result",
    "method_not_found",
    "unavailable",
    "cancelled",
    "timeout",
    "disconnected",
    "rejected",
    "denied",
    "failed",
    "unknown_session",
    "stale_session",
];

impl ServiceCallError {
    /// The stable error code (RPC `error.data.code`); the message is for people.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::MethodUnavailable => "method_not_found",
            Self::CallerDisposed | Self::Cancelled => "cancelled",
            Self::Arguments(_) => "invalid_arguments",
            Self::Result(_) => "invalid_result",
            Self::Handler(_) => "failed",
            Self::CallbackTimeout => "timeout",
            Self::CallbackDisconnected => "disconnected",
            Self::CallbackRejected(_) => "rejected",
            Self::Unconfined | Self::Denied => "denied",
            Self::Coded(code, _) => code,
        }
    }
}
impl std::fmt::Display for ServiceCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("service provider is unavailable"),
            Self::MethodUnavailable => formatter.write_str("service method is not exported"),
            Self::CallerDisposed => formatter.write_str("service caller is disposed"),
            Self::Cancelled => formatter.write_str("service call was cancelled"),
            Self::Arguments(message) => write!(formatter, "invalid service arguments: {message}"),
            Self::Result(message) => write!(formatter, "invalid service result: {message}"),
            Self::Handler(message) => write!(formatter, "service handler failed: {message}"),
            Self::CallbackTimeout => formatter.write_str("service callback timed out"),
            Self::CallbackDisconnected => formatter.write_str("service callback disconnected"),
            Self::CallbackRejected(message) => write!(formatter, "service callback rejected: {message}"),
            Self::Unconfined => formatter.write_str("unconfined service backend is unavailable inside a sandbox"),
            Self::Denied => formatter.write_str("operation is not allowed for the connection this runs for"),
            Self::Coded(_, message) => formatter.write_str(message),
        }
    }
}
impl std::error::Error for ServiceCallError {}
impl From<mlua::Error> for ServiceCallError {
    fn from(error: mlua::Error) -> Self {
        if let Some(known) = error.downcast_ref::<Self>() {
            return known.clone();
        }
        // an error value's string form is `code: message`; keep its code across the boundary
        let text = error.to_string();
        let first = text.lines().next().unwrap_or_default();
        let mut message = first;
        while let Some(rest) = message.strip_prefix("runtime error: ") {
            message = rest;
        }
        for code in ERROR_CODES {
            if let Some(rest) = message.strip_prefix(code).and_then(|rest| rest.strip_prefix(": ")) {
                return Self::Coded(code, rest.to_owned());
            }
        }
        Self::Handler(text)
    }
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
            super::contracts::parse_contracts(lua, Value::Table(wrapper))?.remove(name)
        }
    };
    Ok(ProvideOptions { contract, unconfined })
}

impl ServiceExports {
    /// Derive one JSON adapter per remote contract method. The schemas were validated when the
    /// contract was parsed; nothing here reads the provider implementation.
    pub(crate) fn derive(lua: &Lua, name: &str, contract: &ServiceContract) -> mlua::Result<Option<Self>> {
        if contract.methods.is_empty() {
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
            let invoke=lua.load("local bind,handler,implementation,caller,arguments=...;bind();return handler(implementation,caller,arguments)").into_function()?;
            methods.insert(method.clone(), ServiceMethod { spec: spec.clone(), arguments, response, handler, invoke });
        }
        let failure = failure_metatable(lua)?;
        let mut guards = BTreeMap::new();
        for method in contract.methods.keys() {
            guards.insert(method.clone(), guard(lua, name, method, contract, methods.get(method), &settle, &failure)?);
        }
        Ok(Some(Self { methods, guards }))
    }
}

/// Does the provider implement `method`? An optional contract method may be absent; it is then
/// neither listed nor callable. The set was read at registration exactly as validation reads
/// the provider (metatable `__index` included), so Lua and JSON callers see the same methods.
fn implemented(entry: &crate::ServiceEntry, method: &str) -> bool {
    entry.implemented.contains(method)
}

/// Errors a guard raises are values `{code, message}` (SPEC 5.8.1 part two) that print as the
/// message.
fn failure_metatable(lua: &Lua) -> mlua::Result<Table> {
    let meta = lua.create_table()?;
    // printed as `code: message`, so the code survives a boundary that only keeps strings
    meta.set(
        "__tostring",
        lua.create_function(|_, error: Table| {
            Ok(format!("{}: {}", error.get::<String>("code")?, error.get::<String>("message")?))
        })?,
    )?;
    meta.set("__name", "mare.Error")?;
    Ok(meta)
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
    settle: &Function,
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
                let checked = super::contracts::positional_object(lua, spec, args)
                    .map_err(|e| e.to_string())
                    .and_then(|object| arguments.validate(&object));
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
    if let Some(definition) = typed {
        let (registration, response, settle, meta) =
            (definition.spec.registration, definition.response.clone(), settle.clone(), meta.clone());
        guard.set(
            "leave",
            lua.create_function(move |lua, packed: Table| {
                let value = match settle.call::<Value>((label.as_str(), packed)) {
                    Ok(value) => value,
                    // a provider's own error value passes through unchanged
                    Err(mlua::Error::RuntimeError(message)) => {
                        return Ok((Value::Nil, failure(lua, &meta, "failed", message)?));
                    }
                    Err(error) => return Err(error),
                };
                if registration {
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
                    .and_then(|json| response.validate(&json!({"value": json})));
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
    /// Native bridges use the real caller context's lifecycle, never an id supplied in JSON.
    pub fn service_caller(&self, caller: &AnyUserData) -> Result<(u64, CancellationToken), ServiceCallError> {
        let caller = caller.borrow::<crate::Ctx>().map_err(ServiceCallError::from)?;
        if !std::sync::Weak::ptr_eq(&caller.kernel, &self.weak()) {
            return Err(ServiceCallError::CallerDisposed);
        }
        let state = self.st();
        let context =
            state.ctxs.get(&caller.id).filter(|context| !context.disposed).ok_or(ServiceCallError::CallerDisposed)?;
        Ok((caller.id, context.cancel.clone()))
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
            let methods: BTreeMap<_, _> = exports
                .methods
                .iter()
                .filter(|(name, method)| method.spec.remote() && implemented(entry, name))
                .map(|(name, method)| {
                    let mut item = method.spec.describe();
                    item["unconfined"] = json!(entry.unconfined);
                    (name.clone(), item)
                })
                .collect();
            let mut service = json!({"name":name,"methods":methods});
            if let Some(doc) = &entry.contract.doc {
                service["doc"] = json!(doc);
            }
            services.insert(name.clone(), service);
        }
        services.into_values().collect()
    }

    /// Invoke one JSON export with the same caller identity for Lua and RPC.
    /// Dropping/cancelling the call closes its Lua thread with the inherited execution context.
    pub async fn call_service_export(
        &self,
        caller: AnyUserData,
        name: &str,
        method: &str,
        arguments: Json,
        cancel: CancellationToken,
    ) -> Result<Json, ServiceCallError> {
        mare_shared::session_barrier::check_unpoisoned(self.lua())?;
        let (_, caller_cancel) = self.service_caller(&caller)?;
        let (implementation, definition, provider_cancel, unconfined) = {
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
            (entry.value.clone(), definition.clone(), entry.lifetime.clone(), entry.unconfined)
        };
        self.check_service_scope(unconfined)?;
        if !mare_shared::authority::permits(name, method, definition.spec.access_name()) {
            return Err(ServiceCallError::Denied);
        }
        definition.arguments.validate(&arguments).map_err(ServiceCallError::Arguments)?;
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
            result = mare_shared::lua::call_async::<Value>(self.lua(), &definition.invoke, (bind,definition.handler,implementation,caller.clone(),arguments)) => result?,
        };
        if cancel.is_cancelled() || caller_cancel.is_cancelled() || provider_cancel.is_cancelled() {
            return Err(ServiceCallError::Cancelled);
        }
        let result = if definition.spec.registration {
            self.hold_registration(&caller, result)?
        } else {
            mare_shared::lua::strict_lua_to_json(self.lua(), result)
                .map_err(|error| ServiceCallError::Result(error.to_string()))?
        };
        definition.response.validate(&json!({"value":result})).map_err(ServiceCallError::Result)?;
        Ok(result)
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
            Some(pinned) => entries.iter().rev().find(|e| !e.lifetime.is_cancelled() && &e.value == pinned),
            None => entries.iter().rev().find(|e| !e.lifetime.is_cancelled()),
        };
        // nil: no full contract (or a withdrawn pinned provider); false: a full contract that
        // does not declare `method`
        match entry.and_then(|entry| entry.exports.as_ref()) {
            Some(exports) => {
                exports.guards.get(method).map(|guard| Value::Table(guard.clone())).unwrap_or(Value::Boolean(false))
            }
            None => Value::Nil,
        }
    }

    /// Would work done now be allowed to call `name.method`? Services without a full contract
    /// carry no access rules and are allowed.
    pub fn permitted(&self, name: &str, method: &str) -> bool {
        let contract = {
            let state = self.st();
            match state.services.get(name).and_then(|v| v.iter().rev().find(|e| !e.lifetime.is_cancelled())) {
                Some(entry) if !entry.contract.methods.is_empty() => entry.contract.clone(),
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
            definition.response.clone()
        };
        let json = mare_shared::lua::strict_lua_to_json(self.lua(), value)
            .map_err(|e| format!("invalid_result: {name}.{method}: {e}"))?;
        response.validate(&json!({"value": json})).map_err(|e| format!("invalid_result: {name}.{method}: {e}"))
    }

    /// A JSON caller keeps a Lua disposer by id. It belongs to the caller's ctx: the kernel
    /// calls every disposer it still holds when that ctx is disposed (connection close).
    fn hold_registration(&self, caller: &AnyUserData, value: Value) -> Result<Json, ServiceCallError> {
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
    pub async fn release_registration(&self, caller: &AnyUserData, id: &str) -> Result<bool, ServiceCallError> {
        let (owner, _) = self.service_caller(caller)?;
        let handle = self.st().ctxs.get(&owner).and_then(|context| context.registrations.get(id).cloned());
        let Some(handle) = handle else { return Ok(false) };
        let mut held = handle.lock().await;
        let Some(dispose) = held.clone() else { return Ok(false) };
        dispose.call_async::<Value>(()).await?;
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
    pub(crate) async fn release_all(&self, plugin: &str, held: Vec<crate::Registration>) {
        for handle in held {
            if let Err(error) = self.release_held(&handle).await {
                self.notify_error(plugin, "registration release", &error.to_string());
                self.st().pending_releases.push((plugin.to_owned(), handle));
            }
        }
    }

    async fn release_held(&self, handle: &crate::Registration) -> mlua::Result<()> {
        let mut held = handle.lock().await;
        if let Some(dispose) = held.clone() {
            dispose.call_async::<Value>(()).await?;
            *held = None;
        }
        Ok(())
    }

    /// Retry the releases that failed when their owners were disposed; returns how many are
    /// still pending.
    pub async fn retry_releases(&self) -> usize {
        let pending = std::mem::take(&mut self.st().pending_releases);
        for (plugin, handle) in pending {
            if let Err(error) = self.release_held(&handle).await {
                self.notify_error(&plugin, "registration release", &error.to_string());
                self.st().pending_releases.push((plugin, handle));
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
        self.watchers_before_service(registration).await;
        for entries in self.st().services.values_mut() {
            entries.retain(|entry| !(entry.ctx == owner && entry.seq == registration));
        }
        self.watchers_after_dispose();
        Ok(true)
    }
}
