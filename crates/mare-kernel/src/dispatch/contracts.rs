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
/// `primary`: only the primary connection (default), never grantable to a peer. `peer`: a peer
/// may call it when `peer.allow` lists the exact operation name. `peer_default`: open to any peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Primary,
    Peer,
    PeerDefault,
}
/// The resource a method addresses. RPC callers name the session of a `session` method with
/// a required `session_id`; Lua callers address their own session implicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Host,
    Workspace,
    Session,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Workspace => "workspace",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSpec {
    pub doc: String,
    pub expose: Expose,
    pub access: Access,
    /// True when the contract table explicitly specified `access = ...` (used to enforce
    /// SPEC §5.8.1: non-remote methods must not declare `access`).
    pub access_declared: bool,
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
    /// Option fields a Lua caller may pass as functions (`login`'s `say`/`ask`/`choose`), each
    /// with its LuaLS function type. They have no wire form: JSON callers never send them, the
    /// proxy does not encode them.
    pub callbacks: BTreeMap<String, String>,
    /// Callbacks a JSON caller may also implement (table form of `callbacks`): each becomes a
    /// `callback.call` reverse request checked against these schemas (D11, SPEC §5.8.1 "回调").
    pub remote_callbacks: BTreeMap<String, CallbackSpec>,
    /// The service errors this method raises (names in the contract's `errors`); `None` when
    /// the method does not say, then any of them.
    pub errors: Option<Vec<String>>,
    /// Whether this method is allowed when the session barrier is poisoned (`Some(true)` = `"allow"`,
    /// `Some(false)` = `"deny"`, `None` = unspecified).
    pub poisoned: Option<bool>,
    /// Host-query sandbox confinement: when `true`, direct RPC calls enter the host's active
    /// sandbox policy (`run_host_query`) without bypassing netauth/approvals.
    pub confined: bool,
    /// SPI method called synchronously (non-yielding) during a baseline snapshot cut.
    pub baseline: bool,
    /// Remote `Scope::Host` registration whose effect is inherently single-host (not replicated across sessions via `scope = "all"`).
    pub host_local: bool,
    /// Skip JSON-schema parameter checks on the in-process Lua guard when the Lua implementation validates & reports problems itself.
    pub lua_unchecked: bool,
    /// Lua-only history results use the existing larger, finite history conversion budget.
    pub history_result: bool,
}

/// A callback a JSON caller can implement: its LuaLS function type, named parameters schema (mapped
/// from the provider's positional arguments via `order`), result schema, optionality, and optional
/// incremental `update` schema (`callback.update`, A7-1a).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackSpec {
    pub luals: String,
    pub params: Json,
    pub order: Vec<String>,
    pub result: Json,
    /// Optional schema of partial payloads sent via `callback.update { id, partial }` while this
    /// callback is in flight.
    pub update: Option<Json>,
    /// a JSON caller may leave it out (the provider then sees nil)
    pub optional: bool,
}

/// One of a service's own errors (`errors = { name = { doc, data? } }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorSpec {
    pub doc: String,
    /// JSON Schema of the error's `data`; without one the error carries no data.
    pub data: Option<Json>,
}

