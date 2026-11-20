#![recursion_limit = "512"]
//! mare RPC protocol (SPEC §5.8): JSON-RPC 2.0 over JSONL on stdin/stdout (`mare --rpc`).
//!
//! All wire types live here (Codex `app-server-protocol` style) and a catalog of JSON Schemas
//! is generated from them ([`schema`]); a snapshot test fails when the protocol changes
//! silently. Versioning: [`PROTOCOL_VERSION`] is `major.minor`; only backward-compatible changes
//! (new optional fields, new methods/events) bump the minor version — removals or renames need a
//! new major version. Field names are camelCase on the wire.
//!
//! Directions:
//! * host → mare requests: [`methods`] (`initialize`, `session.*`, `prompt`, …)
//! * host → mare notifications: `callback.update` ([`CallbackUpdateParams`])
//! * mare → host notifications: `event` ([`EventParams`], identical to `mare -p --json` lines)
//!   `ui.notify` and `status/changed` ([`StatusParams`], the unified agent state, SPEC §5.10)
//! * mare → host requests (callbacks): `callback.call`, `approval.request`,
//!   `ui.select`, `ui.input`, `ui.confirm` — only sent when the host declared the capability in
//!   `initialize`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
mod state_namespace;
pub use state_namespace::{
    StateCompareExchangeRequest, StateCompareExchangeResult, StateErrorCode, StateFailure, StateSnapshot,
    StateSnapshotRequest, StateSnapshotResult,
};

/// Single source of truth for protocol built-in public events (`protocol_events!`).
pub mod event_registry;
pub use event_registry::{EventDelivery, EventInfo, EventMode, EventOnError, EventScope, EventsListResult};
/// Typed built-in event payloads.
pub mod events;
/// Policy-constrained filesystem and process RPC payloads.
pub mod fs_proc;
/// The headless `--json` event stream (public event whitelist and line types).
pub mod headless;
/// Pure time query types shared by `mare.time.query` (RPC exposure is a contract for API6).
mod time;
pub use time::{TimePattern, TimeQuery, TimeQueryResult};
/// MCP management RPC types and elicitation callbacks.
pub mod mcp;
pub use mcp::*;
/// Package management, resource directory discovery, and CLI flag query types.
pub mod packages;
pub use packages::*;
mod presentations;
pub use presentations::*;
mod schema;
#[cfg(test)]
mod tests;

pub use schema::{
    MethodAccess, method_access, protocol_components, protocol_methods, schema, schema_text, validate_schema_at,
};
mod registrations;
/// Host tool registration, invocation, and incremental progress wire types.
pub mod tools;
pub use registrations::*;

pub use tools::{
    ToolCallResult, ToolResultBlock, ToolResultContent, ToolSpec, ToolUpdatePartial, ToolsRegisterParams,
    ToolsRegisterResult,
};
/// Typed option and config introspection payloads (`options.get`, `options.set`, `config.describe`).
pub mod options;

pub use options::*;
/// Unified media content types (`Attachment`, `ContentPart`) and audio/video detection.
pub mod content;

pub use content::{AUDIO_EXTENSIONS, Attachment, AttachmentKind, ContentPart, MediaKind, VIDEO_EXTENSIONS};
pub mod services;

mod admission;
pub use admission::{TryPromptOptions, TryPromptParams, TryPromptResult};
pub use fs_proc::FsChangedNotification;

/// Structured agent run outcomes.
pub mod outcome;
/// Message components shared by session records and public payloads (M5 R1).
pub mod session_records;

pub use outcome::{AgentRunResult, AgentTerminationReason};

/// Current protocol version (`major.minor`).
pub const PROTOCOL_VERSION: &str = "3.0";
/// Longest accepted `prompt` `requestId`, in UTF-8 bytes (the schema states it as `maxLength`,
/// which counts characters, so for non-ASCII ids the byte limit is the binding one).
pub const PROMPT_REQUEST_ID_MAX_BYTES: usize = 1024;

/// Default timeout for callbacks into the host.
pub const DEFAULT_CALLBACK_TIMEOUT_MS: u64 = 30_000;
/// Maximum timeout accepted for `initialize.callbackTimeoutMs` (aligned with `3_600_000`ms / 1h host & Codex cap).
pub const MAX_CALLBACK_TIMEOUT_MS: u64 = 3_600_000;

pub const JSONRPC: &str = "2.0";

// ---------------------------------------------------------------------------
// JSON-RPC envelopes
// ---------------------------------------------------------------------------

/// Request id: number or string.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    String(String),
}

