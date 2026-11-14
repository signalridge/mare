//! C16 script protocol contracts, kept independent of the generic host-tool gateway.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxWaitParams {
    pub id: String,
    #[serde(default)]
    pub yield_time_ms: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub terminate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxCellResult {
    pub cell_id: String,
    pub status: String,
    pub content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub is_error: bool,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_unconfirmed: Option<bool>,
}

/// Missing means provider default; explicit null disables only the elapsed deadline.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SandboxTimeout {
    Millis(u64),
    Disabled(()),
}

fn sandbox_timeout<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<SandboxTimeout>, D::Error> {
    Ok(Some(match Option::<u64>::deserialize(deserializer)? {
        Some(ms) => SandboxTimeout::Millis(ms),
        None => SandboxTimeout::Disabled(()),
    }))
}

/// Controlled script request; capabilities are existing tool names, never executable host code.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxRunParams {
    pub id: String,
    pub code: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, deserialize_with = "sandbox_timeout")]
    pub timeout_ms: Option<SandboxTimeout>,
    #[serde(default)]
    pub yield_time_ms: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub state_owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCancelParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxRunResult {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub is_error: bool,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_unconfirmed: Option<bool>,
    #[serde(default)]
    pub output_items: Vec<Value>,
}
