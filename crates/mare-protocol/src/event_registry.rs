//! Single source of truth for protocol built-in public events (SPEC §5.8.3).
//!
//! Each entry in [`protocol_events!`] declares an event's wire name, payload type, dispatch
//! mode, delivery category, client ignorability, retention, listener error handling, documentation,
//! and a schema-validating example payload. [`PUBLIC_EVENTS`], [`BuiltinEvent`], [`PROTOCOL_EVENTS`],
//! schema entries, tap backpressure classification, and `events.list` derive from this table.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events;

/// Dispatch mode declared for a protocol event (SPEC §5.8.3 part 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventMode {
    Emit,
    Parallel,
    Serial,
    Bail,
    Waterfall,
}

/// Execution scope of a registered event (`host`, `session`, or `turn`, SPEC §5.8.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventScope {
    Host,
    #[default]
    Session,
    Turn,
}

impl EventScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Session => "session",
            Self::Turn => "turn",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "host" => Some(Self::Host),
            "session" => Some(Self::Session),
            "turn" => Some(Self::Turn),
            _ => None,
        }
    }
}

/// Stream delivery class under consumer backpressure (SPEC §5.8.3 parts 2 & 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventDelivery {
    Required,
    Lossy,
}

/// How listener errors are handled during dispatch (SPEC §5.8.3 part 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventOnError {
    Continue,
    Abort,
}

/// Static declaration of one built-in public event.
#[derive(Clone, Copy, Debug)]
pub struct EventDefinition {
    pub name: &'static str,
    pub mode: EventMode,
    pub scope: EventScope,
    pub delivery: EventDelivery,
    pub ignorable: bool,
    pub retain: bool,
    pub on_error: EventOnError,
    pub doc: &'static str,
    pub host_emitted: Option<&'static str>,
    pub data_schema: fn() -> Value,
    pub result_schema: Option<fn() -> Value>,
    pub example: fn() -> Value,
}

impl EventDefinition {
    /// Materialize this static declaration into an `events.list` entry.
    pub fn to_info(&self) -> EventInfo {
        EventInfo {
            name: self.name.to_string(),
            mode: self.mode,
            scope: self.scope,
            delivery: self.delivery,
            ignorable: self.ignorable,
            retain: self.retain,
            on_error: self.on_error,
            public: true,
            doc: self.doc.to_string(),
            data_schema: crate::schema::expand_local_refs((self.data_schema)()),
            result_schema: self.result_schema.map(|f| crate::schema::expand_local_refs(f())),
            example: (self.example)(),
        }
    }
}

fn default_public() -> bool {
    true
}

/// Serialized event declaration returned by `events.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventInfo {
    pub name: String,
    pub mode: EventMode,
    #[serde(default)]
    pub scope: EventScope,
    pub delivery: EventDelivery,
    pub ignorable: bool,
    pub retain: bool,
    pub on_error: EventOnError,
    #[serde(default = "default_public")]
    pub public: bool,
    pub doc: String,
    pub data_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_schema: Option<Value>,
    pub example: Value,
}

/// `events.list` result. Currently returns the built-in `protocol_events!` registry entries;
/// service contract `events` declarations are not supported yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventsListResult {
    pub data: Vec<EventInfo>,
}

/// Check whether a list of event names contains any duplicate.
pub const fn has_duplicate_names(names: &[&str]) -> bool {
    let mut i = 0;
    while i < names.len() {
        let mut j = i + 1;
        while j < names.len() {
            let a = names[i].as_bytes();
            let b = names[j].as_bytes();
            if a.len() == b.len() {
                let mut k = 0;
                let mut same = true;
                while k < a.len() {
                    if a[k] != b[k] {
                        same = false;
                        break;
                    }
                    k += 1;
                }
                if same {
                    return true;
                }
            }
            j += 1;
        }
        i += 1;
    }
    false
}

macro_rules! opt_result_schema {
    () => {
        None
    };
    ($result:ty) => {
        Some(crate::schema::s::<$result> as fn() -> Value)
    };
}