/// Any incoming line: request (method + id), notification (method, no id) or response (id +
/// result/error). An error response always carries `id`, `null` when the request's id could not
/// be read (JSON-RPC 2.0 §5).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[schemars(extend("if" = { "required": ["error"] }, "then" = { "required": ["id"] }))]
pub struct Message {
    #[schemars(extend("const" = "2.0"))]
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, deserialize_with = "present_result", skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, deserialize_with = "present_error", skip_serializing_if = "Option::is_none")]
    #[schemars(with = "RpcError")]
    pub error: Option<RpcError>,
}

impl Serialize for Message {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("jsonrpc", &self.jsonrpc)?;
        if self.id.is_some() || self.error.is_some() {
            map.serialize_entry("id", &self.id)?;
        }
        if let Some(method) = &self.method {
            map.serialize_entry("method", method)?;
        }
        if let Some(params) = &self.params {
            map.serialize_entry("params", params)?;
        }
        if let Some(result) = &self.result {
            map.serialize_entry("result", result)?;
        }
        if let Some(error) = &self.error {
            map.serialize_entry("error", error)?;
        }
        map.end()
    }
}

// JSON-RPC distinguishes an explicit null result from a missing result member.
fn present_result<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn present_error<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<RpcError>, D::Error> {
    RpcError::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    code: i64,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// JSON-RPC error numbers (SPEC 5.8.1): the standard five, `-32800` for cancellation and
/// `-32000` for everything else. What an error is says `error.data.code`, from
/// [`ErrorCode`]; `error.data.data` holds the code's additional data.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const SERVER_ERROR: i64 = -32000;
    pub const CANCELLED: i64 = -32800;
}

/// The error vocabulary shared by Lua error values and RPC `error.data.code` (`ErrorCode`).
pub mod errors {
    pub use mare_shared::errors::*;
}

/// Exhaustive core error code enum (`ErrorCode`).
pub use mare_shared::errors::CoreErrorCode as ErrorCode;

impl RpcError {
    /// Construct an error directly from a core [`ErrorCode`]: its JSON-RPC number follows from the code.
    pub fn core(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::coded(code.as_str(), message)
    }

    /// An error with a vocabulary code (`CORE` or `<service>.<name>`): its JSON-RPC number follows from the code.
    pub fn coded(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: errors::rpc_number(code),
            message: message.into(),
            data: Some(serde_json::json!({ "code": code })),
        }
    }

    /// The JSON-RPC numeric code derived from this error's code.
    pub fn code(&self) -> i64 {
        self.code
    }

    /// The human-readable error message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Raw JSON `error.data` payload, if present.
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// Redact secrets in the error message and `data` payload at outbound wire boundaries.
    pub fn project_with(
        &mut self,
        mut project_str: impl FnMut(&str) -> String,
        mut project_val: impl FnMut(&mut Value),
    ) {
        self.message = project_str(&self.message);
        if let Some(data) = &mut self.data {
            project_val(data);
        }
    }

    /// The same error carrying the code's additional data (`error.data.data`).
    pub fn with_data(mut self, data: Value) -> Self {
        if let Some(Value::Object(object)) = &mut self.data {
            object.insert("data".into(), data);
        }
        self
    }
    /// The vocabulary code of this error (`error.data.code`).
    pub fn error_code(&self) -> Option<&str> {
        self.data.as_ref()?.get("code")?.as_str()
    }
    /// Every error sent has `data.code` and the number that code implies. A call site that
    /// gave only a number gets the code that number stands for; other fields it put in `data`
    /// move under `data.data`.
    pub fn normalized(self) -> Self {
        let mut object = match self.data {
            Some(Value::Object(object)) => object,
            Some(other) => serde_json::Map::from_iter([("data".to_owned(), other)]),
            None => serde_json::Map::new(),
        };
        // a core code, or a service's own `<service>.<name>` (the kernel checked it against the
        // contract); anything else is `internal`
        let code = match object.remove("code") {
            Some(Value::String(code)) if errors::is_core(&code) || errors::is_domain_code(&code) => code,
            Some(Value::String(_)) => "internal".to_owned(),
            _ => match self.code {
                codes::PARSE_ERROR => "parse_error",
                codes::INVALID_REQUEST => "invalid_request",
                codes::METHOD_NOT_FOUND => "method_not_found",
                codes::INVALID_PARAMS => "invalid_arguments",
                codes::CANCELLED => "cancelled",
                _ => "internal",
            }
            .to_owned(),
        };
        // the code's data as given; an older call site's other `data` fields join it
        let inner = match (object.remove("data"), object.is_empty()) {
            (inner, true) => inner,
            (Some(Value::Object(mut inner)), false) => {
                inner.extend(object);
                Some(Value::Object(inner))
            }
            (None, false) => Some(Value::Object(object)),
            (Some(other), false) => {
                object.insert("data".to_owned(), other);
                Some(Value::Object(object))
            }
        };
        let mut data = serde_json::Map::from_iter([("code".to_owned(), Value::String(code.clone()))]);
        // an internal error leaves the process with a fixed message and no data; what it said
        // goes to the log (SPEC 5.8.1). Messages already made safe (the kernel's
        // "<service>.<method> failed (details are in the log)") pass as they are.
        let message = if code == "internal" {
            if !self.message.ends_with("(details are in the log)") {
                tracing::warn!(target: "mare::rpc", "internal error: {} {:?}", self.message, inner);
                "internal error (details are in the log)".to_owned()
            } else {
                self.message
            }
        } else {
            if let Some(inner) = inner {
                data.insert("data".to_owned(), inner);
            }
            self.message
        };
        Self { code: errors::rpc_number(&code), message, data: Some(Value::Object(data)) }
    }
}

