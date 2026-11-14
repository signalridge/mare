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
//! * mare → host notifications: `event` ([`EventParams`], identical to `mare -p --json` lines)
//!   `ui.notify` and `status/changed` ([`StatusParams`], the unified agent state, SPEC §5.10)
//! * mare → host requests (callbacks): `tool.call`, `hook.call`, `approval.request`,
//!   `ui.select`, `ui.input`, `ui.confirm` — only sent when the host declared the capability in
//!   `initialize`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Typed built-in event payloads.
pub mod events;
/// The headless `--json` event stream (public event whitelist and line types).
pub mod headless;
mod output;
pub use output::*;

/// Current protocol version (`major.minor`).
pub const PROTOCOL_VERSION: &str = "2.0";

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
/// result/error).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Standard JSON-RPC error codes (+ mare-specific ones in the -32000 range).
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// the agent is busy and the request can't be queued
    pub const BUSY: i64 = -32001;
    /// unsupported protocol major version
    pub const UNSUPPORTED_VERSION: i64 = -32002;
    /// `prompt` reused a `requestId` with different content
    pub const REQUEST_ID_CONFLICT: i64 = -32003;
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
        Self {
            jsonrpc: JSONRPC.into(),
            id,
            method: None,
            params: None,
            result: None,
            error: Some(RpcError { code, message: message.into(), data: None }),
        }
    }
}

/// Method names (host → mare requests).
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const SESSION_NEW: &str = "session.new";
    pub const SESSION_RESUME: &str = "session.resume";
    pub const SESSION_FORK: &str = "session.fork";
    pub const SESSION_LIST: &str = "session.list";
    pub const PROMPT: &str = "prompt";
    pub const STEER: &str = "steer";
    pub const FOLLOW_UP: &str = "follow_up";
    pub const ABORT: &str = "abort";
    pub const OPTIONS_GET: &str = "options.get";
    pub const OPTIONS_SET: &str = "options.set";
    pub const COMMAND_RUN: &str = "command.run";
    pub const STATE_GET: &str = "state.get";
    pub const COMPACT: &str = "compact";
    pub const SHUTDOWN: &str = "shutdown";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const TOOLS_REGISTER: &str = "tools.register";
    pub const HOOKS_SUBSCRIBE: &str = "hooks.subscribe";
    /// read the conversation of the current session (pi `get_messages`)
    pub const SESSION_MESSAGES: &str = "session.messages";
    /// raw session entries (tree: id/parent) and the current leaf (pi `get_entries`/`get_tree`)
    pub const SESSION_ENTRIES: &str = "session.entries";
    /// available models and the current one (pi `get_available_models`)
    pub const MODELS_LIST: &str = "models.list";
    /// peer socket (SPEC §5.11): who this session is
    pub const PEER_INFO: &str = "peer.info";
    /// peer socket: the unified status (SPEC §5.10), read-only
    pub const OUTPUT_BACKENDS: &str = "output.backends";
    pub const OUTPUT_SPILL: &str = "output.spill";
    pub const OUTPUT_SPILL_BYTES: &str = "output.spillBytes";
    pub const OUTPUT_READ_BYTES: &str = "output.readBytes";
    pub const OUTPUT_READ: &str = "output.read";
    pub const OUTPUT_RELEASE: &str = "output.release";
    pub const STATUS_GET: &str = "status.get";
    /// peer socket: the only entry point for messages from other sessions
    pub const PEER_MESSAGE: &str = "peer.message";
    /// peer socket: one `peer.idle` notification the next time this session goes idle (or exits)
    pub const PEER_NOTIFY_WHEN_IDLE: &str = "peer.notify_when_idle";

    /// mare → host notifications
    pub const EVENT: &str = "event";
    pub const STREAM_FAILED: &str = "stream.failed";
    pub const UI_NOTIFY: &str = "ui.notify";
    /// the unified agent state changed (sent to every connection, unaffected by events.subscribe)
    pub const STATUS_CHANGED: &str = "status/changed";
    /// peer socket: the session went idle (or exited) after `peer.notify_when_idle`
    pub const PEER_IDLE: &str = "peer.idle";
    /// peer socket: the receiving user's decision on a held `peer.message`
    pub const PEER_MESSAGE_STATUS: &str = "peer.message_status";

    /// mare → host requests (callbacks)
    pub const TOOL_CALL: &str = "tool.call";
    pub const HOOK_CALL: &str = "hook.call";
    /// typed approval request (Codex `item/*/requestApproval`, dsh `approval/request`)
    pub const APPROVAL_REQUEST: &str = "approval.request";
    /// Server cancels a previously issued callback by its JSON-RPC request ID.
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
    pub const UI_SELECT: &str = "ui.select";
    pub const UI_INPUT: &str = "ui.input";
    pub const UI_CONFIRM: &str = "ui.confirm";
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
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub server: ServerInfo,
    pub capabilities: ServerCapabilities,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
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
}

