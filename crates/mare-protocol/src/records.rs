//! Session-owned custom records, shared across Lua services and RPC controllers.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RecordData {
    Object(serde_json::Map<String, Value>),
    Array(Vec<Value>),
}

/// Session-owned custom record write. Sync acknowledges fsync, not merely file creation.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRecordParams {
    pub kind: String,
    pub data: RecordData,
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(default, rename = "expected_epoch", alias = "expectedEpoch", skip_serializing_if = "Option::is_none")]
    pub expected_epoch: Option<String>,
    #[serde(default)]
    pub sync: bool,
    #[serde(default)]
    pub persist: bool,
}

/// Read custom records of `kind` for the expected session owner.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRecordsParams {
    pub kind: String,
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(default, rename = "expected_epoch", alias = "expectedEpoch", skip_serializing_if = "Option::is_none")]
    pub expected_epoch: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecordResult {
    pub written: bool,
    pub durable: bool,
    pub session_id: String,
    #[serde(default, rename = "session_epoch", alias = "sessionEpoch", skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
}