impl Message {
    pub fn request(id: RequestId, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id: Some(id),
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }
    pub fn notification(method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id: None,
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }
    pub fn response(id: RequestId, result: Value) -> Self {
        Self { jsonrpc: JSONRPC.into(), id: Some(id), method: None, params: None, result: Some(result), error: None }
    }
    /// Construct a JSON-RPC error response from a vocabulary [`ErrorCode`] (M8).
    pub fn error(id: Option<RequestId>, code: ErrorCode, message: impl Into<String>) -> Self {
        Self::rpc_error(id, RpcError::core(code, message))
    }
    pub fn rpc_error(id: Option<RequestId>, error: RpcError) -> Self {
        Self { jsonrpc: JSONRPC.into(), id, method: None, params: None, result: None, error: Some(error.normalized()) }
    }
}

/// Method names (host → mare requests).
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const SERVICES_LIST: &str = "services.list";
    pub const SERVICES_REGISTER: &str = "services.register";
    /// Release one registration returned to this connection (`{registration_id}`).
    pub const REGISTRATIONS_RELEASE: &str = "registrations.release";
    /// server → client: invoke one contract callback the client implements (D11, SPEC 5.8.1 "回调")
    pub const CALLBACK_CALL: &str = "callback.call";
    /// client → server notification: partial update for an in-flight `callback.call` (A7-1a, SPEC 5.8.1)
    pub const CALLBACK_UPDATE: &str = "callback.update";
    pub const PROVIDERS_REGISTER: &str = "providers.register";
    pub const WORKSPACE_GET: &str = "workspace.get";
    pub const WORKSPACE_SET_TRUST: &str = "workspace.set_trust";
    pub const PROMPT: &str = "prompt";
    pub const PROMPT_TRY: &str = "prompt.try";
    pub const STEER: &str = "steer";
    pub const FOLLOW_UP: &str = "follow_up";
    pub const ABORT: &str = "abort";
    pub const OPTIONS_GET: &str = "options.get";
    pub const OPTIONS_SET: &str = "options.set";
    pub const CONFIG_DESCRIBE: &str = "config.describe";
    pub const STATE_GET: &str = "state.get";
    pub const STATE_SNAPSHOT: &str = "state.snapshot";
    pub const STATE_COMPARE_EXCHANGE: &str = "state.compare_exchange";
    pub const COMPACT: &str = "compact";
    pub const SHUTDOWN: &str = "shutdown";
    pub const EVENTS_LIST: &str = "events.list";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const TOOLS_REGISTER: &str = "tools.register";
    /// available models and the current one (pi `get_available_models`)
    pub const MODELS_LIST: &str = "models.list";
    /// list registered extension CLI flags and their resolved values
    pub const FLAGS_LIST: &str = "flags.list";
    /// read a registered extension CLI flag value
    pub const FLAGS_GET: &str = "flags.get";
    /// peer socket (SPEC §5.11): who this session is
    pub const PEER_INFO: &str = "peer.info";
    /// peer socket: the only entry point for messages from other sessions
    pub const PEER_MESSAGE: &str = "peer.message";
    pub const UI_SELECT_HIGHLIGHT: &str = "ui.select.highlight";

    /// host → mare notifications
    pub const MARKDOWN_CHANGED: &str = "ui.markdown_changed";

    /// mare → host notifications
    pub const EVENT: &str = "event";
    pub const SNAPSHOT: &str = "snapshot";
    pub const LAGGED: &str = "lagged";
    pub const DROPPED: &str = "dropped";
    pub const STREAM_FAILED: &str = "stream.failed";
    pub const UI_NOTIFY: &str = "ui.notify";
    pub const UI_SELECT_UPDATE: &str = "ui.select.update";
    pub const UI_SELECT_CLOSE: &str = "ui.select.close";
    pub const UI_SET_EDITOR: &str = "ui.set_editor";
    pub const UI_EDITOR_HINT: &str = "ui.editor_hint";
    pub const UI_EDITOR_CONFIG: &str = "ui.editor_config";
    pub const UI_WIDGET: &str = "ui.widget";
    pub const UI_STATUS: &str = "ui.status";
    pub const UI_OVERLAY: &str = "ui.overlay";
    pub const UI_COMPONENT_UPDATE: &str = "ui.component.update";
    pub const UI_EDITOR_STATE: &str = "ui.editor_state";
    pub const UI_ATTACH: &str = "ui.attach";
    pub const UI_DETACH: &str = "ui.detach";
    pub const UI_INVALIDATE: &str = "ui.invalidate";
    pub const KEYMAP_SNAPSHOT: &str = "keymap.snapshot";
    pub const KEYMAP_SET: &str = "keymap.set";
    pub const KEYMAP_DEL: &str = "keymap.del";
    pub const KEYMAP_INVOKE: &str = "keymap.invoke";
    pub const UI_EDITOR_INPUT: &str = "ui.editor_input";
    pub const UI_EDITOR_SUBMIT: &str = "ui.editor_submit";
    pub const UI_EXTERNAL_EDITOR: &str = "ui.external_editor";
    /// the unified agent state changed (sent to every connection, unaffected by events.subscribe)
    pub const STATUS_CHANGED: &str = "status/changed";
    /// peer socket: the receiving user's decision on a held `peer.message`
    pub const PEER_MESSAGE_STATUS: &str = "peer.message_status";
    /// watched filesystem target changed (policy-filtered)
    pub const FS_CHANGED: &str = "fs/changed";

    /// mare → host requests (callbacks)
    /// typed approval request (Codex `item/*/requestApproval`, dsh `approval/request`)
    pub const APPROVAL_REQUEST: &str = "approval.request";
    /// MCP server elicitation request (primary connection only)
    pub const MCP_ELICITATION: &str = "mcp.elicitation";
    /// Server cancels a previously issued callback by its JSON-RPC request ID.
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
    pub const UI_SELECT: &str = "ui.select";
    pub const UI_INPUT: &str = "ui.input";
    pub const UI_CONFIRM: &str = "ui.confirm";
    pub const UI_EDITOR: &str = "ui.editor";
    pub const UI_QUESTIONS: &str = "ui.questions";
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// Protocol version the host speaks (`major.minor`); the major version must match.
    #[serde(default)]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub client: Option<ClientInfo>,
    /// Callbacks the host can answer. Undeclared callbacks are never sent (defaults apply).
    #[serde(default)]
    pub capabilities: ClientCapabilities,
    /// Timeout for callbacks into the host in milliseconds (default 30000, clamped to 1..=3600000).
    #[serde(default)]
    pub callback_timeout_ms: Option<u64>,
    /// Optional human approval timeout in milliseconds; absent means wait without a deadline.
    #[serde(default)]
    pub approval_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// host answers `callback.call` for contract callbacks, providers, tools, services, web, and renderers it registers
    #[serde(default)]
    pub callbacks: bool,
    /// host answers `ui.select` / `ui.input` / `ui.confirm` and shows `ui.notify`
    #[serde(default)]
    pub ui: bool,
    /// host answers `approval.request` (tool calls and network hosts that need approval);
    /// primary connection only
    #[serde(default)]
    pub approvals: bool,
    /// host answers `mcp.elicitation` (MCP server elicitation requests); primary connection only
    #[serde(default)]
    pub elicitation: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub server: ServerInfo,
    pub capabilities: ServerCapabilities,
    /// The session this process opened at start, if any (`fable-content.md` §7.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    /// Legacy alias kept until 3.0 wire break (A7-4): session-scoped methods take this as `session_id`.
    #[serde(rename = "session_id", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    /// host → mare methods implemented by this server
    pub methods: Vec<String>,
    /// callbacks the server will use (subset of what the host declared)
    pub callbacks: ClientCapabilities,
}

