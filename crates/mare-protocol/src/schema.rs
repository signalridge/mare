//! Protocol JSON Schema catalog generation, snapshot verification, and validation helpers.

use crate::{
    AbortParams, AbortResult, AgentCancelParams, AgentCancelResult, AgentGetParams, AgentInfo, AgentListResult,
    AgentSpawnParams, AgentSteerParams, AgentSteerResult, AgentWaitParams, AgentWaitResult, ApprovalRequestParams,
    ApprovalRequestResult, CancelRequestParams, CommandCallParams, CommandInfo, CommandRegisterParams,
    CommandRegistration, CommandRunParams, CommandRunResult, CommandUnregisterParams, CommandUnregisterResult,
    CompactParams, ConfigDescribeParams, ConfigDescribeResult, EmptyParams, EntryRenderParams, EntryRendererParams,
    EventParams, EventsListResult, EventsSubscribeParams, FlagsGetParams, FlagsGetResult, FlagsListResult,
    FsChangedNotification, FsListParams, FsListResult, FsReadParams, FsReadResult, FsStatParams, FsStatResult,
    FsUnwatchParams, FsUnwatchResult, FsWatchParams, FsWatchResult, FsWriteParams, FsWriteResult, HistoryEvent,
    HistoryEventTrace, HistoryPage, HistoryReadParams, HistorySearchParams, HistorySessionTrace,
    HistoryTraceEventParams, HistoryTraceSessionParams, HookCallParams, HookCallResult, HooksNextParams,
    HooksNextResult, HooksSubscribeParams, HooksSubscribeResult, HooksUnsubscribeParams, HooksUnsubscribeResult,
    InitializeParams, InitializeResult, JobsBackgroundParams, JobsKillParams, JobsKillResult, JobsListParams,
    JobsListResult, JobsReadParams, JobsReadResult, MarkdownIdParams, MarkdownPresentParams, MarkdownPresentation,
    MarkdownPresenter, MarkdownRegisterTransformParams, MarkdownRegisterTransformResult, MarkdownTransformCallParams,
    MarkdownTransformParams, MarkdownTransformResult, McpElicitationParams, McpElicitationResult, McpGetPromptParams,
    McpGetPromptResult, McpListResult, McpPromptsResult, McpReadParams, McpReadResult, McpResourcesResult,
    McpServerActionResult, McpServerFilterParams, McpServerParams, McpServersResult, Message, MessageAppendParams,
    MessageAppendResult, MessageRegisterTypeParams, MessageRenderParams, MessageTypesResult, MessageValidateParams,
    MessageValidateResult, ModelsListResult, OkResult, OptionsGetParams, OptionsSetParams, OutputBackendInfo,
    OutputImageKey, OutputReadBytesParams, OutputReadBytesResult, OutputReadParams, OutputReadResult,
    OutputReleaseParams, OutputSpillBytesParams, OutputSpillParams, OutputSpillResult, PROTOCOL_VERSION,
    PackagesActionParams, PackagesActionResult, PackagesDirsParams, PackagesDirsResult, PackagesStatusParams,
    PackagesStatusResult, PeerIdleParams, PeerInfo, PeerMessageParams, PeerMessageResult, PeerMessageStatus,
    ProcessExitedNotification, ProcessKillParams, ProcessKillResult, ProcessOutputDeltaNotification,
    ProcessResizeParams, ProcessResizeResult, ProcessSpawnParams, ProcessSpawnResult, ProcessWriteParams,
    ProcessWriteResult, PromptParams, PromptResult, ProviderRegisterParams, ProviderRegistration,
    ProviderStreamDeltaParams, ProviderStreamParams, ProviderUnregisterParams, ProviderUnregisterResult,
    QueryCallParams, QueueInputParams, RecordData, RenderCallbackResult, SandboxCancelParams, SandboxCellResult,
    SandboxRunParams, SandboxRunResult, SandboxWaitParams, SessionArchiveParams, SessionArchiveResult,
    SessionDeleteParams, SessionDeleteResult, SessionEntriesResult, SessionForkParams, SessionInfo, SessionLabelParams,
    SessionLabelResult, SessionListParams, SessionMessagesResult, SessionNewParams, SessionRecordParams,
    SessionRecordResult, SessionRecordsParams, SessionRenameParams, SessionResumeParams, SessionRewindParams,
    SessionUnarchiveParams, SessionUnarchiveResult, StateCompareExchangeRequest, StateCompareExchangeResult,
    StateSnapshotRequest, StateSnapshotResult, StatusParams, StreamFailedParams, TerminalCloseParams,
    TerminalCloseResult, TerminalListResult, TerminalOpenParams, TerminalReadParams, TerminalReadResult,
    TerminalResizeParams, TerminalResizeResult, TerminalSendParams, TerminalSendResult, TerminalSessionSnapshot,
    TerminalSignalParams, TerminalSignalResult, ToolCallParams, ToolCallResult, ToolUpdateParams, ToolsRegisterParams,
    ToolsRegisterResult, ToolsUnregisterParams, ToolsUnregisterResult, TryPromptParams, TryPromptResult,
    UiConfirmParams, UiConfirmResult, UiEditorConfigParams, UiEditorHintParams, UiEditorParams, UiEditorResult,
    UiInputParams, UiInputResult, UiNotifyParams, UiQuestionsParams, UiQuestionsResult, UiSelectCloseParams,
    UiSelectHighlightParams, UiSelectHighlightResult, UiSelectParams, UiSelectResult, UiSelectUpdateParams,
    UiSetEditorParams, UiStatusParams, UiWidgetParams, events, headless, methods, mutation, services,
};
use schemars::JsonSchema;
use serde_json::Value;