macro_rules! opt_str {
    () => {
        None
    };
    ($s:expr) => {
        Some($s)
    };
}

macro_rules! opt_scope {
    () => {
        EventScope::Session
    };
    ($scope:ident) => {
        EventScope::$scope
    };
}

macro_rules! protocol_events {
    (
        $(
            $name:literal => $variant:ident ($payload:ty $(, result = $result:ty )?) {
                mode: $mode:ident,
                $(scope: $scope:ident,)?
                delivery: $delivery:ident,
                ignorable: $ignorable:expr,
                retain: $retain:expr,
                on_error: $on_error:ident,
                doc: $doc:expr,
                $(host_emitted: $host_emitted:expr,)?
                example: $example:expr $(,)?
            }
        ),* $(,)?
    ) => {
        /// Public built-in kernel event names forwarded to the headless/RPC event stream.
        pub const PUBLIC_EVENTS: &[&str] = &[ $($name),* ];

        /// Discriminated built-in public events. `agent/stream` remains open to provider-defined
        /// variants; it is reliable and never assumed to be a safe-to-discard text delta.
        #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
        #[serde(tag = "type", content = "data")]
        pub enum BuiltinEvent {
            $(
                #[serde(rename = $name)]
                $variant($payload),
            )*
        }

        /// Complete table of protocol-level public event declarations.
        pub const PROTOCOL_EVENTS: &[EventDefinition] = &[
            $(
                EventDefinition {
                    name: $name,
                    mode: EventMode::$mode,
                    scope: opt_scope!($($scope)?),
                    delivery: EventDelivery::$delivery,
                    ignorable: $ignorable,
                    retain: $retain,
                    on_error: EventOnError::$on_error,
                    doc: $doc,
                    host_emitted: opt_str!($($host_emitted)?),
                    data_schema: crate::schema::s::<$payload> as fn() -> Value,
                    result_schema: opt_result_schema!($($result)?),
                    example: || $example,
                },
            )*
        ];

        const _: () = assert!(!has_duplicate_names(PUBLIC_EVENTS), "duplicate event name in protocol_events!");
    };
}

