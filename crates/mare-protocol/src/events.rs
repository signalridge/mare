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
            /// True when the outbound event tap truncated strings or projected images to stay within `EVENT_MAX_BYTES`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub truncated: Option<bool>,
            #[serde(flatten)] pub extra: Extra,
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnStarted {
    pub turn_id: NonEmptyString,
    pub trigger: NonEmptyString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_item_ids: Option<Vec<NonEmptyString>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnCompleted {
    pub turn_id: NonEmptyString,
    pub status: TurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<crate::AgentTerminationReason>,
    /// Origin of cancellation when `termination_reason` is `interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_cause: Option<crate::CancellationCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Object>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<EventError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_sent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StepStarted {
    pub turn_id: NonEmptyString,
    pub step_id: NonEmptyString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Structured error payload matching protocol component `error` (`{ code, message, data? }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StepCompleted {
    pub turn_id: NonEmptyString,
    pub step_id: NonEmptyString,
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<EventError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub will_retry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}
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

/// Text block inside an outbound wire event message (`item/completed` tool results, user messages).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EventTextBlock {
    #[serde(rename = "type")]
    pub kind: EventTextKind,
    pub text: String,
    /// True when the outbound event tap truncated `text` to stay within `EVENT_MAX_BYTES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum EventTextKind {
    #[serde(rename = "text")]
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum EventImageKind {
    #[serde(rename = "image")]
    Image,
}

/// Image block inside an outbound wire event message.
///
/// Either carries inline base64 `data` (`truncated` absent or false), or a truncated reference
/// `{ type: "image", mime, path?, bytes, truncated: true }` without `data` (full content is
/// retrieved via `session.get_item`).
#[derive(Debug, Clone, Serialize)]
pub struct EventImageBlock {
    #[serde(rename = "type")]
    pub kind: EventImageKind,
    pub mime: NonEmptyString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<NonEmptyString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl<'de> Deserialize<'de> for EventImageBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(rename = "type")]
            kind: EventImageKind,
            mime: NonEmptyString,
            #[serde(default)]
            data: Option<NonEmptyString>,
            #[serde(default)]
            path: Option<String>,
            #[serde(default)]
            bytes: Option<u64>,
            #[serde(default)]
            truncated: Option<bool>,
            #[serde(flatten)]
            extra: Extra,
        }
        let raw = Raw::deserialize(deserializer)?;
        if raw.truncated == Some(true) {
            if raw.data.is_some() {
                return Err(serde::de::Error::custom("truncated image block must not carry inline `data`"));
            }
            if raw.bytes.is_none() {
                return Err(serde::de::Error::custom("truncated image block requires integer `bytes`"));
            }
        } else if raw.data.is_none() {
            return Err(serde::de::Error::custom(
                "image block requires inline `data` unless `truncated` is true with `bytes`",
            ));
        }
        Ok(Self {
            kind: raw.kind,
            mime: raw.mime,
            data: raw.data,
            path: raw.path,
            bytes: raw.bytes,
            truncated: raw.truncated,
            extra: raw.extra,
        })
    }
}

/// Content block inside wire event messages (`text`, inline or truncated `image`, or extension block).
#[derive(Debug, Clone)]
pub enum EventContentBlock {
    Text(EventTextBlock),
    Image(EventImageBlock),
    Other(Object),
}

impl Serialize for EventContentBlock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(b) => b.serialize(serializer),
            Self::Image(b) => b.serialize(serializer),
            Self::Other(obj) => obj.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for EventContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let val = Value::deserialize(deserializer)?;
        let Some(obj) = val.as_object() else {
            return Err(serde::de::Error::custom("content block must be a JSON object"));
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(serde::de::Error::custom("content block requires non-empty string `type`"));
        };
        match kind {
            "text" => serde_json::from_value(val).map(Self::Text).map_err(serde::de::Error::custom),
            "image" => serde_json::from_value(val).map(Self::Image).map_err(serde::de::Error::custom),
            _ => Ok(Self::Other(obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())),
        }
    }
}