/// Session description (`session.new` / `resume` / `fork` results, `session.list` items carry
/// whatever the session index records).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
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
    /// respond only when the run finished (result in `PromptResult.result`); otherwise respond
    /// immediately and follow progress through `event` notifications
    #[serde(default)]
    pub wait: bool,
    /// Idempotency key: a repeated `prompt` with the same `requestId` in the same session returns
    /// the original `turnId` instead of starting another turn; the same id with different
    /// content is an error (`REQUEST_ID_CONFLICT`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// A file (text is inlined into the prompt) or an image (path or base64 data).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    #[serde(default)]
    pub path: Option<String>,
    /// base64 image data (with `mime`)
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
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
    /// with `wait`: `{text, messages, usage, error?}` of the finished run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// id of the run this prompt started (events of that run carry the same `turnId`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TextParams {
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EmptyParams {}

// ---------------------------------------------------------------------------
// options / commands / state / compaction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OptionsGetParams {
    /// option names (default: all)
    #[serde(default)]
    pub keys: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OptionsSetParams {
    /// name → value (e.g. `{"model": "openai/gpt-6.1-terra", "effort": "high"}`)
    pub values: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandRunParams {
    /// e.g. `/compact focus on the parser`
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CompactParams {
    #[serde(default)]
    pub instructions: Option<String>,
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
}

/// `peer.idle` notification (mare → peer).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerIdleParams {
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

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct EventParams {
    /// kernel event name, e.g. `agent/start`, `agent/stream`, `agent/tool-end`, `agent/end`
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub data: Value,
    /// session the event belongs to
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "sessionId")]
    pub session_id: Option<String>,
    /// run (prompt) the event belongs to — matches `PromptResult.turnId`
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "turnId")]
    pub turn_id: Option<String>,
    /// per-connection sequence number, strictly increasing
    #[serde(default)]
    pub seq: u64,
}

// ---------------------------------------------------------------------------
// host tools / hooks
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRegisterParams {
    pub tools: Vec<ToolSpec>,
}

/// A tool implemented by the host; equal to built-in tools (same truncation, timeout, display).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments
    #[serde(default)]
    pub parameters: Value,
    /// no side effects: may run in parallel with other read-only calls
    #[serde(default)]
    pub readonly: bool,
    /// one line for the system prompt's tool list
    #[serde(default)]
    pub snippet: Option<String>,
}

/// `tool.call` (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallParams {
    pub name: String,
    pub call_id: String,
    #[serde(default)]
    pub arguments: Value,
}

