//! One JSON bridge to the kernel service exports. No provider names belong here.
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct Registration {
    /// the provision's disposer ([`mare_kernel::release_disposer`])
    remove: mlua::Value,
    cancel: CancellationToken,
    /// the service name (an explicit replacement on the cordis tree withdraws this connection's own)
    name: String,
}

/// A service error on the wire (SPEC 5.8.1): the number follows from the code, `data.code` is
/// the code a Lua caller sees, `data.data` the code's additional data.
pub(super) fn error(error: mare_kernel::ServiceCallError) -> proto::RpcError {
    let wire = proto::RpcError::coded(error.code(), error.public_message());
    match error.data() {
        Some(data) => wire.with_data(data.clone()),
        None => wire,
    }
}

fn failure(kind: &str, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::coded(kind, message)
}

pub(super) async fn withdraw_all(conn: &Rc<Conn>) {
    let entries = std::mem::take(&mut *conn.service_registrations.borrow_mut());
    for registration in entries.values() {
        registration.cancel.cancel();
    }
    for (_, registration) in entries {
        if let Err(error) = mare_kernel::release_disposer(conn.host.lua(), registration.remove).await {
            tracing::warn!("RPC service cleanup: {error}");
        }
    }
}

/// A contract method is callable by the primary connection. A peer may call it only when the
/// contract says `access = "peer"` and the session grants the operation name; `primary`
/// methods are never grantable by pattern.
fn allowed(conn: &Conn, service: &str, method: &str, access: &str) -> bool {
    if conn.is_owner() {
        return true;
    }
    if access != "peer" {
        return false;
    }
    let op = format!("{service}.{method}");
    super::access::PEER_DEFAULT_OPERATIONS.contains(&op.as_str()) || conn.granted(&op)
}

/// May this connection perform contract operation `service.method` (directly or through an
/// entry point that performs it, such as `options.set`)?
pub(super) fn permits(conn: &Conn, service: &str, method: &str) -> bool {
    conn.is_owner()
        || conn
            .host
            .kernel
            .service_method(service, method)
            .is_some_and(|spec| allowed(conn, service, method, spec.access_name()))
}

/// This connection's grant, for work it starts indirectly.
pub(super) fn grant(conn: &Rc<Conn>) -> mare_shared::authority::Grant {
    let conn = Rc::downgrade(conn);
    Rc::new(move |service, method, access| conn.upgrade().is_some_and(|conn| allowed(&conn, service, method, access)))
}

/// The remote operations this connection may call, as `service.method` names.
pub(super) fn operations(conn: &Conn) -> Vec<String> {
    let mut names = vec![];
    for service in conn.host.kernel.service_exports() {
        let name = service["name"].as_str().unwrap_or_default();
        for (method, spec) in service["methods"].as_object().into_iter().flatten() {
            if allowed(conn, name, method, spec["access"].as_str().unwrap_or_default()) {
                names.push(format!("{name}.{method}"));
            }
        }
    }
    names
}

