//! Service contracts: the single source of truth for a service's methods (SPEC §5.8.1).
//!
//! A full contract declares each method's `doc`, JSON Schema `params` and `result`, the Lua
//! argument `order`, `expose`, `access` and `scope`. The kernel derives the JSON adapter from
//! it when a provider registers; providers never write per-method JSON handlers. The legacy
//! name-only form (`required` / `optional` lists) stays for domains that have not migrated.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use mlua::{Lua, Table, Value};
use serde_json::{Value as Json, json};

use crate::ServiceContract;

pub const SERVICE_SCHEMA_MAX_BYTES: usize = 64 * 1024;
const MAX_METHODS: usize = 128;
/// Trailing `order` entry: the remaining parameters form the final Lua `opts` table.
pub const REST: &str = "...";

/// Who may call a method: `lua` (Lua callers only, the default), `spi` (provider plumbing, not
/// public), `both` (Lua and RPC), `remote` (RPC only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expose {
    Lua,
    Spi,
    Both,
    Remote,
}
/// `primary`: only the primary connection, never grantable to a peer. `peer`: a peer may call it
/// when the session grants the method name (`peer.allow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Primary,
    Peer,
}
/// The resource a method addresses. RPC callers name the session of a `session` method with
/// a required `session_id`; Lua callers address their own session implicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Host,
    Workspace,
    Session,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSpec {
    pub doc: String,
    pub expose: Expose,
    pub access: Access,
    pub scope: Scope,
    /// JSON Schema of the arguments object (object root).
    pub params: Json,
    /// Positional Lua arguments, mapped to parameter names.
    pub order: Vec<String>,
    /// Remaining parameters become the trailing Lua `opts` table.
    pub rest: bool,
    /// JSON Schema of the result. For a registration, `{registration_id}`.
    pub result: Json,
    /// Lua returns a disposer; JSON callers get `{registration_id}`.
    pub registration: bool,
    pub optional: bool,
    /// The method declares its wire form (params/result, or it is remote): Lua callers are
    /// checked against it too. Doc-only Lua methods are not.
    pub typed: bool,
    /// A lua/spi method that performs a public operation of the same service (`select_model`
    /// performs `set_model`): calling it needs that operation's authorization.
    pub authorizes: Option<String>,
    /// Option fields a Lua caller may pass as functions (`login`'s `say`/`ask`/`choose`), each
    /// with its LuaLS function type. They have no wire form: JSON callers never send them, the
    /// proxy does not encode them.
    pub callbacks: BTreeMap<String, String>,
    /// The service errors this method raises (names in the contract's `errors`); `None` when
    /// the method does not say, then any of them.
    pub errors: Option<Vec<String>>,
}

/// One of a service's own errors (`errors = { name = { doc, data? } }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorSpec {
    pub doc: String,
    /// JSON Schema of the error's `data`; without one the error carries no data.
    pub data: Option<Json>,
}

/// May work done for a restricted caller (a peer's request) call `method`? Default deny: a
/// remote method needs its own grant, a method that `authorizes` a public operation needs that
/// operation's grant, and any other method only runs when its contract marks it
/// `access = "peer"` (a read that is safe for any caller). Unrestricted work is not limited.
pub fn admits(service: &str, contract: &ServiceContract, method: &str) -> bool {
    if !mare_shared::authority::restricted() {
        return true;
    }
    let Some(spec) = contract.methods.get(method) else { return false };
    if spec.remote() {
        return mare_shared::authority::permits(service, method, spec.access_name());
    }
    if let Some(target) = spec.authorizes.as_deref() {
        return contract
            .methods
            .get(target)
            .is_some_and(|public| mare_shared::authority::permits(service, target, public.access_name()));
    }
    spec.access == Access::Peer
}

