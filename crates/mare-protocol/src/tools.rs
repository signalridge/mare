//! Host tool registration, invocation, and incremental progress wire types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Atomically register a batch of host tools alongside built-ins (removed on disconnect).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRegisterParams {
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::RegistrationScopeKind>,
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// A tool implemented by the host; equal to built-in tools (same truncation, timeout, display).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments
    pub parameters: Value,
    /// no side effects: may run in parallel with other read-only calls
    #[serde(default)]
    pub readonly: bool,
    /// one line for the system prompt's tool list
    #[serde(default)]
    pub snippet: Option<String>,
}

/// `tools.register` result (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRegisterResult {
    pub ok: bool,
    pub ids: Vec<String>,
}

/// `tools.unregister` (host → mare)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsUnregisterParams {
    pub ids: Vec<String>,
}

/// `tools.unregister` result (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsUnregisterResult {
    pub ok: bool,
    pub removed: Vec<String>,
}

/// `tool.call` (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallParams {
    pub name: String,
    pub call_id: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `tool.update` notification (host → mare): incremental progress for an in-flight `tool.call`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolUpdateParams {
    /// Active `tool.call` identifier from [`ToolCallParams::call_id`].
    pub call_id: String,
    /// Incremental update payload matching `tctx.update(partial)` / `agent/tool-update`
    /// (for example `{"output": "..."}`).
    pub partial: ToolUpdatePartial,
}

/// Incremental progress payload for `tool.update`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolUpdatePartial {
    /// Latest live output text (for example a rolling output tail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Additional extension fields preserved through `tctx.update` to `agent/tool-update`.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `tool.call` result (host → mare)
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    /// text, or content blocks (`[{"type": "text", "text": ...}]`)
    pub content: ToolResultContent,
    #[serde(default)]
    pub is_error: bool,
    /// when every result of a tool batch sets it, the run stops instead of asking the model
    /// again (`agent/turn-stopping` still decides)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminate: bool,
}

/// Host tool content is lossless text or the public text/image content blocks.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ToolResultBlock>),
}

impl Default for ToolResultContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolResultBlock {
    Text { text: String },
    Image { data: String, mime: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_tool_results_require_typed_content() {
        for invalid in [
            r#"{}"#,
            "null",
            r#"{"content":null}"#,
            r#"{"content":42}"#,
            r#"{"content":{}}"#,
            r#"{"content":[{}]}"#,
            r#"{"content":[{"type":"text"}]}"#,
            r#"{"content":[{"type":"text","text":3}]}"#,
            r#"{"content":true}"#,
            r#"{"content":[null]}"#,
            r#"{"content":[{"type":"unknown","text":"x"}]}"#,
            r#"{"content":[{"type":"image","data":"AA=="}]}"#,
            r#"{"content":[{"type":"image","data":3,"mime":"image/png"}]}"#,
            r#"{"content":"ok","isError":"false"}"#,
        ] {
            assert!(serde_json::from_str::<ToolCallResult>(invalid).is_err(), "accepted {invalid}");
        }
        for valid in [
            r#"{"content":""}"#,
            r#"{"content":"ok"}"#,
            r#"{"content":[]}"#,
            r#"{"content":[{"type":"text","text":"ok"}]}"#,
            r#"{"content":[{"type":"image","data":"AA==","mime":"image/png"}]}"#,
        ] {
            assert!(serde_json::from_str::<ToolCallResult>(valid).is_ok(), "rejected {valid}");
        }
    }

    #[test]
    fn tool_update_params_require_call_id_and_object_partial() {
        let valid: ToolUpdateParams =
            serde_json::from_str(r#"{"callId":"call-1","partial":{"output":"chunk 1","step":1}}"#).unwrap();
        assert_eq!(valid.call_id, "call-1");
        assert_eq!(valid.partial.output.as_deref(), Some("chunk 1"));
        assert_eq!(valid.partial.extra.get("step"), Some(&serde_json::json!(1)));

        let empty_partial: ToolUpdateParams = serde_json::from_str(r#"{"callId":"call-2","partial":{}}"#).unwrap();
        assert_eq!(empty_partial.call_id, "call-2");
        assert!(empty_partial.partial.output.is_none());

        for invalid in [
            r#"{}"#,
            r#"{"callId":"call-1"}"#,
            r#"{"partial":{"output":"x"}}"#,
            r#"{"callId":1,"partial":{"output":"x"}}"#,
            r#"{"callId":"call-1","partial":null}"#,
            r#"{"callId":"call-1","partial":"text"}"#,
            r#"{"callId":"call-1","partial":[]}"#,
            r#"{"callId":"call-1","partial":{"output":42}}"#,
        ] {
            assert!(serde_json::from_str::<ToolUpdateParams>(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn tool_spec_requires_parameters_and_tool_call_carries_identity_fields() {
        assert!(serde_json::from_str::<ToolSpec>(r#"{"name":"t","description":"d"}"#).is_err());
        let spec: ToolSpec =
            serde_json::from_str(r#"{"name":"t","description":"d","parameters":{"type":"object"}}"#).unwrap();
        assert_eq!(spec.name, "t");
        assert_eq!(spec.parameters, serde_json::json!({"type": "object"}));

        let call = ToolCallParams {
            name: "t".into(),
            call_id: "call-1".into(),
            arguments: serde_json::json!({"q": "x"}),
            idempotency_key: Some("idem-1".into()),
            cwd: Some("/work".into()),
        };
        let encoded = serde_json::to_value(&call).unwrap();
        assert_eq!(encoded["idempotencyKey"], "idem-1");
        assert_eq!(encoded["cwd"], "/work");
    }
}