impl JsonSchema for EventContentBlock {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "EventContentBlock".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        serde_json::json!({
            "description": "Content block inside wire event messages (`text`, inline `image`, truncated image reference `{ type: \"image\", mime, path?, bytes, truncated: true }`, or extension block).",
            "oneOf": [
                {
                    "type": "object",
                    "required": ["type", "text"],
                    "properties": {
                        "type": { "const": "text" },
                        "text": { "type": "string" },
                        "truncated": { "type": "boolean" }
                    }
                },
                {
                    "type": "object",
                    "required": ["type", "mime", "data"],
                    "properties": {
                        "type": { "const": "image" },
                        "mime": { "type": "string", "minLength": 1 },
                        "data": { "type": "string", "minLength": 1 },
                        "path": { "type": "string" },
                        "bytes": { "type": "integer", "minimum": 0 },
                        "truncated": { "const": false }
                    }
                },
                {
                    "type": "object",
                    "required": ["type", "mime", "bytes", "truncated"],
                    "properties": {
                        "type": { "const": "image" },
                        "mime": { "type": "string", "minLength": 1 },
                        "path": { "type": "string" },
                        "bytes": { "type": "integer", "minimum": 0 },
                        "truncated": { "const": true }
                    },
                    "not": { "required": ["data"] }
                },
                {
                    "type": "object",
                    "required": ["type"],
                    "properties": {
                        "type": { "type": "string", "minLength": 1, "not": { "enum": ["text", "image"] } }
                    }
                }
            ]
        })
        .try_into()
        .expect("valid EventContentBlock schema")
    }
}

/// Lightweight scalar metadata on `item.result` for a completed `tool_call`.
///
/// `item.message` is the sole carrier of `content` and `details`; `item.result` must not duplicate them.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(transparent)]
pub struct ToolCallResultMeta(pub Object);

impl<'de> Deserialize<'de> for ToolCallResultMeta {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = Object::deserialize(deserializer)?;
        if map.contains_key("content") || map.contains_key("details") || map.contains_key("truncated") {
            return Err(serde::de::Error::custom(
                "item.result must not duplicate `content`/`details` or use wire-reserved `truncated`; use `item.message` and `output_truncated`",
            ));
        }
        Ok(Self(map))
    }
}

impl JsonSchema for ToolCallResultMeta {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ToolCallResultMeta".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        serde_json::json!({
            "description": "Lightweight scalar metadata for a completed tool call (`item.message` is the sole carrier of `content` and `details`; model output truncation uses `output_truncated`).",
            "type": "object",
            "not": {
                "anyOf": [
                    { "required": ["content"] },
                    { "required": ["details"] },
                    { "required": ["truncated"] }
                ]
            }
        })
        .try_into()
        .expect("valid ToolCallResultMeta schema")
    }
}

/// Canonical wire field key for item/turn status shared with outbound tap bounding.
pub const FIELD_STATUS: &str = "status";

/// Role of the model-visible message submitted on a `tool_call` result (`item/completed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ToolResultRole {
    #[serde(rename = "tool_result")]
    ToolResult,
}

