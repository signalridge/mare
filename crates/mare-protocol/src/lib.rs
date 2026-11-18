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
//! * host → mare notifications: `tool.update` ([`ToolUpdateParams`])
//! * mare → host notifications: `event` ([`EventParams`], identical to `mare -p --json` lines)
//!   `ui.notify` and `status/changed` ([`StatusParams`], the unified agent state, SPEC §5.10)
//! * mare → host requests (callbacks): `tool.call`, `hook.call`, `approval.request`,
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

/// Subagent (`agent.*`) and background job (`jobs.*`) wire types.
pub mod agent;
/// Single source of truth for protocol built-in public events (`protocol_events!`).
pub mod event_registry;
pub use event_registry::{EventDelivery, EventInfo, EventMode, EventOnError, EventsListResult};
/// Typed built-in event payloads.
pub mod events;
/// Policy-constrained filesystem and process RPC payloads.
pub mod fs_proc;
pub use agent::*;
/// The headless `--json` event stream (public event whitelist and line types).
pub mod headless;
mod output;
pub use output::*;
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
mod sandbox;
pub use sandbox::{
    SandboxCancelParams, SandboxCellResult, SandboxRunParams, SandboxRunResult, SandboxTimeout, SandboxWaitParams,
};
mod schema;
#[cfg(test)]
mod tests;

pub use schema::{schema, schema_text, validate_schema_at};
mod registrations;
/// Host tool registration, invocation, and incremental progress wire types.
pub mod tools;
pub use registrations::*;

pub use tools::{
    ToolCallParams, ToolCallResult, ToolResultBlock, ToolResultContent, ToolSpec, ToolUpdateParams, ToolUpdatePartial,
    ToolsRegisterParams, ToolsRegisterResult, ToolsUnregisterParams, ToolsUnregisterResult,
};
/// Typed option and config introspection payloads (`options.get`, `options.set`, `config.describe`).
pub mod options;

pub use options::*;
/// Unified media content types (`Attachment`, `ContentPart`) and audio/video detection.
pub mod content;

pub use content::{AUDIO_EXTENSIONS, Attachment, AttachmentKind, ContentPart, MediaKind, VIDEO_EXTENSIONS};
/// History search, event reading, and lineage tracing wire contracts.
pub mod history;
/// Custom message / session entry / Markdown transform wire types (C10).
pub mod message;
/// Outbound peer-client resources and idle subscriptions.
pub mod peer_client;
pub mod services;
pub use message::*;

pub use peer_client::*;

/// Typed terminal / PTY RPC payloads.
pub mod terminal;
pub use terminal::*;

pub use history::*;

mod admission;
pub use admission::{TryPromptOptions, TryPromptParams, TryPromptResult};
pub use fs_proc::{
    FsChangedNotification, FsListEntry, FsListParams, FsListResult, FsReadParams, FsReadResult, FsStatParams,
    FsStatResult, FsUnwatchParams, FsUnwatchResult, FsWatchParams, FsWatchResult, FsWriteParams, FsWriteResult,
    ProcessExitedNotification, ProcessKillParams, ProcessKillResult, ProcessOutputDeltaNotification,
    ProcessOutputStream, ProcessResizeParams, ProcessResizeResult, ProcessSpawnParams, ProcessSpawnResult,
    ProcessTerminalSize, ProcessWriteParams, ProcessWriteResult,
};

/// Structured agent run outcomes.
pub mod outcome;
/// Session-owned custom records.
pub mod records;
/// Message components shared by session records and public payloads (M5 R1).
pub mod session_records;

pub use outcome::{AgentRunResult, AgentTerminationReason};
pub use records::{RecordData, SessionRecordParams, SessionRecordResult, SessionRecordsParams};
pub mod web;
pub use web::*;
/// Session transition wire types.
pub mod mutation;

/// Current protocol version (`major.minor`).
pub const PROTOCOL_VERSION: &str = "2.3";
/// Longest accepted `prompt` `requestId`, in UTF-8 bytes (the schema states it as `maxLength`,
/// which counts characters, so for non-ASCII ids the byte limit is the binding one).
pub const PROMPT_REQUEST_ID_MAX_BYTES: usize = 1024;

