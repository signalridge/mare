//! One JSON bridge to the kernel service exports. No provider names belong here.
use super::*;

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

/// A contract method is callable by the primary connection. A peer may call it when the
/// contract says `access = "peer_default"`, or when the contract says `access = "peer"` and the
/// session grants the exact operation name; `primary` methods are never grantable to peers.
fn allowed(conn: &Conn, service: &str, method: &str, access: &str) -> bool {
    if conn.is_owner() {
        return true;
    }
    match access {
        "peer_default" => true,
        "peer" => conn.granted(&format!("{service}.{method}")),
        _ => false,
    }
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

/// Call one contract method for a JSON caller.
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
        #[derive(serde::Deserialize)]
        struct HookSubscribeScope {
            #[serde(default)]
            scope: Option<proto::RegistrationScopeKind>,
            #[serde(default)]
            session_id: Option<String>,
        }
        let parsed: HookSubscribeScope =
            serde_json::from_value(arguments.clone()).map_err(|err| invalid(&err.to_string()))?;
        validate_registration_scope(conn, parsed.scope, parsed.session_id.as_deref()).await?;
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
            invoke_export(conn, service, method, arguments, spec.confined, cancel).await.map_err(error)
        }
        mare_kernel::contracts::Scope::Workspace => {
            let cwd =
                object.remove("cwd").as_ref().and_then(J::as_str).ok_or_else(|| invalid("cwd is required"))?.to_owned();
            let target = resolve_workspace_host(conn, &cwd)?;
            invoke_export_on(target, conn, service, method, arguments, spec.confined, request_cancel())
                .await
                .map_err(error)
        }
        mare_kernel::contracts::Scope::Session => {
            // There is no current session on the wire: the caller names it. The call is bound to
            // that session instance `(id, session_epoch)` and holds it: no switch starts until
            // the call ends, so it never acts on or reports another session.
            let named = object
                .remove("session_id")
                .as_ref()
                .and_then(J::as_str)
                .ok_or_else(|| invalid("session_id is required"))?
                .to_owned();
            if service == "agent" {
                if matches!(method, "prompt" | "continue") {
                    if conn.is_owner() && conn.host.kernel.service_method("agent", "cancel").is_none() {
                        return Err(failure("unsupported", "agent does not support turn-scoped cancellation"));
                    }
                    if conn.output_lost.get() {
                        return Err(proto::RpcError::core(proto::ErrorCode::Internal, "RPC output disconnected"));
                    }
                    if let Some(err) = mare_shared::cancel::or_cancel_both(
                        crate::headless::resume_error(&conn.host),
                        &request_cancel(),
                        Some(&conn.host.session_cancel_token()),
                    )
                    .await
                    .map_err(|_| failure("cancelled", "connection closed"))?
                    {
                        return Err(failure(
                            "unavailable",
                            format!("startup blocked: {err} — session.create or session.load can fix it"),
                        ));
                    }
                    if let Some(schema) = object.get("output_schema").filter(|s| !s.is_null()) {
                        mare_shared::schema::OutputSchema::compile(schema.clone())
                            .map_err(|e| anyhow::anyhow!("{e}"))
                            .and_then(|_| {
                                mare_shared::lua::json_to_lua_lossless(conn.host.lua(), schema)
                                    .map_err(|e| anyhow::anyhow!("{e}"))
                            })
                            .map_err(|e| invalid(&format!("invalid output_schema: {e}")))?;
                    }
                }
                if matches!(method, "prompt" | "steer" | "update_queued")
                    && let Some(J::Array(parts)) = object.get_mut("input")
                {
                    for part in parts.iter_mut() {
                        let Some(part_obj) = part.as_object_mut() else { continue };
                        if part_obj.get("type").and_then(J::as_str) == Some("image")
                            && part_obj.get("data").and_then(J::as_str).is_none_or(str::is_empty)
                            && let Some(path) = part_obj.get("path").and_then(J::as_str).map(str::to_owned)
                        {
                            if !conn.is_owner() {
                                return Err(invalid(
                                    "peer connections cannot attach image paths; pass inline base64 `data` instead",
                                ));
                            }
                            let encoded = super::dispatch::read_policy_image(conn, &path).await?;
                            part_obj.insert("mime".into(), J::String(encoded.mime.to_string()));
                            part_obj.insert("data".into(), J::String(encoded.data));
                            part_obj.remove("path");
                        }
                    }
                }
                if matches!(method, "prompt" | "steer") {
                    if !conn.is_owner() {
                        object.insert("source".into(), J::String("peer".into()));
                    } else if object.get("source").is_none_or(J::is_null) {
                        object.insert("source".into(), J::String("rpc".into()));
                    }
                }
            }
            let allow_poisoned = conn.host.kernel.allows_when_poisoned(service, method);
            let hold = SessionHold::take(conn, allow_poisoned)?;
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
            };
            let after = open_session(conn).await;
            drop(hold);
            let value = value?;
            if after.as_ref() != Some(&before) {
                return Err(failure(
                    "stale_session",
                    format!("session `{named}` changed while `{service}.{method}` ran"),
                ));
            }
            if service == "agent"
                && method == "cancel"
                && value.get("turn_id").and_then(J::as_str).is_some()
                && value.get("duplicate").and_then(J::as_bool) != Some(true)
            {
                conn.cancel_pending(Some(methods::APPROVAL_REQUEST), "turn cancelled");
                conn.cancel_pending(Some(methods::MCP_ELICITATION), "turn cancelled");
            }
            Ok(value)
        }
    }
}

