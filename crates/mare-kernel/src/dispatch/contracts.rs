//! Service contracts: the single source of truth for a service's methods (SPEC §5.8.1).
//!
//! A full contract declares each method's `doc`, JSON Schema `params` and `result`, the Lua
//! argument `order`, `expose`, `access` and `scope`. The kernel derives the JSON adapter from
//! it when a provider registers; providers never write per-method JSON handlers. The legacy
//! name-only form (`required` / `optional` lists) stays for domains that have not migrated.
use std::collections::{BTreeMap, BTreeSet};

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
    /// The backend executes outside local confinement; active sandboxes refuse it.
    pub unconfined: bool,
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
            "unconfined": self.unconfined,
        })
    }
}

/// Lowercase service names never contain the `.` separating service and method, so the
/// operation name `service.method` (and a grant pattern over it) is unambiguous.
pub fn service_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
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
                | "unconfined"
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
    let unconfined = table.get::<Option<bool>>("unconfined")?.unwrap_or(false);
    let params = match table.get::<Value>("params")? {
        Value::Nil => json!({"type":"object","additionalProperties":false}),
        value => mare_shared::lua::strict_lua_to_json(lua, value)?,
    };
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
    Ok(MethodSpec { doc, expose, access, scope, params, order, rest, result, registration, optional, unconfined })
}

fn parse_one(lua: &Lua, name: &str, contract: Table) -> mlua::Result<ServiceContract> {
    if contract.contains_key("methods")? {
        if !service_name(name) {
            return Err(error(name, "service names are lowercase letters, digits, `_` and `-`"));
        }
        for key in contract.clone().pairs::<String, Value>() {
            let key = key?.0;
            if key != "doc" && key != "methods" {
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
        let (optional, required): (Vec<_>, Vec<_>) = methods.iter().partition(|(_, spec)| spec.optional);
        return Ok(ServiceContract {
            required: required.into_iter().map(|(name, _)| name.clone()).collect(),
            optional: optional.into_iter().map(|(name, _)| name.clone()).collect(),
            doc: contract.get("doc")?,
            methods,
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
    Ok(ServiceContract { required, optional, doc: None, methods: BTreeMap::new() })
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

/// One generic Lua adapter per method: JSON arguments → the provider's positional call.
/// `nil, message` from a method becomes a raised error (contract methods have one result);
/// no value becomes `{}` (a mutation returns the resource or `{}`).
pub(crate) const ADAPTER: &str = r#"
local name, order, rest = ...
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
  local result = table.pack(f(impl, caller, table.unpack(values, 1, count)))
  if result[1] == nil and result[2] ~= nil then error(result[2], 0) end
  if result[1] == nil then return {} end
  return result[1]
end
"#;
