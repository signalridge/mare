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

/// The JSON adapters derived from a provider's contract when it registers.
pub(crate) struct ServiceExports {
    methods: BTreeMap<String, ServiceMethod>,
}

pub(crate) struct ProvideOptions {
    pub contract: Option<ServiceContract>,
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
        }
    }
}
impl std::error::Error for ServiceCallError {}
impl From<mlua::Error> for ServiceCallError {
    fn from(error: mlua::Error) -> Self {
        error.downcast_ref::<Self>().cloned().unwrap_or_else(|| Self::Handler(error.to_string()))
    }
}

fn invalid(message: impl ToString) -> mlua::Error {
    mlua::Error::runtime(message.to_string())
}

pub(crate) fn parse_options(lua: &mlua::Lua, name: &str, options: Option<Table>) -> mlua::Result<ProvideOptions> {
    let Some(options) = options else { return Ok(ProvideOptions { contract: None }) };
    for key in options.clone().pairs::<String, Value>() {
        if key?.0.as_str() != "contract" {
            return Err(invalid("unknown service provide option"));
        }
    }
    let contract = match options.get::<Option<Table>>("contract")? {
        None => None,
        Some(contract) => {
            let wrapper = lua.create_table()?;
            wrapper.set(name, contract)?;
            super::contracts::parse_contracts(lua, Value::Table(wrapper))?.remove(name)
        }
    };
    Ok(ProvideOptions { contract })
}

impl ServiceExports {
    /// Derive one JSON adapter per remote contract method. The schemas were validated when the
    /// contract was parsed; nothing here reads the provider implementation.
    pub(crate) fn derive(lua: &Lua, contract: &ServiceContract) -> mlua::Result<Option<Self>> {
        let mut methods = BTreeMap::new();
        for (name, spec) in contract.methods.iter().filter(|(_, spec)| spec.remote()) {
            let arguments = mare_shared::schema::Schema::compile(spec.params.clone()).map_err(invalid)?;
            let response = mare_shared::schema::Schema::compile(super::contracts::result_wrapper(&spec.result))
                .map_err(invalid)?;
            let order = lua.create_sequence_from(spec.order.iter().map(String::as_str))?;
            let handler: Function = lua.load(super::contracts::ADAPTER).set_name("=service-adapter").call((
                name.as_str(),
                order,
                spec.rest,
            ))?;
            let invoke=lua.load("local bind,handler,implementation,caller,arguments=...;bind();return handler(implementation,caller,arguments)").into_function()?;
            methods.insert(name.clone(), ServiceMethod { spec: spec.clone(), arguments, response, handler, invoke });
        }
        Ok((!methods.is_empty()).then_some(Self { methods }))
    }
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
            let methods: BTreeMap<_, _> =
                exports.methods.iter().map(|(name, method)| (name.clone(), method.spec.describe())).collect();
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
        let (implementation, definition, provider_cancel) = {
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
                .ok_or(ServiceCallError::MethodUnavailable)?;
            (entry.value.clone(), definition.clone(), entry.lifetime.clone())
        };
        self.check_service_scope(definition.spec.unconfined)?;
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
            result = definition.invoke.call_async::<Value>((bind,definition.handler,implementation,caller.clone(),arguments)) => result?,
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
        entry.exports.as_ref()?.methods.get(method).map(|method| method.spec.clone())
    }

    /// A JSON caller keeps a Lua disposer by id. It belongs to the caller's ctx: disposing the
    /// ctx drops the handle (the provider releases the registration with its owner).
    fn hold_registration(&self, caller: &AnyUserData, value: Value) -> Result<Json, ServiceCallError> {
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        let (owner, _) = self.service_caller(caller)?;
        let mut state = self.st();
        let id = format!("registration-{}", state.next_id);
        state.next_id += 1;
        let context = state.ctxs.get_mut(&owner).ok_or(ServiceCallError::CallerDisposed)?;
        context.registrations.insert(id.clone(), dispose);
        Ok(json!({"registration_id": id}))
    }

    /// Release one registration held for `caller`. Unknown or foreign ids return false.
    pub async fn release_registration(&self, caller: &AnyUserData, id: &str) -> Result<bool, ServiceCallError> {
        let (owner, _) = self.service_caller(caller)?;
        let dispose = self.st().ctxs.get_mut(&owner).and_then(|context| context.registrations.remove(id));
        match dispose {
            Some(dispose) => {
                dispose.call_async::<Value>(()).await?;
                Ok(true)
            }
            None => Ok(false),
        }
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
