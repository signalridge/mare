//! Session-bound output recovery. No RPC method accepts a host filesystem path.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputSpillParams {
    pub content: String,
    #[serde(default)]
    pub backend: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutputSpillResult {
    pub handle: String,
    pub size: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputReadParams {
    pub handle: String,
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub offset: Option<usize>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 2000))]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutputReadResult {
    pub content: String,
    pub more: bool,
    pub next_byte: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputReleaseParams {
    pub handle: String,
}

/// The per-operation byte ceiling; wire base64 has its corresponding encoded ceiling.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_OUTPUT_BASE64: usize = 11184812;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputSpillBytesParams {
    #[serde(default)]
    pub backend: Option<String>,
    /// Strict padded standard base64, without whitespace.
    #[schemars(length(max = 11184812))]
    pub data: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputReadBytesParams {
    pub handle: String,
    #[serde(default)]
    pub cursor: Option<u64>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 8388608))]
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutputReadBytesResult {
    pub data: String,
    pub more: bool,
    pub next_byte: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputBackendInfo {
    pub name: String,
    pub selected: bool,
}
