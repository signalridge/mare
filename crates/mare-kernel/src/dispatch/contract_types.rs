//! Service contract method and metadata type definitions.

use std::collections::BTreeMap;

use serde_json::{Value as Json, json};

use super::contracts::{Access, Expose, MethodProvider, REST, ReleaseOn, Scope};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSpec {
    pub doc: String,
    pub expose: Expose,
    pub provider: MethodProvider,
    pub access: Access,
    /// True when the contract table explicitly specified `access = ...` (used to enforce
    /// non-remote methods must not declare `access`).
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
    /// Optional LuaLS return types for Lua-only/multi-return methods whose Lua return shape
    /// cannot be expressed by a single JSON Schema value (does not affect wire schemas).
    pub lua_result: Option<Vec<String>>,
    /// Lua returns a disposer; JSON callers get `{registration_id}`.
    pub registration: bool,
    /// Kernel reserves a registration ID ahead of invocation and injects `{ id = registration_id }`
    /// as the provider method's trailing `mare.RegistrationContext` argument.
    pub registration_context: bool,
    pub optional: bool,
    /// Option fields a Lua caller may pass as functions (`login`'s `say`/`ask`/`choose`), each
    /// with its LuaLS function type. They have no wire form: JSON callers never send them, the
    /// proxy does not encode them.
    pub callbacks: BTreeMap<String, String>,
    /// Callbacks a JSON caller may also implement (table form of `callbacks`): each becomes a
    /// `callback.call` reverse request checked against these schemas.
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
    /// `Scope::Host` method that always executes on the anchor host rather than routing via `session_id` / default session.
    pub host_anchor: bool,
    /// Parameter key on a `Scope::Host` registration that supersedes prior registrations of the same method when `replace = true`.
    pub replace_key: Option<String>,
    /// Optional parameter key validated as an RPC-safe identifier (`^[A-Za-z0-9_-]{1,64}$`) at the RPC edge.
    pub remote_identifier_key: Option<String>,
    /// Automatic release trigger for registrations held by a client connection.
    pub release_on: ReleaseOn,
    /// Remote session-scoped method whose optional `viewport` argument updates the caller's shell viewport.
    pub updates_viewport: bool,
    /// Remote read-only method allowed for view-only browser clients (`Principal::Viewer`).
    pub viewer_read: bool,
    /// When true on a scoped registration, callers must pass an explicit `session_id` or `scope = "all"` (no implicit default).
    pub require_explicit_scope: bool,
    /// Named capabilities from the service contract that the active provider must implement for this method.
    pub requires_capabilities: Vec<String>,
    /// Service-level flag: RPC calls targeting a named session runtime enforce multi-host project scope.
    pub project_scoped: bool,
    /// Skip JSON-schema parameter/result checks on the in-process Lua guard when the Lua implementation validates itself or returns non-JSON/multi-value Lua results.
    pub lua_unchecked: bool,
    /// Lua-only history results use the existing larger, finite history conversion budget.
    pub history_result: bool,
    /// Lua-only methods that raise structured tables carrying a string `kind` field pass those tables through to in-process Lua callers instead of settling them into `internal`.
    pub lua_kind_errors: bool,
    /// Whether the Lua method is async and should be annotated with `---@async`.
    pub lua_async: bool,
    /// Lua-only synchronous method whose `mare.Service` wrapper switches owner via
    /// `prims.owner.enter_sync` on the caller's exact coroutine rather than `prims.owner.enter`.
    pub lua_sync: bool,
}

/// A callback a JSON caller can implement: its LuaLS function type, named parameters schema (mapped
/// from the provider's positional arguments via `order`), result schema, optionality, and optional
/// incremental `update` schema (`callback.update`).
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
    /// JSON Schema of the error's `data` (absent data is checked as `{}`); without one, no data.
    pub data: Option<Json>,
}

/// One named capability declared by a service contract (`capabilities = { name = { method, doc } }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilitySpec {
    pub method: String,
    pub doc: String,
}

/// One named LuaLS class derived from a service contract schema (`types = { stem = { class, schema, ... } }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedTypeSpec {
    pub class: String,
    pub doc: Option<String>,
    pub schema: Json,
    /// Required field names for the generated LuaLS class (when `None`, falls back to `schema["required"]`).
    pub required: Option<Vec<String>>,
    /// Lua-only runtime fields not exposed on the wire JSON Schema (field name -> LuaLS type).
    pub lua_fields: BTreeMap<String, String>,
}

impl MethodSpec {
    pub fn remote(&self) -> bool {
        self.expose == Expose::Both
    }
    pub fn is_host(&self) -> bool {
        self.provider == MethodProvider::Host
    }
    #[cfg(test)]
    pub fn provider_name(&self) -> &'static str {
        self.provider.as_str()
    }
    pub fn expose_name(&self) -> &'static str {
        match self.expose {
            Expose::Lua => "lua",
            Expose::Both => "both",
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
        if self.is_host() {
            entry["provider"] = json!("host");
        }
        if self.history_result {
            entry["history_result"] = json!(true);
        }
        if !self.requires_capabilities.is_empty() {
            entry["requires_capabilities"] = json!(self.requires_capabilities);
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