impl MethodSpec {
    pub fn remote(&self) -> bool {
        matches!(self.expose, Expose::Both | Expose::Remote)
    }
    pub fn expose_name(&self) -> &'static str {
        match self.expose {
            Expose::Lua => "lua",
            Expose::Spi => "spi",
            Expose::Both => "both",
            Expose::Remote => "remote",
        }
    }
    pub fn access_name(&self) -> &'static str {
        match self.access {
            Access::Primary => "primary",
            Access::Peer => "peer",
        }
    }
    pub fn scope_name(&self) -> &'static str {
        match self.scope {
            Scope::Host => "host",
            Scope::Workspace => "workspace",
            Scope::Session => "session",
        }
    }
    /// The arguments as an RPC caller sends them: a session method also names its session.
    pub fn wire_params(&self) -> Json {
        let mut params = self.params.clone();
        if self.scope == Scope::Session
            && let Some(object) = params.as_object_mut()
        {
            if let Some(properties) = object.entry("properties").or_insert_with(|| json!({})).as_object_mut() {
                properties.insert("session_id".into(), json!({"type":"string"}));
            }
            if let Some(required) = object.entry("required").or_insert_with(|| json!([])).as_array_mut() {
                required.push(json!("session_id"));
            }
        }
        params
    }
    /// The catalog entry (`services.list`, docs, generated types).
    pub fn describe(&self) -> Json {
        let mut order = self.order.clone();
        if self.rest {
            order.push(REST.into());
        }
        json!({
            "doc": self.doc, "expose": self.expose_name(), "access": self.access_name(),
            "scope": self.scope_name(), "parameters": self.wire_params(), "order": order,
            "result": self.result, "registration": self.registration, "optional": self.optional,
        })
    }
}

/// Roots of protocol-layer methods that no built-in contract owns (SPEC 5.8.1 part one). A
/// service of the same name would let a grant or a method name mean two things (`command.run`
/// the protocol method vs a service `command`), so these are never service names. A test in
/// mare-cli keeps this list complete against the protocol's method table.
pub const PROTOCOL_ROOTS: &[&str] = &[
    "abort",
    "approval",
    "callback",
    "command",
    "config",
    "entry",
    "event",
    "events",
    "flags",
    "follow_up",
    "fs",
    "hook",
    "hooks",
    "initialize",
    "markdown",
    "models",
    "options",
    "packages",
    "peer",
    "process",
    "prompt",
    "provider",
    "providers",
    "realtime",
    "registrations",
    "service",
    "services",
    "shutdown",
    "state",
    "steer",
    "stream",
    "tool",
];

/// Lowercase service names never contain the `.` separating service and method, so the
/// operation name `service.method` (and a grant pattern over it) is unambiguous.
pub fn service_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !PROTOCOL_ROOTS.contains(&value)
        && !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(b))
}
pub fn method_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn error(service: &str, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(format!("service `{service}` contract: {message}"))
}

fn compile(service: &str, what: &str, schema: &Json) -> mlua::Result<()> {
    if schema.to_string().len() > SERVICE_SCHEMA_MAX_BYTES {
        return Err(error(service, format!("{what} schema exceeds 64 KiB")));
    }
    mare_shared::schema::Schema::compile(schema.clone()).map(|_| ()).map_err(|e| error(service, format!("{what}: {e}")))
}

fn keyword<T>(
    service: &str,
    method: &str,
    table: &Table,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
    default: T,
) -> mlua::Result<T> {
    match table.get::<Option<String>>(key)? {
        None => Ok(default),
        Some(value) => parse(&value).ok_or_else(|| error(service, format!("`{method}`: invalid {key} `{value}`"))),
    }
}

/// Results are validated as `{value}` so the root of a result schema can be any JSON type.
pub fn result_wrapper(result: &Json) -> Json {
    json!({"type":"object","properties":{"value":result},"required":["value"],"additionalProperties":false})
}

/// The result schema of every registration: Lua gets the disposer instead.
pub fn registration_schema() -> Json {
    json!({"type":"object","properties":{"registration_id":{"type":"string"}},
        "required":["registration_id"],"additionalProperties":false})
}