async fn invoke_export_on(
    target: &Arc<Host>,
    conn: &Rc<Conn>,
    service: &str,
    method: &str,
    arguments: J,
    confined: bool,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<J, mare_kernel::ServiceCallError> {
    let reader = super::tree_hooks::connection_ctx(conn);
    if !confined {
        return target.kernel.call_service_export(conn.ctx_id, reader, service, method, arguments, cancel).await;
    }
    let lua = target.lua();
    let host = target.clone();
    let ctx_id = conn.ctx_id;
    let service = service.to_owned();
    let method = method.to_owned();
    let slot: Rc<std::cell::RefCell<Option<Result<J, mare_kernel::ServiceCallError>>>> =
        Rc::new(std::cell::RefCell::new(None));
    let slot_write = slot.clone();
    let call_fn = lua
        .create_async_function(move |_, ()| {
            let host = host.clone();
            let reader = reader.clone();
            let service = service.clone();
            let method = method.clone();
            let arguments = arguments.clone();
            let cancel = cancel.clone();
            let slot_write = slot_write.clone();
            async move {
                let res = host.kernel.call_service_export(ctx_id, reader, &service, &method, arguments, cancel).await;
                *slot_write.borrow_mut() = Some(res);
                Ok(())
            }
        })
        .map_err(mare_kernel::ServiceCallError::from)?;
    mare_binding::exec_ctx::run_host_query(lua, &target.cwd, call_fn, mlua::MultiValue::new())
        .await
        .map_err(mare_kernel::ServiceCallError::from)?;
    slot.borrow_mut().take().unwrap_or_else(|| Err(mare_kernel::ServiceCallError::Cancelled))
}

async fn invoke_export(
    conn: &Rc<Conn>,
    service: &str,
    method: &str,
    arguments: J,
    confined: bool,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<J, mare_kernel::ServiceCallError> {
    invoke_export_on(&conn.host, conn, service, method, arguments, confined, cancel).await
}

/// Call one contract method for a JSON caller. Both `service.method` and `services.call`
/// arrive here, so they share access, addressing, validation and errors.
pub(super) async fn call(conn: &Rc<Conn>, service: &str, method: &str, mut arguments: J) -> Result<J, proto::RpcError> {
    let invalid = |message: &str| failure("invalid_arguments", message);
    let spec = conn
        .host
        .kernel
        .service_method(service, method)
        .ok_or_else(|| failure("method_not_found", format!("unknown method `{service}.{method}`")))?;
    if !allowed(conn, service, method, spec.access_name()) {
        return Err(failure("denied", format!("`{service}.{method}` is not allowed on this connection")));
    }
    if service == "hooks" && method == "subscribe" {
        let obj = arguments.as_object().ok_or_else(|| invalid("arguments must be an object"))?;
        let scope = obj
            .get("scope")
            .map(|v| {
                v.as_str()
                    .and_then(|s| match s {
                        "all" => Some(proto::RegistrationScopeKind::All),
                        "session" => Some(proto::RegistrationScopeKind::Session),
                        _ => None,
                    })
                    .ok_or_else(|| invalid("scope must be `all` or `session`"))
            })
            .transpose()?;
        let session_id = match obj.get("session_id") {
            Some(v) => Some(v.as_str().ok_or_else(|| invalid("session_id must be a string"))?.to_owned()),
            None => None,
        };
        validate_registration_scope(conn, scope, session_id.as_deref()).await?;
    }
    let object = arguments.as_object_mut().ok_or_else(|| invalid("arguments must be an object"))?;
    match spec.scope {
        mare_kernel::contracts::Scope::Host => {
            let cancel = if service == "session" && matches!(method, "create" | "load" | "fork" | "close" | "rewind") {
                let req = request_cancel();
                if req.is_cancelled() {
                    return Err(error(mare_kernel::ServiceCallError::Cancelled));
                }
                // Committed session switches cannot roll back once started; report the committed outcome (M8-CG #1).
                tokio_util::sync::CancellationToken::new()
            } else {
                request_cancel()
            };
            let value = invoke_export(conn, service, method, arguments, spec.confined, cancel).await.map_err(error)?;
            if service == "fs" && method == "write" {
                conn.watch_wake.notify_waiters();
            }
            Ok(value)
        }
        mare_kernel::contracts::Scope::Workspace => {
            let cwd =
                object.remove("cwd").as_ref().and_then(J::as_str).ok_or_else(|| invalid("cwd is required"))?.to_owned();
            let target = resolve_workspace_host(conn, &cwd)?;
            let value = invoke_export_on(target, conn, service, method, arguments, spec.confined, request_cancel())
                .await
                .map_err(error)?;
            if service == "fs" && method == "write" {
                conn.watch_wake.notify_waiters();
            }
            Ok(value)
        }
        mare_kernel::contracts::Scope::Session => {
            // There is no current session on the wire: the caller names it. The call is bound to
            // that session instance `(id, session_epoch)` and cancelled/rejected if it switches.
            let named = object
                .remove("session_id")
                .as_ref()
                .and_then(J::as_str)
                .ok_or_else(|| invalid("session_id is required"))?
                .to_owned();
            let instance = require_session_target(conn, &named, None).await?;
            let before = (instance.id, instance.session_epoch);
            let session_cancel = conn.host.session_cancel_token();
            let call = invoke_export(conn, service, method, arguments, spec.confined, request_cancel());
            let value = match mare_shared::cancel::OrCancelExt::or_cancel(
                CALL_SESSION.scope(named.clone(), call),
                &session_cancel,
            )
            .await
            {
                Ok(res) => res.map_err(error),
                Err(_) => Err(failure("cancelled", format!("`{service}.{method}` cancelled"))),
            }?;
            let after = open_session(conn).await;
            if after.as_ref() != Some(&before) {
                return Err(failure(
                    "stale_session",
                    format!("session `{named}` changed while `{service}.{method}` ran"),
                ));
            }
            Ok(value)
        }
    }
}

tokio::task_local! {
    /// The session a session-scoped call is bound to; reverse callbacks carry it.
    static CALL_SESSION: String;
}

/// The current session instance: its id and in-memory `session_epoch` (rotates on every
/// session create, load, or switch).
pub(super) async fn open_session(conn: &Conn) -> Option<(String, String)> {
    let identity = SessionIdentity::current(&conn.host).await?;
    Some((identity.id, identity.session_epoch))
}
pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, proto::RpcError> {
    let invalid = |message: String| failure("invalid_arguments", message);
    match method {
        methods::SERVICES_LIST => {
            let _: proto::EmptyParams = super::params(params).map_err(invalid)?;
            let mut list = vec![];
            for mut service in conn.host.kernel.service_exports() {
                let name = service["name"].as_str().unwrap_or_default().to_owned();
                if let Some(methods) = service["methods"].as_object_mut() {
                    methods.retain(|method, spec| {
                        allowed(conn, &name, method, spec["access"].as_str().unwrap_or_default())
                    });
                    if !methods.is_empty() {
                        list.push(service);
                    }
                }
            }
            Ok(json!(list))
        }
        methods::SERVICES_CALL => {
            let request: proto::services::CallParams = params_req(params).map_err(invalid)?;
            call(conn, &request.service, &request.method, request.arguments).await
        }
        methods::SERVICES_REGISTER => {
            let definition: proto::services::RegisterParams = params_req(params).map_err(invalid)?;
            validate_registration_scope(conn, definition.scope, definition.session_id.as_deref()).await?;
            register(conn, definition).await.map_err(|error| invalid(error.to_string()))
        }
        methods::SERVICES_UNREGISTER => {
            let request: proto::services::UnregisterParams = params_req(params).map_err(invalid)?;
            let registration = conn.service_registrations.borrow_mut().remove(&request.id);
            let removed = if let Some(registration) = registration {
                registration.cancel.cancel();
                mare_kernel::release_disposer(conn.host.lua(), registration.remove).await.map_err(|error| {
                    // the original stays in the log (SPEC 5.8.1)
                    tracing::warn!("services.unregister: {error}");
                    failure("internal", "services.unregister failed (details are in the log)")
                })?;
                true
            } else {
                false
            };
            Ok(json!({"removed":removed}))
        }
        methods::REGISTRATIONS_RELEASE => {
            let request: proto::services::ReleaseParams = params_req(params).map_err(invalid)?;
            // `removed`: this caller's registration existed (and is withdrawn now), CK-2 §14.x
            let removed =
                conn.host.kernel.release_registration(conn.ctx_id, &request.registration_id).await.map_err(error)?;
            Ok(serde_json::to_value(proto::services::ReleaseResult { removed }).unwrap_or_else(|_| json!({})))
        }
        _ => Err(failure("method_not_found", "unknown service operation")),
    }
}

#[derive(Clone)]
struct RemoteMethod {
    connection: std::rc::Weak<Conn>,
    registration: String,
    service: String,
    method: String,
    arguments: mare_shared::schema::Schema,
    /// the parameters' JSON Schema: a Lua caller's empty tables take its shape
    params: J,
    response: mare_shared::schema::Schema,
    cancel: CancellationToken,
    /// session-scoped: every callback names the session it acts on
    session_scoped: bool,
}

impl RemoteMethod {
    async fn invoke(&self, lua: &mlua::Lua, caller: Value, mut arguments: J) -> mlua::Result<Value> {
        use mare_kernel::ServiceCallError as E;
        // the arguments were converted from Lua here (a Lua caller's, or JSON a caller sent and
        // the kernel checked before it became Lua): the encoding sent follows the schema
        mare_shared::schema::shape_empty(&mut arguments, &self.params);
        self.arguments.validate(&arguments).map_err(|error| mlua::Error::external(E::Arguments(error)))?;
        let connection = self.connection.upgrade().ok_or_else(|| mlua::Error::external(E::CallbackDisconnected))?;
        connection.host.kernel.check_service_scope(true).map_err(mlua::Error::external)?;
        // the caller's owner record, by id (rpc.lua's RpcService:provide; nil: the host)
        let owner = match &caller {
            Value::Nil => None,
            Value::Integer(owner) => Some(*owner as u64),
            _ => return Err(mlua::Error::external(E::CallerDisposed)),
        };
        let (caller_id, caller_cancel) = match owner {
            Some(owner) => {
                let (id, cancel) = connection.host.kernel.service_caller(owner).map_err(mlua::Error::external)?;
                (Some(id.to_string()), cancel)
            }
            None => (None, CancellationToken::new()),
        };
        if self.cancel.is_cancelled() || !connection.caps.borrow().services {
            return Err(mlua::Error::external(E::Unavailable));
        }
        // bound by an RPC entry, else (a Lua caller) the session current at the call
        let session_id = match CALL_SESSION.try_with(Clone::clone) {
            Ok(id) => Some(id),
            Err(_) if self.session_scoped => match open_session(&connection).await {
                Some((id, _)) => Some(id),
                // a session method acts on one session: without one to bind, it is not called
                None => {
                    return Err(mlua::Error::external(E::coded(
                        "unknown_session",
                        format!("{}.{} needs an open session to bind", self.service, self.method),
                    )));
                }
            },
            Err(_) => None,
        };
        let params = serde_json::to_value(proto::services::CallbackParams {
            registration_id: self.registration.clone(),
            service: self.service.clone(),
            method: self.method.clone(),
            arguments,
            caller_id,
            session_id,
        })
        .map_err(mlua::Error::external)?;
        let value = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(mlua::Error::external(E::Unavailable)),
            _ = caller_cancel.cancelled() => return Err(mlua::Error::external(E::CallerDisposed)),
            value = connection.call_result(methods::SERVICE_CALL, params, Some(connection.timeout.get())) => value.map_err(mlua::Error::external)?,
        };
        if caller_cancel.is_cancelled() {
            return Err(mlua::Error::external(E::CallerDisposed));
        }
        if self.cancel.is_cancelled() || !connection.caps.borrow().services {
            return Err(mlua::Error::external(E::Unavailable));
        }
        self.response.validate(&json!({"value":value})).map_err(|error| mlua::Error::external(E::Result(error)))?;
        mare_shared::lua::json_to_lua_lossless(lua, &value)
    }
}

/// One remote method as the kernel sees it: its contract entry and its positional mapping.
struct RemoteSpec {
    session_scoped: bool,
    params: J,
    result: J,
    order: Vec<String>,
    rest: bool,
    entry: Option<Table>,
}

/// The wire form of a method: the declared contract's entry when the service already has a
/// contract (the remote implements that interface), else the registrant's own declaration.
fn remote_spec(
    lua: &mlua::Lua,
    declared: Option<&mare_kernel::ServiceContract>,
    service: &str,
    name: &str,
    spec: &proto::services::MethodSpec,
) -> mlua::Result<RemoteSpec> {
    let invalid = |message: String| mlua::Error::runtime(message);
    let size = |value: &Option<J>| {
        value.as_ref().is_some_and(|value| value.to_string().len() > mare_kernel::SERVICE_SCHEMA_MAX_BYTES)
    };
    if size(&spec.parameters) || size(&spec.result) {
        return Err(invalid("service schema exceeds 64 KiB".into()));
    }
    if !mare_kernel::contracts::method_name(name) {
        return Err(invalid(format!("invalid service method `{name}`")));
    }
    if let Some(contract) = declared {
        let method = contract
            .methods
            .get(name)
            .ok_or_else(|| invalid(format!("`{service}.{name}` is not a method of the declared contract")))?;
        let same = |given: &Option<J>, declared: &J| -> mlua::Result<bool> {
            match given {
                Some(given) => mare_shared::schema::try_json_equal(given, declared).map_err(mlua::Error::runtime),
                None => Ok(true),
            }
        };
        let order_matches = spec.param_order.is_empty() || spec.param_order == method.order;
        // expose, access and scope belong to the declared contract: given, they must repeat it
        let named = |given: &Option<String>, declared: &str| given.as_deref().is_none_or(|given| given == declared);
        let model_matches = named(&spec.expose, method.expose_name())
            && named(&spec.access, method.access_name())
            && named(&spec.scope, method.scope_name());
        if !same(&spec.parameters, &method.params)?
            || !same(&spec.result, &method.result)?
            || !order_matches
            || !model_matches
        {
            return Err(invalid(format!(
                "`{service}.{name}` differs from the declared contract (omit parameters, result, param_order, expose, access and scope, or repeat them exactly)"
            )));
        }
        return Ok(RemoteSpec {
            session_scoped: method.scope == mare_kernel::contracts::Scope::Session,
            params: method.params.clone(),
            result: method.result.clone(),
            order: method.order.clone(),
            rest: method.rest,
            entry: None,
        });
    }
    let parameters =
        spec.parameters.clone().ok_or_else(|| invalid("parameters are required for a new service".into()))?;
    let result = spec.result.clone().ok_or_else(|| invalid("result is required for a new service".into()))?;
    if spec.param_order.len() > 64 {
        return Err(invalid("invalid service method".into()));
    }
    // Parameters the order does not place travel in the trailing opts table.
    let properties = parameters.get("properties").and_then(J::as_object);
    let rest = !(properties.is_none_or(|properties| properties.keys().all(|key| spec.param_order.contains(key)))
        && parameters.get("additionalProperties") == Some(&J::Bool(false)));
    let mut order = spec.param_order.clone();
    if rest {
        order.push(mare_kernel::contracts::REST.into());
    }
    let entry = lua.create_table()?;
    let doc =
        if spec.doc.is_empty() { format!("{service}.{name}, provided by an RPC connection") } else { spec.doc.clone() };
    entry.set("doc", doc)?;
    entry.set("params", mare_shared::lua::json_to_lua_lossless(lua, &parameters)?)?;
    entry.set("result", mare_shared::lua::json_to_lua_lossless(lua, &result)?)?;
    entry.set("order", lua.create_sequence_from(order)?)?;
    // the contract model's own fields and defaults (parsed and checked by the kernel like any
    // contract): access primary, scope host; a registration is exposed to both by default
    entry.set("expose", spec.expose.as_deref().unwrap_or("both"))?;
    if let Some(access) = &spec.access {
        entry.set("access", access.as_str())?;
    }
    if let Some(scope) = &spec.scope {
        entry.set("scope", scope.as_str())?;
    }
    entry.set("optional", spec.optional)?;
    Ok(RemoteSpec {
        session_scoped: spec.scope.as_deref() == Some("session"),
        params: parameters,
        result,
        order: spec.param_order.clone(),
        rest,
        entry: Some(entry),
    })
}

/// Can a remote connection provide the whole of an existing contract? Every method needs a
/// wire form; provider plumbing (spi) and registering methods cannot cross the wire yet
/// (registration handles arrive with the unified registration model, API5).
fn remotely_implementable(service: &str, contract: &mare_kernel::ServiceContract) -> Result<(), String> {
    use mare_kernel::contracts::Expose;
    if !contract.full {
        return Err(format!("`{service}` has no wire contract yet; it cannot be provided over RPC"));
    }
    // the reasons in order of what blocks most: plumbing, registrations, then missing wire forms
    type Blocks = fn(&mare_kernel::contracts::MethodSpec) -> bool;
    let blockers: [(&str, Blocks); 3] = [
        ("is provider plumbing (spi)", |spec| spec.expose == Expose::Spi),
        ("returns a registration, which cannot cross the wire before the unified registration model", |spec| {
            spec.registration
        }),
        ("has no wire form", |spec| !spec.typed || !spec.callbacks.is_empty()),
    ];
    for (reason, blocks) in blockers {
        if let Some((method, _)) = contract.methods.iter().find(|(_, spec)| blocks(spec)) {
            return Err(format!("`{service}` cannot be provided over RPC: `{method}` {reason}"));
        }
    }
    Ok(())
}

/// A JSON caller's service becomes an ordinary provider: of the declared contract when the
/// service has one, else of the contract it declares. The kernel derives its JSON adapter like
/// any other; Lua callers reach it positionally. Running outside local confinement is a
/// property of this backend, not of the contract.
async fn register(conn: &Rc<Conn>, definition: proto::services::RegisterParams) -> mlua::Result<J> {
    let invalid = mlua::Error::runtime;
    if !conn.caps.borrow().services {
        return Err(invalid("services callback capability is required"));
    }
    if !mare_kernel::contracts::service_name(&definition.name)
        || definition.methods.is_empty()
        || definition.methods.len() > 64
    {
        return Err(invalid("invalid service name or method count"));
    }
    if !conn.granted(&format!("service-register:{}", definition.name)) {
        return Err(invalid("service registration is not allowed on this connection"));
    }
    if conn.service_registrations.borrow().len() >= 64 {
        return Err(invalid("service registration limit exceeded"));
    }
    if conn.host.kernel.service(&definition.name).is_some() && !definition.replace {
        return Err(invalid("service already has a provider; replacement must be explicit"));
    }
    // the cordis tree has one slot per service (SPEC 3.2): an explicit replacement withdraws this
    // connection's own earlier provision once the new definition has passed the kernel's admission
    // (dry-run below: a refused replacement leaves the old one serving); another owner's provision
    // stays and the provide is refused (already_provided)
    let own: Vec<String> = if definition.replace {
        conn.service_registrations
            .borrow()
            .iter()
            .filter(|(_, registration)| registration.name == definition.name)
            .map(|(id, _)| id.clone())
            .collect()
    } else {
        vec![]
    };
    // the replaced provision's runtime contract goes with it: the new one is held to a declared
    // contract only
    let declared = if own.is_empty() {
        conn.host.kernel.declared_contract(&definition.name)
    } else {
        conn.host.kernel.static_contract(&definition.name)
    };
    if let Some(contract) = &declared {
        remotely_implementable(&definition.name, contract).map_err(mlua::Error::runtime)?;
    }
    let lua = conn.host.lua();
    let implementation = lua.create_table()?;
    let methods = lua.create_table()?;
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("service-{}-{n}", conn.ctx_id);
    let cancel = CancellationToken::new();
    for (name, spec) in &definition.methods {
        let wire = remote_spec(lua, declared.as_ref(), &definition.name, name, spec)?;
        let arguments =
            mare_shared::schema::Schema::compile_contract(wire.params.clone()).map_err(mlua::Error::runtime)?;
        let response =
            mare_shared::schema::Schema::compile_contract(mare_kernel::contracts::result_wrapper(&wire.result))
                .map_err(mlua::Error::runtime)?;
        let remote = RemoteMethod {
            connection: Rc::downgrade(conn),
            registration: id.clone(),
            service: definition.name.clone(),
            method: name.clone(),
            arguments,
            params: wire.params.clone(),
            response,
            cancel: cancel.clone(),
            session_scoped: wire.session_scoped,
        };
        let (positional, rest) = (wire.order.clone(), wire.rest);
        implementation.set(
            name.as_str(),
            lua.create_async_function(move |lua, (_implementation, caller, args): (Value, Value, MultiValue)| {
                let remote = remote.clone();
                let order = positional.clone();
                async move {
                    if args.len() > order.len() + usize::from(rest) {
                        return Err(mlua::Error::runtime("too many positional service arguments"));
                    }
                    let mut object = serde_json::Map::new();
                    for (index, value) in args.into_iter().enumerate() {
                        if value.is_nil() {
                            continue;
                        }
                        match order.get(index) {
                            Some(key) => {
                                object.insert(key.clone(), mare_shared::lua::strict_lua_to_json(&lua, value)?);
                            }
                            None => match mare_shared::lua::strict_lua_to_json(&lua, value)? {
                                // each parameter maps once: opts never overrides a positional one
                                J::Object(options) => {
                                    for (key, value) in options {
                                        if order.contains(&key) || object.contains_key(&key) {
                                            return Err(mlua::Error::runtime(format!(
                                                "service option `{key}` is also a positional parameter"
                                            )));
                                        }
                                        object.insert(key, value);
                                    }
                                }
                                _ => return Err(mlua::Error::runtime("service options must be a table")),
                            },
                        }
                    }
                    remote.invoke(&lua, caller, J::Object(object)).await
                }
            })?,
        )?;
        if let Some(entry) = wire.entry {
            methods.set(name.as_str(), entry)?;
        }
    }
    let options = lua.create_table()?;
    if declared.is_none() {
        let contract = lua.create_table()?;
        contract.set("methods", methods)?;
        options.set("contract", contract)?;
    }
    options.set("unconfined", true)?;
    // the kernel's admission, dry-run before anything is withdrawn (the one set of checks: a
    // declared contract's required methods, schemas, `expose`): a replacement it refuses leaves the
    // old provider serving
    conn.host.kernel.check_admission(
        conn.ctx_id,
        &definition.name,
        &mlua::Value::Table(implementation.clone()),
        Some(options.clone()),
        !own.is_empty(),
    )?;
    for id in own {
        let registration = conn.service_registrations.borrow_mut().remove(&id);
        if let Some(registration) = registration {
            registration.cancel.cancel();
            mare_kernel::release_disposer(conn.host.lua(), registration.remove).await?;
        }
    }
    // the cordis tree: provided from the connection's fiber through the contracts host plugin
    let remove =
        super::tree_hooks::provide(conn, &definition.name, mlua::Value::Table(implementation), options).await?;
    conn.service_registrations
        .borrow_mut()
        .insert(id.clone(), Registration { remove, cancel, name: definition.name.clone() });
    Ok(json!({"id":id,"name":definition.name}))
}

/// How this connection answers contract callbacks: `callback.call` reverse requests carrying
/// `{registration_id, callback, session_id?, turn_id?, call_id?, arguments}` under the connection's
/// callback timeout (`Codex` app-server `external_auth.rs:42-68` / `dsh` `connection.ts:90-100`).
struct ConnCallbacks(std::rc::Weak<Conn>);

impl mare_kernel::CallbackChannel for ConnCallbacks {
    fn call(
        &self,
        registration_id: String,
        callback: String,
        call_id: Option<String>,
        arguments: J,
        update: Option<mpsc::Sender<J>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<J, mare_kernel::ServiceCallError>>>> {
        let conn = self.0.clone();
        Box::pin(async move {
            let Some(conn) = conn.upgrade() else {
                return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
            };
            if !conn.caps.borrow().callbacks {
                return Err(mare_kernel::ServiceCallError::coded(
                    "unsupported",
                    "this connection no longer answers callback.call",
                ));
            }
            let session_id = match CALL_SESSION.try_with(Clone::clone) {
                Ok(id) => Some(id),
                Err(_) => {
                    let conn_session = conn.session_id.borrow().clone();
                    match conn_session {
                        Some(id) => Some(id),
                        None => open_session(&conn).await.map(|(id, _)| id),
                    }
                }
            };
            let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id,
                callback,
                session_id,
                turn_id,
                call_id,
                arguments,
            })
            .map_err(|error| mare_kernel::ServiceCallError::Result(error.to_string()))?;
            conn.call_result_with_updates(methods::CALLBACK_CALL, params, Some(conn.timeout.get()), update).await
        })
    }
}