/// May work done for a restricted caller (a peer's request) call `method`? In-process Lua/SPI
/// operations are trusted once past the RPC bridge (SPEC §5.13.1); remote-exposed operations called
/// indirectly still check the peer's grant. Unrestricted work is not limited.
pub fn admits(service: &str, contract: &ServiceContract, method: &str) -> bool {
    if !mare_shared::authority::restricted() {
        return true;
    }
    let Some(spec) = contract.methods.get(method) else { return false };
    !spec.remote() || mare_shared::authority::permits(service, method, spec.access_name())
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
            Access::PeerDefault => "peer_default",
        }
    }
    pub fn scope_name(&self) -> &'static str {
        self.scope.as_str()
    }
    pub fn supports_registration_scope(&self) -> bool {
        self.remote() && self.registration && self.scope == Scope::Host && !self.host_local
    }
    /// The arguments as an RPC caller sends them: a session method also names its session, a
    /// scoped host registration adds `{scope, session_id}`, and a method with remote callbacks adds `callbacks: [...]`.
    pub fn wire_params(&self) -> Json {
        fn add_field(params: &mut Json, key: &str, schema: Json, mark_required: bool) {
            let Some(object) = params.as_object_mut() else { return };
            if let Some(properties) = object.entry("properties").or_insert_with(|| json!({})).as_object_mut() {
                properties.insert(key.into(), schema);
            }
            if mark_required
                && let Some(required) = object.entry("required").or_insert_with(|| json!([])).as_array_mut()
                && !required.iter().any(|v| v.as_str() == Some(key))
            {
                required.push(json!(key));
            }
        }
        let mut params = self.params.clone();
        if !self.remote_callbacks.is_empty() {
            let names: Vec<&String> = self.remote_callbacks.keys().collect();
            add_field(
                &mut params,
                "callbacks",
                json!({"type":"array","items":{"enum":names},"uniqueItems":true}),
                self.remote_callbacks.values().any(|cb| !cb.optional),
            );
        }
        if self.supports_registration_scope() {
            add_field(&mut params, "scope", json!({"type":"string","enum":["all", Scope::Session.as_str()]}), false);
            add_field(&mut params, "session_id", json!({"type":"string"}), false);
        }
        if self.scope == Scope::Session {
            // `expected_session` is an internal Lua fencing option; RPC uses `session_id` + `expected_epoch`.
            if let Some(object) = params.as_object_mut() {
                if let Some(properties) = object.get_mut("properties").and_then(Json::as_object_mut) {
                    properties.remove("expected_session");
                }
                if let Some(required) = object.get_mut("required").and_then(Json::as_array_mut) {
                    required.retain(|v| v.as_str() != Some("expected_session"));
                }
            }
            add_field(&mut params, "session_id", json!({"type":"string"}), true);
            add_field(&mut params, "expected_epoch", json!({"type":"string"}), false);
        }
        if self.scope == Scope::Workspace {
            add_field(&mut params, "cwd", json!({"type":"string"}), true);
        }
        params
    }
    /// The catalog entry (`services.list`, docs, generated types).
    pub fn describe(&self) -> Json {
        let mut order = self.order.clone();
        if self.rest {
            order.push(REST.into());
        }
        let mut entry = json!({
            "doc": self.doc, "expose": self.expose_name(), "access": self.access_name(),
            "scope": self.scope_name(), "parameters": self.wire_params(), "order": order,
            "result": self.result, "registration": self.registration, "optional": self.optional,
        });
        if self.history_result {
            entry["history_result"] = json!(true);
        }
        if !self.remote_callbacks.is_empty() {
            let callbacks: serde_json::Map<String, Json> = self
                .remote_callbacks
                .iter()
                .map(|(name, spec)| {
                    let mut cb = json!({
                        "params": spec.params,
                        "order": spec.order,
                        "result": spec.result,
                        "optional": spec.optional,
                    });
                    if let Some(update) = &spec.update {
                        cb["update"] = update.clone();
                    }
                    (name.clone(), cb)
                })
                .collect();
            entry["callbacks"] = Json::Object(callbacks);
        }
        entry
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
    "config",
    "connection",
    "event",
    "events",
    "flags",
    "follow_up",
    "initialize",
    "markdown",
    "models",
    "options",
    "peer",
    "prompt",
    "provider",
    "providers",
    "registrations",
    "service",
    "services",
    "shutdown",
    "state",
    "steer",
    "stream",
    "tool",
    "workspace",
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
/// A contract method name. `constructor` and `super` are the fields the class machinery reads off a
/// provider's class (cordis class.lua `construct`, the class chain), so no provider can have them as
/// methods: a remote one would replace its class's constructor (`new` is a method like any other,
/// cordis-lua D4). `name` and `ctx` are instance fields set by the service constructor.
pub fn method_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !matches!(value, "constructor" | "super" | "name" | "ctx")
        && !bytes.is_empty()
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
    mare_shared::schema::Schema::compile_contract(schema.clone())
        .map(|_| ())
        .map_err(|e| error(service, format!("{what}: {e}")))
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

fn parse_order_list(service: &str, what: &str, value: Value) -> mlua::Result<Vec<String>> {
    match value {
        Value::Nil => Ok(vec![]),
        Value::Table(list) => {
            let count = list.clone().pairs::<Value, Value>().count();
            let names = list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?;
            if count != names.len() {
                return Err(error(service, format!("{what} order must be a dense list")));
            }
            Ok(names)
        }
        _ => Err(error(service, format!("{what} order must be a list"))),
    }
}

fn validate_order_schema(
    service: &str,
    what: &str,
    params: &Json,
    order: &[String],
    rest: bool,
    extra: &BTreeSet<String>,
    require_closed: bool,
) -> mlua::Result<BTreeSet<String>> {
    let object = params.as_object().filter(|o| o.get("type") == Some(&json!("object")));
    let Some(object) = object else {
        return Err(error(service, format!("{what} params must be an object schema")));
    };
    let properties: BTreeSet<String> =
        object.get("properties").and_then(Json::as_object).map(|p| p.keys().cloned().collect()).unwrap_or_default();
    let mut seen = BTreeSet::new();
    for name in order {
        if name == REST || !(properties.contains(name) || extra.contains(name)) || !seen.insert(name) {
            return Err(error(service, format!("{what} order must name unique declared parameters, `...` last")));
        }
    }
    if !rest {
        if properties.iter().any(|name| !seen.contains(name)) {
            return Err(error(service, format!("{what} order leaves parameters unmapped; add `...`")));
        }
        if require_closed && object.get("additionalProperties") != Some(&json!(false)) {
            return Err(error(service, format!("{what} params must set additionalProperties = false without `...`")));
        }
    }
    Ok(properties)
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(dead_code)]
struct MethodAttrs {
    doc: Json,
    expose: Json,
    access: Json,
    scope: Json,
    params: Json,
    order: Json,
    result: Json,
    registration: Option<bool>,
    optional: Option<bool>,
    callbacks: Json,
    lua: Json,
    errors: Json,
    poisoned: Json,
    confined: Option<bool>,
    baseline: Option<bool>,
    host_local: Option<bool>,
    lua_unchecked: Option<bool>,
    history_result: Option<bool>,
}

fn parse_method(lua: &Lua, service: &str, method: &str, table: Table) -> mlua::Result<MethodSpec> {
    let mut attr_map = serde_json::Map::new();
    for pair in table.clone().pairs::<String, Value>() {
        let (key, val) = pair?;
        let probe = serde_json::Map::from_iter([(key.clone(), Json::Null)]);
        if serde_json::from_value::<MethodAttrs>(Json::Object(probe)).is_err() {
            return Err(error(service, format!("`{method}` has unknown field `{key}`")));
        }
        let encoded = match val {
            Value::Boolean(b) => Json::Bool(b),
            Value::Nil => Json::Null,
            _ => Json::Number(0.into()),
        };
        attr_map.insert(key, encoded);
    }
    let attrs: MethodAttrs = serde_json::from_value(Json::Object(attr_map)).map_err(mlua::Error::external)?;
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
    let access_declared = table.contains_key("access")?;
    let access = keyword(
        service,
        method,
        &table,
        "access",
        |v| match v {
            "primary" => Some(Access::Primary),
            "peer" => Some(Access::Peer),
            "peer_default" => Some(Access::PeerDefault),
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
    let registration = attrs.registration.unwrap_or(false);
    let optional = attrs.optional.unwrap_or(false);
    let confined = attrs.confined.unwrap_or(false);
    let baseline = attrs.baseline.unwrap_or(false);
    let host_local = attrs.host_local.unwrap_or(false);
    let lua_unchecked = attrs.lua_unchecked.unwrap_or(false);
    let history_result = attrs.history_result.unwrap_or(false);
    if baseline && expose != Expose::Spi {
        return Err(error(service, format!("`{method}`: `baseline = true` requires `expose = \"spi\"`")));
    }
    if baseline && optional {
        return Err(error(service, format!("`{method}`: `baseline = true` cannot be `optional`")));
    }
    let remote_flag = matches!(expose, Expose::Both | Expose::Remote);
    if host_local && !(remote_flag && registration && scope == Scope::Host) {
        return Err(error(
            service,
            format!("`{method}`: `host_local = true` requires remote registration with `scope = \"host\"`"),
        ));
    }
    let params = match table.get::<Value>("params")? {
        Value::Nil => json!({"type":"object","additionalProperties":false}),
        value => mare_shared::lua::strict_lua_to_json(lua, value)?,
    };
    let typed = table.contains_key("params")? || table.contains_key("result")? || registration;
    if history_result && (expose != Expose::Lua || !table.contains_key("result")? || registration) {
        return Err(error(
            service,
            format!("`{method}`: `history_result = true` requires a typed Lua-only non-registration method"),
        ));
    }
    let declared_result = match table.get::<Value>("result")? {
        Value::Nil => None,
        value => Some(mare_shared::lua::strict_lua_to_json(lua, value)?),
    };
    let what = format!("`{method}`");
    let mut order = parse_order_list(service, &what, table.get::<Value>("order")?)?;
    let rest = order.last().is_some_and(|last| last == REST);
    if rest {
        order.pop();
    }
    let remote = matches!(expose, Expose::Both | Expose::Remote);
    if !remote && table.contains_key("access")? {
        return Err(error(service, format!("non-remote method `{method}` cannot declare `access`")));
    }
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
    // Lua-only parameters (`lua`) are named in order but have no schema in params
    let lua_names: BTreeSet<String> = match table.get::<Value>("lua")? {
        Value::Table(map) => map.pairs::<String, Value>().filter_map(|pair| pair.ok().map(|(name, _)| name)).collect(),
        _ => BTreeSet::new(),
    };
    let properties = validate_order_schema(service, &what, &params, &order, rest, &lua_names, true)?;
    let scoped_reg = remote && registration && scope == Scope::Host && !host_local;
    if scoped_reg && properties.contains("scope") {
        return Err(error(service, format!("`{method}`: scope is added by the RPC adapter")));
    }
    if (scope == Scope::Session || scoped_reg) && properties.contains("session_id") {
        return Err(error(service, format!("`{method}`: session_id is added by the RPC adapter")));
    }
    if scope == Scope::Workspace && properties.contains("cwd") {
        return Err(error(service, format!("`{method}`: cwd is added by the RPC adapter")));
    }
    compile(service, &format!("`{method}` params"), &params)?;
    // a result may be any JSON value; validation wraps it the way calls do
    compile(service, &format!("`{method}` result"), &result_wrapper(&result))?;
    let typed = typed || remote;
    // a callback is its LuaLS function type (Lua callers only), or a table declaring its wire
    // schemas so JSON callers can implement it via `callback.call`: { type, params?, order?,
    // result?, optional? }
    let mut callbacks = BTreeMap::new();
    let mut remote_callbacks = BTreeMap::new();
    let shape = || error(service, format!("`{method}` callbacks map each name to its LuaLS function type"));
    match table.get::<Value>("callbacks")? {
        Value::Nil => {}
        Value::Table(map) => {
            for pair in map.pairs::<String, Value>() {
                let (name, value) = pair.map_err(|_| shape())?;
                match value {
                    Value::String(kind) => {
                        callbacks.insert(name, kind.to_str()?.to_owned());
                    }
                    Value::Table(entry) => {
                        let spec = parse_callback(lua, service, method, &name, entry)?;
                        callbacks.insert(name.clone(), spec.luals.clone());
                        remote_callbacks.insert(name, spec);
                    }
                    _ => return Err(shape()),
                }
            }
        }
        _ => return Err(shape()),
    }
    if !remote_callbacks.is_empty() && !registration {
        return Err(error(service, format!("`{method}` has callbacks for JSON callers, so it must be a registration")));
    }
    if !remote_callbacks.is_empty() && properties.contains("callbacks") {
        return Err(error(service, format!("`{method}`: callbacks is reserved by the RPC adapter")));
    }
    if let Some((name, _)) = callbacks.iter().find(|(_, t)| !t.starts_with("fun(")) {
        return Err(error(service, format!("`{method}` callback `{name}` needs a LuaLS function type (`fun(...)`)")));
    }
    if !callbacks.is_empty() && !rest {
        return Err(error(service, format!("`{method}` callbacks are fields of the trailing opts (`...`)")));
    }
    // Lua-only parameters (positional or opts fields): Lua values with no wire form (functions,
    // tables holding them), passed to the provider as they are, typed for LuaLS. They live in
    // the same map as callbacks: neither is encoded nor checked against `params`.
    match table.get::<Value>("lua")? {
        Value::Nil => {}
        Value::Table(map) => {
            for pair in map.pairs::<String, String>() {
                let (name, kind) = pair.map_err(|_| {
                    error(service, format!("`{method}` lua maps each Lua-only parameter to its LuaLS type"))
                })?;
                if remote && (!rest || order.contains(&name)) {
                    return Err(error(
                        service,
                        format!("`{method}` is exported to JSON callers; Lua-only parameters have no wire form"),
                    ));
                }
                if !rest && !order.contains(&name) {
                    return Err(error(
                        service,
                        format!("`{method}` Lua-only parameter `{name}` is not in order and there are no opts"),
                    ));
                }
                callbacks.insert(name, kind);
            }
        }
        _ => return Err(error(service, format!("`{method}` lua maps each Lua-only parameter to its LuaLS type"))),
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
    let poisoned = keyword(
        service,
        method,
        &table,
        "poisoned",
        |v| match v {
            "allow" => Some(Some(true)),
            "deny" => Some(Some(false)),
            _ => None,
        },
        None,
    )?;
    Ok(MethodSpec {
        doc,
        expose,
        access,
        access_declared,
        scope,
        params,
        order,
        rest,
        result,
        registration,
        optional,
        typed,
        callbacks,
        remote_callbacks,
        errors,
        poisoned,
        confined,
        baseline,
        host_local,
        lua_unchecked,
        history_result,
    })
}

fn parse_callback(lua: &Lua, service: &str, method: &str, name: &str, entry: Table) -> mlua::Result<CallbackSpec> {
    for key in entry.clone().pairs::<String, Value>() {
        let key = key?.0;
        if !matches!(key.as_str(), "type" | "params" | "order" | "result" | "update" | "optional") {
            return Err(error(service, format!("`{method}` callback `{name}` has unknown field `{key}`")));
        }
    }
    let luals: String = entry.get::<Option<String>>("type")?.unwrap_or_default();
    let params = match entry.get::<Value>("params")? {
        Value::Nil => json!({"type":"object","additionalProperties":false}),
        value => mare_shared::lua::strict_lua_to_json(lua, value)?,
    };
    let what = format!("`{method}` callback `{name}`");
    let order = parse_order_list(service, &what, entry.get::<Value>("order")?)?;
    validate_order_schema(service, &what, &params, &order, false, &BTreeSet::new(), false)?;
    compile(service, &format!("{what} params"), &params)?;
    let result = match entry.get::<Value>("result")? {
        Value::Nil => json!({}),
        value => mare_shared::lua::strict_lua_to_json(lua, value)?,
    };
    compile(service, &format!("{what} result"), &result_wrapper(&result))?;
    let update = match entry.get::<Value>("update")? {
        Value::Nil => None,
        value => {
            let schema = mare_shared::lua::strict_lua_to_json(lua, value)?;
            compile(service, &format!("{what} update"), &result_wrapper(&schema))?;
            Some(schema)
        }
    };
    Ok(CallbackSpec {
        luals,
        params,
        order,
        result,
        update,
        optional: entry.get::<Option<bool>>("optional")?.unwrap_or(false),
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

fn parse_essential(name: &str, contract: &Table) -> mlua::Result<bool> {
    match contract.get::<Value>("essential")? {
        Value::Nil => Ok(false),
        Value::Boolean(b) => Ok(b),
        _ => Err(error(name, "`essential` must be a boolean")),
    }
}

fn parse_one(lua: &Lua, name: &str, contract: Table) -> mlua::Result<ServiceContract> {
    let essential = parse_essential(name, &contract)?;
    let has_methods = contract.contains_key("methods")?;
    let has_legacy = contract.contains_key("required")?
        || contract.contains_key("optional")?
        || contract.contains_key("poisoned")?;
    let has_events = contract.contains_key("events")?;
    if !has_methods && !has_legacy && has_events {
        for key in contract.clone().pairs::<String, Value>() {
            let key = key?.0;
            if !matches!(key.as_str(), "doc" | "events" | "owner" | "essential") {
                return Err(error(name, format!("unknown field `{key}`")));
            }
        }
        if essential {
            return Err(error(name, "event-only contract root cannot be `essential`"));
        }
        let owner: String = contract
            .get::<Option<String>>("owner")?
            .filter(|s| service_name(s))
            .ok_or_else(|| error(name, "event-only contract root must declare a valid `owner` service"))?;
        if !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_lowercase()
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        {
            let events = super::contract_events::parse_events(lua, name, &owner, contract.get("events")?)?;
            return Ok(ServiceContract { doc: contract.get("doc")?, owner: Some(owner), events, ..Default::default() });
        }
        return Err(error(name, "event root names are lowercase letters, digits, `_` and `-`"));
    }
    if has_methods {
        if !service_name(name) {
            return Err(error(name, "service names are lowercase letters, digits, `_` and `-`"));
        }
        for key in contract.clone().pairs::<String, Value>() {
            let key = key?.0;
            if !matches!(key.as_str(), "doc" | "methods" | "errors" | "essential" | "events") {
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
        let events = super::contract_events::parse_events(lua, name, name, contract.get("events")?)?;
        let poisoned_allow = if methods.values().any(|spec| spec.poisoned.is_some()) {
            Some(
                methods
                    .iter()
                    .filter(|(_, spec)| spec.poisoned == Some(true))
                    .map(|(method, _)| method.clone())
                    .collect(),
            )
        } else {
            None
        };
        let (optional, required): (Vec<_>, Vec<_>) = methods.iter().partition(|(_, spec)| spec.optional);
        return Ok(ServiceContract {
            required: required.into_iter().map(|(name, _)| name.clone()).collect(),
            optional: optional.into_iter().map(|(name, _)| name.clone()).collect(),
            doc: contract.get("doc")?,
            methods,
            errors,
            full: true,
            essential,
            poisoned_allow,
            owner: None,
            events,
        });
    }
    for key in contract.clone().pairs::<String, Value>() {
        let (key, _) = key?;
        if !matches!(key.as_str(), "required" | "optional" | "essential" | "poisoned" | "spi" | "events") {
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
    let mut required = list("required")?;
    let mut optional = list("optional")?;
    let mut spi_methods = BTreeMap::new();
    match contract.get::<Value>("spi")? {
        Value::Nil => {}
        Value::Table(t) => {
            for row in t.pairs::<String, Table>() {
                let (method, table) = row?;
                if !method_name(&method) || spi_methods.len() >= MAX_METHODS {
                    return Err(error(name, format!("invalid SPI method name `{method}`")));
                }
                let spec = parse_method(lua, name, &method, table)?;
                if spec.expose != Expose::Spi {
                    return Err(error(name, format!("`spi.{method}` must declare `expose = \"spi\"`")));
                }
                if spec.optional {
                    optional.push(method.clone());
                } else {
                    required.push(method.clone());
                }
                spi_methods.insert(method, spec);
            }
        }
        _ => return Err(error(name, "`spi` must be a table of method specifications")),
    }
    let mut seen = BTreeSet::new();
    for method in required.iter().chain(&optional) {
        if method.is_empty() || !seen.insert(method) {
            return Err(error(name, format!("empty or duplicate method `{method}`")));
        }
    }
    let poisoned_allow = match contract.get::<Value>("poisoned")? {
        Value::Nil => None,
        Value::Table(map) => {
            let mut allow = BTreeSet::new();
            for pair in map.pairs::<Value, Value>() {
                let (method, policy) = pair?;
                let Value::String(method) = method else {
                    return Err(error(name, "`poisoned` keys must be method names"));
                };
                let method = method.to_str()?.to_owned();
                if !method_name(&method) {
                    return Err(error(name, format!("`poisoned` invalid method name `{method}`")));
                }
                match policy {
                    Value::String(s) if s.to_str()? == "allow" => {
                        allow.insert(method);
                    }
                    Value::String(s) if s.to_str()? == "deny" => {}
                    _ => {
                        return Err(error(name, format!("`poisoned.{method}` must be \"allow\" or \"deny\"")));
                    }
                }
            }
            Some(allow)
        }
        _ => return Err(error(name, "`poisoned` must be a table")),
    };
    let events = super::contract_events::parse_events(lua, name, name, contract.get("events")?)?;
    Ok(ServiceContract {
        required,
        optional,
        doc: None,
        methods: spi_methods,
        errors: BTreeMap::new(),
        full: false,
        essential,
        poisoned_allow,
        owner: None,
        events,
    })
}

/// Read service contracts without inferring them from any provider implementation.
pub fn parse_contracts(lua: &Lua, value: Value) -> mlua::Result<BTreeMap<String, ServiceContract>> {
    let Value::Table(contracts) = value else {
        return Err(mlua::Error::runtime("service contracts must be a table"));
    };
    let mut out = BTreeMap::new();
    let mut seen_events = BTreeSet::new();
    for entry in contracts.pairs::<String, Table>() {
        let (name, contract) = entry?;
        if name.is_empty() {
            return Err(mlua::Error::runtime("service contract name is empty"));
        }
        let parsed = parse_one(lua, &name, contract)?;
        for spec in parsed.events.values() {
            if !seen_events.insert(spec.name.clone()) {
                return Err(error(&name, format!("duplicate event `{}` across contracts", spec.name)));
            }
        }
        out.insert(name, parsed);
    }
    Ok(out)
}

/// Policy decision point names declared across a Lua `contracts` manifest (`mode = "policy"`).
pub fn policy_points_from_lua(lua: &Lua, value: Value) -> mlua::Result<Vec<String>> {
    let mut points = Vec::new();
    for contract in parse_contracts(lua, value)?.into_values() {
        for spec in contract.events.into_values() {
            if spec.mode == mare_protocol::EventMode::Policy {
                points.push(spec.name);
            }
        }
    }
    Ok(points)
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

/// Event catalog entries for `mare rpc schema` (`PROTOCOL_EVENTS` merged with built-in contract `events`).
pub fn rpc_events(lua: &Lua, contracts: Value) -> mlua::Result<BTreeMap<String, Json>> {
    let mut out = BTreeMap::new();
    for info in mare_protocol::event_registry::list_events() {
        let key = info.name.clone();
        out.insert(key, serde_json::to_value(info).map_err(mlua::Error::runtime)?);
    }
    for (_, contract) in parse_contracts(lua, contracts)? {
        for spec in contract.events.values() {
            if out.contains_key(&spec.name) {
                return Err(mlua::Error::runtime(format!("event `{}` declared twice", spec.name)));
            }
            out.insert(spec.name.clone(), serde_json::to_value(spec.to_info()).map_err(mlua::Error::runtime)?);
        }
    }
    Ok(out)
}

/// Expanded protocol `components` JSON Schemas serialized as a Lua table expression (no `$ref`).
pub fn protocol_components_lua() -> String {
    fn write_lua(val: &Json, out: &mut String) {
        use std::fmt::Write as _;
        match val {
            Json::Null => out.push_str("nil"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => {
                let _ = write!(out, "{n}");
            }
            Json::String(s) => {
                out.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Json::Array(items) => {
                out.push('{');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_lua(item, out);
                }
                out.push('}');
            }
            Json::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push('[');
                    write_lua(&Json::String(k.clone()), out);
                    out.push_str("] = ");
                    write_lua(v, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_lua(&mare_protocol::protocol_components(), &mut out);
    out
}

/// Positional Lua arguments → the arguments object, the inverse of [`ADAPTER`]. Each parameter
/// maps once: an opts field never overrides a positional parameter.
/// Mark the positional Lua arguments with the shapes their shaped JSON object has
/// (lua::apply_shape): named parameters by name, the trailing opts table field by field.
pub(crate) fn mark_arguments(lua: &Lua, spec: &MethodSpec, args: &mlua::MultiValue, object: &Json) -> mlua::Result<()> {
    // check first, change nothing: a call refused for a conflict leaves the caller's tables alone
    mark_arguments_with(lua, spec, args, object, mare_shared::lua::ShapeMarks::dry())?;
    mark_arguments_with(lua, spec, args, object, mare_shared::lua::ShapeMarks::default())
}

fn mark_arguments_with(
    lua: &Lua,
    spec: &MethodSpec,
    args: &mlua::MultiValue,
    object: &Json,
    mut marks: mare_shared::lua::ShapeMarks,
) -> mlua::Result<()> {
    for (index, value) in args.iter().enumerate() {
        match spec.order.get(index) {
            Some(key) => {
                if let Some(shaped) = object.get(key) {
                    mare_shared::lua::apply_shape_with(lua, value, shaped, &mut marks)?;
                }
            }
            None => {
                // the opts table as a whole: its fields' shaped values (callbacks stay out). As a
                // whole, the same table also passed in another place for other shapes is found
                // and the call refused (a top-level value has no parent to copy it in)
                if let (Value::Table(options), Some(object)) = (value, object.as_object()) {
                    let mut fields = serde_json::Map::new();
                    for pair in options.clone().pairs::<Value, Value>() {
                        if let (Value::String(key), _) = pair? {
                            let key = key.to_str()?.to_string();
                            if !spec.order.contains(&key)
                                && let Some(shaped) = object.get(&key)
                            {
                                fields.insert(key, shaped.clone());
                            }
                        }
                    }
                    mare_shared::lua::apply_shape_with(lua, value, &Json::Object(fields), &mut marks)?;
                }
            }
        }
    }
    Ok(())
}

pub fn positional_object(lua: &Lua, spec: &MethodSpec, args: mlua::MultiValue) -> mlua::Result<Json> {
    let props = spec.params.get("properties").and_then(Json::as_object);
    let prop_names: BTreeSet<&str> = props.map(|map| map.keys().map(String::as_str).collect()).unwrap_or_default();
    let mut obj = positional_fields(lua, &spec.order, spec.rest, &spec.callbacks, &prop_names, args.clone())?;
    // If a hybrid `table|fun(...)` parameter in `params.required` (like `tools.register`'s
    // `parameters`) was passed as a Lua function in trailing opts, satisfy required-object presence
    // for contract parameter validation while keeping the original Lua function intact.
    if spec.rest
        && let Some(props) = props
        && let Some(required) = spec.params.get("required").and_then(Json::as_array)
        && let Some(Value::Table(options)) = args.get(spec.order.len())
        && let Some(map) = obj.as_object_mut()
    {
        for (name, kind) in &spec.callbacks {
            if required.iter().any(|v| v.as_str() == Some(name.as_str()))
                && kind.contains("fun(")
                && props.contains_key(name)
                && !map.contains_key(name)
                && matches!(options.get::<Value>(name.as_str())?, Value::Function(_))
            {
                let placeholder = match props.get(name).and_then(|s| s.get("type")).and_then(Json::as_str) {
                    Some("string") => json!("_"),
                    Some("array") => json!([]),
                    Some("boolean") => json!(false),
                    Some("integer") => json!(1),
                    Some("number") => json!(0),
                    _ => json!({}),
                };
                map.insert(name.clone(), placeholder);
            }
        }
    }
    Ok(obj)
}

pub(crate) fn positional_fields(
    lua: &Lua,
    order: &[String],
    rest: bool,
    callbacks: &BTreeMap<String, String>,
    wire_props: &BTreeSet<&str>,
    args: mlua::MultiValue,
) -> mlua::Result<Json> {
    let limit = order.len() + usize::from(rest);
    if args.len() > limit {
        return Err(mlua::Error::runtime(format!("too many arguments (at most {limit})")));
    }
    let mut object = serde_json::Map::new();
    for (index, value) in args.into_iter().enumerate() {
        if value.is_nil() {
            continue;
        }
        // a Lua-only positional parameter has no wire form: not encoded, not checked
        if order.get(index).is_some_and(|key| callbacks.contains_key(key)) {
            continue;
        }
        // Lua-only callback fields of the opts table stay out of the encoded arguments; hybrid
        // fields declared in `params.properties` keep their non-function wire value.
        let value = match (&value, order.get(index)) {
            (Value::Table(options), None) if !callbacks.is_empty() => {
                let copy = lua.create_table()?;
                for pair in options.pairs::<Value, Value>() {
                    let (key, field) = pair?;
                    let callback = matches!(&key, Value::String(k) if callbacks.iter().any(|(c, kind)| {
                        k.as_bytes().as_ref() == c.as_bytes()
                            && (!wire_props.contains(c.as_str())
                                || !kind.contains("fun(")
                                || matches!(field, Value::Function(_)))
                    }));
                    if !callback {
                        copy.raw_set(key, field)?;
                    }
                }
                Value::Table(copy)
            }
            _ => value,
        };
        let value = mare_shared::lua::strict_lua_to_json(lua, value)?;
        match order.get(index) {
            Some(key) => {
                object.insert(key.clone(), value);
            }
            None => {
                let Json::Object(options) = value else {
                    return Err(mlua::Error::runtime("options must be a table"));
                };
                for (key, value) in options {
                    if object.contains_key(&key) || order.iter().any(|name| name == &key) {
                        return Err(mlua::Error::runtime(format!("option `{key}` is also a positional parameter")));
                    }
                    object.insert(key, value);
                }
            }
        }
    }
    Ok(Json::Object(object))
}

/// Does `result`'s schema explicitly allow `null`? Only then may a typed method return explicit `nil`.
pub(crate) fn allows_null(result: &Json) -> bool {
    let has_null_type = match result.get("type") {
        Some(Json::String(kind)) => kind == "null",
        Some(Json::Array(kinds)) => kinds.iter().any(|k| k.as_str() == Some("null")),
        _ => false,
    };
    has_null_type
        || ["anyOf", "oneOf"]
            .iter()
            .any(|key| result.get(key).and_then(Json::as_array).is_some_and(|arms| arms.iter().any(allows_null)))
}

/// How a contract method's Lua results become its one result, shared by the JSON adapter and
/// the Lua proxy: `nil, message` raises the message; an explicit `nil` without a message is an
/// error unless `nullable` (`result` schema allows `null`); no value at all is a mutation's `{}`.
pub(crate) const SETTLE: &str = r#"
local name, nullable, r = ...
if r.n == 0 then return {} end
if r[1] == nil then
  if r[2] ~= nil then error(r[2], 0) end
  if nullable then return nil end
  -- the same coded value the Lua guard gives (invalid_result), not text
  error({ code = "invalid_result", message = ("%s: returned nil"):format(name) }, 0)
end
return r[1]
"#;

/// One generic Lua adapter per method: JSON arguments → the provider's positional call.
/// Parameters named by `order` are positional; with `...` the remaining ones form the opts
/// table. The provider's results are settled by [`SETTLE`].
pub(crate) const ADAPTER: &str = r#"
local name, order, rest, nullable, settle = ...
local n, member = #order, {}
for i = 1, n do member[order[i]] = true end
-- a mare.Service's method takes its arguments after self; the caller is the ctx the service was
-- read through (`self.ctx`)
return function(impl, args)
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
  -- a traced method is a callable table
  local f = impl[name]
  if f == nil then error(("service method `%s` is not implemented"):format(name), 0) end
  return settle(name, nullable, table.pack(f(impl, table.unpack(values, 1, count))))
end
"#;

pub use super::contract_events::{
    CORE_ONLY_EVENT_ROOTS, EventRetain, EventScope, EventSpec, is_protocol_reserved_event_root, valid_event_kebab_name,
};
pub use super::luals::{luals_events, luals_schema_type, luals_types};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_callbacks_declare_wire_params_and_catalog_schemas() {
        let lua = Lua::new();
        let value: Value = lua
            .load(
                r#"return {
                    watcher = {
                        methods = {
                            watch = {
                                doc = "watch with a remote callback",
                                expose = "both",
                                registration = true,
                                params = {
                                    type = "object",
                                    properties = { prefix = { type = "string" } },
                                    required = { "prefix" },
                                    additionalProperties = false,
                                },
                                order = { "prefix", "..." },
                                callbacks = {
                                    greet = {
                                        type = "fun(name: string): string",
                                        params = {
                                            type = "object",
                                            properties = { name = { type = "string" } },
                                            required = { "name" },
                                            additionalProperties = false,
                                        },
                                        order = { "name" },
                                        result = { type = "string" },
                                    },
                                    done = {
                                        type = "fun()",
                                        optional = true,
                                    },
                                },
                            },
                        },
                    },
                }"#,
            )
            .eval()
            .unwrap();
        let parsed = parse_contracts(&lua, value).unwrap();
        let spec = &parsed["watcher"].methods["watch"];
        assert_eq!(spec.remote_callbacks.len(), 2);
        let wire = spec.wire_params();
        assert!(wire["properties"]["callbacks"].is_object(), "{wire}");
        assert!(wire["required"].as_array().unwrap().contains(&json!("callbacks")), "{wire}");
        let described = spec.describe();
        assert_eq!(described["callbacks"]["greet"]["order"], json!(["name"]), "{described}");
        assert_eq!(described["callbacks"]["greet"]["result"], json!({"type": "string"}), "{described}");
        assert_eq!(described["callbacks"]["done"]["optional"], json!(true), "{described}");

        let non_reg: Value = lua
            .load(
                r#"return {
                    bad = {
                        methods = {
                            call = {
                                doc = "not a registration",
                                expose = "both",
                                order = { "..." },
                                result = { type = "string" },
                                callbacks = { cb = { type = "fun()" } },
                            },
                        },
                    },
                }"#,
            )
            .eval()
            .unwrap();
        let err = parse_contracts(&lua, non_reg).unwrap_err().to_string();
        assert!(err.contains("registration"), "{err}");
    }

    #[test]
    fn remote_callbacks_reject_property_conflicts_and_invalid_callback_order() {
        let lua = Lua::new();
        for (label, snippet) in [
            (
                "callbacks property conflict",
                r#"return { svc = { methods = { watch = {
                    doc = "conflict", expose = "both", registration = true,
                    params = { type = "object", properties = { callbacks = { type = "array" } }, additionalProperties = false },
                    order = { "callbacks", "..." },
                    callbacks = { cb = { type = "fun()" } },
                } } } }"#,
            ),
            (
                "duplicate callback order",
                r#"return { svc = { methods = { watch = {
                    doc = "dup", expose = "both", registration = true,
                    order = { "..." },
                    callbacks = { cb = {
                        type = "fun(a: string)",
                        params = { type = "object", properties = { a = { type = "string" } }, additionalProperties = false },
                        order = { "a", "a" },
                    } },
                } } } }"#,
            ),
            (
                "sparse callback order",
                r#"return { svc = { methods = { watch = {
                    doc = "sparse", expose = "both", registration = true,
                    order = { "..." },
                    callbacks = { cb = {
                        type = "fun(a: string)",
                        params = { type = "object", properties = { a = { type = "string" } }, additionalProperties = false },
                        order = { [1] = "a", [3] = "a" },
                    } },
                } } } }"#,
            ),
            (
                "uncovered callback property",
                r#"return { svc = { methods = { watch = {
                    doc = "uncovered", expose = "both", registration = true,
                    order = { "..." },
                    callbacks = { cb = {
                        type = "fun(a: string)",
                        params = { type = "object", properties = { a = { type = "string" }, b = { type = "string" } }, required = { "b" }, additionalProperties = false },
                        order = { "a" },
                    } },
                } } } }"#,
            ),
        ] {
            let value: Value = lua.load(snippet).eval().unwrap();
            let err = parse_contracts(&lua, value).expect_err(label).to_string();
            assert!(!err.is_empty(), "{label}");
        }
    }

    #[test]
    fn workspace_scope_adds_required_cwd_and_rejects_declared_cwd() {
        let lua = Lua::new();
        let valid: Value = lua
            .load(
                r#"return { ws = { methods = { get = {
                    doc = "read workspace", expose = "both", scope = "workspace",
                    params = { type = "object", properties = {}, additionalProperties = false },
                    result = { type = "object" },
                } } } }"#,
            )
            .eval()
            .unwrap();
        let parsed = parse_contracts(&lua, valid).unwrap();
        let wire = parsed["ws"].methods["get"].wire_params();
        assert_eq!(wire["properties"]["cwd"], json!({ "type": "string" }));
        assert!(wire["required"].as_array().unwrap().contains(&json!("cwd")));

        let dup: Value = lua
            .load(
                r#"return { ws = { methods = { get = {
                    doc = "conflict", expose = "both", scope = "workspace",
                    params = { type = "object", properties = { cwd = { type = "string" } }, additionalProperties = false },
                    order = { "cwd" },
                    result = { type = "object" },
                } } } }"#,
            )
            .eval()
            .unwrap();
        let err = parse_contracts(&lua, dup).unwrap_err().to_string();
        assert!(err.contains("cwd"), "{err}");
    }
}
