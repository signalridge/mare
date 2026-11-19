//! Outbound peer-client resources. Handles belong to the requesting RPC connection.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PeerTarget {
    Name(String),
    Instance(PeerInstance),
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeerInstance {
    pub pid: u32,
    pub started: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PeerTimeout {
    Milliseconds(u64),
    Disabled(bool),
}
impl JsonSchema for PeerTimeout {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PeerTimeout".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"anyOf":[{"type":"integer","minimum":0,"maximum":3600000},{"const":false}]})
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerConnectParams {
    pub target: PeerTarget,
    pub timeout_ms: Option<PeerTimeout>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerHandleParams {
    pub handle: String,
    pub timeout_ms: Option<PeerTimeout>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerSendParams {
    pub handle: String,
    pub text: String,
    #[serde(default)]
    pub notify_when_idle: bool,
    #[serde(default)]
    pub queue_only: bool,
    pub timeout_ms: Option<PeerTimeout>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerWaitMessageParams {
    pub handle: String,
    pub id: String,
    pub timeout_ms: Option<PeerTimeout>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerWaitIdleParams {
    pub handle: String,
    #[serde(default)]
    pub current_or_next: bool,
    pub timeout_ms: Option<PeerTimeout>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct PeerClientError {
    pub code: String,
    pub message: String,
}
/// Domain failures are data, identically to Lua's nil + structured error.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PeerClientOutcome {
    Success { value: Value },
    Failure { error: PeerClientError },
}

pub(super) fn schema_methods() -> serde_json::Map<String, Value> {
    use super::{MethodAccess, methods::*, schema::s};
    let m = |params: Value, result: Value, access: MethodAccess| serde_json::json!({"params":params,"result":result,"access":access.as_str()});
    serde_json::json!({
        PEER_IDLE_SUBSCRIBE: m(s::<PeerIdleSubscribeParams>(), s::<PeerIdleSubscribeResult>(), MethodAccess::PeerDefault),
        PEER_IDLE_UNSUBSCRIBE: m(s::<PeerIdleUnsubscribeParams>(), s::<PeerIdleUnsubscribeResult>(), MethodAccess::PeerDefault),
        PEER_CLIENT_LIST: m(s::<super::EmptyParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_CONNECT: m(s::<PeerConnectParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_INFO: m(s::<PeerHandleParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_STATUS: m(s::<PeerHandleParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_SEND: m(s::<PeerSendParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_WAIT_MESSAGE: m(s::<PeerWaitMessageParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_WAIT_IDLE: m(s::<PeerWaitIdleParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
        PEER_CLIENT_CLOSE: m(s::<PeerHandleParams>(), s::<PeerClientOutcome>(), MethodAccess::Peer),
    })
    .as_object()
    .unwrap()
    .clone()
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerIdleSubscribeParams {
    pub subscription_id: String,
    #[serde(default)]
    pub current_or_next: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerIdleUnsubscribeParams {
    pub subscription_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerIdleSubscribeResult {
    pub subscription_id: String,
    pub existing: bool,
    pub active: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerIdleUnsubscribeResult {
    pub subscription_id: String,
    pub removed: bool,
}