pub(crate) fn s<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
}

/// Expand all local `#/$defs/...` references in-place and remove `$defs` (SPEC §5.8.3 part 1:
/// runtime event schemas are self-contained without `$ref`).
pub(crate) fn expand_local_refs(mut root: Value) -> Value {
    fn inline(node: &mut Value, defs: &Value, visiting: &mut Vec<String>) {
        match node {
            Value::Object(obj) => {
                if let Some(Value::String(reference)) = obj.get("$ref")
                    && let Some(name) = reference.strip_prefix("#/$defs/")
                    && !visiting.iter().any(|seen| seen == name)
                    && let Some(target) = defs.get(name)
                {
                    let mut expanded = target.clone();
                    visiting.push(name.to_string());
                    inline(&mut expanded, defs, visiting);
                    visiting.pop();
                    let extras: Vec<(String, Value)> =
                        obj.iter().filter(|(k, _)| k.as_str() != "$ref").map(|(k, v)| (k.clone(), v.clone())).collect();
                    if let Value::Object(mut target_obj) = expanded {
                        for (k, mut v) in extras {
                            inline(&mut v, defs, visiting);
                            target_obj.entry(k).or_insert(v);
                        }
                        *node = Value::Object(target_obj);
                    } else {
                        *node = expanded;
                    }
                    return;
                }
                for (key, child) in obj.iter_mut() {
                    if matches!(key.as_str(), "default" | "examples" | "const" | "enum") {
                        continue;
                    }
                    inline(child, defs, visiting);
                }
            }
            Value::Array(arr) => {
                for child in arr.iter_mut() {
                    inline(child, defs, visiting);
                }
            }
            _ => {}
        }
    }

    let defs = root.as_object_mut().and_then(|o| o.remove("$defs")).unwrap_or(Value::Null);
    let mut visiting = Vec::new();
    inline(&mut root, &defs, &mut visiting);
    root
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
            SERVICES_LIST: m(s::<EmptyParams>(), s::<Vec<services::ServiceInfo>>()),
            SERVICES_CALL: m(s::<services::CallParams>(), serde_json::json!({})),
            SERVICES_REGISTER: m(s::<services::RegisterParams>(), s::<services::Registration>()),
            SERVICES_UNREGISTER: m(s::<services::UnregisterParams>(), s::<services::UnregisterResult>()),
            REGISTRATIONS_RELEASE: m(s::<services::ReleaseParams>(), s::<services::ReleaseResult>()),
            COMMANDS_REGISTER: m(s::<CommandRegisterParams>(), s::<CommandRegistration>()),
            COMMANDS_LIST: m(s::<EmptyParams>(), s::<Vec<CommandInfo>>()),
            COMMANDS_UNREGISTER: m(s::<CommandUnregisterParams>(), s::<CommandUnregisterResult>()),
            PROVIDERS_REGISTER: m(s::<ProviderRegisterParams>(), s::<ProviderRegistration>()),
            PROVIDERS_UNREGISTER: m(s::<ProviderUnregisterParams>(), s::<ProviderUnregisterResult>()),
            INITIALIZE: m(s::<InitializeParams>(), s::<InitializeResult>()),
            MARKDOWN_PRESENT: m(s::<MarkdownPresentParams>(), s::<MarkdownPresentation>()),
            MARKDOWN_SNAPSHOT: m(s::<MarkdownIdParams>(), s::<Option<MarkdownPresentation>>()),
            MARKDOWN_CANCEL: m(s::<MarkdownIdParams>(), s::<OkResult>()),
            MARKDOWN_RELEASE: m(s::<MarkdownIdParams>(), s::<OkResult>()),
            MARKDOWN_PRESENTERS: m(s::<EmptyParams>(), s::<Vec<MarkdownPresenter>>()),
            SESSION_NEW: m(s::<SessionNewParams>(), s::<SessionInfo>()),
            SESSION_RESUME: m(s::<SessionResumeParams>(), s::<SessionInfo>()),
            SESSION_FORK: m(s::<SessionForkParams>(), s::<SessionInfo>()),
            SESSION_LIST: m(s::<SessionListParams>(), serde_json::json!({ "type": "array", "items": { "type": "object" } })),
            QUERY_CALL: m(s::<QueryCallParams>(), serde_json::json!({ "type": "object" })),
            QUERY_PROVIDERS: m(serde_json::json!({ "type": "object" }), serde_json::json!({ "type": "array", "items": { "type": "object" } })),
            SESSION_SEARCH_SESSIONS: m(s::<HistorySearchParams>(), s::<HistoryPage>()),
            SESSION_SEARCH_EVENTS: m(s::<HistorySearchParams>(), s::<HistoryPage>()),
            SESSION_READ_EVENT: m(s::<HistoryReadParams>(), s::<HistoryEvent>()),
            SESSION_TRACE_SESSION: m(s::<HistoryTraceSessionParams>(), s::<HistorySessionTrace>()),
            SESSION_TRACE_EVENT: m(s::<HistoryTraceEventParams>(), s::<HistoryEventTrace>()),
            SESSION_TRANSITION: m(s::<mutation::TransitionParams>(), s::<mutation::TransitionReceipt>()),
            SESSION_RENAME: m(s::<SessionRenameParams>(), s::<SessionInfo>()),
            SESSION_LABEL: m(s::<SessionLabelParams>(), s::<SessionLabelResult>()),
            SESSION_ARCHIVE: m(s::<SessionArchiveParams>(), s::<SessionArchiveResult>()),
            SESSION_UNARCHIVE: m(s::<SessionUnarchiveParams>(), s::<SessionUnarchiveResult>()),
            SESSION_DELETE: m(s::<SessionDeleteParams>(), s::<SessionDeleteResult>()),
            SESSION_REWIND: m(s::<SessionRewindParams>(), s::<SessionInfo>()),
            PROMPT: m(s::<PromptParams>(), s::<PromptResult>()),
            PROMPT_TRY: m(s::<TryPromptParams>(), s::<TryPromptResult>()),
            STEER: m(s::<QueueInputParams>(), s::<OkResult>()),
            FOLLOW_UP: m(s::<QueueInputParams>(), s::<OkResult>()),
            ABORT: m(s::<AbortParams>(), s::<AbortResult>()),
            OPTIONS_GET: m(s::<OptionsGetParams>(), serde_json::json!({ "type": "object" })),
            OPTIONS_SET: m(s::<OptionsSetParams>(), s::<OkResult>()),
            CONFIG_DESCRIBE: m(s::<ConfigDescribeParams>(), s::<ConfigDescribeResult>()),
            COMMAND_RUN: m(s::<CommandRunParams>(), s::<CommandRunResult>()),
            STATE_GET: m(s::<EmptyParams>(), serde_json::json!({ "type": "object" })),
            STATE_SNAPSHOT: m(s::<StateSnapshotRequest>(), s::<StateSnapshotResult>()),
            STATE_COMPARE_EXCHANGE: m(s::<StateCompareExchangeRequest>(), s::<StateCompareExchangeResult>()),
            COMPACT: m(s::<CompactParams>(), s::<OkResult>()),
            SHUTDOWN: m(s::<EmptyParams>(), s::<OkResult>()),
            EVENTS_LIST: m(s::<EmptyParams>(), s::<EventsListResult>()),
            EVENTS_SUBSCRIBE: m(s::<EventsSubscribeParams>(), s::<OkResult>()),
            SANDBOX_START: m(s::<SandboxRunParams>(), s::<SandboxCellResult>()),
            SANDBOX_WAIT: m(s::<SandboxWaitParams>(), s::<SandboxCellResult>()),
            SANDBOX_RESET: m(s::<EmptyParams>(), s::<OkResult>()),
            SANDBOX_LIST: m(s::<EmptyParams>(), serde_json::json!({"type":"array","items":{"type":"object","properties":{"cellId":{"type":"string"},"status":{"type":"string"}},"required":["cellId","status"]}})),
            SANDBOX_STATUS: m(s::<EmptyParams>(), serde_json::json!({"type":"object"})),
            SANDBOX_RUN: m(s::<SandboxRunParams>(), s::<SandboxRunResult>()),
            SANDBOX_CATALOG: m(s::<EmptyParams>(), serde_json::json!({"type":"array","items":{"type":"object"}})),
            SANDBOX_CANCEL: m(s::<SandboxCancelParams>(), s::<OkResult>()),
            TOOLS_REGISTER: m(s::<ToolsRegisterParams>(), s::<ToolsRegisterResult>()),
            TOOLS_UNREGISTER: m(s::<ToolsUnregisterParams>(), s::<ToolsUnregisterResult>()),
            HOOKS_SUBSCRIBE: m(s::<HooksSubscribeParams>(), s::<HooksSubscribeResult>()),
            HOOKS_UNSUBSCRIBE: m(s::<HooksUnsubscribeParams>(), s::<HooksUnsubscribeResult>()),
            HOOKS_NEXT: m(s::<HooksNextParams>(), s::<HooksNextResult>()),
            SESSION_MESSAGES: m(s::<EmptyParams>(), s::<SessionMessagesResult>()),
            SESSION_ENTRIES: m(s::<EmptyParams>(), s::<SessionEntriesResult>()),
            SESSION_RECORD: m(s::<SessionRecordParams>(), s::<SessionRecordResult>()),
            SESSION_RECORDS: m(s::<SessionRecordsParams>(), s::<Vec<RecordData>>()),
            MODELS_LIST: m(s::<EmptyParams>(), s::<ModelsListResult>()),
            MCP_SERVERS: m(s::<EmptyParams>(), s::<McpServersResult>()),
            MCP_LIST: m(s::<McpServerFilterParams>(), s::<McpListResult>()),
            MCP_CONNECT: m(s::<McpServerParams>(), s::<McpServerActionResult>()),
            MCP_RECONNECT: m(s::<McpServerParams>(), s::<McpServerActionResult>()),
            MCP_RESOURCES: m(s::<McpServerFilterParams>(), s::<McpResourcesResult>()),
            MCP_READ: m(s::<McpReadParams>(), s::<McpReadResult>()),
            MCP_PROMPTS: m(s::<McpServerFilterParams>(), s::<McpPromptsResult>()),
            MCP_GET: m(s::<McpGetPromptParams>(), s::<McpGetPromptResult>()),
            PACKAGES_STATUS: m(s::<PackagesStatusParams>(), s::<PackagesStatusResult>()),
            PACKAGES_INSTALL: m(s::<PackagesActionParams>(), s::<PackagesActionResult>()),
            PACKAGES_UPDATE: m(s::<PackagesActionParams>(), s::<PackagesActionResult>()),
            PACKAGES_REMOVE: m(s::<PackagesActionParams>(), s::<PackagesActionResult>()),
            PACKAGES_DIRS: m(s::<PackagesDirsParams>(), s::<PackagesDirsResult>()),
            FLAGS_LIST: m(s::<EmptyParams>(), s::<FlagsListResult>()),
            FLAGS_GET: m(s::<FlagsGetParams>(), s::<FlagsGetResult>()),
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
            TERMINAL_OPEN: m(s::<TerminalOpenParams>(), s::<TerminalSessionSnapshot>()),
            TERMINAL_SEND: m(s::<TerminalSendParams>(), s::<TerminalSendResult>()),
            TERMINAL_READ: m(s::<TerminalReadParams>(), s::<TerminalReadResult>()),
            TERMINAL_SIGNAL: m(s::<TerminalSignalParams>(), s::<TerminalSignalResult>()),
            TERMINAL_RESIZE: m(s::<TerminalResizeParams>(), s::<TerminalResizeResult>()),
            TERMINAL_CLOSE: m(s::<TerminalCloseParams>(), s::<TerminalCloseResult>()),
            TERMINAL_LIST: m(s::<EmptyParams>(), s::<TerminalListResult>()),
            FS_READ: m(s::<FsReadParams>(), s::<FsReadResult>()),
            FS_WRITE: m(s::<FsWriteParams>(), s::<FsWriteResult>()),
            FS_LIST: m(s::<FsListParams>(), s::<FsListResult>()),
            FS_STAT: m(s::<FsStatParams>(), s::<FsStatResult>()),
            FS_WATCH: m(s::<FsWatchParams>(), s::<FsWatchResult>()),
            FS_UNWATCH: m(s::<FsUnwatchParams>(), s::<FsUnwatchResult>()),
            PROCESS_SPAWN: m(s::<ProcessSpawnParams>(), s::<ProcessSpawnResult>()),
            PROCESS_WRITE: m(s::<ProcessWriteParams>(), s::<ProcessWriteResult>()),
            PROCESS_KILL: m(s::<ProcessKillParams>(), s::<ProcessKillResult>()),
            PROCESS_RESIZE: m(s::<ProcessResizeParams>(), s::<ProcessResizeResult>()),
            AGENT_SPAWN: m(s::<AgentSpawnParams>(), s::<AgentInfo>()),
            AGENT_LIST: m(s::<EmptyParams>(), s::<AgentListResult>()),
            AGENT_GET: m(s::<AgentGetParams>(), s::<AgentInfo>()),
            AGENT_WAIT: m(s::<AgentWaitParams>(), s::<AgentWaitResult>()),
            AGENT_STEER: m(s::<AgentSteerParams>(), s::<AgentSteerResult>()),
            AGENT_CANCEL: m(s::<AgentCancelParams>(), s::<AgentCancelResult>()),
            JOBS_LIST: m(s::<JobsListParams>(), s::<JobsListResult>()),
            JOBS_READ: m(s::<JobsReadParams>(), s::<JobsReadResult>()),
            JOBS_BACKGROUND: m(s::<JobsBackgroundParams>(), s::<OkResult>()),
            JOBS_KILL: m(s::<JobsKillParams>(), s::<JobsKillResult>()),
            UI_SELECT_HIGHLIGHT: m(s::<UiSelectHighlightParams>(), s::<UiSelectHighlightResult>()),
            MESSAGE_REGISTER_TYPE: m(s::<MessageRegisterTypeParams>(), s::<OkResult>()),
            MESSAGE_APPEND: m(s::<MessageAppendParams>(), s::<MessageAppendResult>()),
            MESSAGE_TYPES: m(s::<EmptyParams>(), s::<MessageTypesResult>()),
            ENTRY_RENDERER: m(s::<EntryRendererParams>(), s::<OkResult>()),
            MARKDOWN_REGISTER_TRANSFORM: m(s::<MarkdownRegisterTransformParams>(), s::<MarkdownRegisterTransformResult>()),
            MARKDOWN_TRANSFORM: m(s::<MarkdownTransformParams>(), s::<MarkdownTransformResult>()),
        },
        "clientNotifications": {
            TOOL_UPDATE: s::<ToolUpdateParams>(),
            PROVIDER_STREAM_DELTA: s::<ProviderStreamDeltaParams>(),
        },
        "notifications": {
            CANCEL_REQUEST: s::<CancelRequestParams>(),
            EVENT: rpc_event_schema(),
            STREAM_FAILED: s::<StreamFailedParams>(),
            UI_NOTIFY: s::<UiNotifyParams>(),
            UI_SELECT_UPDATE: s::<UiSelectUpdateParams>(),
            UI_SELECT_CLOSE: s::<UiSelectCloseParams>(),
            UI_SET_EDITOR: s::<UiSetEditorParams>(),
            UI_EDITOR_HINT: s::<UiEditorHintParams>(),
            UI_EDITOR_CONFIG: s::<UiEditorConfigParams>(),
            UI_WIDGET: s::<UiWidgetParams>(),
            UI_STATUS: s::<UiStatusParams>(),
            MARKDOWN_CHANGED: s::<MarkdownPresentation>(),
            STATUS_CHANGED: s::<StatusParams>(),
            PEER_IDLE: s::<PeerIdleParams>(),
            PEER_MESSAGE_STATUS: s::<PeerMessageStatus>(),
            FS_CHANGED: s::<FsChangedNotification>(),
            PROCESS_OUTPUT_DELTA: s::<ProcessOutputDeltaNotification>(),
            PROCESS_EXITED: s::<ProcessExitedNotification>(),
            HOOK_NOTIFY: s::<HookCallParams>(),
        },
        "uiImageResource": s::<mare_shared::image_resource::Descriptor>(),
        "uiOutputImageKey": s::<OutputImageKey>(),
        "callbacks": {
            SERVICE_CALL: m(s::<services::CallbackParams>(), serde_json::json!({})),
            COMMAND_CALL: m(s::<CommandCallParams>(), serde_json::json!({})),
            PROVIDER_STREAM: m(s::<ProviderStreamParams>(), serde_json::json!({ "type": "object" })),
            TOOL_CALL: m(s::<ToolCallParams>(), s::<ToolCallResult>()),
            HOOK_CALL: m(s::<HookCallParams>(), s::<HookCallResult>()),
            APPROVAL_REQUEST: m(s::<ApprovalRequestParams>(), s::<ApprovalRequestResult>()),
            MCP_ELICITATION: m(s::<McpElicitationParams>(), s::<McpElicitationResult>()),
            UI_SELECT: m(s::<UiSelectParams>(), s::<UiSelectResult>()),
            UI_INPUT: m(s::<UiInputParams>(), s::<UiInputResult>()),
            UI_CONFIRM: m(s::<UiConfirmParams>(), s::<UiConfirmResult>()),
            UI_EDITOR: m(s::<UiEditorParams>(), s::<UiEditorResult>()),
            UI_QUESTIONS: m(s::<UiQuestionsParams>(), s::<UiQuestionsResult>()),
            MESSAGE_VALIDATE: m(s::<MessageValidateParams>(), s::<MessageValidateResult>()),
            MESSAGE_RENDER: m(s::<MessageRenderParams>(), s::<RenderCallbackResult>()),
            ENTRY_RENDER: m(s::<EntryRenderParams>(), s::<RenderCallbackResult>()),
            MARKDOWN_TRANSFORM_CALL: m(s::<MarkdownTransformCallParams>(), s::<MarkdownTransformResult>()),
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
        "errors": crate::errors::CORE
            .iter()
            .map(|(code, meaning)| (code.to_string(), serde_json::json!({ "number": crate::errors::rpc_number(code), "meaning": meaning })))
            .collect::<serde_json::Map<_, _>>(),
    });
    catalog["methods"].as_object_mut().unwrap().extend(crate::peer_client::schema_methods());
    crate::web::extend_schema(&mut catalog);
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

