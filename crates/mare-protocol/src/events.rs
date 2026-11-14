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
payload!(Message { message: Object });
payload!(ToolStart { call: Object, info: Object });
payload!(ToolUpdate { call: Object, partial: Option<Value> });
payload!(ToolEnd { call: Object, result: Object });
payload!(ToolResult { call: Object, message: Object, result_status: ResultStatus, execution_status: ExecutionStatus });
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
payload!(AgentEnd { text: String, messages: Vec<Value>, usage: Object, error: Option<String>, error_kind: Option<String>, not_sent: Option<bool> });
payload!(AgentError { error: String });
payload!(RequestError { error: Option<String>, kind: Option<String> });
payload!(Notice { level: String, text: String });
payload!(Steer { text: String });
payload!(ApprovalResult { call: Object, info: Object, decision: String, amendment: Option<Value>, source: Option<String>, reason: Option<String>, snapshot: Option<Value> });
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
payload!(ApprovalReviewResult { category: String, snapshot: Option<Value>, result: Object });
payload!(PermissionChanged { preset: Option<String>, label: Option<String>, partial: Option<bool> });
payload!(SessionChanged { id: String, path: Option<String>, reason: String });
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
    cost: f64,
    requests: f64,
    subscription_requests: f64,
    side_requests: f64,
    last_context: f64,
    last_cache_read: f64
});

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

/// Discriminated built-ins. `agent/stream` remains open to provider-defined variants; it is
/// reliable and is never assumed to be a safe-to-discard text delta.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data")]
pub enum BuiltinEvent {
    #[serde(rename = "agent/start")]
    AgentStart(AgentStart),
    #[serde(rename = "agent/turn-start")]
    TurnStart(TurnStart),
    #[serde(rename = "agent/stream")]
    Stream(StreamPayload),
    #[serde(rename = "agent/message")]
    Message(Message),
    #[serde(rename = "agent/tool-start")]
    ToolStart(ToolStart),
    #[serde(rename = "agent/tool-update")]
    ToolUpdate(ToolUpdate),
    #[serde(rename = "agent/tool-end")]
    ToolEnd(ToolEnd),
    #[serde(rename = "agent/tool-result")]
    ToolResult(ToolResult),
    #[serde(rename = "agent/turn-end")]
    TurnEnd(TurnEnd),
    #[serde(rename = "agent/end")]
    AgentEnd(AgentEnd),
    #[serde(rename = "agent/error")]
    AgentError(AgentError),
    #[serde(rename = "agent/request-error")]
    RequestError(RequestError),
    #[serde(rename = "agent/notice")]
    Notice(Notice),
    #[serde(rename = "agent/steer")]
    Steer(Steer),
    #[serde(rename = "tool/approval-result")]
    ApprovalResult(ApprovalResult),
    #[serde(rename = "llm/retry")]
    Retry(Retry),
    #[serde(rename = "compact/start")]
    CompactStart(CompactStart),
    #[serde(rename = "compact/pruned")]
    CompactPruned(CompactPruned),
    #[serde(rename = "compact/offloaded")]
    CompactOffloaded(CompactOffloaded),
    #[serde(rename = "compact/stage")]
    CompactStage(CompactStage),
    #[serde(rename = "compact/end")]
    CompactEnd(CompactEnd),
    #[serde(rename = "compact/after")]
    CompactAfter(CompactAfter),
    #[serde(rename = "compact/stalled")]
    CompactStalled(CompactStalled),
    #[serde(rename = "jobs/changed")]
    JobsChanged(JobsChanged),
    #[serde(rename = "status/changed")]
    StatusChanged(StatusChanged),
    #[serde(rename = "approval/changed")]
    ApprovalChanged(ApprovalChanged),
    #[serde(rename = "approval/review-result")]
    ApprovalReviewResult(ApprovalReviewResult),
    #[serde(rename = "permission/changed")]
    PermissionChanged(PermissionChanged),
    #[serde(rename = "session/changed")]
    SessionChanged(SessionChanged),
    #[serde(rename = "model/changed")]
    ModelChanged(ModelChanged),
    #[serde(rename = "usage/changed")]
    UsageChanged(UsageChanged),
}

/// Validate built-in payloads before delivery. An extension name stays open, but cannot override
/// the validation for a known event. Validation never reconstructs or strips unknown fields.
pub fn validate_builtin(name: &str, data: &Value) -> Result<(), serde_json::Error> {
    if !crate::headless::is_public(name) {
        return Ok(());
    }
    serde_json::from_value::<BuiltinEvent>(serde_json::json!({"type": name, "data": data})).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn tool_result_statuses_match_the_v2_contract() {
        for status in ["success", "error", "denied", "cancelled", "persist-failed"] {
            assert!(
                validate_builtin(
                    "agent/tool-result",
                    &json!({
                        "call": {},
                        "message": {},
                        "result_status": status,
                        "execution_status": "unknown"
                    }),
                )
                .is_ok(),
                "status {status} must validate"
            );
        }
        assert!(
            validate_builtin(
                "agent/tool-result",
                &json!({
                    "call": {},
                    "message": {},
                    "result_status": "not-a-status",
                    "execution_status": "unknown"
                }),
            )
            .is_err()
        );
    }
}
