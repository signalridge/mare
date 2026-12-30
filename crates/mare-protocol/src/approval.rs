//! `approval.request` wire types: decisions, permission profiles and grant scopes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An approval decision: allow-class decisions run the call;
/// `allow_session` / `allow_amend` are reported to the permissions plugin to cache / persist;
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

/// Subagent attribution attached to an `approval.request` when triggered by a child subagent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_epoch: Option<String>,
}

/// `approval.request` (mare → host): a tool call or a network host needs approval.
/// No answer (timeout, disconnect, error, invalid result) counts as `deny`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalRequestParams {
    /// session that needs approval
    pub session_id: String,
    /// active turn id, when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// "tool" or "network"
    pub kind: String,
    /// unique approval lifecycle id (pairs with `approval/requested` and `approval/resolved`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// tool call id (kind = tool)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// tool name (kind = tool)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// the call's arguments (kind = tool)
    #[serde(default)]
    pub arguments: Value,
    /// shell command, when the tool runs one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// structured direct argv vector, when the tool runs a direct argv command
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_argv: Option<Vec<String>>,
    /// proposed change (patch / edit), when the tool writes files
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// host:port (kind = network)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub cwd: String,
    /// Non-local execution environment id, when the call targets a remote environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// why approval is needed (from the policy vote)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// "read" | "write" | "external"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect: Option<String>,
    /// runs outside the local sandbox (MCP / RPC-host tools)
    #[serde(default)]
    pub unconfined: bool,
    /// a rule the policy proposes for `allow_amend` (opaque to core)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_amendment: Option<Value>,
    /// false: the host applies `allow_session` / `allow_amend` as `allow` (protected arguments or
    /// a turn-scoped permission request), so offer only allow / deny / abort. Absent (older
    /// hosts): treat as true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_allowed: Option<bool>,
    /// Explicit permission increment requested by this tool call (read/write paths, network hosts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_permissions: Option<PermissionProfile>,
    /// Requested maximum lifetime, when this is a structured permission request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<PermissionGrantScope>,
    /// Subagent origin metadata when the request originated from a delegated child subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ApprovalOrigin>,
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
#[serde(deny_unknown_fields)]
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
    /// with `allow_amend`: the rule to persist (opaque to core)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amendment: Option<Value>,
    /// shown to the model when denied
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
