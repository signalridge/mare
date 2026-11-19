//! Public conditional idle admission, shared by Lua and RPC.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Attachment;

/// Conditional whole-run idle admission. Never queues when the agent is busy.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TryPromptParams {
    pub text: String,
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(default, rename = "expected_epoch", alias = "expectedEpoch", skip_serializing_if = "Option::is_none")]
    pub expected_epoch: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub options: TryPromptOptions,
}

/// Admission status mirrors the public Lua service; busy/stale never enqueue work.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TryPromptResult {
    Started { turn_id: String },
    Busy,
    Stale,
    Rejected { error: String },
}

/// Supported prompt controls; execution identity and history are never caller-controlled.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TryPromptOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}