/// `tool.call` result (host → mare)
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    /// text, or content blocks (`[{"type": "text", "text": ...}]`)
    pub content: ToolResultContent,
    #[serde(default)]
    pub is_error: bool,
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
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HooksSubscribeParams {
    pub hooks: Vec<HookSpec>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookSpec {
    /// kernel event, e.g. `tool/before`, `request/build`, `agent/turn-stopping`
    pub event: String,
    #[serde(default)]
    pub mode: HookMode,
    /// listeners with higher priority run first
    #[serde(default)]
    pub priority: i64,
}

/// `hook.call` (mare → host)
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookCallParams {
    pub event: String,
    pub mode: HookMode,
    /// the event arguments (for waterfall: the current value first)
    pub args: Vec<Value>,
}

/// `hook.call` result: `null`/absent `value` = don't intervene
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookCallResult {
    #[serde(default)]
    pub value: Option<Value>,
}

// ---------------------------------------------------------------------------
// UI callbacks
// ---------------------------------------------------------------------------

/// Cancels an outstanding mare-to-host request. Late replies to this ID are ignored.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct CancelRequestParams {
    pub id: RequestId,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectParams {
    #[serde(default)]
    pub title: String,
    /// Explanatory lines shown above the options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<String>,
    pub items: Vec<UiSelectItem>,
    /// 0-based preselected index
    #[serde(default)]
    pub selected: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectItem {
    pub label: String,
    #[serde(default)]
    pub detail: Option<String>,
    /// Visible and searchable, but a conforming UI must not select this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

/// 0-based index, or null when cancelled
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiSelectResult {
    #[serde(default)]
    pub index: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiInputParams {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub placeholder: String,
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

fn s<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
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

/// A discriminator-bound schema: extensions stay open but cannot match an invalid built-in.
fn event_line_schema(headless: bool) -> Value {
    let mut builtin = s::<events::BuiltinEvent>();
    let mut variants = builtin.get_mut("oneOf").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
    let mut excluded: Vec<&str> = headless::PUBLIC_EVENTS.to_vec();
    if headless {
        excluded.extend(["session", "turn.failed", "settled", "lagged"]);
        for (name, data) in [
            ("session", s::<headless::SessionRecord>()),
            ("turn.failed", s::<headless::TurnFailed>()),
            ("lagged", s::<headless::Lagged>()),
            ("settled", s::<headless::Settled>()),
        ] {
            variants.push(serde_json::json!({"type":"object", "properties":{"type":{"const":name}, "data":data}, "required":["type","data"]}));
        }
    }
    variants.push(serde_json::json!({"type":"object", "properties":{"type":{"type":"string", "not":{"enum":excluded}}, "data":{}}, "required":["type","data"]}));
    builtin["oneOf"] = Value::Array(variants);
    builtin
}

fn rpc_event_schema() -> Value {
    let mut line = event_line_schema(false);
    let variants = line.as_object_mut().and_then(|o| o.remove("oneOf")).unwrap_or(Value::Null);
    let mut base = s::<EventParams>();
    base["allOf"] = serde_json::json!([{ "oneOf": variants }]);
    if let Some(defs) = line.as_object_mut().and_then(|o| o.remove("$defs")) {
        base["$defs"] = defs;
    }
    base
}

/// The whole protocol as one JSON document: version, host→mare methods (params/result),
/// mare→host notifications and callbacks. Printed by `mare rpc schema`.
pub fn schema() -> Value {
    use methods::*;
    let m = |params: Value, result: Value| serde_json::json!({ "params": params, "result": result });
    let mut catalog = serde_json::json!({
        "$comment": "mare RPC protocol — JSON-RPC 2.0, one message per line on stdin/stdout (mare --rpc)",
        "protocolVersion": PROTOCOL_VERSION,
        "envelope": s::<Message>(),
        "methods": {
            INITIALIZE: m(s::<InitializeParams>(), s::<InitializeResult>()),
            SESSION_NEW: m(s::<SessionNewParams>(), s::<SessionInfo>()),
            SESSION_RESUME: m(s::<SessionResumeParams>(), s::<SessionInfo>()),
            SESSION_FORK: m(s::<SessionForkParams>(), s::<SessionInfo>()),
            SESSION_LIST: m(s::<SessionListParams>(), serde_json::json!({ "type": "array", "items": { "type": "object" } })),
            PROMPT: m(s::<PromptParams>(), s::<PromptResult>()),
            STEER: m(s::<TextParams>(), s::<OkResult>()),
            FOLLOW_UP: m(s::<TextParams>(), s::<OkResult>()),
            ABORT: m(s::<EmptyParams>(), s::<AbortResult>()),
            OPTIONS_GET: m(s::<OptionsGetParams>(), serde_json::json!({ "type": "object" })),
            OPTIONS_SET: m(s::<OptionsSetParams>(), s::<OkResult>()),
            COMMAND_RUN: m(s::<CommandRunParams>(), s::<OkResult>()),
            STATE_GET: m(s::<EmptyParams>(), serde_json::json!({ "type": "object" })),
            COMPACT: m(s::<CompactParams>(), s::<OkResult>()),
            SHUTDOWN: m(s::<EmptyParams>(), s::<OkResult>()),
            EVENTS_SUBSCRIBE: m(s::<EventsSubscribeParams>(), s::<OkResult>()),
            TOOLS_REGISTER: m(s::<ToolsRegisterParams>(), s::<OkResult>()),
            HOOKS_SUBSCRIBE: m(s::<HooksSubscribeParams>(), s::<OkResult>()),
            SESSION_MESSAGES: m(s::<EmptyParams>(), s::<SessionMessagesResult>()),
            SESSION_ENTRIES: m(s::<EmptyParams>(), s::<SessionEntriesResult>()),
            MODELS_LIST: m(s::<EmptyParams>(), s::<ModelsListResult>()),
            PEER_INFO: m(s::<EmptyParams>(), s::<PeerInfo>()),
            OUTPUT_BACKENDS: m(s::<EmptyParams>(), s::<Vec<OutputBackendInfo>>()),
            OUTPUT_SPILL: m(s::<OutputSpillParams>(), s::<OutputSpillResult>()),
            OUTPUT_SPILL_BYTES: m(s::<OutputSpillBytesParams>(), s::<OutputSpillResult>()),
            OUTPUT_READ_BYTES: m(s::<OutputReadBytesParams>(), s::<OutputReadBytesResult>()),
            OUTPUT_READ: m(s::<OutputReadParams>(), s::<OutputReadResult>()),
            OUTPUT_RELEASE: m(s::<OutputReleaseParams>(), s::<OkResult>()),
            STATUS_GET: m(s::<EmptyParams>(), s::<StatusParams>()),
            PEER_MESSAGE: m(s::<PeerMessageParams>(), s::<PeerMessageResult>()),
            PEER_NOTIFY_WHEN_IDLE: m(s::<EmptyParams>(), s::<OkResult>()),
        },
        "notifications": {
            CANCEL_REQUEST: s::<CancelRequestParams>(),
            EVENT: rpc_event_schema(),
            STREAM_FAILED: s::<StreamFailedParams>(),
            UI_NOTIFY: s::<UiNotifyParams>(),
            STATUS_CHANGED: s::<StatusParams>(),
            PEER_IDLE: s::<PeerIdleParams>(),
            PEER_MESSAGE_STATUS: s::<PeerMessageStatus>(),
        },
        "callbacks": {
            TOOL_CALL: m(s::<ToolCallParams>(), s::<ToolCallResult>()),
            HOOK_CALL: m(s::<HookCallParams>(), s::<HookCallResult>()),
            APPROVAL_REQUEST: m(s::<ApprovalRequestParams>(), s::<ApprovalRequestResult>()),
            UI_SELECT: m(s::<UiSelectParams>(), s::<UiSelectResult>()),
            UI_INPUT: m(s::<UiInputParams>(), s::<UiInputResult>()),
            UI_CONFIRM: m(s::<UiConfirmParams>(), s::<UiConfirmResult>()),
        },
        "headless": {
            "$comment": "mare --json: first line session, public events, turn.failed on failure, settled last",
            "line": event_line_schema(true),
            "builtinEvent": s::<events::BuiltinEvent>(),
            "session": s::<headless::SessionRecord>(),
            "turnFailed": s::<headless::TurnFailed>(),
            "lagged": s::<headless::Lagged>(),
            "settled": s::<headless::Settled>(),
            "publicEvents": headless::PUBLIC_EVENTS,
        },
        "errors": {
            "parseError": codes::PARSE_ERROR,
            "invalidRequest": codes::INVALID_REQUEST,
            "methodNotFound": codes::METHOD_NOT_FOUND,
            "invalidParams": codes::INVALID_PARAMS,
            "internalError": codes::INTERNAL_ERROR,
            "busy": codes::BUSY,
            "unsupportedVersion": codes::UNSUPPORTED_VERSION,
            "requestIdConflict": codes::REQUEST_ID_CONFLICT,
        },
    });
    catalog_references(&mut catalog, "", "");
    catalog
}

// Schemars emits document-relative references. Each generated document is embedded in our
// catalog, so retain its original resource root while making those references catalog-relative.
fn catalog_references(value: &mut Value, path: &str, schema_path: &str) {
    match value {
        Value::Object(object) => {
            let schema_path = if object.get("$schema").is_some_and(Value::is_string) { path } else { schema_path };
            if let Some(Value::String(reference)) = object.get_mut("$ref")
                && let Some(suffix) = reference.strip_prefix("#/$defs/")
            {
                *reference = format!("#{schema_path}/$defs/{suffix}");
            }
            for (key, child) in object {
                // These keywords contain instance data, not schemas.
                if matches!(key.as_str(), "default" | "examples" | "const" | "enum") {
                    continue;
                }
                let escaped = key.replace('~', "~0").replace('/', "~1");
                catalog_references(child, &format!("{path}/{escaped}"), schema_path);
            }
        }
        Value::Array(array) => {
            for (index, child) in array.iter_mut().enumerate() {
                catalog_references(child, &format!("{path}/{index}"), schema_path);
            }
        }
        _ => {}
    }
}

/// Pretty-printed schema text (stable key order via serde_json's BTreeMap-backed maps).
pub fn schema_text() -> String {
    let mut s = serde_json::to_string_pretty(&schema()).unwrap_or_default();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_catalog_local_references_resolve() {
        fn check(node: &Value, catalog: &Value, count: &mut usize) {
            match node {
                Value::Object(object) => {
                    if let Some(Value::String(reference)) = object.get("$ref") {
                        let pointer = reference.strip_prefix('#').expect("expected a local reference");
                        assert!(catalog.pointer(pointer).is_some(), "unresolved schema reference {reference}");
                        *count += 1;
                    }
                    for child in object.values() {
                        check(child, catalog, count);
                    }
                }
                Value::Array(array) => {
                    for child in array {
                        check(child, catalog, count);
                    }
                }
                _ => {}
            }
        }
        let catalog = schema();
        let mut count = 0;
        check(&catalog, &catalog, &mut count);
        assert!(count > 0);
    }

    #[test]
    fn schema_catalog_references_escape_paths_and_preserve_instance_data() {
        let mut catalog = serde_json::json!({"a/b~c": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "properties": {"value": {"$ref": "#/$defs/Foo"}},
            "$defs": {"Foo": {"type": "string"}},
            "default": {"$schema": "custom", "$ref": "#/$defs/instance"}
        }});
        catalog_references(&mut catalog, "", "");
        assert_eq!(catalog["a/b~c"]["properties"]["value"]["$ref"], "#/a~1b~0c/$defs/Foo");
        assert_eq!(catalog["a/b~c"]["default"]["$ref"], "#/$defs/instance");
        assert!(catalog.pointer("/a~1b~0c/$defs/Foo").is_some());
    }

    /// Snapshot: the protocol must not change silently. After an intentional change, update the
    /// protocol version as required and run `UPDATE_SCHEMA=1 cargo test -p mare-protocol`.
    #[test]
    fn schema_snapshot() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schema.json");
        let now = schema_text();
        if std::env::var_os("UPDATE_SCHEMA").is_some() {
            std::fs::write(&path, &now).unwrap();
        }
        // compare values, not text: key order depends on serde_json's `preserve_order`, which
        // feature unification may switch on in workspace builds
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_default()).unwrap_or_default();
        assert!(snap == schema(), "protocol schema changed — review, bump PROTOCOL_VERSION, then UPDATE_SCHEMA=1");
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
    fn envelopes_roundtrip() {
        let line = r#"{"jsonrpc":"2.0","id":7,"method":"prompt","params":{"text":"hi"}}"#;
        let m: Message = serde_json::from_str(line).unwrap();
        assert_eq!(m.id, Some(RequestId::Number(7)));
        let p: PromptParams = serde_json::from_value(m.params.unwrap()).unwrap();
        assert_eq!(p.text, "hi");
        assert!(compatible("2.0") && compatible("2.1") && !compatible("1.6"));
    }

    #[test]
    fn protocol_version_requires_strict_major_minor() {
        assert_eq!(parse_version("2.0"), Some((2, 0)));
        assert_eq!(parse_version("2.12"), Some((2, 12)));
        assert!(compatible("2.0"));
        assert!(compatible("2.5"));
        for bad in [
            "1.7",
            "3.0",
            "2",
            "2.",
            ".0",
            "2.invalid",
            "2.0.1",
            "",
            " ",
            " 2.0",
            "2.0 ",
            "2. 0",
            "+2.0",
            "-2.0",
            "2.-1",
            "999999999999999999999999.0",
        ] {
            assert!(!compatible(bad), "unexpectedly accepted {bad:?}");
        }
    }
    #[test]
    fn partial_permission_answers_are_typed_and_explicit_null_is_not_full_approval() {
        let full: ApprovalRequestResult = serde_json::from_value(serde_json::json!({"decision":"allow"})).unwrap();
        assert!(full.permissions.is_none());
        let empty: ApprovalRequestResult =
            serde_json::from_value(serde_json::json!({"decision":"allow", "permissions":{}, "scope":"turn"})).unwrap();
        assert!(empty.permissions.is_some());
        assert_eq!(empty.scope.unwrap().as_str(), "turn");
        for bad in [
            serde_json::json!({"decision":"allow", "permissions":null}),
            serde_json::json!({"decision":"allow", "scope":null}),
            serde_json::json!({"decision":"allow", "permissions":{"write":"all"}}),
            serde_json::json!({"decision":"allow", "permissions":{"all":true}}),
            serde_json::json!({"decision":"allow", "scope":"forever"}),
            serde_json::json!({"decision":"allow", "permission":{}}),
        ] {
            assert!(serde_json::from_value::<ApprovalRequestResult>(bad.clone()).is_err(), "{bad}");
        }
    }
}
