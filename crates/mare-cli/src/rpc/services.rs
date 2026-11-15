//! One JSON bridge to the kernel service exports. No provider names belong here.
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct Registration {
    remove: Function,
    cancel: CancellationToken,
}

pub(super) fn error(error: mare_kernel::ServiceCallError) -> (i64, String) {
    use mare_kernel::ServiceCallError as E;
    let code = match &error {
        E::Arguments(_) => codes::INVALID_PARAMS,
        E::Unavailable | E::MethodUnavailable => codes::METHOD_NOT_FOUND,
        E::Cancelled | E::CallerDisposed => codes::SERVICE_CANCELLED,
        E::CallbackTimeout => codes::SERVICE_TIMEOUT,
        E::CallbackDisconnected => codes::SERVICE_DISCONNECTED,
        E::Unconfined => codes::SERVICE_DENIED,
        E::Result(_) | E::Handler(_) | E::CallbackRejected(_) => codes::INTERNAL_ERROR,
    };
    (code, error.to_string())
}

pub(super) async fn withdraw_all(conn: &Rc<Conn>) {
    let entries = std::mem::take(&mut *conn.service_registrations.borrow_mut());
    for registration in entries.values() {
        registration.cancel.cancel();
    }
    for (_, registration) in entries {
        if let Err(error) = registration.remove.call_async::<bool>(()).await {
            tracing::warn!("RPC service cleanup: {error}");
        }
    }
}

/// A contract method is callable by the primary connection. A peer may call it only when the
/// contract says `access = "peer"` and the session grants the operation name; `primary`
/// methods are never grantable by pattern.
fn allowed(conn: &Conn, service: &str, method: &str, access: &str) -> bool {
    conn.primary || (access == "peer" && conn.allowed(&format!("{service}.{method}")))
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

/// Call one contract method for a JSON caller. Both `service.method` and `services.call`
/// arrive here, so they share access, addressing, validation and errors.
pub(super) async fn call(conn: &Rc<Conn>, service: &str, method: &str, mut arguments: J) -> Result<J, (i64, String)> {
    let invalid = |message: &str| (codes::INVALID_PARAMS, message.to_owned());
    let spec = conn
        .host
        .kernel
        .service_method(service, method)
        .ok_or_else(|| (codes::METHOD_NOT_FOUND, format!("unknown method `{service}.{method}`")))?;
    if !allowed(conn, service, method, spec.access_name()) {
        return Err((codes::METHOD_NOT_FOUND, format!("`{service}.{method}` is not allowed on this connection")));
    }
    let object = arguments.as_object_mut().ok_or_else(|| invalid("arguments must be an object"))?;
    if spec.scope == mare_kernel::contracts::Scope::Session {
        // There is no current session on the wire: the caller names it, the host checks it.
        let named = object.remove("session_id");
        let named = named.as_ref().and_then(J::as_str).ok_or_else(|| invalid("session_id is required"))?;
        let current = call_service(&conn.host, "session", "info", vec![]).await.ok();
        let current = current.as_ref().and_then(|info| info.get("id")).and_then(J::as_str);
        if current != Some(named) {
            return Err((codes::INVALID_PARAMS, format!("session `{named}` is not open in this process")));
        }
    }
    conn.host
        .kernel
        .call_service_export(conn.ctx.clone(), service, method, arguments, request_cancel())
        .await
        .map_err(error)
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, (i64, String)> {
    let invalid = |message: String| (codes::INVALID_PARAMS, message);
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
            register(conn, definition).await.map_err(|error| (codes::INVALID_PARAMS, error.to_string()))
        }
        methods::SERVICES_UNREGISTER => {
            let request: proto::services::UnregisterParams = params_req(params).map_err(invalid)?;
            let registration = conn.service_registrations.borrow_mut().remove(&request.id);
            let removed = if let Some(registration) = registration {
                registration.cancel.cancel();
                registration
                    .remove
                    .call_async::<bool>(())
                    .await
                    .map_err(|error| (codes::INTERNAL_ERROR, error.to_string()))?
            } else {
                false
            };
            Ok(json!({"removed":removed}))
        }
        methods::REGISTRATIONS_RELEASE => {
            let request: proto::services::ReleaseParams = params_req(params).map_err(invalid)?;
            conn.host.kernel.release_registration(&conn.ctx, &request.registration_id).await.map_err(error)?;
            Ok(json!({}))
        }
        _ => Err((codes::METHOD_NOT_FOUND, "unknown service operation".into())),
    }
}

#[derive(Clone)]
struct RemoteMethod {
    connection: std::rc::Weak<Conn>,
    registration: String,
    service: String,
    method: String,
    arguments: mare_shared::schema::Schema,
    response: mare_shared::schema::Schema,
    cancel: CancellationToken,
}

