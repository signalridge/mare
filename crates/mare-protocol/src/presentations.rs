//! Generic Markdown documents using the existing UI component-description format.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarkdownViewport {
    #[schemars(range(min = 1, max = 10000))]
    pub width: Option<u16>,
    #[schemars(range(min = 1, max = 10000))]
    pub height: Option<u16>,
    /// This consumer can display image data. Does not alter native terminal capabilities.
    pub supports_images: Option<bool>,
    /// This consumer resolves output-backed image references through the same connection.
    pub supports_artifact_images: Option<bool>,
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarkdownPresentParams {
    #[schemars(length(min = 1, max = 256))]
    pub id: String,
    #[schemars(length(max = 8388608))]
    pub source: String,
    pub viewport: Option<MarkdownViewport>,
    #[serde(default)]
    pub replay: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarkdownIdParams {
    #[schemars(length(min = 1, max = 256))]
    pub id: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownPresentation {
    pub id: String,
    pub source: String,
    pub revision: u64,
    pub generation: u64,
    pub session_id: Option<String>,
    pub session_generation: Option<String>,
    pub pending: usize,
    pub enhanced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// Existing Node description. Image bytes become bounded canonical base64 `data`; no paths,
    /// callbacks, tokens, or userdata. Deserialize via mare.ui.node_from_wire in a Lua frontend.
    pub node: Value,
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownPresenter {
    pub language: String,
    pub requires_artifact_images: bool,
    pub preview: bool,
    pub timeout_ms: u64,
}

/// JSON payload of an image resource key in the built-in `output` namespace. The locator is
/// opaque and must be read on the originating RPC connection; these facts grant no access.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputImageKey {
    pub session_id: String,
    pub generation: String,
    pub handle: String,
    #[schemars(length(min = 64, max = 64), regex(pattern = "^[0-9a-f]{64}$"))]
    pub sha256: String,
}
