//! Session transition RPC wire types (`session.transition`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionSource {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionParams {
    pub spec: Value,
    pub expected: TransitionSource,
    #[serde(default)]
    pub defer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransitionReceipt {
    Applied {
        id: String,
        mode: String,
        source: TransitionSource,
        target: TransitionSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    Deferred {
        id: String,
        mode: String,
        source: TransitionSource,
    },
    Queued {
        id: String,
        mode: String,
        source: TransitionSource,
    },
    Stale,
    Rejected {
        error: String,
    },
    Indeterminate {
        id: String,
        mode: String,
        source: TransitionSource,
        error: String,
    },
}
