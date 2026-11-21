//! Host tool registration, invocation, and incremental progress wire types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Atomically register a batch of host tools alongside built-ins (removed on disconnect).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRegisterParams {
    /// Each tool may declare `access` entries with `kind = "file"`, `op = "read" | "write" | "create" | "delete"`,
    /// `path_arg` naming a required string property, and `recursive = false`.
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::RegistrationScopeKind>,
    #[serde(default, rename = "session_id", skip_serializing_if = "Option::is_none")]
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
    /// Complete static file access declarations, bound to required string arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Vec<ToolFileAccess>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolFileAccess {
    pub kind: ToolAccessKind,
    pub op: ToolAccessOp,
    pub path_arg: String,
    pub recursive: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccessKind {
    File,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccessOp {
    Read,
    Write,
    Create,
    Delete,
}

impl ToolAccessOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Create => "create",
            Self::Delete => "delete",
        }
    }
}

/// `tools.register` result (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRegisterResult {
    pub ids: Vec<String>,
}

/// Incremental progress payload for `callback.update` during host tool execution.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolUpdatePartial {
    /// Latest live output text (for example a rolling output tail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Additional extension fields preserved through `tctx.update` to tool output updates.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Host tool `callback.call` execution result (host → mare)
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
    fn tool_spec_access_uses_snake_case() {
        let spec = serde_json::json!({
            "name": "remote-read", "description": "read", "parameters": {
                "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"]
            },
            "access": [{ "kind": "file", "op": "read", "path_arg": "path", "recursive": false }]
        });
        let parsed: ToolSpec = serde_json::from_value(spec.clone()).unwrap();
        let encoded = serde_json::to_value(parsed).unwrap();
        assert_eq!(encoded["access"], spec["access"]);
        let mut camel = spec;
        camel["access"][0].as_object_mut().unwrap().remove("path_arg");
        camel["access"][0]["pathArg"] = "path".into();
        assert!(serde_json::from_value::<ToolSpec>(camel).is_err(), "pathArg must not be accepted");
    }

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
    fn tool_update_partial_validates_object_and_output_field() {
        let valid: ToolUpdatePartial = serde_json::from_str(r#"{"output":"chunk 1","step":1}"#).unwrap();
        assert_eq!(valid.output.as_deref(), Some("chunk 1"));
        assert_eq!(valid.extra.get("step"), Some(&serde_json::json!(1)));

        let empty_partial: ToolUpdatePartial = serde_json::from_str(r#"{}"#).unwrap();
        assert!(empty_partial.output.is_none());

        for invalid in [r#"null"#, r#""text""#, r#"[]"#, r#"{"output":42}"#] {
            assert!(serde_json::from_str::<ToolUpdatePartial>(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn tool_spec_requires_parameters() {
        assert!(serde_json::from_str::<ToolSpec>(r#"{"name":"t","description":"d"}"#).is_err());
        let spec: ToolSpec =
            serde_json::from_str(r#"{"name":"t","description":"d","parameters":{"type":"object"}}"#).unwrap();
        assert_eq!(spec.name, "t");
        assert_eq!(spec.parameters, serde_json::json!({"type": "object"}));
    }
}