fn parse_method(lua: &Lua, service: &str, method: &str, table: Table) -> mlua::Result<MethodSpec> {
    for key in table.clone().pairs::<String, Value>() {
        let key = key?.0;
        if !matches!(
            key.as_str(),
            "doc"
                | "expose"
                | "access"
                | "scope"
                | "params"
                | "order"
                | "result"
                | "registration"
                | "optional"
                | "authorizes"
                | "callbacks"
                | "errors"
        ) {
            return Err(error(service, format!("`{method}` has unknown field `{key}`")));
        }
    }
    let doc = table.get::<Option<String>>("doc")?.unwrap_or_default();
    let expose = keyword(
        service,
        method,
        &table,
        "expose",
        |v| match v {
            "lua" => Some(Expose::Lua),
            "spi" => Some(Expose::Spi),
            "both" => Some(Expose::Both),
            "remote" => Some(Expose::Remote),
            _ => None,
        },
        Expose::Lua,
    )?;
    let access = keyword(
        service,
        method,
        &table,
        "access",
        |v| match v {
            "primary" => Some(Access::Primary),
            "peer" => Some(Access::Peer),
            _ => None,
        },
        Access::Primary,
    )?;
    let scope = keyword(
        service,
        method,
        &table,
        "scope",
        |v| match v {
            "host" => Some(Scope::Host),
            "workspace" => Some(Scope::Workspace),
            "session" => Some(Scope::Session),
            _ => None,
        },
        Scope::Host,
    )?;
    let registration = table.get::<Option<bool>>("registration")?.unwrap_or(false);
    let optional = table.get::<Option<bool>>("optional")?.unwrap_or(false);
    let params = match table.get::<Value>("params")? {
        Value::Nil => json!({"type":"object","additionalProperties":false}),
        value => mare_shared::lua::strict_lua_to_json(lua, value)?,
    };
    let typed = table.contains_key("params")? || table.contains_key("result")? || registration;
    let declared_result = match table.get::<Value>("result")? {
        Value::Nil => None,
        value => Some(mare_shared::lua::strict_lua_to_json(lua, value)?),
    };
    let mut order = match table.get::<Value>("order")? {
        Value::Nil => vec![],
        Value::Table(list) => {
            let count = list.clone().pairs::<Value, Value>().count();
            let names = list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?;
            if count != names.len() {
                return Err(error(service, format!("`{method}` order must be a dense list")));
            }
            names
        }
        _ => return Err(error(service, format!("`{method}` order must be a list"))),
    };
    let rest = order.last().is_some_and(|last| last == REST);
    if rest {
        order.pop();
    }
    let remote = matches!(expose, Expose::Both | Expose::Remote);
    if remote && doc.is_empty() {
        return Err(error(service, format!("remote method `{method}` needs a doc")));
    }
    if registration && declared_result.is_some() {
        return Err(error(service, format!("registration `{method}` has a fixed result")));
    }
    if remote && !registration && declared_result.is_none() {
        return Err(error(service, format!("remote method `{method}` needs a result schema")));
    }
    let result = if registration { registration_schema() } else { declared_result.unwrap_or_else(|| json!({})) };
    // The adapter maps every parameter to exactly one Lua argument; nothing is dropped.
    let object = params.as_object().filter(|o| o.get("type") == Some(&json!("object")));
    let Some(object) = object else {
        return Err(error(service, format!("`{method}` params must be an object schema")));
    };
    let properties: BTreeSet<&String> =
        object.get("properties").and_then(Json::as_object).map(|p| p.keys().collect()).unwrap_or_default();
    let mut seen = BTreeSet::new();
    for name in &order {
        if name == REST || !properties.contains(name) || !seen.insert(name) {
            return Err(error(service, format!("`{method}` order must name unique declared parameters, `...` last")));
        }
    }
    if !rest {
        if properties.iter().any(|name| !seen.contains(name)) {
            return Err(error(service, format!("`{method}` order leaves parameters unmapped; add `...`")));
        }
        if object.get("additionalProperties") != Some(&json!(false)) {
            return Err(error(
                service,
                format!("`{method}` params must set additionalProperties = false without `...`"),
            ));
        }
    }
    if scope == Scope::Session && properties.iter().any(|name| *name == "session_id") {
        return Err(error(service, format!("`{method}`: session_id is added by the RPC adapter")));
    }
    compile(service, &format!("`{method}` params"), &params)?;
    // a result may be any JSON value; validation wraps it the way calls do
    compile(service, &format!("`{method}` result"), &result_wrapper(&result))?;
    let typed = typed || remote;
    let authorizes = table.get::<Option<String>>("authorizes")?;
    if remote && authorizes.is_some() {
        return Err(error(service, format!("remote method `{method}` is its own operation; drop authorizes")));
    }
    let callbacks = match table.get::<Value>("callbacks")? {
        Value::Nil => BTreeMap::new(),
        Value::Table(map) => map
            .pairs::<String, String>()
            .collect::<mlua::Result<BTreeMap<_, _>>>()
            .map_err(|_| error(service, format!("`{method}` callbacks map each name to its LuaLS function type")))?,
        _ => return Err(error(service, format!("`{method}` callbacks map each name to its LuaLS function type"))),
    };
    if let Some((name, _)) = callbacks.iter().find(|(_, t)| !t.starts_with("fun(")) {
        return Err(error(service, format!("`{method}` callback `{name}` needs a LuaLS function type (`fun(...)`)")));
    }
    if !callbacks.is_empty() && !rest {
        return Err(error(service, format!("`{method}` callbacks are fields of the trailing opts (`...`)")));
    }
    let errors = match table.get::<Value>("errors")? {
        Value::Nil => None,
        Value::Table(list) => Some(
            list.sequence_values::<String>()
                .collect::<mlua::Result<Vec<_>>>()
                .map_err(|_| error(service, format!("`{method}` errors lists the service error names it raises")))?,
        ),
        _ => return Err(error(service, format!("`{method}` errors lists the service error names it raises"))),
    };
    Ok(MethodSpec {
        doc,
        expose,
        access,
        scope,
        params,
        order,
        rest,
        result,
        registration,
        optional,
        typed,
        authorizes,
        callbacks,
        errors,
    })
}

