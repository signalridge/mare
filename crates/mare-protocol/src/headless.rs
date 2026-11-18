//! `mare --json` (headless) event stream: one `{type, data}` object per line (pi json mode,
//! Codex `exec --json`). Only the public events below are written — internal plugin events
//! never leak, so the stream is a stable contract:
//!
//! 1. first line: [`SessionRecord`] (`type = "session"`) — the id/path a caller resumes with;
//! 2. the public agent events of the run, in order ([`PUBLIC_EVENTS`]), with a `lagged` record
//!    when selected best-effort events were dropped;
//! 3. on failure: [`TurnFailed`] (`type = "turn.failed"`);
//! 4. last line: [`Settled`] (`type = "settled"`) — the run's final text, usage and error.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Kernel events forwarded to the headless stream (everything else stays internal).
pub const PUBLIC_EVENTS: &[&str] = &[
    "agent/start",
    "agent/turn-start",
    "agent/stream",
    "agent/message-start",
    "agent/message-update",
    "agent/message",
    "agent/message-end",
    "agent/tool-start",
    "agent/tool-update",
    "agent/tool-end",
    "agent/tool-result",
    "agent/turn-end",
    "agent/end",
    "agent/error",
    "agent/request-error",
    "agent/notice",
    "agent/steer",
    "agent/child-start",
    "agent/child-end",
    "tool/approval-result",
    "llm/retry",
    "compact/start",
    "compact/pruned",
    "compact/offloaded",
    "compact/stage",
    "compact/end",
    "compact/after",
    "compact/stalled",
    "jobs/changed",
    "status/changed",
    "permission/changed",
    "approval/changed",
    "approval/review-result",
    "session/changed",
    "session/entry",
    "model/changed",
    "usage/changed",
    "realtime/started",
    "realtime/audio-delta",
    "realtime/transcript-delta",
    "realtime/error",
    "realtime/closed",
    "web/providers-changed",
];

/// Events a remote participant may attach to, each with the dispatch mode its emitter uses (SPEC
/// 5.8.3 parts four and seven; fidelity A3: remote participants attach to asynchronous dispatch
/// only). `emit` here is a one-way notification (`hook.notify`, nothing awaited); `parallel` and
/// `serial` a request (`hook.call`); `waterfall` an asynchronous waterfall the emitter awaits
/// (`hook.call` with a `next_id`, `hooks.next`). Security decisions are not events: they are the
/// `policy` service's voters. One source for the RPC and Lua faces.
pub const REMOTE_HOOKS: &[(&str, &str)] = &[
    ("agent/queue", "emit"),
    ("status/changed", "emit"),
    ("request/prepare", "serial"),
    ("request/build", "waterfall"),
    ("tool/rewrite", "waterfall"),
    ("tool/result", "waterfall"),
];

/// The mode a remote participant attaches to `event` with, if it may at all.
pub fn remote_hook_mode(event: &str) -> Option<&'static str> {
    REMOTE_HOOKS.iter().find(|(name, _)| *name == event).map(|(_, mode)| *mode)
}

/// Events that never leave the process, whatever `public_events` says: the events of the former
/// process-local channel (`emit_local` / `on_local`, removed with ck2-interface §14.12 ②; their
/// values may carry secrets, handles or functions), and the `pipeline/` namespace (the in-process
/// full values of events that also have a public projection). It keeps that channel's guarantee
/// and nothing else: a new in-process event stays in the process by not being on [`PUBLIC_EVENTS`].
pub const PROCESS_ONLY: &[&str] = &[
    "agent/approval-dialog",
    "agent/child-approval",
    "agent/commit",
    "compact/idle",
    "extension/shared",
    "jobs/internal-changed",
    "llm/model-changed",
    "llm/model-changing",
    "option/apply",
    "option/current",
    "provider/event",
    "provider/request",
    "provider/transport",
    "tool/authorized",
];
/// The process-only namespace (see [`PROCESS_ONLY`]).
pub const PROCESS_ONLY_PREFIX: &str = "pipeline/";

/// Whether `name` never leaves the process (see [`PROCESS_ONLY`]).
pub fn is_process_only(name: &str) -> bool {
    name.starts_with(PROCESS_ONLY_PREFIX) || PROCESS_ONLY.contains(&name)
}

/// Whether a kernel event belongs to the public headless stream.
pub fn is_public(name: &str) -> bool {
    PUBLIC_EVENTS.contains(&name)
}

/// [`is_public`] plus extra names configured by plugins / init.lua (`public_events`, exact names
/// or `prefix*`): the whitelist is extendable (SPEC §1).
pub fn is_public_with(name: &str, extra: &[String]) -> bool {
    // an owner's `public_events` widens the stream, never past the process-only events
    if is_process_only(name) {
        return false;
    }
    is_public(name)
        || extra.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => p == name,
        })
}

/// One line of the stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Line {
    /// `"session"`, a name from [`PUBLIC_EVENTS`], `"turn.failed"` or `"settled"`
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
}

/// First line (`type = "session"`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecord {
    pub protocol_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// session file (absent with `--no-session`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `--no-session`: nothing is persisted, the run can't be resumed and has no crash recovery
    /// (a side-effecting call interrupted by a crash has an unknown, unverifiable outcome)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
}

impl Default for SessionRecord {
    fn default() -> Self {
        Self {
            protocol_version: crate::PROTOCOL_VERSION.into(),
            id: None,
            path: None,
            cwd: String::new(),
            model: None,
            ephemeral: false,
        }
    }
}

/// Structured failure (`type = "turn.failed"`), written before `settled`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnFailed {
    pub error: String,
}

/// Loss count for selected best-effort events omitted from the headless stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Lagged {
    pub skipped: u64,
}

/// Last line (`type = "settled"`): nothing else follows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Settled {
    /// final assistant text
    #[serde(default)]
    pub text: String,
    /// parsed JSON result when `--output-schema` was given and validation succeeded
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// the process exit code (SPEC §5.1): 0 completed, 1 error, 2 arguments/configuration,
    /// 3 an approval was needed and nobody could answer, 4 `--max-turns` / `--timeout` reached,
    /// 130 interrupted (SIGINT)
    #[serde(default)]
    pub exit_code: i32,
    /// why the run ended: `completed` | `error` | `usage` | `approval_unavailable` |
    /// `max_turns` | `timeout` | `interrupted`
    #[serde(default)]
    pub reason: String,
    /// structured agent outcome (`completed` | `usage_limit` | `interrupted` | `turn_limit` | `error`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<crate::AgentTerminationReason>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn public_events_are_extendable() {
        let extra = vec!["myplugin/done".to_string(), "workflow/*".to_string()];
        assert!(super::is_public_with("agent/end", &extra));
        assert!(super::is_public("compact/stalled"));
        assert!(super::is_public_with("myplugin/done", &extra));
        assert!(super::is_public_with("workflow/phase", &extra));
        assert!(!super::is_public_with("kernel/reloaded", &extra));
    }
}