// ---------------------------------------------------------------------------
/// Connection registration / subscription scope (`SPEC §5.13.1` #3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationScopeKind {
    /// Scoped to a single open session (`session_id` required).
    Session,
    /// Host-wide across sessions (primary connection only).
    All,
}

/// Optional `session_id` parameter for session-scoped queries/actions that otherwise take no arguments.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTargetParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// `workspace.get` params (`SPEC §5.8.1`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceGetParams {
    pub cwd: String,
}

/// `workspace.get` result (`{ root, trusted, dirs }`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceGetResult {
    pub root: String,
    pub trusted: bool,
    pub dirs: Vec<String>,
}

/// `workspace.set_trust` params (`SPEC §5.8.1`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSetTrustParams {
    pub cwd: String,
    pub trusted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// fork the path before this entry id (default: copy the whole current path)
    #[serde(default)]
    pub before_entry: Option<String>,
    /// subscribe this RPC connection to the forked session's events (default: true; pass false to opt out)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<bool>,
}

/// Session description (`session.new` / `resume` / `fork` results).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, rename = "session_epoch", alias = "sessionEpoch", skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRewindParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub before_entry: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub summarize: bool,
}

// ---------------------------------------------------------------------------
// prompting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PromptParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Optional structured content parts (text, image, video, audio, file) alongside `attachments`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentPart>,
    /// respond only when the run finished (result in `PromptResult.result`); otherwise respond
    /// immediately and follow progress through `event` notifications
    #[serde(default)]
    pub wait: bool,
    /// Idempotency key: a repeated `prompt` with the same `requestId` in the same session returns
    /// the original `turnId` instead of starting another turn; the same id with different
    /// content is an error (`REQUEST_ID_CONFLICT`). Non-empty and at most `PROMPT_REQUEST_ID_MAX_BYTES`
    /// (1024) UTF-8 bytes; an empty or longer id is rejected with `INVALID_PARAMS` before anything runs
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = PROMPT_REQUEST_ID_MAX_BYTES))]
    pub request_id: Option<String>,
    /// Optional JSON Schema that the final assistant output must conform to (`-32602` if malformed or agent is busy; final answer is validated into `result.structured` or fails with `error_kind = "invalid_output"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PromptResult {
    /// a new run started
    #[serde(default)]
    pub started: bool,
    /// the agent was busy: the message was queued as a follow-up
    #[serde(default)]
    pub queued: bool,
    /// with `wait`: `{text, messages, usage, structured?, error?, error_kind?, termination_reason, not_sent?}` of the finished run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<AgentRunResult>,
    /// id of the run this prompt started (events of that run carry the same `turnId`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct QueueInputParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Optional structured content parts (text, image, video, audio, file) alongside `attachments`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentPart>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EmptyParams {}