/// The service's own error codes, `<service>.<name>` → `{doc, data?}` (`services.list`).
pub fn declared_errors(service: &str, contract: &ServiceContract) -> BTreeMap<String, Json> {
    contract
        .errors
        .iter()
        .map(|(name, spec)| {
            let mut entry = json!({ "doc": spec.doc });
            if let Some(data) = &spec.data {
                entry["data"] = data.clone();
            }
            (mare_shared::errors::domain_code(service, name), entry)
        })
        .collect()
}

/// The service errors `method` may raise, by name: its own list, or every one.
pub fn method_errors(contract: &ServiceContract, method: &str) -> BTreeMap<String, ErrorSpec> {
    let listed = contract.methods.get(method).and_then(|spec| spec.errors.as_ref());
    contract
        .errors
        .iter()
        .filter(|(name, _)| listed.is_none_or(|list| list.contains(name)))
        .map(|(name, spec)| (name.clone(), spec.clone()))
        .collect()
}

/// `errors = { name = { doc = "what it means", data = <JSON Schema>? } }`: the service's own
/// codes, raised as `<service>.<name>`.
fn parse_errors(lua: &Lua, service: &str, value: Value) -> mlua::Result<BTreeMap<String, ErrorSpec>> {
    let shape = || error(service, "`errors` maps each error name to `{ doc = ..., data = <schema>? }`");
    let table = match value {
        Value::Nil => return Ok(BTreeMap::new()),
        Value::Table(table) => table,
        _ => return Err(shape()),
    };
    let mut errors = BTreeMap::new();
    for row in table.pairs::<Value, Value>() {
        let (Value::String(key), Value::Table(entry)) = row? else { return Err(shape()) };
        let key = key.to_str()?.to_owned();
        if !mare_shared::errors::valid_name(&key) {
            return Err(error(service, format!("error name `{key}` is not lowercase snake_case")));
        }
        for field in entry.clone().pairs::<Value, Value>() {
            if !matches!(&field?.0, Value::String(name) if name == "doc" || name == "data") {
                return Err(shape());
            }
        }
        let Value::String(doc) = entry.get::<Value>("doc")? else { return Err(shape()) };
        let data = match entry.get::<Value>("data")? {
            Value::Nil => None,
            schema => {
                let schema = mare_shared::lua::strict_lua_to_json(lua, schema)?;
                compile(service, &format!("error `{key}` data"), &schema)?;
                Some(schema)
            }
        };
        errors.insert(key, ErrorSpec { doc: doc.to_str()?.to_owned(), data });
    }
    Ok(errors)
}