/// Model-visible tool result message on a `tool_call` result (`item/completed`); extra fields remain open to plugins.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ToolResultMessage {
    pub role: ToolResultRole,
    pub tool_call_id: NonEmptyString,
    pub content: Vec<EventContentBlock>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Terminal `tool_call` result payload (`item/completed`) enforcing call/message shape and ID correspondence.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ToolResult {
    pub tool_call_id: NonEmptyString,
    pub name: NonEmptyString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolCallResultMeta>,
    pub message: ToolResultMessage,
    pub result_status: ResultStatus,
    pub execution_status: ExecutionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl<'de> Deserialize<'de> for ToolResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            tool_call_id: NonEmptyString,
            name: NonEmptyString,
            #[serde(default)]
            result: Option<ToolCallResultMeta>,
            message: ToolResultMessage,
            result_status: ResultStatus,
            execution_status: ExecutionStatus,
            #[serde(default)]
            truncated: Option<bool>,
            #[serde(flatten)]
            extra: Extra,
        }
        let raw = Raw::deserialize(deserializer)?;
        if raw.message.tool_call_id != raw.tool_call_id {
            return Err(serde::de::Error::custom(format!(
                "item/completed tool_call message.tool_call_id ({:?}) must match tool_call_id ({:?})",
                raw.message.tool_call_id.as_str(),
                raw.tool_call_id.as_str(),
            )));
        }
        Ok(Self {
            tool_call_id: raw.tool_call_id,
            name: raw.name,
            result: raw.result,
            message: raw.message,
            result_status: raw.result_status,
            execution_status: raw.execution_status,
            truncated: raw.truncated,
            extra: raw.extra,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
    PersistFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemDeltaKind {
    Text,
    Reasoning,
    ToolArguments,
    ToolOutput,
    Event,
}

/// Discriminated item payload shared across `item/started` and `item/completed`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    UserMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Object>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Value>,
        /// True when outbound tap projection truncated strings or projected images on this item.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
    AssistantMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Object>,
        /// True when outbound tap projection truncated strings or projected images on this item.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
    ToolCall {
        tool_call_id: NonEmptyString,
        name: NonEmptyString,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<Value>,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ToolCallResultMeta>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Box<ToolResultMessage>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_status: Option<ResultStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_status: Option<ExecutionStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        info: Option<Object>,
        /// True when outbound tap projection truncated arguments/text or projected images on this item (`session.get_item` retrieves full content).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
    Custom {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Object>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Object>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pruned_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offloaded_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<Value>,
        /// The summary was written in the background before compaction was due.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precomputed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stalled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<EventError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancelled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ItemStarted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<NonEmptyString>,
    pub item_id: NonEmptyString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<NonEmptyString>,
    pub item: Item,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ItemDelta {
    pub turn_id: NonEmptyString,
    pub item_id: NonEmptyString,
    pub kind: ItemDeltaKind,
    pub delta: String,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ItemCompleted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<NonEmptyString>,
    pub item_id: NonEmptyString,
    pub status: ItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Item>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_omitted: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl<'de> Deserialize<'de> for ItemCompleted {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            turn_id: Option<NonEmptyString>,
            item_id: NonEmptyString,
            status: ItemStatus,
            item: Option<Item>,
            item_omitted: Option<bool>,
            #[serde(flatten)]
            extra: Extra,
        }
        let raw = Raw::deserialize(deserializer)?;
        if raw.item.is_none() && raw.item_omitted != Some(true) {
            return Err(serde::de::Error::custom("item/completed requires `item` unless `item_omitted` is true"));
        }
        if let Some(Item::ToolCall { tool_call_id, message, .. }) = &raw.item
            && let Some(msg) = message
            && &msg.tool_call_id != tool_call_id
        {
            return Err(serde::de::Error::custom(format!(
                "item/completed tool_call message.tool_call_id ({:?}) must match tool_call_id ({:?})",
                msg.tool_call_id.as_str(),
                tool_call_id.as_str(),
            )));
        }
        Ok(Self {
            turn_id: raw.turn_id,
            item_id: raw.item_id,
            status: raw.status,
            item: raw.item,
            item_omitted: raw.item_omitted,
            extra: raw.extra,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueueLane {
    Steer,
    FollowUp,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct QueueItem {
    pub input_id: Option<String>,
    pub lane: QueueLane,
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}
payload!(QueueChanged {
    items: Vec<QueueItem>,
    action: Option<String>,
});
payload!(Notice { level: String, text: String });
payload!(SubagentStarted {
    subagent_id: String,
    agent_id: Option<String>,
    name: Option<String>,
    label: Option<String>,
    run_id: Option<String>,
    seq: Option<u64>,
    task: Option<String>,
    parent_session_id: Option<String>,
    parent_session_epoch: Option<String>
});
payload!(SubagentProgress {
    subagent_id: String,
    parent_session_id: Option<String>,
    parent_session_epoch: Option<String>,
    progress: Object
});
payload!(SubagentCompleted {
    subagent_id: String,
    agent_id: Option<String>,
    name: Option<String>,
    label: Option<String>,
    status: String,
    run_id: Option<String>,
    seq: Option<u64>,
    parent_session_id: Option<String>,
    parent_session_epoch: Option<String>,
    text: Option<String>,
    error: Option<EventError>,
    error_kind: Option<String>,
    usage: Option<Value>,
    spend: Option<Value>,
    output_truncated: Option<bool>,
    stop_reason: Option<String>
});
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalAuditCall {
    pub tool_call_id: String,
    pub name: String,
}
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
#[serde(rename_all = "snake_case")]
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
    pub tool_call_id: Option<String>,
    pub snapshot: Option<Value>,
    pub child_approval_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalResolved {
    pub approval_id: String,
    pub category: String,
    pub tool_call_id: Option<String>,
    pub result: ApprovalResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}
payload!(StatusChanged { state: String, message: String, session: Object, seq: u64 });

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
pub use crate::event_registry::ProtocolEvent;

/// Validate protocol event payloads before delivery. Domain/extension event names stay open here
/// (validated against their owning service contract declarations). Validation never reconstructs or
/// strips unknown fields.
pub fn validate_protocol(name: &str, data: &Value) -> Result<(), serde_json::Error> {
    crate::event_registry::validate_protocol_payload(name, data)
}

#[cfg(test)]
#[path = "events_test_fixtures.rs"]
pub(crate) mod test_fixtures;

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