/// Forward a `callback.update { id, partial }` client notification to the matching active
/// `callback.call` request (`Codex` `OutgoingMessageSender` pending request lookup by `RequestId`).
pub(super) fn handle_callback_update(conn: &Conn, params: proto::CallbackUpdateParams) {
    if conn.closed.get() || conn.shutdown.get() || conn.output_lost.get() || !conn.caps.borrow().callbacks {
        return;
    }
    let key = match &params.id {
        RequestId::String(s) => s.clone(),
        RequestId::Number(n) => n.to_string(),
    };
    let tx = {
        let pending = conn.pending.borrow();
        let Some(entry) = pending.get(&key) else {
            return;
        };
        if entry.method != methods::CALLBACK_CALL {
            return;
        }
        let Some(tx) = entry.update_tx.as_ref() else {
            return;
        };
        tx.clone()
    };
    if let Err(err) = tx.try_send(params.partial) {
        tracing::debug!("rpc: dropping callback.update for {key}: {err}");
    }
}

pub(super) fn callback_channel(conn: &Rc<Conn>) -> Rc<dyn mare_kernel::CallbackChannel> {
    Rc::new(ConnCallbacks(Rc::downgrade(conn)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_provider_refuses_typed_methods_with_lua_callbacks() {
        let lua = mlua::Lua::new();
        for extra in
            ["callbacks = { sink = 'fun()' }, order = { '...' }", "lua = { sink = 'fun()' }, order = { 'sink' }"]
        {
            let declaration: Value = lua
                .load(format!(
                    "return {{ probe = {{ methods = {{ call = {{ params = {{type = 'object', properties = {{}}, \
                     additionalProperties = false}}, {extra} }} }} }} }}"
                ))
                .eval()
                .unwrap();
            let contracts = mare_kernel::contracts::parse_contracts(&lua, declaration).unwrap();
            let contract = &contracts["probe"];
            assert!(contract.methods["call"].typed);
            let error = remotely_implementable("probe", contract).expect_err("Lua callbacks have no wire form");
            assert!(error.contains("call"), "{error}");
        }
    }
}