/// Validate a JSON instance against a schema entry inside the generated protocol catalog.
#[doc(hidden)]
pub fn validate_schema_at(catalog: &Value, pointer: &str, value: &Value) -> Result<(), String> {
    let root = resolve_pointer(catalog, pointer)?;
    validate_node(catalog, root, value, "$", 0)
}

fn resolve_pointer<'a>(catalog: &'a Value, reference: &str) -> Result<&'a Value, String> {
    let ptr = reference.strip_prefix('#').ok_or_else(|| format!("non-local schema ref {reference}"))?;
    catalog.pointer(ptr).ok_or_else(|| format!("unresolved schema ref {reference}"))
}

fn validate_node(catalog: &Value, schema: &Value, value: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > 64 {
        return Err(format!("{path}: schema recursion limit exceeded"));
    }
    match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return Err(format!("{path}: schema is false")),
        Value::Object(_) => {}
        _ => return Err(format!("{path}: invalid schema node")),
    }
    let obj = schema.as_object().expect("checked object");
    if let Some(Value::String(reference)) = obj.get("$ref") {
        let target = resolve_pointer(catalog, reference)?;
        validate_node(catalog, target, value, path, depth + 1)?;
    }
    if let Some(t) = obj.get("type") {
        let matches = |name: &str| match name {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => {
                value.as_i64().is_some() || value.as_u64().is_some() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
            }
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        };
        let ok = match t {
            Value::String(name) => matches(name),
            Value::Array(names) => names.iter().filter_map(Value::as_str).any(matches),
            _ => false,
        };
        if !ok {
            return Err(format!("{path}: expected type {t}"));
        }
    }
    if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
        && let Some(s) = value.as_str()
        && (s.chars().count() as u64) < min
    {
        return Err(format!("{path}: string length below minLength {min}"));
    }
    if let Some(expected) = obj.get("const")
        && value != expected
    {
        return Err(format!("{path}: expected const {expected}"));
    }
    if let Some(Value::Array(variants)) = obj.get("enum")
        && !variants.iter().any(|v| v == value)
    {
        return Err(format!("{path}: value {value} not in enum"));
    }
    if let Some(Value::Array(branches)) = obj.get("allOf") {
        for branch in branches {
            validate_node(catalog, branch, value, path, depth + 1)?;
        }
    }
    if let Some(Value::Array(branches)) = obj.get("oneOf") {
        let matches =
            branches.iter().filter(|branch| validate_node(catalog, branch, value, path, depth + 1).is_ok()).count();
        if matches != 1 {
            return Err(format!("{path}: oneOf matched {matches} branches"));
        }
    }
    if let Some(disallowed) = obj.get("not")
        && validate_node(catalog, disallowed, value, path, depth + 1).is_ok()
    {
        return Err(format!("{path}: matched disallowed `not` schema"));
    }
    if let Some(map) = value.as_object() {
        if let Some(Value::Array(required)) = obj.get("required") {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    return Err(format!("{path}: missing required key {key:?}"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        for (key, child) in map {
            let child_path = format!("{path}/{key}");
            if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
                validate_node(catalog, prop_schema, child, &child_path, depth + 1)?;
            } else if let Some(additional) = obj.get("additionalProperties") {
                validate_node(catalog, additional, child, &child_path, depth + 1)?;
            }
        }
    }
    if let (Some(items_value), Some(item_schema)) = (value.as_array(), obj.get("items")) {
        for (i, child) in items_value.iter().enumerate() {
            validate_node(catalog, item_schema, child, &format!("{path}/{i}"), depth + 1)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::test_fixtures::{invalid_tool_result_cases, valid_tool_result_cases};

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
    fn tool_result_schema_matches_shared_positive_and_negative_cases() {
        let catalog = schema();
        let targets = ["#/notifications/event", "#/headless/line", "#/headless/builtinEvent"];
        for (label, payload) in valid_tool_result_cases() {
            let envelope = serde_json::json!({ "type": "agent/tool-result", "data": payload });
            for target in targets {
                validate_schema_at(&catalog, target, &envelope)
                    .unwrap_or_else(|e| panic!("{label} failed {target}: {e}"));
            }
        }
        for (label, payload, schema_rejects) in invalid_tool_result_cases() {
            let envelope = serde_json::json!({ "type": "agent/tool-result", "data": payload });
            for target in targets {
                let res = validate_schema_at(&catalog, target, &envelope);
                if schema_rejects {
                    assert!(res.is_err(), "{label} should be rejected by {target}");
                } else {
                    assert!(res.is_ok(), "{label} is a cross-field check beyond JSON Schema on {target}: {res:?}");
                }
            }
        }
    }

    #[test]
    fn removed_hook_events_are_valid_extensions() {
        let catalog = schema();
        for (event, data) in [
            ("hook/start", serde_json::json!({"id":"x", "event":"e", "plugin":"p", "mode":"emit"})),
            (
                "hook/end",
                serde_json::json!({"id":"x", "event":"e", "plugin":"p", "mode":"emit", "status":"completed", "duration_ms":1.0}),
            ),
        ] {
            let envelope = serde_json::json!({"type": event, "data": data});
            for target in ["#/notifications/event", "#/headless/line"] {
                validate_schema_at(&catalog, target, &envelope)
                    .unwrap_or_else(|error| panic!("{event} at {target}: {error}"));
            }
        }
    }
}