/// Default timeout for callbacks into the host.
pub const DEFAULT_CALLBACK_TIMEOUT_MS: u64 = 30_000;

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
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC error numbers (SPEC 5.8.1): the standard five, `-32800` for cancellation and
/// `-32000` for everything else. What an error is says `error.data.code`, from
/// [`ErrorCode`](errors::CORE); `error.data.data` holds the code's additional data.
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

impl RpcError {
    /// An error with a vocabulary code: its JSON-RPC number follows from the code.
    pub fn coded(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: errors::rpc_number(code),
            message: message.into(),
            data: Some(serde_json::json!({ "code": code })),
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
    pub fn error(id: Option<RequestId>, code: i64, message: impl Into<String>) -> Self {
        Self::rpc_error(id, RpcError { code, message: message.into(), data: None })
    }
    pub fn rpc_error(id: Option<RequestId>, error: RpcError) -> Self {
        Self { jsonrpc: JSONRPC.into(), id, method: None, params: None, result: None, error: Some(error.normalized()) }
    }
}

/// Method names (host → mare requests).
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const SERVICES_LIST: &str = "services.list";
    pub const SERVICES_CALL: &str = "services.call";
    pub const SERVICES_REGISTER: &str = "services.register";
    pub const SERVICES_UNREGISTER: &str = "services.unregister";
    pub const SERVICE_CALL: &str = "service.call";
    /// Release one registration returned to this connection (`{registration_id}`).
    pub const REGISTRATIONS_RELEASE: &str = "registrations.release";
    pub const COMMANDS_REGISTER: &str = "commands.register";
    pub const COMMANDS_LIST: &str = "commands.list";
    pub const COMMANDS_UNREGISTER: &str = "commands.unregister";
    pub const COMMAND_CALL: &str = "command.call";
    pub const PROVIDERS_REGISTER: &str = "providers.register";
    pub const PROVIDERS_UNREGISTER: &str = "providers.unregister";
    pub const PROVIDER_STREAM: &str = "provider.stream";
    pub const PROVIDER_STREAM_DELTA: &str = "provider.stream_delta";
    pub const SESSION_NEW: &str = "session.new";
    pub const SESSION_RESUME: &str = "session.resume";
    pub const SESSION_FORK: &str = "session.fork";
    pub const SESSION_LIST: &str = "session.list";
    pub const SESSION_SEARCH_SESSIONS: &str = "session.search_sessions";
    pub const SESSION_SEARCH_EVENTS: &str = "session.search_events";
    pub const SESSION_READ_EVENT: &str = "session.read_event";
    pub const SESSION_TRACE_SESSION: &str = "session.trace_session";
    pub const SESSION_TRACE_EVENT: &str = "session.trace_event";
    pub const SESSION_TRANSITION: &str = "session.transition";
    pub const SESSION_RENAME: &str = "session.rename";
    pub const SESSION_LABEL: &str = "session.label";
    pub const SESSION_ARCHIVE: &str = "session.archive";
    pub const SESSION_UNARCHIVE: &str = "session.unarchive";
    pub const SESSION_DELETE: &str = "session.delete";
    pub const SESSION_REWIND: &str = "session.rewind";
    pub const PROMPT: &str = "prompt";
    pub const PROMPT_TRY: &str = "prompt.try";
    pub const STEER: &str = "steer";
    pub const FOLLOW_UP: &str = "follow_up";
    pub const ABORT: &str = "abort";
    pub const OPTIONS_GET: &str = "options.get";
    pub const OPTIONS_SET: &str = "options.set";
    pub const CONFIG_DESCRIBE: &str = "config.describe";
    pub const COMMAND_RUN: &str = "command.run";
    pub const STATE_GET: &str = "state.get";
    pub const STATE_SNAPSHOT: &str = "state.snapshot";
    pub const STATE_COMPARE_EXCHANGE: &str = "state.compare_exchange";
    pub const COMPACT: &str = "compact";
    pub const SHUTDOWN: &str = "shutdown";
    pub const EVENTS_LIST: &str = "events.list";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const SANDBOX_START: &str = "sandbox.start";
    pub const SANDBOX_WAIT: &str = "sandbox.wait";
    pub const SANDBOX_RESET: &str = "sandbox.reset";
    pub const SANDBOX_LIST: &str = "sandbox.list";
    pub const SANDBOX_STATUS: &str = "sandbox.status";
    pub const SANDBOX_RUN: &str = "sandbox.run";
    pub const SANDBOX_CATALOG: &str = "sandbox.catalog";
    pub const SANDBOX_CANCEL: &str = "sandbox.cancel";
    pub const TOOLS_REGISTER: &str = "tools.register";
    pub const TOOLS_UNREGISTER: &str = "tools.unregister";
    pub const HOOKS_SUBSCRIBE: &str = "hooks.subscribe";
    pub const HOOKS_UNSUBSCRIBE: &str = "hooks.unsubscribe";
    /// host → mare (the cordis tree): the inner value of a remote waterfall step
    pub const HOOKS_NEXT: &str = "hooks.next";
    /// mare → host notification (the cordis tree): an `emit` event a remote hook listens to
    pub const HOOK_NOTIFY: &str = "hook.notify";
    /// read the conversation of the current session (pi `get_messages`)
    pub const SESSION_MESSAGES: &str = "session.messages";
    /// raw session entries (tree: id/parent) and the current leaf (pi `get_entries`/`get_tree`)
    pub const SESSION_ENTRIES: &str = "session.entries";
    /// write a session-owned custom record (optionally with durable sync)
    pub const SESSION_RECORD: &str = "session.record";
    /// read custom records of a given kind for the expected session owner
    pub const SESSION_RECORDS: &str = "session.records";
    /// available models and the current one (pi `get_available_models`)
    pub const MODELS_LIST: &str = "models.list";
    /// declared packages' status, manifests, and resource directories
    pub const PACKAGES_STATUS: &str = "packages.status";
    /// install missing declared git packages (`sync` / `sync_only`)
    pub const PACKAGES_INSTALL: &str = "packages.install";
    /// update declared git packages (`upgrade`)
    pub const PACKAGES_UPDATE: &str = "packages.update";
    /// remove disabled or undeclared package checkouts (`clean`)
    pub const PACKAGES_REMOVE: &str = "packages.remove";
    /// query installed package roots or resource subdirectories (`skills|prompts|themes|types`)
    pub const PACKAGES_DIRS: &str = "packages.dirs";
    /// list registered extension CLI flags and their resolved values
    pub const FLAGS_LIST: &str = "flags.list";
    /// read a registered extension CLI flag value
    pub const FLAGS_GET: &str = "flags.get";
    pub const WEB_PROVIDERS: &str = "web.providers";
    pub const WEB_SEARCH: &str = "web.search";
    pub const WEB_FETCH: &str = "web.fetch";
    pub const WEB_SELECTION: &str = "web.selection";
    pub const WEB_REGISTER: &str = "web.register";
    pub const WEB_UNREGISTER: &str = "web.unregister";
    pub const WEB_CALL: &str = "web.call";
    /// register a custom message type with optional validation/render callbacks
    pub const MESSAGE_REGISTER_TYPE: &str = "message.register_type";
    /// append a custom message that enters model context (pi `sendMessage`)
    pub const MESSAGE_APPEND: &str = "message.append";
    /// list registered custom message types
    pub const MESSAGE_TYPES: &str = "message.types";
    /// register a host renderer for a display-only custom entry kind
    pub const ENTRY_RENDERER: &str = "entry.renderer";
    /// register a host Markdown transformer for selected UI surfaces
    pub const MARKDOWN_REGISTER_TRANSFORM: &str = "markdown.register_transform";
    /// run registered Markdown transformers on text for a given UI surface
    pub const MARKDOWN_TRANSFORM: &str = "markdown.transform";
    /// peer socket (SPEC §5.11): who this session is
    pub const PEER_CLIENT_LIST: &str = "peer.client_list";
    pub const PEER_CLIENT_CONNECT: &str = "peer.client_connect";
    pub const PEER_CLIENT_INFO: &str = "peer.client_info";
    pub const PEER_CLIENT_STATUS: &str = "peer.client_status";
    pub const PEER_CLIENT_SEND: &str = "peer.client_send";
    pub const PEER_CLIENT_WAIT_MESSAGE: &str = "peer.client_wait_message";
    pub const PEER_CLIENT_WAIT_IDLE: &str = "peer.client_wait_idle";
    pub const PEER_CLIENT_CLOSE: &str = "peer.client_close";
    pub const PEER_INFO: &str = "peer.info";
    /// peer socket: the unified status (SPEC §5.10), read-only
    pub const OUTPUT_BACKENDS: &str = "output.backends";
    pub const OUTPUT_SPILL: &str = "output.spill";
    pub const OUTPUT_SPILL_BYTES: &str = "output.spillBytes";
    pub const OUTPUT_READ_BYTES: &str = "output.readBytes";
    pub const OUTPUT_READ: &str = "output.read";
    pub const OUTPUT_RELEASE: &str = "output.release";
    /// peer socket: the only entry point for messages from other sessions
    pub const PEER_MESSAGE: &str = "peer.message";
    /// peer socket: one `peer.idle` notification the next time this session goes idle (or exits)
    pub const PEER_IDLE_SUBSCRIBE: &str = "peer.idle_subscribe";
    pub const PEER_IDLE_UNSUBSCRIBE: &str = "peer.idle_unsubscribe";
    pub const PEER_NOTIFY_WHEN_IDLE: &str = "peer.notify_when_idle";
    pub const TERMINAL_OPEN: &str = "terminal.open";
    pub const TERMINAL_SEND: &str = "terminal.send";
    pub const TERMINAL_READ: &str = "terminal.read";
    pub const TERMINAL_SIGNAL: &str = "terminal.signal";
    pub const TERMINAL_RESIZE: &str = "terminal.resize";
    pub const TERMINAL_CLOSE: &str = "terminal.close";
    pub const TERMINAL_LIST: &str = "terminal.list";
    /// policy-constrained filesystem operations
    pub const FS_READ: &str = "fs.read";
    pub const FS_WRITE: &str = "fs.write";
    pub const FS_LIST: &str = "fs.list";
    pub const FS_STAT: &str = "fs.stat";
    pub const FS_WATCH: &str = "fs.watch";
    pub const FS_UNWATCH: &str = "fs.unwatch";
    /// policy-constrained process operations
    pub const PROCESS_SPAWN: &str = "process.spawn";
    pub const PROCESS_WRITE: &str = "process.write";
    pub const PROCESS_KILL: &str = "process.kill";
    pub const PROCESS_RESIZE: &str = "process.resize";
    /// subagent lifecycle and control
    pub const AGENT_SPAWN: &str = "agent.spawn";
    pub const AGENT_LIST: &str = "agent.list";
    pub const AGENT_GET: &str = "agent.get";
    pub const AGENT_WAIT: &str = "agent.wait";
    pub const AGENT_STEER: &str = "agent.steer";
    pub const AGENT_CANCEL: &str = "agent.cancel";
    pub const UI_SELECT_HIGHLIGHT: &str = "ui.select.highlight";