impl RemoteMethod {
    async fn invoke(&self, lua: &mlua::Lua, caller: Value, arguments: J) -> mlua::Result<Value> {
        use mare_kernel::ServiceCallError as E;
        self.arguments.validate(&arguments).map_err(|error| mlua::Error::external(E::Arguments(error)))?;
        let connection = self.connection.upgrade().ok_or_else(|| mlua::Error::external(E::CallbackDisconnected))?;
        connection.host.kernel.check_service_scope(true).map_err(mlua::Error::external)?;
        let (caller_id, caller_cancel) = match caller {
            Value::UserData(caller) => {
                let (id, cancel) = connection.host.kernel.service_caller(&caller).map_err(mlua::Error::external)?;
                (Some(id.to_string()), cancel)
            }
            Value::Nil => (None, CancellationToken::new()),
            _ => return Err(mlua::Error::external(E::CallerDisposed)),
        };
        if self.cancel.is_cancelled() || !connection.caps.borrow().services {
            return Err(mlua::Error::external(E::Unavailable));
        }
        let params = serde_json::to_value(proto::services::CallbackParams {
            registration_id: self.registration.clone(),
            service: self.service.clone(),
            method: self.method.clone(),
            arguments,
            caller_id,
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

/// A JSON caller's service becomes an ordinary provider with a full contract: the kernel
/// derives its JSON adapter like any other, and Lua callers reach it positionally.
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
    if !conn.allowed(&format!("service-register:{}", definition.name)) {
        return Err(invalid("service registration is not allowed on this connection"));
    }
    if conn.service_registrations.borrow().len() >= 64 {
        return Err(invalid("service registration limit exceeded"));
    }
    if conn.host.kernel.service(&definition.name).is_some() && !definition.replace {
        return Err(invalid("service already has a provider; replacement must be explicit"));
    }
    let lua = conn.host.lua();
    let implementation = lua.create_table()?;
    let methods = lua.create_table()?;
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("service-{}-{n}", conn.ctx_id);
    let cancel = CancellationToken::new();
    for (name, spec) in &definition.methods {
        if !mare_kernel::contracts::method_name(name) || spec.param_order.len() > 64 {
            return Err(invalid("invalid service method"));
        }
        // Parameters the order does not place travel in the trailing opts table.
        let properties = spec.parameters.get("properties").and_then(J::as_object);
        let covered = properties.is_none_or(|properties| properties.keys().all(|key| spec.param_order.contains(key)))
            && spec.parameters.get("additionalProperties") == Some(&J::Bool(false));
        let mut order = spec.param_order.clone();
        if !covered {
            order.push(mare_kernel::contracts::REST.into());
        }
        let arguments = mare_shared::schema::Schema::compile(spec.parameters.clone()).map_err(mlua::Error::runtime)?;
        let response = mare_shared::schema::Schema::compile(json!({
            "type":"object","properties":{"value":spec.result},"required":["value"],"additionalProperties":false,
        }))
        .map_err(mlua::Error::runtime)?;
        let remote = RemoteMethod {
            connection: Rc::downgrade(conn),
            registration: id.clone(),
            service: definition.name.clone(),
            method: name.clone(),
            arguments,
            response,
            cancel: cancel.clone(),
        };
        let positional = spec.param_order.clone();
        let rest = !covered;
        implementation.set(
            name.as_str(),
            lua.create_async_function(move |lua, (_implementation, caller, args): (Value, Value, MultiValue)| {
                let remote = remote.clone();
                let order = positional.clone();
                async move {
                    let limit = order.len() + usize::from(rest);
                    if args.len() > limit {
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
                                J::Object(options) => object.extend(options),
                                _ => return Err(mlua::Error::runtime("service options must be a table")),
                            },
                        }
                    }
                    remote.invoke(&lua, caller, J::Object(object)).await
                }
            })?,
        )?;
        let entry = lua.create_table()?;
        let doc = if spec.doc.is_empty() {
            format!("{}.{name}, provided by an RPC connection", definition.name)
        } else {
            spec.doc.clone()
        };
        entry.set("doc", doc)?;
        entry.set("params", mare_shared::lua::json_to_lua_lossless(lua, &spec.parameters)?)?;
        entry.set("result", mare_shared::lua::json_to_lua_lossless(lua, &spec.result)?)?;
        entry.set("order", lua.create_sequence_from(order)?)?;
        entry.set("expose", "both")?;
        entry.set("access", "peer")?;
        entry.set("unconfined", true)?;
        entry.set("optional", spec.optional)?;
        methods.set(name.as_str(), entry)?;
    }
    let contract = lua.create_table()?;
    contract.set("methods", methods)?;
    let options = lua.create_table()?;
    options.set("contract", contract)?;
    let provide: Function = lua
        .load("local owner,name,implementation,options=...;return owner:provide(name,implementation,options)")
        .into_function()?;
    let remove: Function = provide.call((conn.ctx.clone(), definition.name.clone(), implementation, options))?;
    conn.service_registrations.borrow_mut().insert(id.clone(), Registration { remove, cancel });
    Ok(json!({"id":id,"name":definition.name}))
}