fn parse_one(lua: &Lua, name: &str, contract: Table) -> mlua::Result<ServiceContract> {
    if contract.contains_key("methods")? {
        if !service_name(name) {
            return Err(error(name, "service names are lowercase letters, digits, `_` and `-`"));
        }
        for key in contract.clone().pairs::<String, Value>() {
            let key = key?.0;
            if key != "doc" && key != "methods" && key != "errors" {
                return Err(error(name, format!("unknown field `{key}`")));
            }
        }
        let mut methods = BTreeMap::new();
        for row in contract.get::<Table>("methods")?.pairs::<String, Table>() {
            let (method, table) = row?;
            if !method_name(&method) || methods.len() >= MAX_METHODS {
                return Err(error(name, format!("invalid method name `{method}` or more than {MAX_METHODS} methods")));
            }
            let spec = parse_method(lua, name, &method, table)?;
            methods.insert(method, spec);
        }
        let errors = parse_errors(lua, name, contract.get("errors")?)?;
        for (method, spec) in &methods {
            if let Some(unknown) = spec.errors.iter().flatten().find(|listed| !errors.contains_key(*listed)) {
                return Err(error(
                    name,
                    format!("`{method}` lists error `{unknown}`, which `errors` does not declare"),
                ));
            }
        }
        for (method, spec) in &methods {
            if let Some(target) = &spec.authorizes
                && !methods.get(target).is_some_and(MethodSpec::remote)
            {
                return Err(error(name, format!("`{method}` authorizes `{target}`, which is not a remote method")));
            }
        }
        let (optional, required): (Vec<_>, Vec<_>) = methods.iter().partition(|(_, spec)| spec.optional);
        return Ok(ServiceContract {
            required: required.into_iter().map(|(name, _)| name.clone()).collect(),
            optional: optional.into_iter().map(|(name, _)| name.clone()).collect(),
            doc: contract.get("doc")?,
            methods,
            errors,
        });
    }
    for key in contract.clone().pairs::<String, Value>() {
        let (key, _) = key?;
        if key != "required" && key != "optional" {
            return Err(error(name, format!("unknown field `{key}`")));
        }
    }
    let list = |key: &str| -> mlua::Result<Vec<String>> {
        match contract.get::<Value>(key)? {
            Value::Nil => Ok(vec![]),
            Value::Table(t) => {
                let count = t.clone().pairs::<Value, Value>().count();
                let methods = t.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?;
                if count != methods.len() {
                    return Err(error(name, format!("`{key}` must be a dense list")));
                }
                Ok(methods)
            }
            _ => Err(error(name, format!("`{key}` must be a list"))),
        }
    };
    let required = list("required")?;
    let optional = list("optional")?;
    let mut seen = BTreeSet::new();
    for method in required.iter().chain(&optional) {
        if method.is_empty() || !seen.insert(method) {
            return Err(error(name, format!("empty or duplicate method `{method}`")));
        }
    }
    Ok(ServiceContract { required, optional, doc: None, methods: BTreeMap::new(), errors: BTreeMap::new() })
}