    /// host → mare notifications
    pub const TOOL_UPDATE: &str = "tool.update";
    pub const MARKDOWN_PRESENT: &str = "ui.markdown.present";
    pub const MARKDOWN_SNAPSHOT: &str = "ui.markdown.snapshot";
    pub const MARKDOWN_CANCEL: &str = "ui.markdown.cancel";
    pub const MARKDOWN_RELEASE: &str = "ui.markdown.release";
    pub const MARKDOWN_PRESENTERS: &str = "ui.markdown.presenters";
    pub const MARKDOWN_CHANGED: &str = "ui.markdown.changed";

    /// mare → host notifications
    pub const EVENT: &str = "event";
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
    /// the unified agent state changed (sent to every connection, unaffected by events.subscribe)
    pub const STATUS_CHANGED: &str = "status/changed";
    /// peer socket: the session went idle (or exited) after `peer.notify_when_idle`
    pub const PEER_IDLE: &str = "peer.idle";
    /// peer socket: the receiving user's decision on a held `peer.message`
    /// peer socket: the receiving user's decision on a held `peer.message`
    pub const PEER_MESSAGE_STATUS: &str = "peer.message_status";
    /// watched filesystem target changed (policy-filtered)
    pub const FS_CHANGED: &str = "fs/changed";
    /// spawned process stdout/stderr/pty delta
    pub const PROCESS_OUTPUT_DELTA: &str = "process/outputDelta";
    /// spawned process exited
    pub const PROCESS_EXITED: &str = "process/exited";