// ---------------------------------------------------------------------------
// options / state / compaction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CompactParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Interrupt the active turn and cancel any pending `tool.call`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AbortParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Idempotency key: a repeated `abort` with the same `requestId` in the same session
    /// returns the original cancelled inputs without cancelling a newer turn or clearing
    /// newer queue entries; the same id with different content is `REQUEST_ID_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Empty object result for side-effect methods with no resource payload (`{}`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct EmptyResult {}

/// Uniform registration result (`{ registration_id }`) for `registrations.release`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistrationResult {
    pub registration_id: String,
}

/// Complete durable input transferred back to an RPC caller by cancellation.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct CancelledInput {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<Value>>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AbortResult {
    pub ok: bool,
    pub cancelled: Vec<CancelledInput>,
}

// ---------------------------------------------------------------------------
// peer socket (SPEC §5.11)
// ---------------------------------------------------------------------------

/// `peer.info` result.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    pub name: String,
    pub pid: u32,
    pub cwd: String,
    /// mare version
    pub version: String,
    /// methods this connection may call (default set + the session's `peer.allow`)
    pub allowed: Vec<String>,
    /// supported inbound message delivery modes (e.g. `trigger_turn`, `queue_only`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_modes: Vec<String>,
}

/// The sender of a `peer.message` as it describes itself — shown to the receiving user (with
/// whether the session registry knows the name), never grounds for allowing anything.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerRef {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// `peer.message` params: a message from another session. Where the socket reports the
/// connecting process (Unix credentials), a `from` that disagrees with it is refused: a `pid`
/// other than the connecting process's, or the `name` of a registered session that isn't it.
/// Everything else in `from`, and `policy`, is self-reported: shown only, never grounds for
/// allowing anything. Always held until the receiving user confirms (SPEC §5.11); a plugin can
/// take it over via the `peer/inbound` event. Never an approval.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerMessageParams {
    #[serde(default)]
    pub from: PeerRef,
    pub text: String,
    /// enqueue the message without waking an idle receiver
    #[serde(default)]
    pub queue_only: bool,
    /// the sender's policy as it reports it (display only until identities can be verified)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Value>,
}

/// `peer.message` result.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerMessageResult {
    /// id of this message (repeated in `peer.message_status`)
    pub id: String,
    /// "held" (waiting for the receiving user; the outcome follows as `peer.message_status`) or
    /// "handled" (a plugin took it over via `peer/inbound`)
    pub status: String,
}

/// `peer.message_status` notification (mare → peer): the receiving user's decision on a held
/// message.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerMessageStatus {
    pub id: String,
    /// "delivered" | "rejected"
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// events
// ---------------------------------------------------------------------------

