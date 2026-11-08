//! `mare --json` (headless) event stream: one `{type, data}` object per line (pi json mode,
//! Codex `exec --json`). Only the public events below are written — internal plugin events
//! never leak, so the stream is a stable contract:
//!
//! 1. first line: [`SessionRecord`] (`type = "session"`) — the id/path a caller resumes with;
//! 2. the public agent events of the run, in order ([`PUBLIC_EVENTS`]);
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
    "agent/message",
    "agent/tool-start",
    "agent/tool-update",
    "agent/tool-end",
    "agent/turn-end",
    "agent/end",
    "agent/error",
    "agent/request-error",
    "agent/notice",
    "agent/steer",
    "tool/approval-result",
    "llm/retry",
    "compact/start",
    "compact/pruned",
    "compact/end",
    "jobs/changed",
    "status/changed",
    "permission/changed",
    "session/changed",
    "model/changed",
    "usage/changed",
];

/// Whether a kernel event belongs to the public headless stream.
pub fn is_public(name: &str) -> bool {
    PUBLIC_EVENTS.contains(&name)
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// session file (absent with `--no-session`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Structured failure (`type = "turn.failed"`), written before `settled`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnFailed {
    pub error: String,
}

/// Last line (`type = "settled"`): nothing else follows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Settled {
    /// final assistant text
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