protocol_events! {
    // Lifecycle boundaries & non-delta agent items: Required (`ignorable: false, retain: false`, SPEC §5.8.3).
    "agent/start" => AgentStart(events::AgentStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Agent turn started.",
        example: json!({"turn_id": "t-1", "text": "hi"}),
    },
    "agent/turn-start" => TurnStart(events::TurnStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Model turn step started within a run.",
        example: json!({"turn": 1}),
    },
    "agent/stream" => Stream(events::StreamPayload) {
        mode: Emit,
        delivery: Lossy,
        ignorable: true,
        retain: false,
        on_error: Continue,
        doc: "Raw provider stream delta.",
        example: json!({"type": "text_delta", "delta": "hi"}),
    },
    "agent/message-start" => MessageStart(events::MessageStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Assistant or tool message started.",
        example: json!({"message": {"role": "assistant"}}),
    },
    "agent/message-update" => MessageUpdate(events::MessageUpdate) {
        mode: Emit,
        delivery: Lossy,
        ignorable: true,
        retain: false,
        on_error: Continue,
        doc: "Incremental update to an in-flight message.",
        example: json!({"message": {"role": "assistant"}, "event": {"type": "text_delta", "delta": "hi"}}),
    },
    "agent/message" => Message(events::Message) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Complete message emitted to the conversation.",
        example: json!({"message": {"role": "assistant"}}),
    },
    "agent/message-end" => MessageEnd(events::MessageEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Assistant or tool message completed.",
        example: json!({"message": {"role": "assistant"}}),
    },
    "agent/tool-start" => ToolStart(events::ToolStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Tool invocation started.",
        example: json!({"call": {"id": "c-1", "name": "read"}, "info": {}}),
    },
    "agent/tool-update" => ToolUpdate(events::ToolUpdate) {
        mode: Emit,
        delivery: Lossy,
        ignorable: true,
        retain: false,
        on_error: Continue,
        doc: "Incremental tool execution output.",
        example: json!({"call": {"id": "c-1", "name": "read"}, "partial": {"text": "x"}}),
    },
    "agent/tool-end" => ToolEnd(events::ToolEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Tool invocation finished executing.",
        example: json!({"call": {"id": "c-1", "name": "read"}, "result": {"content": []}}),
    },
    "agent/tool-result" => ToolResult(events::ToolResult) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Final persisted tool result with outcome and status.",
        example: json!({
            "call": {"id": "c-1", "name": "read"},
            "message": {"role": "tool_result", "tool_call_id": "c-1", "tool_name": "read", "content": [], "is_error": false},
            "result_status": "success",
            "execution_status": "unknown",
        }),
    },
    "agent/turn-end" => TurnEnd(events::TurnEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Model turn step completed with assistant message, tool results, and usage.",
        example: json!({"message": {"role": "assistant"}, "results": [], "usage": {"input": 1}}),
    },
    "agent/end" => AgentEnd(events::AgentEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Agent turn completed with final text, messages, usage, and termination reason.",
        example: json!({"text": "done", "messages": [], "usage": {}, "termination_reason": "completed"}),
    },
    "agent/error" => AgentError(events::AgentError) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Fatal agent loop error.",
        example: json!({"error": "boom"}),
    },
    "agent/request-error" => RequestError(events::RequestError) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Model request error emitted before retry or failure.",
        example: json!({"error": "bad", "kind": "provider"}),
    },
    // Advisory UI/diagnostic notices: unknown clients may skip (`ignorable: true`) and bursts drop under pressure (`Lossy`).
    "agent/notice" => Notice(events::Notice) {
        mode: Emit,
        delivery: Lossy,
        ignorable: true,
        retain: false,
        on_error: Continue,
        doc: "Informational or warning notice from the agent.",
        host_emitted: "crates/mare-host/src/frontend.rs",
        example: json!({"level": "info", "text": "ok"}),
    },
    "agent/steer" => Steer(events::Steer) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Steering message injected into the running turn.",
        example: json!({"text": "stop"}),
    },
    "agent/child-start" => AgentChildStart(events::AgentChildStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Subagent run started.",
        host_emitted: "crates/mare-host/src/approvals/child.rs",
        example: json!({"id": 1}),
    },
    "agent/child-end" => AgentChildEnd(events::AgentChildEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Subagent run completed.",
        host_emitted: "crates/mare-host/src/approvals/child.rs",
        example: json!({"id": 1, "ok": true}),
    },
    "approval/requested" => ApprovalRequested(events::ApprovalRequested) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Approval prompt opened or requested for an action.",
        example: json!({"approval_id": "ap-1", "category": "tool", "call_id": "c-1", "snapshot": "snap-1"}),
    },
    "approval/resolved" => ApprovalResolved(events::ApprovalResolved) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Approval prompt resolved with its decision outcome.",
        example: json!({
            "approval_id": "ap-1",
            "category": "tool",
            "call_id": "c-1",
            "result": {"call": {"id": "c-1", "name": "write"}, "decision": "allow", "source": "user"},
        }),
    },
    "llm/retry" => Retry(events::Retry) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Model request retry scheduled after a transient failure.",
        example: json!({"attempt": 1, "delay_ms": 100.0, "error": "rate", "reset": false}),
    },
    // Compaction boundaries & summaries: low-rate non-delta events, promoted to Required (`ignorable: false`).
    "compact/start" => CompactStart(events::CompactStart) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Context compaction started.",
        example: json!({"messages": 4}),
    },
    "compact/pruned" => CompactPruned(events::CompactPruned) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Messages pruned during compaction.",
        example: json!({"count": 2, "tokens_before": 100.0, "tokens_after": 50.0}),
    },
    "compact/offloaded" => CompactOffloaded(events::CompactOffloaded) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Large payloads offloaded to artifacts during compaction.",
        example: json!({"count": 1, "tokens_before": 100.0, "tokens_after": 80.0}),
    },
    "compact/stage" => CompactStage(events::CompactStage) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Compaction pipeline stage transition.",
        example: json!({"stage": "prune", "phase": "before", "tokens": 100.0}),
    },
    "compact/end" => CompactEnd(events::CompactEnd) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Context compaction finished.",
        example: json!({"tokens_before": 100.0, "tokens_after": 60.0, "changed": true}),
    },
    "compact/after" => CompactAfter(events::CompactAfter) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Post-compaction summary and accounting.",
        example: json!({"reason": "auto", "ok": true, "tokens_before": 100.0, "tokens_after": 60.0}),
    },
    "compact/stalled" => CompactStalled(events::CompactStalled) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Compaction failed to reduce context below threshold.",
        example: json!({
            "tokens": 100.0,
            "threshold": 90.0,
            "window": 128.0,
            "compactions": 3,
            "overhead": 10.0,
            "summary": 20.0,
            "kept": 70.0,
            "message": "stalled",
        }),
    },
    "jobs/changed" => JobsChanged(events::JobsChanged) {
        mode: Emit,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Background job state changed.",
        example: json!({"job": {"id": "j-1", "status": "running"}}),
    },
    "status/changed" => StatusChanged(events::StatusChanged) {
        mode: Emit,
        scope: Host,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Unified agent status changed.",
        example: json!({"state": "idle", "message": "ready", "session": {}, "seq": 1}),
    },
    "permission/changed" => PermissionChanged(events::PermissionChanged) {
        mode: Emit,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Active permission preset or policy state changed.",
        example: json!({"preset": "default", "label": "DEFAULT"}),
    },
    "approval/changed" => ApprovalChanged(events::ApprovalChanged) {
        mode: Emit,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Approval policy or revision changed.",
        example: json!({"policy": "ask", "revision": 1}),
    },
    "approval/review-result" => ApprovalReviewResult(events::ApprovalReviewResult) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Automated approval reviewer outcome.",
        example: json!({
            "category": "exec",
            "result": {"call": {"id": "c-1", "name": "exec"}, "decision": "allow", "source": "reviewer"},
        }),
    },
    "session/changed" => SessionChanged(events::SessionChanged) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Active session created, resumed, or forked.",
        example: json!({"id": "s-1", "path": null, "reason": "start"}),
    },
    "session/entry" => SessionEntry(events::SessionEntry) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Session journal entry appended.",
        example: json!({"entry": {"type": "custom", "kind": "note"}}),
    },
    "model/changed" => ModelChanged(events::ModelChanged) {
        mode: Emit,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Active model selection changed.",
        example: json!({"ref": "openai/gpt-5", "provider": "openai", "id": "gpt-5"}),
    },
    "usage/changed" => UsageChanged(events::UsageChanged) {
        mode: Emit,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Session token usage and cost totals changed.",
        example: json!({
            "input": 1.0,
            "output": 2.0,
            "cache_read": 0.0,
            "cache_write": 0.0,
            "cost": 0.01,
            "requests": 1.0,
            "subscription_requests": 0.0,
            "side_requests": 0.0,
            "last_context": 10.0,
            "last_cache_read": 0.0,
        }),
    },
    "web/providers-changed" => WebProvidersChanged(events::WebProvidersChanged) {
        mode: Emit,
        scope: Host,
        delivery: Lossy,
        ignorable: false,
        retain: true,
        on_error: Continue,
        doc: "Registered web search or fetch providers changed.",
        example: json!({"kind": "added"}),
    },
    "interaction/requested" => InteractionRequested(events::InteractionRequested) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Interactive prompt opened and waiting for a responder.",
        example: json!({"interaction_id": "int-1", "kind": "select", "title": "Pick"}),
    },
    "interaction/resolved" => InteractionResolved(events::InteractionResolved) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "Interactive prompt finished with answered, cancelled, or unavailable.",
        example: json!({"interaction_id": "int-1", "kind": "select", "outcome": "answered"}),
    },
    "ui/print" => UiPrint(events::UiPrint) {
        mode: Emit,
        delivery: Lossy,
        ignorable: true,
        retain: false,
        on_error: Continue,
        doc: "Ephemeral UI print output outside the durable session log.",
        example: json!({"text": "hello", "lines": ["hello"]}),
    },
    "ui/card" => UiCard(events::UiCard) {
        mode: Emit,
        delivery: Required,
        ignorable: false,
        retain: false,
        on_error: Continue,
        doc: "UI card emitted via ui.card (persistent cards are also written to session records).",
        example: json!({"title": "Note", "markdown": "**hi**", "kind": "info", "persistent": false}),
    },
}