/// Read service contracts without inferring them from any provider implementation.
pub fn parse_contracts(lua: &Lua, value: Value) -> mlua::Result<BTreeMap<String, ServiceContract>> {
    let Value::Table(contracts) = value else {
        return Err(mlua::Error::runtime("service contracts must be a table"));
    };
    let mut out = BTreeMap::new();
    for entry in contracts.pairs::<String, Table>() {
        let (name, contract) = entry?;
        if name.is_empty() {
            return Err(mlua::Error::runtime("service contract name is empty"));
        }
        out.insert(name.clone(), parse_one(lua, &name, contract)?);
    }
    Ok(out)
}

/// RPC catalog entries derived from contracts: `service.method` → `{description, params, result}`.
pub fn rpc_methods(lua: &Lua, contracts: Value) -> mlua::Result<BTreeMap<String, Json>> {
    let mut out = BTreeMap::new();
    for (service, contract) in parse_contracts(lua, contracts)? {
        for (method, spec) in contract.methods.iter().filter(|(_, spec)| spec.remote()) {
            out.insert(
                format!("{service}.{method}"),
                json!({"description": spec.doc, "params": spec.wire_params(), "result": spec.result}),
            );
        }
    }
    Ok(out)
}

/// Positional Lua arguments → the arguments object, the inverse of [`ADAPTER`]. Each parameter
/// maps once: an opts field never overrides a positional parameter.
/// Mark the positional Lua arguments with the shapes their shaped JSON object has
/// (lua::apply_shape): named parameters by name, the trailing opts table field by field.
pub(crate) fn mark_arguments(lua: &Lua, spec: &MethodSpec, args: &mlua::MultiValue, object: &Json) -> mlua::Result<()> {
    let mut marks = mare_shared::lua::ShapeMarks::default();
    for (index, value) in args.iter().enumerate() {
        match spec.order.get(index) {
            Some(key) => {
                if let Some(shaped) = object.get(key) {
                    mare_shared::lua::apply_shape_with(lua, value, shaped, &mut marks)?;
                }
            }
            None => {
                if let Value::Table(options) = value {
                    for pair in options.clone().pairs::<Value, Value>() {
                        let (key, field) = pair?;
                        if let (Value::String(key), Some(object)) = (&key, object.as_object())
                            && let Some(shaped) = object.get(key.to_str()?.as_ref() as &str)
                        {
                            // a field of opts: shared with another place, it gets its own copy
                            if mare_shared::lua::apply_shape_with(lua, &field, shaped, &mut marks).is_err() {
                                let wrapper = lua.create_table()?;
                                wrapper.raw_set("v", field.clone())?;
                                let shaped = serde_json::json!({ "v": shaped });
                                mare_shared::lua::apply_shape_with(
                                    lua,
                                    &Value::Table(wrapper.clone()),
                                    &shaped,
                                    &mut marks,
                                )?;
                                options.raw_set(key.clone(), wrapper.raw_get::<Value>("v")?)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn positional_object(lua: &Lua, spec: &MethodSpec, args: mlua::MultiValue) -> mlua::Result<Json> {
    let limit = spec.order.len() + usize::from(spec.rest);
    if args.len() > limit {
        return Err(mlua::Error::runtime(format!("too many arguments (at most {limit})")));
    }
    let mut object = serde_json::Map::new();
    for (index, value) in args.into_iter().enumerate() {
        if value.is_nil() {
            continue;
        }
        // Lua-only callback fields of the opts table stay out of the encoded arguments
        let value = match (&value, spec.order.get(index)) {
            (Value::Table(options), None) if !spec.callbacks.is_empty() => {
                let copy = lua.create_table()?;
                for pair in options.pairs::<Value, Value>() {
                    let (key, field) = pair?;
                    let callback = matches!(&key, Value::String(k) if spec.callbacks.keys().any(|c| k.as_bytes().as_ref() == c.as_bytes()))
                        && matches!(field, Value::Function(_));
                    if !callback {
                        copy.raw_set(key, field)?;
                    }
                }
                Value::Table(copy)
            }
            _ => value,
        };
        let value = mare_shared::lua::strict_lua_to_json(lua, value)?;
        match spec.order.get(index) {
            Some(key) => {
                object.insert(key.clone(), value);
            }
            None => {
                let Json::Object(options) = value else {
                    return Err(mlua::Error::runtime("options must be a table"));
                };
                for (key, value) in options {
                    if object.contains_key(&key) || spec.order.contains(&key) {
                        return Err(mlua::Error::runtime(format!("option `{key}` is also a positional parameter")));
                    }
                    object.insert(key, value);
                }
            }
        }
    }
    Ok(Json::Object(object))
}

/// How a contract method's Lua results become its one result, shared by the JSON adapter and
/// the Lua proxy: `nil, message` raises the message; an explicit `nil` without a message is an
/// error (a missing result is never success); no value at all is a mutation's `{}`.
pub(crate) const SETTLE: &str = r#"
local name, r = ...
if r.n == 0 then return {} end
if r[1] == nil then
  if r[2] ~= nil then error(r[2], 0) end
  -- the same coded value the Lua guard gives (invalid_result), not text
  error({ code = "invalid_result", message = ("%s: returned nil"):format(name) }, 0)
end
return r[1]
"#;

/// One generic Lua adapter per method: JSON arguments → the provider's positional call.
/// Parameters named by `order` are positional; with `...` the remaining ones form the opts
/// table. The provider's results are settled by [`SETTLE`].
pub(crate) const ADAPTER: &str = r#"
local name, order, rest, settle = ...
local n, member = #order, {}
for i = 1, n do member[order[i]] = true end
return function(impl, caller, args)
  local values, count = {}, n
  for i = 1, n do values[i] = args[order[i]] end
  if rest then
    local opts
    for k, v in pairs(args) do
      if not member[k] then opts = opts or {}; opts[k] = v end
    end
    count = n + 1
    values[count] = opts
  end
  while count > 0 and values[count] == nil do count = count - 1 end
  local f = impl[name]
  if type(f) ~= "function" then error(("service method `%s` is not implemented"):format(name), 0) end
  return settle(name, table.pack(f(impl, caller, table.unpack(values, 1, count))))
end
"#;

/// The LuaLS type the generator writes for a JSON Schema (what a titled class's field is checked
/// against).
pub fn luals_schema_type(schema: &Json) -> String {
    luals_type(schema)
}

/// The LuaLS type of a JSON Schema (the subset contracts use).
fn luals_type(schema: &Json) -> String {
    // a Lua-only field (a callback) carries its LuaLS type; a union return is parenthesized
    if let Some(Json::String(kind)) = schema.get("luals") {
        return wrap(kind);
    }
    // a schema titled with a LuaLS class (`mare.ThemeSnapshot`) is that class, whose field
    // types may say more than JSON can (mare.Style, mare.Node); `title` has no RPC meaning
    if let Some(Json::String(title)) = schema.get("title")
        && title.strip_prefix("mare.").is_some_and(|rest| {
            rest.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    {
        return title.clone();
    }
    if let Some(values) = schema.get("enum").and_then(Json::as_array) {
        return values.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|");
    }
    let kind = |t: &str| match t {
        "string" => "string".to_owned(),
        "integer" => "integer".to_owned(),
        "number" => "number".to_owned(),
        "boolean" => "boolean".to_owned(),
        "null" => "nil".to_owned(),
        "array" => match schema.get("items") {
            Some(items) => format!("{}[]", wrap(&luals_type(items))),
            None => "any[]".to_owned(),
        },
        "object" => object_type(schema),
        _ => "any".to_owned(),
    };
    match schema.get("type") {
        Some(Json::String(t)) => kind(t),
        Some(Json::Array(types)) => types.iter().filter_map(Json::as_str).map(kind).collect::<Vec<_>>().join("|"),
        _ => "any".to_owned(),
    }
}

fn wrap(t: &str) -> String {
    if t.contains('|') { format!("({t})") } else { t.to_owned() }
}

fn object_type(schema: &Json) -> String {
    let required: BTreeSet<&str> =
        schema.get("required").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str).collect();
    // `additionalProperties`: a schema types the other fields; `true` allows any; absent or
    // false closes the object
    let extra = match schema.get("additionalProperties") {
        Some(Json::Object(values)) => Some(luals_type(&Json::Object(values.clone()))),
        Some(Json::Bool(true)) => Some("any".to_owned()),
        _ => None,
    };
    match schema.get("properties").and_then(Json::as_object) {
        Some(properties) if !properties.is_empty() => {
            let mut fields: Vec<String> = properties
                .iter()
                .map(|(k, v)| format!("{k}{}: {}", if required.contains(k.as_str()) { "" } else { "?" }, luals_type(v)))
                .collect();
            // fields beyond the named ones keep their type too
            if let Some(values) = extra {
                fields.push(format!("[string]: {values}"));
            }
            format!("{{{}}}", fields.join(", "))
        }
        _ => match extra {
            Some(values) => format!("table<string, {values}>"),
            None => "table".to_owned(),
        },
    }
}

/// LuaLS declarations generated from a service contract (SPEC 5.8.1 part one: the contract is
/// the truth, the types derive from it). Only methods with a wire form (typed) are generated;
/// remote-only and spi methods are not public Lua API. `class` is the service's LuaLS class.
/// (`write!` into a String cannot fail.)
pub fn luals_types(service: &str, class: &str, contract: &ServiceContract) -> String {
    let mut out = format!(
        "---@meta _\n-- GENERATED from types/mare/services/contracts.lua (service `{service}`): do not edit.\n\
         -- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current\n\n\
         ---@class {class}\nlocal M = {{}}\n"
    );
    for (method, spec) in
        contract.methods.iter().filter(|(_, s)| s.typed && matches!(s.expose, Expose::Lua | Expose::Both))
    {
        out.push('\n');
        for line in spec.doc.lines().filter(|l| !l.is_empty()) {
            let _ = writeln!(out, "--- {line}");
        }
        let properties = spec.params.get("properties").and_then(Json::as_object);
        let required: BTreeSet<&str> = spec
            .params
            .get("required")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .collect();
        let mut names = vec![];
        for name in &spec.order {
            let schema = properties.and_then(|p| p.get(name)).cloned().unwrap_or(Json::Null);
            let optional = if required.contains(name.as_str()) { "" } else { "?" };
            let _ = writeln!(out, "---@param {name}{optional} {}", luals_type(&schema));
            names.push(name.clone());
        }
        if spec.rest {
            // the trailing opts: the params not named in order, with their required list and
            // their additionalProperties; opts itself is optional only when nothing in it is
            let mut rest: serde_json::Map<String, Json> = properties
                .into_iter()
                .flatten()
                .filter(|(k, _)| !spec.order.contains(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (name, kind) in &spec.callbacks {
                rest.insert(name.clone(), json!({ "luals": kind }));
            }
            let rest_required: Vec<&str> = required.iter().copied().filter(|k| rest.contains_key(*k)).collect();
            let mut schema = json!({ "type": "object", "properties": rest, "required": rest_required });
            if let Some(extra) = spec.params.get("additionalProperties") {
                schema["additionalProperties"] = extra.clone();
            }
            let optional = if rest_required.is_empty() { "?" } else { "" };
            let _ = writeln!(out, "---@param opts{optional} {}", object_type(&schema));
            names.push("opts".to_owned());
        }
        if spec.registration {
            out.push_str("---@return fun() dispose releases this registration\n");
        } else {
            let _ = writeln!(out, "---@return {}", luals_type(&spec.result));
        }
        let _ = writeln!(out, "function M:{method}({}) end", names.join(", "));
    }
    out
}

/// Reserved: event declarations from the event registry (SPEC 5.8.3) will be generated here;
/// API4 generates service methods only.
pub fn luals_events() -> Option<String> {
    None
}
