//! One JSON bridge to the kernel service exports. No provider names belong here.
use std::collections::BTreeSet;

use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct Registration {
    remove: Function,
    cancel: CancellationToken,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.:/".contains(&byte))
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

fn allowed(conn: &Conn, service: &str, method: &str) -> bool {
    // Components are escaped so `service:public.*` cannot also grant a different
    // service named `public.private`. The separator is never part of a component.
    let escape = |value: &str| {
        value
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"_-".contains(&byte) {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect::<String>()
    };
    conn.allowed(&format!("service:{}.{}", escape(service), escape(method)))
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
                    methods.retain(|method, _| allowed(conn, &name, method));
                    if !methods.is_empty() {
                        list.push(service);
                    }
                }
            }
            Ok(json!(list))
        }
        methods::SERVICES_CALL => {
            let call: proto::services::CallParams = params_req(params).map_err(invalid)?;
            if !identifier(&call.service) || !identifier(&call.method) || !call.arguments.is_object() {
                return Err(invalid("invalid service, method or arguments object".into()));
            }
            if !allowed(conn, &call.service, &call.method) {
                return Err((codes::METHOD_NOT_FOUND, "service route is not allowed on this connection".into()));
            }
            conn.host
                .kernel
                .call_service_export(conn.ctx.clone(), &call.service, &call.method, call.arguments, request_cancel())
                .await
                .map_err(error)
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

async fn register(conn: &Rc<Conn>, definition: proto::services::RegisterParams) -> mlua::Result<J> {
    let invalid = mlua::Error::runtime;
    if !conn.caps.borrow().services {
        return Err(invalid("services callback capability is required"));
    }
    if !identifier(&definition.name) || definition.methods.is_empty() || definition.methods.len() > 64 {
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
    let exports = lua.create_table()?;
    let contract = lua.create_table()?;
    let required = lua.create_table()?;
    let optional = lua.create_table()?;
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("service-{}-{n}", conn.ctx_id);
    let cancel = CancellationToken::new();
    for (name, spec) in &definition.methods {
        if spec.parameters.to_string().len() > mare_kernel::SERVICE_SCHEMA_MAX_BYTES
            || spec.result.to_string().len() > mare_kernel::SERVICE_SCHEMA_MAX_BYTES
        {
            return Err(invalid("service schema exceeds 64 KiB"));
        }
        if !identifier(name) || spec.param_order.len() > 64 {
            return Err(invalid("invalid service method"));
        }
        let properties = spec.parameters.get("properties").and_then(J::as_object);
        let mut seen = BTreeSet::new();
        for argument in &spec.param_order {
            if argument.is_empty()
                || !seen.insert(argument)
                || !properties.is_some_and(|properties| properties.contains_key(argument))
            {
                return Err(invalid("parameter order must name unique declared properties"));
            }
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
        let ordered = spec.param_order.clone();
        let normal = remote.clone();
        implementation.set(
            name.as_str(),
            lua.create_async_function(move |lua, (_implementation, caller, args): (Value, Value, MultiValue)| {
                let remote = normal.clone();
                let order = ordered.clone();
                async move {
                    if args.len() > order.len() {
                        return Err(mlua::Error::runtime("too many positional service arguments"));
                    }
                    let mut object = serde_json::Map::new();
                    for (index, value) in args.into_iter().enumerate() {
                        if !value.is_nil() {
                            object.insert(order[index].clone(), mare_shared::lua::strict_lua_to_json(&lua, value)?);
                        }
                    }
                    remote.invoke(&lua, caller, J::Object(object)).await
                }
            })?,
        )?;
        let handler =
            lua.create_async_function(move |lua, (_implementation, caller, args): (Value, Value, Value)| {
                let remote = remote.clone();
                async move { remote.invoke(&lua, caller, mare_shared::lua::strict_lua_to_json(&lua, args)?).await }
            })?;
        let export = lua.create_table()?;
        export.set("parameters", mare_shared::lua::json_to_lua_lossless(lua, &spec.parameters)?)?;
        export.set("result", mare_shared::lua::json_to_lua_lossless(lua, &spec.result)?)?;
        export.set("handler", handler)?;
        export.set("unconfined", true)?;
        exports.set(name.as_str(), export)?;
        let list = if spec.optional { &optional } else { &required };
        list.raw_push(name.as_str())?;
    }
    contract.set("required", required)?;
    contract.set("optional", optional)?;
    let options = lua.create_table()?;
    options.set("contract", contract)?;
    options.set("exports", exports)?;
    let provide: Function = lua
        .load("local owner,name,implementation,options=...;return owner:provide(name,implementation,options)")
        .into_function()?;
    let remove: Function = provide.call((conn.ctx.clone(), definition.name.clone(), implementation, options))?;
    conn.service_registrations.borrow_mut().insert(id.clone(), Registration { remove, cancel });
    Ok(json!({"id":id,"name":definition.name}))
}