/// A hold on the current session for one bound call; released however the call ends. There is
/// no unbound way through: without a session provider that can hold, the call is refused.
struct SessionHold(Option<Function>);
impl SessionHold {
    fn take(conn: &Conn, allow_poisoned: bool) -> Result<Self, proto::RpcError> {
        if allow_poisoned && mare_binding::exec_gate::poison_reason(conn.host.lua()).is_some() {
            return Ok(Self(None));
        }
        let unavailable = |why: String| failure("unavailable", why);
        let session = conn
            .host
            .service_table("session")
            .ok_or_else(|| unavailable("session-scoped calls need a session service".into()))?;
        let hold = session
            .get::<Function>("hold")
            .map_err(|_| unavailable("the session service cannot bind a call to its session (no `hold`)".into()))?;
        hold.call::<Function>(session)
            .map(|release| Self(Some(release)))
            .map_err(|e| failure("stale_session", e.to_string()))
    }
}
impl Drop for SessionHold {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.call::<()>(());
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

/// Live `(session_id, turn_id)` context attached to outbound `callback.call` requests.
pub(super) async fn callback_context(conn: &Conn) -> (Option<String>, Option<String>) {
    let session_id = open_session(conn).await.map(|(sid, _)| sid);
    let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
    (session_id, turn_id)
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
        methods::SERVICES_REGISTER => {
            let definition: proto::services::RegisterParams = params_req(params).map_err(invalid)?;
            validate_registration_scope(conn, definition.scope, definition.session_id.as_deref()).await?;
            register(conn, definition).await.map_err(|error| invalid(error.to_string()))
        }
        methods::REGISTRATIONS_RELEASE => {
            let request: proto::services::ReleaseParams = params_req(params).map_err(invalid)?;
            let _ =
                conn.host.kernel.release_registration(conn.ctx_id, &request.registration_id).await.map_err(error)?;
            Ok(serde_json::to_value(proto::services::ReleaseResult {}).unwrap_or_else(|_| json!({})))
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
    cancel: tokio_util::sync::CancellationToken,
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
        let (caller_id, caller_cancel) = match &caller {
            Value::Nil => (None, tokio_util::sync::CancellationToken::new()),
            Value::Integer(owner) => {
                let (id, cancel) =
                    connection.host.kernel.service_caller(*owner as u64).map_err(mlua::Error::external)?;
                (Some(id.to_string()), cancel)
            }
            _ => return Err(mlua::Error::external(E::CallerDisposed)),
        };
        if self.cancel.is_cancelled() || !connection.caps.borrow().callbacks {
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
        let turn_id = connection.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
        let params = serde_json::to_value(proto::CallbackCallParams {
            registration_id: self.registration.clone(),
            callback: self.method.clone(),
            session_id,
            turn_id,
            call_id: None,
            caller_id,
            arguments,
        })
        .map_err(mlua::Error::external)?;
        let value = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(mlua::Error::external(E::Unavailable)),
            _ = caller_cancel.cancelled() => return Err(mlua::Error::external(E::CallerDisposed)),
            value = connection.call_result_with_updates(methods::CALLBACK_CALL, params, Some(connection.timeout.get()), None) => {
                value.map_err(mlua::Error::external)?
            }
        };
        if caller_cancel.is_cancelled() {
            return Err(mlua::Error::external(E::CallerDisposed));
        }
        if self.cancel.is_cancelled() || !connection.caps.borrow().callbacks {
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
/// wire form; provider plumbing (spi) and registering methods cannot cross the wire from a remote
/// service registration.
fn remotely_implementable(service: &str, contract: &mare_kernel::ServiceContract) -> Result<(), String> {
    use mare_kernel::contracts::Expose;
    if !contract.full {
        return Err(format!("`{service}` has no wire contract yet; it cannot be provided over RPC"));
    }
    // the reasons in order of what blocks most: plumbing, registrations, then missing wire forms
    type Blocks = fn(&mare_kernel::contracts::MethodSpec) -> bool;
    let blockers: [(&str, Blocks); 3] = [
        ("is provider plumbing (spi)", |spec| spec.expose == Expose::Spi),
        ("returns a registration, which cannot cross the wire from a remote service registration", |spec| {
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
    if !conn.caps.borrow().callbacks {
        return Err(invalid("callbacks capability is required"));
    }
    if !mare_kernel::contracts::service_name(&definition.name)
        || definition.methods.is_empty()
        || definition.methods.len() > 64
    {
        return Err(invalid("invalid service name or method count"));
    }
    let existing = conn.host.kernel.owner_registrations_matching(conn.ctx_id, "service:");
    if existing.len() >= 64 {
        return Err(invalid("service registration limit exceeded"));
    }
    if conn.host.kernel.service(&definition.name).is_some() && !definition.replace {
        return Err(invalid("service already has a provider; replacement must be explicit"));
    }
    let service_prefix = format!("service:{}:", definition.name);
    let own: Vec<String> = if definition.replace {
        existing.into_iter().filter(|id| id.starts_with(&service_prefix)).collect()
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
    let id = format!("service:{}:{n}", definition.name);
    let cancel = tokio_util::sync::CancellationToken::new();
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
    for old_id in own {
        conn.host.kernel.release_registration(conn.ctx_id, &old_id).await.map_err(mlua::Error::external)?;
    }
    // the cordis tree: provided from the connection's fiber through the contracts host plugin
    let remove =
        super::tree_hooks::provide(conn, &definition.name, mlua::Value::Table(implementation), options).await?;
    conn.host
        .kernel
        .insert_connection_registration(conn.ctx_id, Some(id.clone()), remove, Some(cancel))
        .map_err(mlua::Error::external)?;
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
            let (live_session_id, turn_id) = callback_context(&conn).await;
            let session_id = CALL_SESSION.try_with(Clone::clone).ok().or(live_session_id);
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id,
                callback,
                session_id,
                turn_id,
                call_id,
                caller_id: None,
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