/// Event wire name constant for unified process status changes (carried inside `event` envelope).
pub const EVENT_STATUS_CHANGED: &str = "status/changed";

/// Look up a built-in protocol event declaration by wire name.
pub fn find(name: &str) -> Option<&'static EventDefinition> {
    PROTOCOL_EVENTS.iter().find(|def| def.name == name)
}

/// Scope (`host`, `session`, or `turn`) of a built-in protocol event, if declared in
/// [`PROTOCOL_EVENTS`].
pub fn scope_of(name: &str) -> Option<EventScope> {
    find(name).map(|def| def.scope)
}

/// Delivery class of a built-in protocol event, if declared in [`PROTOCOL_EVENTS`].
pub fn delivery_of(name: &str) -> Option<EventDelivery> {
    find(name).map(|def| def.delivery)
}

/// Whether a built-in protocol event is marked ignorable (safe for clients to skip when unknown
/// or delta-filtered).
pub fn is_ignorable(name: &str) -> bool {
    find(name).is_some_and(|def| def.ignorable)
}

/// Materialize all built-in protocol event declarations for `events.list`.
pub fn list_events() -> Vec<EventInfo> {
    PROTOCOL_EVENTS.iter().map(EventDefinition::to_info).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{events, headless, schema};
    use std::collections::BTreeSet;

    #[test]
    fn duplicate_event_names_are_rejected() {
        assert!(has_duplicate_names(&["agent/start", "agent/end", "agent/start"]));
        assert!(!has_duplicate_names(PUBLIC_EVENTS));
    }

    fn contains_schema_keyword(node: &Value, needle: &str) -> bool {
        match node {
            Value::Object(map) => {
                if map.contains_key(needle) {
                    return true;
                }
                map.iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "default" | "examples" | "const" | "enum"))
                    .any(|(_, v)| contains_schema_keyword(v, needle))
            }
            Value::Array(arr) => arr.iter().any(|v| contains_schema_keyword(v, needle)),
            _ => false,
        }
    }

    #[test]
    fn every_public_event_has_one_declaration_with_schema_delivery_ignorable_and_example() {
        let catalog = schema::schema();
        let schema_public: Vec<&str> = catalog["headless"]["publicEvents"]
            .as_array()
            .expect("headless.publicEvents must be an array")
            .iter()
            .filter_map(Value::as_str)
            .collect();

        let table_names: Vec<&str> = PROTOCOL_EVENTS.iter().map(|def| def.name).collect();
        let unique: BTreeSet<&str> = table_names.iter().copied().collect();
        assert_eq!(unique.len(), table_names.len(), "PROTOCOL_EVENTS must not contain duplicate names");
        assert_eq!(table_names, headless::PUBLIC_EVENTS, "PROTOCOL_EVENTS must match headless::PUBLIC_EVENTS 1:1");
        assert_eq!(schema_public, table_names, "schema headless.publicEvents must match PROTOCOL_EVENTS");

        assert!(!table_names.contains(&"hook/start"), "hook/start must stay internal");
        assert!(!table_names.contains(&"hook/end"), "hook/end must stay internal");
        assert!(find("unknown/event").is_none());
        assert_eq!(delivery_of("unknown/event"), None);
        assert!(!is_ignorable("unknown/event"));

        let listed = list_events();
        assert_eq!(listed.len(), PROTOCOL_EVENTS.len());

        for (def, info) in PROTOCOL_EVENTS.iter().zip(listed.iter()) {
            assert_eq!(info, &def.to_info());
            assert_eq!(info.name, def.name);
            assert_eq!(info.mode, EventMode::Emit);
            assert_eq!(info.on_error, EventOnError::Continue);
            assert_eq!(info.retain, def.name.ends_with("/changed") || def.name.ends_with("-changed"));
            assert_eq!(info.result_schema, None);
            assert!(!def.doc.trim().is_empty(), "{} must have non-empty doc", def.name);
            let data_schema = (def.data_schema)();
            assert!(data_schema.is_object(), "{} data_schema must be a JSON Schema object: {data_schema}", def.name);
            assert!(
                !contains_schema_keyword(&info.data_schema, "$ref"),
                "{} expanded data_schema still has $ref",
                def.name
            );
            assert!(
                !contains_schema_keyword(&info.data_schema, "$defs"),
                "{} expanded data_schema still has $defs",
                def.name
            );
            let example = (def.example)();
            assert!(
                events::validate_builtin(def.name, &example).is_ok(),
                "{} example must pass validate_builtin",
                def.name
            );
            assert!(
                schema::validate_schema_at(&data_schema, "#", &example).is_ok(),
                "{} example must validate against its data_schema",
                def.name
            );
            assert!(
                schema::validate_schema_at(&info.data_schema, "#", &example).is_ok(),
                "{} example must validate against expanded data_schema",
                def.name
            );
            let envelope = json!({ "type": def.name, "seq": 1, "data": example });
            for pointer in ["#/notifications/event", "#/headless/line"] {
                assert!(
                    schema::validate_schema_at(&catalog, pointer, &envelope).is_ok(),
                    "{} example failed {pointer}",
                    def.name
                );
            }
            let builtin = json!({ "type": def.name, "data": (def.example)() });
            assert!(
                schema::validate_schema_at(&catalog, "#/headless/builtinEvent", &builtin).is_ok(),
                "{} example failed #/headless/builtinEvent",
                def.name
            );
            assert!(contains_schema_keyword(&json!({"$ref": "#/$defs/X"}), "$ref"));
            // SPEC §5.8.3: `lossy` is only permitted when `retain` or `ignorable` is true.
            if def.delivery == EventDelivery::Lossy {
                assert!(
                    def.retain || def.ignorable,
                    "{} violates SPEC §5.8.3: Lossy requires retain or ignorable",
                    def.name
                );
            }
            let expected_delivery = if matches!(
                def.name,
                "agent/stream"
                    | "agent/message-update"
                    | "agent/tool-update"
                    | "agent/notice"
                    | "jobs/changed"
                    | "status/changed"
                    | "permission/changed"
                    | "approval/changed"
                    | "model/changed"
                    | "usage/changed"
                    | "web/providers-changed"
                    | "ui/print"
            ) {
                EventDelivery::Lossy
            } else {
                EventDelivery::Required
            };
            assert_eq!(def.delivery, expected_delivery, "{} delivery mismatch", def.name);
            assert_eq!(delivery_of(def.name), Some(expected_delivery));
            let expected_ignorable = matches!(
                def.name,
                "agent/stream" | "agent/message-update" | "agent/tool-update" | "agent/notice" | "ui/print"
            );
            assert_eq!(def.ignorable, expected_ignorable, "{} ignorable mismatch", def.name);
            assert_eq!(is_ignorable(def.name), expected_ignorable);
        }
    }

    #[test]
    fn c9_interaction_and_ui_events_are_registered_with_expected_properties() {
        let req = find("interaction/requested").expect("interaction/requested must be registered");
        assert_eq!(req.mode, EventMode::Emit);
        assert_eq!(req.delivery, EventDelivery::Required);
        assert!(!req.ignorable);

        let res = find("interaction/resolved").expect("interaction/resolved must be registered");
        assert_eq!(res.mode, EventMode::Emit);
        assert_eq!(res.delivery, EventDelivery::Required);
        assert!(!res.ignorable);

        let pr = find("ui/print").expect("ui/print must be registered");
        assert_eq!(pr.mode, EventMode::Emit);
        assert_eq!(pr.delivery, EventDelivery::Lossy);
        assert!(pr.ignorable);

        let card = find("ui/card").expect("ui/card must be registered");
        assert_eq!(card.mode, EventMode::Emit);
        assert_eq!(card.delivery, EventDelivery::Required);
        assert!(!card.ignorable);
    }
}
