//! The JSON export call path: the per-call task-local caller state, invoking one export for
//! Lua and RPC callers, service introspection and requirement checks, and connection-level
//! caller access.
use std::collections::BTreeMap;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use mlua::{Function, Lua, Table, Thread, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::Kernel;

#[cfg(feature = "test-support")]
use super::exports::failure_metatable;
use super::{
    ServiceCallError, callbacks::take_callbacks, exports::validate_service_result, registration::next_registration_id,
};

#[derive(Default)]
pub(super) struct ExportCallState {
    pub(super) allow_provider_reload: Rc<Cell<bool>>,
}

pub(super) struct CallCommitted {
    pub(super) kernel_id: u64,
    pub(super) provider_owner: u64,
    pub(super) caller: u64,
    pub(super) is_host_provider: bool,
    pub(super) committed: Rc<Cell<bool>>,
}

tokio::task_local! {
    /// Per-call reload allowance for the JSON export running now (`Kernel::call_service_export`).
    pub(super) static EXPORT_CALL: RefCell<ExportCallState>;
    /// Caller context id (`conn.ctx_id`) of the currently running JSON export.
    static EXPORT_CALLER: u64;
    /// Set once a service export crosses its durable commit point so client disconnect no longer
    /// aborts post-commit publication or cleanup. Scoped to the export provider's own owner so
    /// foreign plugins running in the same task (hooks, voters, downstream services) cannot
    /// prematurely flip the outer export call's commit flag.
    pub(super) static CALL_COMMITTED: CallCommitted;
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

/// Connection-level path-addressing authorizer.
pub type CallerPathAuthorizer = Rc<dyn Fn() -> bool>;

/// Connection-level access profile attached to an RPC connection's kernel `ctx_id`.
#[derive(Clone)]
pub struct CallerAccess {
    pub is_peer: bool,
    pub allows: CallerAuthorizer,
    /// Authorizer for addressing sessions by host filesystem path.
    pub allows_session_path: CallerPathAuthorizer,
}

/// Mark the running service export call as past its commit boundary when called by that export's
/// own service provider owner on the matching kernel.
pub fn mark_service_call_committed(kernel_id: u64) {
    let active = crate::active_owner_id();
    let _ = CALL_COMMITTED.try_with(|c| {
        if c.kernel_id == kernel_id && active == Some(c.provider_owner) {
            c.committed.set(true);
        }
    });
}

/// Whether the current task is directly executing a host-provided (`provider = "host"`) service
/// export call on `kernel_id` (as opposed to in-process Lua, a nested call from inside a plugin's
/// export, or an export belonging to a different kernel).
pub fn is_direct_host_export_call(kernel_id: u64) -> bool {
    let active = crate::active_owner_id();
    CALL_COMMITTED
        .try_with(|c| c.kernel_id == kernel_id && c.is_host_provider && (active.is_none() || active == Some(c.caller)))
        .unwrap_or(false)
}

/// Mark the running host-provided (`provider = "host"`) service export call on `kernel_id` as past
/// its commit boundary. Only host Rust implementations call this directly; foreign plugins cannot
/// bypass `mark_service_call_committed`'s owner check, nested foreign plugin owners cannot flip it,
/// and calls on a different kernel cannot collide with its numeric owner/caller ids.
pub fn mark_host_service_call_committed(kernel_id: u64) {
    let active = crate::active_owner_id();
    let _ = CALL_COMMITTED.try_with(|c| {
        if c.kernel_id == kernel_id && c.is_host_provider && (active.is_none() || active == Some(c.caller)) {
            c.committed.set(true);
        }
    });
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

// Function::call_async terminates its suspended Rust future on cancellation. Keep the
// captured execution context bound through that termination and any Lua __close scopes,
// then restore the thread's previous binding (clearing a recycled thread, or preserving a
// caller's tagged owner thread when a tool body invokes an exported service).
type SavedCallBinding = Rc<RefCell<Option<(Thread, Option<Table>)>>>;

struct CallBinding {
    lua: Lua,
    binding: SavedCallBinding,
}
impl Drop for CallBinding {
    fn drop(&mut self) {
        if let Some((thread, previous)) = self.binding.borrow_mut().take() {
            let _ = mare_shared::exec_ctx::bind(&self.lua, &thread, previous);
        }
    }
}

/// `(implementation, name, reader) -> receiver`: see `export_receiver`.
const EXPORT_RECEIVER: &str = r#"
local impl, name, reader = ...
if reader == nil then return impl end
return reader:get(name)
"#;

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

/// Cancels a callbacks lifetime unless forgotten when the registration is held.
struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = &self.0 {
            token.cancel();
        }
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
    /// The caller `owner`'s lifecycle (an owner record of this kernel: a plugin's, the host's, an
    /// RPC connection's), never an id supplied in JSON. Calls are refused after the owner is disposed.
    pub fn service_caller(&self, owner: u64) -> Result<(u64, CancellationToken), ServiceCallError> {
        let state = self.st();
        let context =
            state.ctxs.get(&owner).filter(|context| !context.disposed).ok_or(ServiceCallError::CallerDisposed)?;
        Ok((owner, context.cancel.clone()))
    }
    /// Whether any live service currently exports a contract surface.
    pub fn has_service_exports(&self) -> bool {
        self.st().services.values().any(|entry| !entry.lifetime.is_cancelled() && entry.exports.is_some())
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
                .contract
                .methods
                .iter()
                .filter(|(name, spec)| spec.remote() && implemented(entry, name))
                .map(|(name, spec)| {
                    let mut item = spec.describe();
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
            if !entry.contract.capabilities.is_empty() {
                let caps: BTreeMap<_, _> = entry
                    .contract
                    .capabilities
                    .iter()
                    .filter(|(_, cap)| implemented(entry, &cap.method))
                    .map(|(cap_name, cap)| (cap_name.clone(), json!({ "method": cap.method, "doc": cap.doc })))
                    .collect();
                if !caps.is_empty() {
                    service["capabilities"] = json!(caps);
                }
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
                    let exports = self.st().live_service(name).and_then(|entry| entry.exports.clone());
                    if let Some(exports) = exports
                        && let Some(definition) = exports.method(&lua, method)?
                    {
                        let _ = definition.arguments.shape_and_validate(&mut arguments);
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
    /// service as `reader:get(name)` returns it, so `self.ctx` in the method is the caller.
    /// Without one (a Ctx userdata caller), a mare.Service method runs on the published instance,
    /// `self.ctx` being the provider.
    /// Validate export arguments and return requested callback names without invoking the provider.
    pub fn validate_export_call(
        &self,
        name: &str,
        method: &str,
        mut arguments: Json,
    ) -> Result<Vec<String>, ServiceCallError> {
        let exports = {
            let state = self.st();
            let entry = state.live_service(name).ok_or(ServiceCallError::Unavailable)?;
            let exports = entry.exports.as_ref().ok_or(ServiceCallError::MethodUnavailable)?;
            exports
                .contract
                .methods
                .get(method)
                .filter(|spec| spec.remote() && implemented(entry, method))
                .ok_or(ServiceCallError::MethodUnavailable)?;
            Rc::clone(exports)
        };
        let definition = exports.method(self.lua(), method)?.ok_or(ServiceCallError::MethodUnavailable)?;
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
        let (implementation, exports, provider_owner, provider_cancel, unconfined, errors) = {
            let state = self.st();
            let entry = state.live_service(name).ok_or(ServiceCallError::Unavailable)?;
            let exports = entry.exports.as_ref().ok_or(ServiceCallError::MethodUnavailable)?;
            exports
                .contract
                .methods
                .get(method)
                .filter(|spec| spec.remote() && implemented(entry, method))
                .ok_or(ServiceCallError::MethodUnavailable)?;
            (
                entry.value.clone(),
                Rc::clone(exports),
                entry.ctx,
                entry.lifetime.clone(),
                entry.unconfined,
                super::contracts::method_errors(&entry.contract, method),
            )
        };
        let definition = exports.method(self.lua(), method)?.ok_or(ServiceCallError::MethodUnavailable)?;
        self.check_service_scope(unconfined)?;
        if !self.permitted_for_caller(Some(caller), name, method) {
            return Err(ServiceCallError::Denied);
        }
        let mut arguments = arguments;
        let wanted = take_callbacks(&mut arguments, &definition.spec)?;
        // checked as it was sent: a Lua caller (ctx:call_service) shaped its empty tables already
        definition.arguments.validate(&arguments).map_err(ServiceCallError::Arguments)?;
        let implementation = self.export_receiver(name, implementation, reader)?;
        let arguments = mare_shared::lua::json_to_lua_lossless(self.lua(), &arguments)
            .map_err(|e| ServiceCallError::Arguments(e.to_string()))?;
        let pending = if definition.spec.registration {
            Some(self.reserve_registration(caller, registration_id.clone())?)
        } else {
            None
        };
        let reg_id = pending.as_ref().map(|p| p.id().to_owned()).or(registration_id);
        let reg_ctx = if definition.spec.registration && definition.spec.registration_context {
            let p = pending.as_ref().ok_or_else(|| ServiceCallError::Internal {
                label: "registration_context".into(),
                detail: "missing pending registration".into(),
            })?;
            Value::Table(p.registration_context()?)
        } else {
            Value::Nil
        };
        let mut lifetime = None;
        // A call that does not end in a held registration cancels its callbacks' lifetime on exit.
        let mut lifetime_guard = CancelOnDrop(None);
        if !wanted.is_empty() {
            let channel = self.st().callback_channels.get(&caller).cloned().ok_or_else(|| {
                ServiceCallError::coded("unsupported", "this connection does not answer callback.call")
            })?;
            let id = reg_id.clone().unwrap_or_else(next_registration_id);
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
        let binding = Rc::new(RefCell::new(None));
        let _binding = CallBinding { lua: self.lua().clone(), binding: binding.clone() };
        let bind = mare_shared::lua::reg::internal_sync_fn(self.lua(), move |lua, ()| {
            let current = lua.current_thread();
            let previous = mare_shared::exec_ctx::current(lua);
            mare_shared::exec_ctx::bind(lua, &current, context.clone())?;
            *binding.borrow_mut() = Some((current, previous));
            Ok(())
        })?;
        let reloading = Rc::new(Cell::new(false));
        let reloaded_provider = Rc::new(Cell::new(false));
        let committed = Rc::new(Cell::new(false));
        if cancel.is_cancelled() {
            return Err(ServiceCallError::Cancelled);
        }
        let is_host_provider = definition.spec.provider == super::contracts::MethodProvider::Host;
        let mut honor_cancel = true;
        let mut honor_caller_cancel = true;
        let mut honor_provider_cancel = true;
        let call_fut = EXPORT_CALLER.scope(
            caller,
            EXPORT_CALL.scope(
                RefCell::new(ExportCallState { allow_provider_reload: reloading.clone() }),
                CALL_COMMITTED.scope(
                    CallCommitted {
                        kernel_id: self.id(),
                        provider_owner,
                        caller,
                        is_host_provider,
                        committed: committed.clone(),
                    },
                    mare_shared::lua::call_async::<(bool, Value)>(
                        self.lua(),
                        &definition.invoke,
                        (bind, definition.handler, implementation, arguments, reg_ctx),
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
                _ = caller_cancel.cancelled(), if honor_caller_cancel => {
                    if committed.get() {
                        honor_caller_cancel = false;
                    } else {
                        return Err(ServiceCallError::CallerDisposed);
                    }
                }
                _ = async {
                    provider_cancel.cancelled().await;
                    if reloading.get() {
                        reloaded_provider.set(true);
                        std::future::pending::<()>().await;
                    }
                }, if honor_provider_cancel => {
                    if is_host_provider && committed.get() {
                        honor_provider_cancel = false;
                    } else {
                        return Err(ServiceCallError::Unavailable);
                    }
                }
                result = &mut call_fut => break result?,
            }
        };
        let result = match result {
            (true, value) => value,
            (false, raised) => {
                return Err(super::service_error::settle_error(self.lua(), name, method, &errors, raised));
            }
        };
        let caller_committed = committed.get() && !definition.spec.registration;
        let host_committed = is_host_provider && committed.get();
        let cancelled = if cancel.is_cancelled() && !committed.get() {
            Some(ServiceCallError::Cancelled)
        } else if caller_cancel.is_cancelled() && !caller_committed {
            Some(ServiceCallError::CallerDisposed)
        } else if provider_cancel.is_cancelled() && !reloading.get() && !reloaded_provider.get() && !host_committed {
            Some(ServiceCallError::Unavailable)
        } else {
            None
        };
        if let Some(err) = cancelled {
            self.release_undelivered_registration(name, definition.spec.registration, result).await;
            drop(pending);
            return Err(err);
        }
        let mut pending = pending;
        let result = if definition.spec.registration {
            let pending = pending.take().expect("registration call always reserves pending registration");
            let held = self.hold_registration(pending, name, result).await?;
            lifetime_guard.0 = None;
            if let Some((id, token)) = &lifetime {
                self.st().callback_lifetimes.insert(id.clone(), token.clone());
            }
            definition.response.validate(&json!({"value": held})).map_err(ServiceCallError::Result)?;
            held
        } else {
            let (json, _) =
                validate_service_result(self.lua(), result, &definition.response, &definition.spec.result, false)
                    .map_err(ServiceCallError::Result)?;
            json
        };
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
            .contract
            .methods
            .get(method)
            .filter(|spec| spec.remote() && implemented(entry, method))
            .cloned()
    }

    /// Whether the active provider for `service` declares and implements the named contract `capability`.
    pub fn service_has_capability(&self, service: &str, capability: &str) -> bool {
        let state = self.st();
        let Some(entry) = state.live_service(service) else { return false };
        let Some(cap) = entry.contract.capabilities.get(capability) else { return false };
        implemented(entry, &cap.method)
    }

    /// Return the first capability required by `service.method` that the active provider does not
    /// implement, or `None` when all required capabilities are satisfied (or the method requires none).
    pub fn method_missing_capability(&self, service: &str, method: &str) -> Option<String> {
        let state = self.st();
        let entry = state.live_service(service)?;
        let spec = entry.contract.methods.get(method)?;
        for cap_name in &spec.requires_capabilities {
            let ok = entry.contract.capabilities.get(cap_name).is_some_and(|cap| implemented(entry, &cap.method));
            if !ok {
                return Some(cap_name.clone());
            }
        }
        None
    }

    /// Evaluate whether `service` satisfies a web panel's RPC service requirement: required methods
    /// must be implemented and exported to RPC (`expose = "both"`), while
    /// `requires_capabilities` and explicit `capabilities` verify implementation presence.
    pub fn check_service_requirement_for_rpc(
        &self,
        service: &str,
        methods: &[String],
        capabilities: &[String],
    ) -> Result<(), String> {
        self.check_service_requirement_inner(service, methods, capabilities, true, None)
    }

    /// Variant of [`Self::check_service_requirement_for_rpc`] that also checks per-caller
    /// [`CallerAccess`] authorization (such as peer allowlists) when `caller` is `Some(ctx_id)`.
    pub fn check_service_requirement_for_rpc_caller(
        &self,
        service: &str,
        methods: &[String],
        capabilities: &[String],
        caller: Option<u64>,
    ) -> Result<(), String> {
        self.check_service_requirement_inner(service, methods, capabilities, true, caller)
    }

    /// Resolve a Lua service caller value (numeric `ctx_id` or Cordis `Context`) to its numeric `ctx_id`.
    pub fn resolve_lua_caller_id(&self, caller: &Value) -> Option<u64> {
        match caller {
            Value::Integer(id) => u64::try_from(*id).ok(),
            Value::Number(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
            Value::Table(_) => {
                let booted = self.lua().named_registry_value::<mlua::Table>("mare.cordis_boot").ok()?;
                let f: Function = booted.get("caller_id").ok()?;
                f.call::<Option<u64>>(caller.clone()).ok().flatten()
            }
            _ => None,
        }
    }

    /// Evaluate whether `service` is currently live on this kernel and implements every required
    /// method and contract capability. Returns `Ok(())` when satisfied, or a human-readable
    /// diagnostic reason otherwise.
    #[cfg(test)]
    pub fn check_service_requirement(
        &self,
        service: &str,
        methods: &[String],
        capabilities: &[String],
    ) -> Result<(), String> {
        self.check_service_requirement_inner(service, methods, capabilities, false, None)
    }

    fn check_service_requirement_inner(
        &self,
        service: &str,
        methods: &[String],
        capabilities: &[String],
        rpc_only: bool,
        caller: Option<u64>,
    ) -> Result<(), String> {
        let mut pending_access_checks: Vec<(&str, &'static str)> = Vec::new();
        let caller_access = {
            let state = self.st();
            let caller_access =
                if rpc_only { caller.and_then(|id| state.caller_access.get(&id).cloned()) } else { None };
            let Some(entry) = state.live_service(service) else {
                drop(state);
                if methods.is_empty() && capabilities.is_empty() && self.cordis_service(service).is_some() {
                    return Ok(());
                }
                return Err(format!("missing required service '{service}'"));
            };
            for method in methods {
                let Some(spec) = entry.contract.methods.get(method) else {
                    return Err(format!("service '{service}' missing required method '{method}'"));
                };
                if !implemented(entry, method) {
                    return Err(format!("service '{service}' missing required method '{method}'"));
                }
                if rpc_only {
                    if !spec.remote() {
                        return Err(format!("service '{service}' method '{method}' is not exported to RPC"));
                    }
                    if caller_access.is_some() {
                        pending_access_checks.push((method.as_str(), spec.access_name()));
                    }
                }
                for cap_name in &spec.requires_capabilities {
                    let ok =
                        entry.contract.capabilities.get(cap_name).is_some_and(|cap| implemented(entry, &cap.method));
                    if !ok {
                        return Err(format!(
                            "service '{service}' method '{method}' missing required capability '{cap_name}'"
                        ));
                    }
                }
            }
            for capability in capabilities {
                let ok = entry.contract.capabilities.get(capability).is_some_and(|cap| implemented(entry, &cap.method));
                if !ok {
                    return Err(format!("service '{service}' missing required capability '{capability}'"));
                }
            }
            caller_access
        };

        if let Some(access) = caller_access {
            for (method, spec_access) in pending_access_checks {
                if !(access.allows)(service, method, spec_access) {
                    if access.is_peer {
                        return Err(format!("service '{service}' method '{method}' is not allowed for peer caller"));
                    }
                    return Err(format!("service '{service}' method '{method}' is not allowed for caller"));
                }
            }
        }
        Ok(())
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

    /// Whether `caller` is permitted to address sessions by filesystem path (owners only; never peers).
    pub fn allows_session_path(&self, caller: Option<u64>) -> bool {
        let Some(caller_id) = caller else {
            return true;
        };
        let access = self.st().caller_access.get(&caller_id).cloned();
        match access {
            None => true,
            Some(access) => (access.allows_session_path)(),
        }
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
                Some(entry) => match entry.contract.methods.get(method) {
                    Some(spec) => (spec.remote(), spec.access_name().to_owned()),
                    None => return false,
                },
                None => return true,
            };
            (access, remote, spec_access)
        };
        !remote || (access.allows)(name, method, &spec_access)
    }

    /// Check `value` against the result contract of `name.method` without calling anything, so
    /// a provider can validate a result before it commits a change.
    pub fn validate_result(&self, name: &str, method: &str, value: Value) -> Result<(), String> {
        let exports = {
            let state = self.st();
            let entry =
                state.live_service(name).ok_or_else(|| format!("unavailable: service `{name}` has no provider"))?;
            let exports = entry
                .exports
                .as_ref()
                .filter(|exports| exports.contract.methods.contains_key(method))
                .ok_or_else(|| format!("method_not_found: `{name}.{method}` declares no result"))?;
            Rc::clone(exports)
        };
        let definition = exports
            .method(self.lua(), method)
            .map_err(|e| format!("invalid_result: {name}.{method}: {e}"))?
            .ok_or_else(|| format!("method_not_found: `{name}.{method}` declares no result"))?;
        validate_service_result(
            self.lua(),
            value,
            &definition.response,
            &definition.spec.result,
            definition.spec.history_result,
        )
        .map(|_| ())
        .map_err(|e| format!("invalid_result: {name}.{method}: {e}"))
    }
}
