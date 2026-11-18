//! Public event payloads. Unknown object fields are retained for plugin extensibility.
//! Nested provider, message and tool objects remain open because replacement services own them.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

type Extra = BTreeMap<String, Value>;
type Object = BTreeMap<String, Value>;

macro_rules! payload {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
        pub struct $name {
            $(pub $field: $ty,)*
            #[serde(flatten)] pub extra: Extra,
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentStart {
    pub turn_id: String,
    pub text: Option<String>,
    pub source: Option<String>,
    #[serde(rename = "continue")]
    pub continuing: Option<bool>,
    pub notification: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}
payload!(TurnStart { turn: u64 });
payload!(MessageStart { message: Object });
payload!(MessageUpdate { message: Option<Object>, event: StreamPayload });
payload!(Message { message: Object });
payload!(MessageEnd { message: Object });
payload!(ToolStart { call: Object, info: Object });
payload!(ToolUpdate { call: Object, partial: Option<Value> });
payload!(ToolEnd { call: Object, result: Object });
/// Non-empty string required on core protocol fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct NonEmptyString(String);

impl NonEmptyString {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for NonEmptyString {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for NonEmptyString {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<String> for NonEmptyString {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() { Err("string must be non-empty") } else { Ok(Self(value)) }
    }
}

impl<'de> Deserialize<'de> for NonEmptyString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for NonEmptyString {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NonEmptyString".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        serde_json::json!({
            "type": "string",
            "minLength": 1
        })
        .try_into()
        .expect("valid non-empty string schema")
    }
}

/// Core call identity on `agent/tool-result`; additional fields remain open to providers/plugins.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ToolResultCall {
    pub id: NonEmptyString,
    pub name: NonEmptyString,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Role of the model-visible message submitted on `agent/tool-result`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ToolResultRole {
    #[serde(rename = "tool_result")]
    ToolResult,
}

/// Model-visible tool result message on `agent/tool-result`; extra fields remain open to plugins.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ToolResultMessage {
    pub role: ToolResultRole,
    pub tool_call_id: NonEmptyString,
    pub content: Vec<Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Terminal `agent/tool-result` event payload enforcing call/message shape and ID correspondence.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ToolResult {
    pub call: ToolResultCall,
    pub message: ToolResultMessage,
    pub result_status: ResultStatus,
    pub execution_status: ExecutionStatus,
    #[serde(flatten)]
    pub extra: Extra,
}

impl<'de> Deserialize<'de> for ToolResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            call: ToolResultCall,
            message: ToolResultMessage,
            result_status: ResultStatus,
            execution_status: ExecutionStatus,
            #[serde(flatten)]
            extra: Extra,
        }
        let raw = Raw::deserialize(deserializer)?;
        if raw.message.tool_call_id != raw.call.id {
            return Err(serde::de::Error::custom(format!(
                "agent/tool-result message.tool_call_id ({:?}) must match call.id ({:?})",
                raw.message.tool_call_id.as_str(),
                raw.call.id.as_str(),
            )));
        }
        Ok(Self {
            call: raw.call,
            message: raw.message,
            result_status: raw.result_status,
            execution_status: raw.execution_status,
            extra: raw.extra,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ResultStatus {
    Success,
    Error,
    Denied,
    Cancelled,
    PersistFailed,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Unknown,
}
payload!(TurnEnd { message: Object, results: Vec<Value>, usage: Option<Value> });
payload!(AgentEnd {
    text: String,
    messages: Vec<Value>,
    usage: Object,
    error: Option<String>,
    error_kind: Option<String>,
    termination_reason: crate::AgentTerminationReason,
    not_sent: Option<bool>,
    turn_id: Option<String>
});
payload!(AgentError { error: String });
payload!(RequestError { error: Option<String>, kind: Option<String> });
payload!(Notice { level: String, text: String });
payload!(Steer { text: String });
payload!(AgentChildStart {
    id: u64,
    agent_id: Option<String>,
    name: Option<String>,
    label: Option<String>,
    run_id: Option<String>,
    seq: Option<u64>,
    task: Option<String>,
    parent_session: Option<String>,
    parent_generation: Option<String>,
    child_session_id: Option<String>
});
payload!(AgentChildEnd {
    id: u64,
    agent_id: Option<String>,
    name: Option<String>,
    label: Option<String>,
    ok: bool,
    status: Option<String>,
    run_id: Option<String>,
    seq: Option<u64>,
    parent_session: Option<String>,
    parent_generation: Option<String>,
    child_session_id: Option<String>,
    text: Option<String>,
    error: Option<String>,
    usage: Option<Value>
});
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalAuditCall {
    pub id: String,
    pub name: String,
}
pub type CallIdentity = ApprovalAuditCall;
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalAuditDecision {
    Allow,
    AllowSession,
    AllowAmend,
    Deny,
    Abort,
    Unavailable,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalAuditSource {
    User,
    Policy,
    Reviewer,
    Rule,
    ApprovalPolicy,
    Cancelled,
    Error,
    None,
    Hook,
    Host,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalAuditOutcome {
    Timeout,
    Cancelled,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalResult {
    pub call: ApprovalAuditCall,
    pub decision: ApprovalAuditDecision,
    pub source: Option<ApprovalAuditSource>,
    pub outcome: Option<ApprovalAuditOutcome>,
    pub child_approval_id: Option<u64>,
    pub scope: Option<crate::PermissionGrantScope>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequested {
    pub approval_id: String,
    pub category: String,
    pub call_id: Option<String>,
    pub snapshot: Option<Value>,
    pub child_approval_id: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalResolved {
    pub approval_id: String,
    pub category: String,
    pub call_id: Option<String>,
    pub result: ApprovalResult,
}
payload!(Retry { attempt: u64, delay_ms: f64, error: String, kind: Option<String>, reset: bool });
payload!(CompactStart { messages: u64 });
payload!(CompactPruned { count: u64, tokens_before: f64, tokens_after: f64 });
payload!(CompactOffloaded { count: u64, tokens_before: f64, tokens_after: f64, reason: Option<String> });
payload!(CompactStage { stage: String, phase: String, tokens: Option<f64>, changed: Option<bool>, tokens_before: Option<f64>, tokens_after: Option<f64>, reason: Option<String> });
payload!(CompactEnd { tokens_before: f64, tokens_after: f64, changed: bool, summary: Option<Value>, split: Option<Value>, mid_turn: Option<bool>, error: Option<String>, cancelled: Option<bool> });
payload!(CompactAfter { reason: String, ok: bool, tokens_before: f64, tokens_after: f64, error: Option<String>, cancelled: Option<bool> });
payload!(CompactStalled {
    tokens: f64,
    threshold: f64,
    window: f64,
    compactions: u64,
    overhead: f64,
    summary: f64,
    kept: f64,
    message: String
});
payload!(JobsChanged { job: Object });
payload!(StatusChanged { state: String, message: String, session: Object, seq: u64 });
payload!(ApprovalChanged { policy: Value, revision: u64 });
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalReviewResult {
    pub category: String,
    pub result: ApprovalResult,
}
payload!(PermissionChanged { preset: Option<String>, label: Option<String>, partial: Option<bool> });
payload!(SessionChanged { id: String, path: Option<String>, reason: String });
payload!(SessionEntry { entry: Object });
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelChanged {
    pub provider: String,
    pub id: String,
    #[serde(rename = "ref")]
    pub model_ref: String,
    #[serde(flatten)]
    pub extra: Extra,
}
payload!(UsageChanged {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    cache_write_1h: Option<f64>,
    cost: f64,
    cost_unknown: Option<bool>,
    requests: f64,
    subscription_requests: f64,
    side_requests: f64,
    last_context: f64,
    last_cache_read: f64
});
payload!(WebProvidersChanged { kind: String });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    Select,
    Input,
    Confirm,
    Questions,
    Editor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionOutcome {
    Answered,
    Cancelled,
    Unavailable,
}

payload!(InteractionRequested {
    interaction_id: NonEmptyString,
    kind: InteractionKind,
    title: Option<String>,
    session_id: Option<String>,
});
payload!(InteractionResolved {
    interaction_id: NonEmptyString,
    kind: InteractionKind,
    outcome: InteractionOutcome,
    title: Option<String>,
    session_id: Option<String>,
});
payload!(UiPrint { text: String, lines: Option<Vec<String>> });
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UiCard {
    pub id: Option<String>,
    pub block_id: Option<u64>,
    pub title: String,
    pub markdown: String,
    pub kind: String,
    pub persistent: bool,
    pub after_entry_id: Option<String>,
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Provider-defined stream values are open, but known incremental variants have a
/// checked shape; unknown variants are preserved exactly.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct StreamPayload(pub Value);

impl<'de> Deserialize<'de> for StreamPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = Value::deserialize(deserializer)?;
        let name = value.get("type").and_then(Value::as_str);
        if matches!(name, Some("text_delta" | "thinking_delta" | "tool_call_delta")) {
            if !value.get("delta").is_some_and(Value::is_string) {
                return Err(D::Error::custom("known stream delta requires a string delta"));
            }
            if value.get("id").is_some_and(|v| !v.is_null() && !v.is_string()) {
                return Err(D::Error::custom("stream id must be a string"));
            }
        } else if name == Some("tool_call_start")
            && (!value.get("id").is_some_and(Value::is_string) || !value.get("name").is_some_and(Value::is_string))
        {
            return Err(D::Error::custom("tool_call_start requires string id and name"));
        }
        Ok(Self(value))
    }
}

impl JsonSchema for StreamPayload {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "StreamPayload".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        serde_json::json!({"oneOf": [
            {"type":"object", "properties": {"type":{"enum":["text_delta","thinking_delta","tool_call_delta"]}, "delta":{"type":"string"}, "id":{"type":["string","null"]}}, "required":["type","delta"]},
            {"type":"object", "properties": {"type":{"const":"tool_call_start"}, "id":{"type":"string"}, "name":{"type":"string"}}, "required":["type","id","name"]},
            {"not":{"type":"object", "properties":{"type":{"enum":["text_delta","thinking_delta","tool_call_delta","tool_call_start"]}}, "required":["type"]}}
        ]}).try_into().expect("valid stream schema")
    }
}

pub use crate::event_registry::BuiltinEvent;

/// Validate built-in payloads before delivery. An extension name stays open, but cannot override
/// the validation for a known event. Validation never reconstructs or strips unknown fields.
pub fn validate_builtin(name: &str, data: &Value) -> Result<(), serde_json::Error> {
    if !crate::headless::is_public(name) {
        return Ok(());
    }
    serde_json::from_value::<BuiltinEvent>(serde_json::json!({"type": name, "data": data})).map(|_| ())
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use serde_json::{Value, json};

    pub(crate) fn valid_tool_result_with(status: &str, content: Value) -> Value {
        json!({
            "call": {
                "type": "tool_call",
                "id": "call_1",
                "name": "read",
                "arguments": { "path": "a.txt" },
                "plugin_call_tag": "ext"
            },
            "message": {
                "role": "tool_result",
                "tool_call_id": "call_1",
                "tool_name": "read",
                "content": content,
                "is_error": status != "success",
                "plugin_msg_tag": 1
            },
            "result_status": status,
            "execution_status": "unknown",
            "plugin_top_tag": true
        })
    }

    pub(crate) fn valid_tool_result_cases() -> Vec<(String, Value)> {
        let mut cases: Vec<(String, Value)> = ["success", "error", "denied", "cancelled", "persist-failed"]
            .into_iter()
            .map(|status| {
                (format!("status_{status}"), valid_tool_result_with(status, json!([{ "type": "text", "text": "ok" }])))
            })
            .collect();
        cases.push(("empty_content_array".into(), valid_tool_result_with("success", json!([]))));
        cases
    }

    /// `(label, payload, schema_rejects)`. `mismatched_tool_call_id` is enforced in Rust
    /// deserialization (`ToolResult`) because JSON Schema cannot express cross-field equality.
    pub(crate) fn invalid_tool_result_cases() -> Vec<(&'static str, Value, bool)> {
        vec![
            (
                "empty_call_and_message",
                json!({
                    "call": {},
                    "message": {},
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "missing_call_id",
                json!({
                    "call": { "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "empty_call_id",
                json!({
                    "call": { "id": "", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "missing_call_name",
                json!({
                    "call": { "id": "call_1" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "empty_call_name",
                json!({
                    "call": { "id": "call_1", "name": "" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "missing_message_role",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "wrong_message_role_assistant",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "assistant", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "wrong_message_role_camel",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "toolResult", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "missing_message_content",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1" },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "object_message_content",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": {} },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "string_message_content",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": "ok" },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "null_message_content",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": null },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "missing_tool_call_id",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "empty_tool_call_id",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "mismatched_tool_call_id",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_2", "content": [] },
                    "result_status": "success",
                    "execution_status": "unknown"
                }),
                false,
            ),
            (
                "invalid_result_status",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "not-a-status",
                    "execution_status": "unknown"
                }),
                true,
            ),
            (
                "invalid_execution_status",
                json!({
                    "call": { "id": "call_1", "name": "read" },
                    "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                    "result_status": "success",
                    "execution_status": "completed"
                }),
                true,
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{invalid_tool_result_cases, valid_tool_result_cases};
    use super::*;
    use serde_json::json;

    #[test]
    fn approval_audit_is_closed_and_never_accepts_execution_data() {
        let result = json!({"call":{"id":"call-1","name":"effect"},"decision":"allow","source":"user"});
        let resolved = json!({
            "approval_id": "ap-1",
            "category": "tool",
            "call_id": "call-1",
            "result": result
        });
        assert!(validate_builtin("approval/resolved", &resolved).is_ok());
        for field in ["arguments", "schema", "cwd", "snapshot", "origin"] {
            let mut invalid = resolved.clone();
            invalid["result"]["call"][field] = json!("private execution data");
            assert!(validate_builtin("approval/resolved", &invalid).is_err(), "accepted result.call.{field}");
        }
        for field in ["info", "permissions", "amendment", "reason", "human_approval"] {
            let mut invalid = resolved.clone();
            invalid["result"][field] = json!("private execution data");
            assert!(validate_builtin("approval/resolved", &invalid).is_err(), "accepted result.{field}");
        }
        let requested = json!({
            "approval_id": "ap-1",
            "category": "tool",
            "call_id": "call-1",
            "snapshot": "sha256:abc"
        });
        assert!(validate_builtin("approval/requested", &requested).is_ok());
        let mut bad_req = requested.clone();
        bad_req["arguments"] = json!({"secret": "x"});
        assert!(validate_builtin("approval/requested", &bad_req).is_err(), "accepted unexpected request field");
    }

    #[test]
    fn builtins_validate_and_preserve_unknown_fields() {
        let input = json!({"type":"agent/message", "data":{"message":{"role":"assistant"}, "future":{"x":1}}});
        let parsed: BuiltinEvent = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), input);
        assert!(validate_builtin("agent/message", &json!({"message": "not an object"})).is_err());
        assert!(validate_builtin("agent/tool-end", &json!({"call": {}})).is_err());
        assert!(validate_builtin("plugin/future", &json!({"anything": [1, 2]})).is_ok());
        assert!(validate_builtin("agent/stream", &json!({"type":"text_delta", "delta":12})).is_err());
        assert!(validate_builtin("agent/stream", &json!({"type":"plugin_variant", "extra":12})).is_ok());
    }

    #[test]
    fn tool_result_enforces_nested_contract_and_id_correspondence() {
        for (label, payload) in valid_tool_result_cases() {
            validate_builtin("agent/tool-result", &payload).unwrap_or_else(|e| panic!("{label} must validate: {e}"));
            let parsed: ToolResult =
                serde_json::from_value(payload.clone()).unwrap_or_else(|e| panic!("{label} must deserialize: {e}"));
            assert_eq!(parsed.call.id, parsed.message.tool_call_id, "{label}");
            assert_eq!(serde_json::to_value(&parsed).unwrap(), payload, "{label} roundtrip");
        }

        for (label, payload, _) in invalid_tool_result_cases() {
            assert!(
                validate_builtin("agent/tool-result", &payload).is_err(),
                "{label} must be rejected by validate_builtin"
            );
            assert!(
                serde_json::from_value::<ToolResult>(payload).is_err(),
                "{label} must be rejected by ToolResult::deserialize"
            );
        }
    }

    #[test]
    fn all_public_events_have_typed_builtin_contracts() {
        for def in crate::event_registry::PROTOCOL_EVENTS {
            let mut payload = (def.example)();
            if !matches!(def.name, "approval/requested" | "approval/resolved" | "approval/review-result")
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert("_ext".to_string(), json!(1));
            }
            validate_builtin(def.name, &payload).unwrap_or_else(|e| panic!("{} must validate: {e}", def.name));
        }

        // Key negative contracts: missing required fields or wrong types must be rejected.
        for (name, bad) in [
            ("model/changed", json!({"provider": "openai", "id": "gpt-5"})),
            ("agent/turn-end", json!({"message": {"role": "assistant"}})),
            ("agent/end", json!({"messages": [], "error": null})),
            ("session/changed", json!({"id": "s-1"})),
            ("agent/start", json!({"text": "hi"})),
            ("agent/message-start", json!({"message": "not-an-object"})),
            ("agent/message-update", json!({"event": {"type": "text_delta", "delta": 12}})),
            ("agent/message-end", json!({})),
        ] {
            assert!(validate_builtin(name, &bad).is_err(), "{name} must reject invalid payload {bad}");
        }
    }

    #[test]
    fn usage_changed_roundtrips_cache_write_1h() {
        let ev = BuiltinEvent::UsageChanged(UsageChanged {
            input: 1.0,
            output: 2.0,
            cache_read: 3.0,
            cache_write: 10.0,
            cache_write_1h: Some(4.0),
            cost: 0.5,
            cost_unknown: Some(true),
            requests: 1.0,
            subscription_requests: 0.0,
            side_requests: 0.0,
            last_context: 16.0,
            last_cache_read: 3.0,
            extra: Default::default(),
        });
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["data"]["cache_write_1h"], 4.0);
        assert_eq!(val["data"]["cost_unknown"], true);
    }

    #[test]
    fn c9_interaction_and_ui_event_payloads_enforce_closed_variants_and_fields() {
        assert!(
            validate_builtin(
                "interaction/requested",
                &json!({"interaction_id": "int-1", "kind": "select", "title": "Pick"})
            )
            .is_ok()
        );
        assert!(
            validate_builtin(
                "interaction/resolved",
                &json!({"interaction_id": "int-1", "kind": "confirm", "outcome": "answered"})
            )
            .is_ok()
        );
        assert!(validate_builtin("ui/print", &json!({"text": "hello", "lines": ["hello"]})).is_ok());
        assert!(
            validate_builtin(
                "ui/card",
                &json!({"title": "Note", "markdown": "**hi**", "kind": "info", "persistent": false})
            )
            .is_ok()
        );

        for (name, bad) in [
            ("interaction/requested", json!({"interaction_id": "", "kind": "select"})),
            ("interaction/requested", json!({"interaction_id": "int-1", "kind": "bogus"})),
            ("interaction/resolved", json!({"interaction_id": "int-1", "kind": "select", "outcome": "unknown"})),
            ("interaction/resolved", json!({"interaction_id": "int-1", "kind": "select", "outcome": "disconnected"})),
            ("ui/print", json!({})),
            ("ui/card", json!({"title": "Note", "markdown": "hi", "kind": "info"})),
        ] {
            assert!(validate_builtin(name, &bad).is_err(), "{name} must reject invalid payload {bad}");
        }
    }
}