    /// mare → host requests (callbacks)
    pub const TOOL_CALL: &str = "tool.call";
    pub const HOOK_CALL: &str = "hook.call";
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
    /// validate a custom message registered via `message.register_type`
    pub const MESSAGE_VALIDATE: &str = "message.validate";
    /// render a custom message registered via `message.register_type`
    pub const MESSAGE_RENDER: &str = "message.render";
    /// render a custom session entry registered via `entry.renderer`
    pub const ENTRY_RENDER: &str = "entry.render";
    /// invoke a Markdown transformer registered via `markdown.register_transform`
    pub const MARKDOWN_TRANSFORM_CALL: &str = "markdown.transform_call";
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
    /// Timeout for callbacks into the host (default 30000).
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
    /// host answers `service.call` for explicitly registered JSON service providers
    #[serde(default)]
    pub services: bool,
    /// host answers `command.call` for commands it registers
    #[serde(default)]
    pub commands: bool,
    /// host answers `provider.stream` for providers it registers
    #[serde(default)]
    pub providers: bool,
    /// host answers `tool.call` for tools it registers
    #[serde(default)]
    pub tools: bool,
    /// host answers `hook.call` for hooks it subscribes
    #[serde(default)]
    pub hooks: bool,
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
    /// host answers `web.call` for web search/fetch backends it registers
    #[serde(default)]
    pub web: bool,
    /// host answers `message.validate` and `message.render` for custom message types it registers
    #[serde(default)]
    pub messages: bool,
    /// host answers `entry.render` and `markdown.transform_call` for renderers/transforms it registers
    #[serde(default)]
    pub renderers: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub server: ServerInfo,
    pub capabilities: ServerCapabilities,
    /// The session this process opened at start, if any: session-scoped contract methods take
    /// it as `session_id` (there is no implicit current session on the wire).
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
// sessions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewParams {}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionResumeParams {
    /// session file path, or a session id (prefix)
    pub session: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkParams {
    /// fork the path before this entry id (default: copy the whole current path)
    #[serde(default)]
    pub before_entry: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionListParams {
    /// every project instead of the current working directory
    #[serde(default)]
    pub all: bool,
    /// archived sessions instead of active ones
    #[serde(default)]
    pub archived: bool,
    /// maximum number of sessions to return
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Session description (`session.new` / `resume` / `fork` results, `session.list` items carry
/// whatever the session index records).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRenameParams {
    pub name: String,
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionLabelParams {
    pub label: String,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionLabelResult {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub generation: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub leaf: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionArchiveParams {
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionArchiveResult {
    #[serde(default)]
    pub archived_id: Option<String>,
    #[serde(default)]
    pub archived_path: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub generation: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionUnarchiveParams {
    pub session: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionUnarchiveResult {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    pub archived: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteParams {
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionDeleteResult {
    #[serde(default)]
    pub deleted_id: Option<String>,
    #[serde(default)]
    pub deleted_path: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub generation: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRewindParams {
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
// options / commands / state / compaction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandRunParams {
    /// e.g. `/compact focus on the parser`
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandRunResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CompactParams {
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Interrupt the active turn and cancel any pending `tool.call`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AbortParams {
    /// Idempotency key: a repeated `abort` with the same `requestId` in the same session
    /// returns the original cancelled inputs without cancelling a newer turn or clearing
    /// newer queue entries; the same id with different content is `REQUEST_ID_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OkResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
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
    /// also send one `peer.idle` notification on this connection the next time the receiver goes idle
    #[serde(default)]
    pub notify_when_idle: bool,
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

/// `peer.idle` notification (mare → peer).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerIdleParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub pid: u32,
    #[serde(default)]
    pub name: Option<String>,
    /// "idle" | "exited"
    pub state: String,
}

// ---------------------------------------------------------------------------
// events
// ---------------------------------------------------------------------------

/// `events.subscribe`: event-name patterns (`agent/*`, `agent/tool-end`). Default: everything.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventsSubscribeParams {
    #[serde(default)]
    pub include: Option<Vec<String>>,
    #[serde(default)]
    pub exclude: Option<Vec<String>>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HookMode {
    /// notification: the result is ignored
    Emit,
    /// first non-null result wins (e.g. `tool/before` → `{"block": "reason"}`)
    #[default]
    Bail,
    /// the result replaces the value (e.g. `request/build`, `context/transform`)
    Waterfall,
    /// security vote (SPEC §3.6): every listener votes, deny > ask > allow; `{"decision":
    /// "allow"|"ask"|"deny", "reason": …}` (or `{"block": reason}`). A host that times out,
    /// disconnects or answers invalidly votes deny. Used by `tool/before` and `tool/approval`.
    Policy,
    /// the cordis tree (SPEC 5.8.3): every listener runs, the dispatch waits for all; the answer is
    /// this listener's result
    Parallel,
    /// the cordis tree: listeners in turn, the first non-empty answer ends the dispatch
    Serial,
}

/// Atomically subscribe to remote hook events (requires `capabilities.hooks=true`; cleaned up on disconnect). On the cordis tree `priority` does not order listeners; use `prepend` to run before earlier listeners.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksSubscribeParams {
    pub hooks: Vec<HookSpec>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksSubscribeResult {
    pub ok: bool,
    pub ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksUnsubscribeParams {
    pub ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksUnsubscribeResult {
    pub ok: bool,
    pub removed: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookSpec {
    /// kernel event or decision point, e.g. `tool/before`, `request/build`, `status/changed`
    pub event: String,
    // HookMode also describes callbacks; synchronous bail is not remotely subscribable.
    #[schemars(with = "String", extend("enum" = ["emit", "parallel", "serial", "waterfall", "policy"]))]
    pub mode: HookMode,
    /// listeners with higher priority run first (the Rust engine; the cordis tree has none)
    #[serde(default)]
    pub priority: i64,
    /// the cordis tree (SPEC 5.8.3): run before the listeners registered earlier
    #[serde(default)]
    pub prepend: bool,
}

/// `hook.call` (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookCallParams {
    pub event: String,
    pub mode: HookMode,
    /// the event arguments (for waterfall: the current value first)
    pub args: Vec<Value>,
    /// the cordis tree: the hook's id (from `hooks.subscribe`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<String>,
    /// the cordis tree, an asynchronous waterfall: a one-time id for `hooks.next` (a rewrite point,
    /// `tool/rewrite`, refuses `hooks.next`: answer `{ next: true }` or `{ value: call }`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_id: Option<String>,
}

/// `hooks.next` (host → mare, the cordis tree): run the inner part of a remote waterfall step
/// once and return its value; the host then answers its `hook.call` with `{ value }`. Not for a
/// rewrite point (`tool/rewrite`): it has no inner value, and the call is refused.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HooksNextParams {
    pub next_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksNextResult {
    #[serde(default)]
    pub value: Option<Value>,
}

/// `hook.call` result: a waterfall uses `{"next":true}` to continue or `{"value":...}` to
/// short-circuit. An empty result is invalid. For `tool/rewrite`, the value is the call object
/// containing `arguments`. For policy, an absent value is an abstention.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookCallResult {
    #[serde(default)]
    pub value: Option<Value>,
    /// the cordis tree, an asynchronous waterfall: pass on (or, after `hooks.next`, keep its value)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<bool>,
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
    pub title_right: Option<String>,
    /// Explanatory lines shown above the options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<String>,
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
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    /// Visible and searchable, but a conforming UI must not select this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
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
    pub preview: Option<String>,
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
    pub id: String,
    pub slot: String,
    #[serde(default)]
    pub order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiStatusParams {
    pub id: String,
    pub align: String,
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub keep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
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
    pub preview: Option<String>,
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
pub struct SessionMessagesResult {
    /// the model-visible conversation (messages after the latest compaction)
    pub messages: Vec<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntriesResult {
    /// every entry of the session file in order (tree: `id` / `parent`)
    pub entries: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelsListResult {
    /// `{ref, name?, provider, context_window?, ...}` per model
    pub models: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}
