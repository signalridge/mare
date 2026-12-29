//! The input editor's settings on the wire (`ui.editor_config`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct UiEditorConfigParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
    /// Transient placeholder of the empty editor while idle; `null` removes it, absent leaves it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<Option<String>>,
}
