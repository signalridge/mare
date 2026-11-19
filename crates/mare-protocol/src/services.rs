//! Declared JSON service interfaces; provider-specific names never enter host dispatch.
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn object() -> Value {
    serde_json::json!({})
}

/// A method of a registered service. For a service that already has a contract, omit
/// parameters, result and param_order: the remote implements the declared interface.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Positional Lua arguments, in order, mapped to keys of the JSON parameters object.
    #[serde(default)]
    pub param_order: Vec<String>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub doc: String,
    /// The same contract model as Lua (SPEC 5.8.1): `both` (default for a registration),
    /// `remote` or `lua`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expose: Option<String>,
    /// `primary` (default: never grantable to a peer) or `peer` (grantable by `peer.allow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// `host` (default), `workspace` or `session`: a session method takes `session_id` and its
    /// callback is bound to that session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// One contract method as callers see it (the runtime catalog, like `nvim_get_api_info`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodInfo {
    pub doc: String,
    /// `both` or `remote`: only remotely callable methods are listed.
    pub expose: String,
    /// `primary` (never grantable to a peer) or `peer` (grantable by `peer.allow`).
    pub access: String,
    /// `host`, `workspace` or `session`; a session method takes a required `session_id`.
    pub scope: String,
    pub parameters: Value,
    /// Positional Lua arguments; a trailing `...` is the opts table of the remaining ones.
    pub order: Vec<String>,
    pub result: Value,
    /// Lua gets a disposer; JSON callers get `{registration_id}` for `registrations.release`.
    pub registration: bool,
    pub optional: bool,
    pub unconfined: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub methods: BTreeMap<String, MethodInfo>,
}

/// Release one registration this connection holds; answered once it is withdrawn.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseParams {
    pub registration_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseResult {
    /// this connection held the registration and it is withdrawn now (false for an unknown,
    /// foreign or already released id)
    pub removed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallParams {
    pub service: String,
    pub method: String,
    #[serde(default = "object")]
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterParams {
    pub name: String,
    pub methods: BTreeMap<String, MethodSpec>,
    #[serde(default)]
    pub replace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::RegistrationScopeKind>,
    #[serde(default, alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnregisterParams {
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnregisterResult {
    pub removed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallbackParams {
    pub registration_id: String,
    pub service: String,
    pub method: String,
    pub arguments: Value,
    /// Server-derived correlation only; not a permission grant or a client-supplied id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_id: Option<String>,
    /// The session a session-scoped call is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}
