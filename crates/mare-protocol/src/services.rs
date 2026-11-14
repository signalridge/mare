//! Declared JSON service interfaces; provider-specific names never enter host dispatch.
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn object() -> Value {
    serde_json::json!({})
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MethodSpec {
    pub parameters: Value,
    pub result: Value,
    /// Positional Lua arguments, in order, mapped to keys of the JSON parameters object.
    #[serde(default)]
    pub param_order: Vec<String>,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodInfo {
    pub parameters: Value,
    pub result: Value,
    #[serde(default)]
    pub unconfined: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceInfo {
    pub name: String,
    pub methods: BTreeMap<String, MethodInfo>,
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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallbackParams {
    pub registration_id: String,
    pub service: String,
    pub method: String,
    pub arguments: Value,
    /// Server-derived correlation only; not a permission grant or a client-supplied id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_id: Option<String>,
}