/// `events.subscribe`: subscribe to (or filter) a session's event stream (`SPEC §5.8.3`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct EventsSubscribeParams {
    /// session id to subscribe to (when omitted, updates the filter on the connection's current session)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// last observed `session_epoch`; mismatches fall back to `mode = "baseline"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
    /// last delivered `seq` within `session_epoch` for resumptive replay
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<RegistrationScopeKind>,
    #[serde(default)]
    pub include: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
}

/// How an `events.subscribe` cursor starts streaming (`SPEC §5.8.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SubscribeMode {
    Live,
    Replay,
    Baseline,
}

/// Result of `events.subscribe` (`SPEC §5.8.3`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct EventsSubscribeResult {
    pub mode: SubscribeMode,
    pub session_epoch: String,
    /// sequence number at which the stream continues (`next_seq` for `live`/`baseline`, `last_seq + 1` for `replay`)
    pub seq: u64,
}

/// `snapshot` notification (mare → host): emitted immediately after an `events.subscribe` reply
/// with `mode = "baseline"`, and immediately after `lagged` when a live cursor is evicted (`SPEC §5.8.3`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct BaselineSnapshotParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub session_epoch: String,
    /// Ring tail sequence number `S` at the moment of the non-yielding cut; following events start at `S + 1`.
    pub seq: u64,
    /// Opaque handle for paging `parts` via `baseline.read`.
    pub baseline_id: String,
    /// Retained state (`events`, `status`, `queue`, `active_turn`, `active_items` skeletons, pending approvals/interactions).
    #[serde(default)]
    pub retained: std::collections::BTreeMap<String, Value>,
    /// Baseline parts available to page via `baseline.read` (e.g. `["entries", "active_items"]`).
    #[serde(default)]
    pub parts: Vec<String>,
}

/// Wire payload returned by `baseline.read` when a handle has been released, superseded,
/// expired, or invalidated by an epoch change (`SPEC §5.8.3`).
#[derive(Clone, Debug, Serialize)]
pub struct BaselineReadStale {
    pub status: &'static str,
}

impl BaselineReadStale {
    pub fn stale() -> Self {
        Self { status: "stale" }
    }
}

/// `event` notification params — exactly one `mare -p --json` line.
/// An event stream is incomplete and this connection will close.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StreamFailedParams {
    pub error: String,
}

/// Envelope of an `event` notification (`SPEC §5.8.3`): unified across RPC and headless streams.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct EventParams {
    /// kernel event name, e.g. `agent/start`, `agent/stream`, `agent/tool-end`, `agent/end`
    #[serde(rename = "type")]
    pub kind: String,
    /// session the event belongs to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// opaque in-memory epoch identifier that rotates on every session create, load, or switch
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
    /// per-session, per-epoch sequence number (1-based, contiguous)
    #[serde(default)]
    pub seq: u64,
    /// run (prompt) the event belongs to — matches `PromptResult.turnId`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// whether a client that does not recognize this event type may skip it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
    #[serde(default)]
    pub data: Value,
}

// ---------------------------------------------------------------------------
// host tools / hooks
// ---------------------------------------------------------------------------

