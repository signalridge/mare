//! What the host reads from a child VM: the end-of-run snapshot taken before the child is torn
//! down, and the message/status baseline of an attached transcript.

use mlua::{Function, MultiValue, Table};

use crate::Host;

/// Service snapshots of a finished child, carried to the parent in `subagent/completed`.
#[derive(Default)]
pub(super) struct EndSnapshot {
    pub(super) status: Option<serde_json::Value>,
    pub(super) spend: Option<serde_json::Value>,
}

/// End the subagents this child still runs and deliver their `subagent/completed` on the child's
/// kernel, so the child's services have settled before the end-of-run snapshot reads them. The
/// `subagent` service drains without completion notices, which would wake the finished child for
/// another request.
pub(super) async fn drain_descendants(host: &Host) {
    // the first recorded reason stands: these runs end as they do in `Host::shutdown`
    super::cancel_session_as(host.lua(), "host");
    let drained = match host.service_table("subagent") {
        Some(_) => host.call_service("subagent", "drain", MultiValue::new()).await.map(|_| ()),
        None => super::drain_session_as(host.lua(), "host", host.shutdown_grace()).await.map_err(Into::into),
    };
    if let Err(e) = drained {
        tracing::warn!("child descendants did not drain before the end-of-run snapshot: {e}");
    }
}

pub(super) fn capture_child_status(host: &Host) -> Option<serde_json::Value> {
    let svc = host.service_table("status")?;
    let get_fn: Function = svc.get("get").ok()?;
    let val: mlua::Value = get_fn.call(svc).ok()?;
    mare_shared::lua::lua_to_json(host.lua(), val).ok()
}

pub(super) fn capture_child_messages(host: &Host) -> Option<Vec<serde_json::Value>> {
    let svc = host.service_table(mare_shared::AGENT_SERVICE_NAME)?;
    let list_fn: Function = svc.get("list_messages").ok()?;
    let val: mlua::Value = list_fn.call(svc).ok()?;
    let json = mare_shared::lua::lua_to_json(host.lua(), val).ok()?;
    json.get("data").and_then(|v| v.as_array()).cloned()
}

pub(super) fn capture_child_model(host: &Host) -> (Option<String>, Option<String>) {
    let Some(svc) = host.service_table(mare_shared::LLM_SERVICE_NAME) else {
        return (None, None);
    };
    let model = svc
        .get::<Function>("current")
        .ok()
        .and_then(|f| f.call::<Option<Table>>(svc.clone()).ok().flatten())
        .and_then(|t| t.get::<Option<String>>("ref").ok().flatten())
        .filter(|s| !s.is_empty());
    let effort = svc
        .get::<Function>("effort")
        .ok()
        .and_then(|f| f.call::<Option<String>>(svc).ok().flatten())
        .filter(|s| !s.is_empty());
    (model, effort)
}

/// `usage:spent()`: what this run spent, its own subagents included.
pub(super) fn capture_child_spend(host: &Host) -> Option<serde_json::Value> {
    let svc = host.service_table("usage")?;
    let spent: Function = svc.get("spent").ok()?;
    let val: mlua::Value = spent.call(svc).ok()?;
    mare_shared::lua::lua_to_json(host.lua(), val).ok()
}