/// Public web capability kind (C17), shared by direct calls and reverse backend registration.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WebKind {
    Search,
    Fetch,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebProvidersParams {
    pub kind: WebKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebProviderInfo {
    pub id: String,
    pub available: bool,
    #[serde(default)]
    pub unconfined: bool,
}

// ---------------------------------------------------------------------------
// UI callbacks
// ---------------------------------------------------------------------------

/// Cancels an outstanding mare-to-host request. Late replies to this ID are ignored.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct CancelRequestParams {
    pub id: RequestId,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_right: Option<Value>,
    /// Explanatory lines shown above the options (strings or wire `Node` objects).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<Value>,
    pub items: Vec<UiSelectItem>,
    /// 0-based preselected index
    #[serde(default)]
    pub selected: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<UiSelectTab>,
    /// 0-based initial tab index
    #[serde(default)]
    pub tab: usize,
    /// "list" | "confirm"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<UiSelectKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vim: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_highlight: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectTab {
    pub name: String,
    pub items: Vec<UiSelectItem>,
    /// 0-based preselected index
    #[serde(default)]
    pub selected: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectKey {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    /// Visible and searchable, but a conforming UI must not select this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Value>,
}

/// 0-based index/tab, optional action key and filter text, or null index when cancelled
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectResult {
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectUpdateParams {
    pub select_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<UiSelectItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<UiSelectTab>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectCloseParams {
    pub select_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectHighlightParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub select_id: String,
    /// 0-based item index
    pub index: usize,
    /// 0-based tab index
    #[serde(default)]
    pub tab: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectHighlightResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiInputParams {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiInputResult {
    /// null when cancelled
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiConfirmParams {
    pub prompt: String,
    #[serde(default)]
    pub default: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiConfirmResult {
    pub confirmed: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiNotifyParams {
    pub text: String,
    /// info | success | warning | error
    #[serde(default)]
    pub level: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorParams {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub prefill: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorResult {
    /// null when cancelled
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSetEditorParams {
    pub text: String,
    #[serde(default)]
    pub keep_draft: bool,
    #[serde(default)]
    pub prepend: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorHintParams {
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorConfigParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiWidgetParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub id: String,
    pub slot: String,
    #[serde(default)]
    pub order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiStatusParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub id: String,
    pub align: String,
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub keep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiOverlayParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Value>,
    pub open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiComponentUpdateParams {
    #[serde(rename = "session_id", alias = "sessionId")]
    pub session_id: String,
    pub component: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiViewport {
    #[schemars(range(min = 1, max = 10000))]
    pub width: Option<u16>,
    #[schemars(range(min = 1, max = 10000))]
    pub height: Option<u16>,
    /// This consumer can display image data. Does not alter native terminal capabilities.
    pub supports_images: Option<bool>,
    /// This consumer resolves output-backed image references through the same connection.
    pub supports_artifact_images: Option<bool>,
}

const NAMED_UI_TAKEOVERS: &[&str] =
    &["select", "confirm", "input", "questions", "editor", "working", "status", "notices", "overlay"];

/// Validate and deduplicate external UI component takeover identifiers (`C9-5`).
pub fn validate_takeovers(raw: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in raw {
        let trimmed = item.trim();
        let valid = NAMED_UI_TAKEOVERS.contains(&trimmed)
            || trimmed.strip_prefix("widget:").is_some_and(|rest| !rest.is_empty());
        if !valid {
            return Err(format!("unknown takeover component `{item}`"));
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiAttachParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responder: Option<bool>,
    #[serde(default)]
    pub takeover: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<UiViewport>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiAttachResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub session_epoch: String,
    pub responder: bool,
    pub takeover: Vec<String>,
    pub snapshot: UiShellSnapshot,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiDetachParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiDetachResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiInvalidateParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<UiViewport>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiInvalidateResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiWorkingSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub background: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorAttachment {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorStateParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub text: String,
    pub cursor: usize,
    #[serde(default)]
    pub shell_mode: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<UiEditorAttachment>,
    #[serde(default)]
    pub external_editor_running: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiShellSnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub widgets: Vec<UiWidgetParams>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<UiStatusParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working: Option<UiWorkingSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_config: Option<UiEditorConfigParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_hint: Option<String>,
    pub editor_state: UiEditorStateParams,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<UiOverlayParams>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub flags: std::collections::BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiEditorInputParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_markers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<UiEditorAttachment>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorInputResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub revision: u64,
    pub text: String,
    pub cursor: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiEditorSubmitParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// "prompt" | "steer" | "follow_up" (default "prompt")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiEditorSubmitResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub revision: u64,
    pub handled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiExternalEditorParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// "start" | "commit" | "cancel"
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiExternalEditorResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub running: bool,
    pub text: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeymapSnapshotParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapContextInfo {
    pub name: String,
    pub parents: Vec<String>,
    pub core: bool,
    pub bindable: bool,
    pub chain: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapActionInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default)]
    pub contexts: Vec<String>,
    #[serde(default)]
    pub core: bool,
    #[serde(default)]
    pub essential: bool,
    #[serde(default)]
    pub keys: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapBindingInfo {
    pub context: String,
    pub key: String,
    pub key_label: String,
    pub action: Value,
    pub unbound: bool,
    #[serde(default)]
    pub when: Vec<String>,
    #[serde(default)]
    pub declines: bool,
    pub rank: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub active: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapConflictEntry {
    pub context: String,
    pub action: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapConflicts {
    #[serde(default)]
    pub missing_essential: Vec<KeymapConflictEntry>,
    #[serde(default)]
    pub unbound_essential: Vec<KeymapConflictEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapSnapshotResult {
    pub contexts: Vec<KeymapContextInfo>,
    pub actions: Vec<KeymapActionInfo>,
    pub bindings: Vec<KeymapBindingInfo>,
    pub conflicts: KeymapConflicts,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeymapSetParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub context: String,
    pub key: String,
    /// Action name (string) or false to mask/unbind lower bindings.
    pub action: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapSetResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub context: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeymapDelParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub context: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapDelResult {
    pub ok: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub context: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeymapInvokeParams {
    #[serde(default, rename = "session_id", alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeymapInvokeResult {
    pub handled: bool,
    #[serde(default)]
    pub declined: bool,
    #[serde(default)]
    pub masked: bool,
    #[serde(rename = "session_id")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiQuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiQuestionItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    pub options: Vec<UiQuestionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiQuestionsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub questions: Vec<UiQuestionItem>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiQuestionAnswer {
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiQuestionsResult {
    #[serde(default)]
    pub answers: std::collections::HashMap<String, UiQuestionAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `status/changed` (mare → host): the unified agent state of SPEC §5.10.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatusParams {
    /// idle | working | blocked
    pub state: String,
    /// what it is doing or waiting for ("bash: cargo test", "waiting: Allow git push?")
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub session: StatusSession,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// strictly increasing; drop updates with a lower seq than the last one seen
    pub seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatusSession {
    #[serde(default)]
    pub id: Option<String>,
    /// the session JSONL file
    #[serde(default)]
    pub path: Option<String>,
    /// argv that resumes this session, e.g. ["mare", "-r", "<id>"]
    #[serde(default)]
    pub resume: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// schema
// ---------------------------------------------------------------------------

/// Parse a strict `major.minor` version: two non-negative ASCII integers separated by `.`.
pub fn parse_version(version: &str) -> Option<(u64, u64)> {
    let (major, minor) = version.split_once('.')?;
    let part =
        |s: &str| (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u64>().ok()).flatten();
    Some((part(major)?, part(minor)?))
}

/// Is a host's protocol version compatible (strict `major.minor`, same major)?
pub fn compatible(version: &str) -> bool {
    matches!(
        (parse_version(version), parse_version(PROTOCOL_VERSION)),
        (Some((maj, _)), Some((cur, _))) if maj == cur
    )
}

// ---------------------------------------------------------------------------
// approvals (SPEC §5.9 / §3.6) and history
// ---------------------------------------------------------------------------

/// An approval decision (Codex `ReviewDecision`): allow-class decisions run the call;
/// `allowSession` / `allowAmend` are reported to the permissions plugin to cache / persist;
/// `abort` denies and ends the current turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    AllowSession,
    AllowAmend,
    Deny,
    Abort,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowSession => "allow_session",
            Self::AllowAmend => "allow_amend",
            Self::Deny => "deny",
            Self::Abort => "abort",
        }
    }
}

/// Additional rights requested or granted by a scoped permission tool. Paths are native
/// absolute paths in callbacks; write roots must be existing physical directories.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<PermissionNetwork>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PermissionNetwork {
    Enabled(bool),
    Hosts(Vec<String>),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrantScope {
    Turn,
    Session,
}
impl PermissionGrantScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Session => "session",
        }
    }
}

/// `approval.request` (mare → host): a tool call or a network host needs approval.
/// No answer (timeout, disconnect, error, invalid result) counts as `deny`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequestParams {
    /// "tool" or "network"
    pub kind: String,
    /// unique approval lifecycle id (pairs with `approval/requested` and `approval/resolved`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// tool call id (kind = tool)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// tool name (kind = tool)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// the call's arguments (kind = tool)
    #[serde(default)]
    pub arguments: Value,
    /// shell command, when the tool runs one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// proposed change (patch / edit), when the tool writes files
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// host:port (kind = network)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub cwd: String,
    /// why approval is needed (from the policy vote)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// "read" | "write" | "external"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect: Option<String>,
    /// runs outside the local sandbox (MCP / RPC-host tools)
    #[serde(default)]
    pub unconfined: bool,
    /// a rule the policy proposes for `allowAmend` (opaque to core)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_amendment: Option<Value>,
    /// Explicit permission increment requested by this tool call (read/write paths, network hosts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_permissions: Option<PermissionProfile>,
    /// Requested maximum lifetime, when this is a structured permission request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<PermissionGrantScope>,
}

// Omission keeps legacy full-approval behavior; an explicit null must not accidentally
// become an omitted partial grant and authorize the complete request.
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalRequestResult {
    pub decision: ApprovalDecision,
    /// Optional structured subset of the requested read/write/network increment.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_present")]
    #[schemars(with = "PermissionProfile")]
    pub permissions: Option<PermissionProfile>,
    /// Lifetime of the grant: turn or session (the request remains an upper bound).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_present")]
    #[schemars(with = "PermissionGrantScope")]
    pub scope: Option<PermissionGrantScope>,
    /// with `allowAmend`: the rule to persist (opaque to core)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amendment: Option<Value>,
    /// shown to the model when denied
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelsListResult {
    /// `{ref, name?, provider, context_window?, ...}` per model
    pub models: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}
