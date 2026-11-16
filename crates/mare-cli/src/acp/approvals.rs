//! ACP approval forwarding (`tool/approval`, `net/approval` -> `session/request_permission`).

use std::sync::Arc;

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use mlua::{MultiValue, Value};
use serde_json::Value as J;
use tokio_util::sync::CancellationToken;

use mare_host::Host;
use mare_shared::lua::lua_to_json;

fn acp_tool_kind(name: &str) -> ToolKind {
    match name {
        "read" => ToolKind::Read,
        "write" | "edit" | "apply_patch" => ToolKind::Edit,
        "bash" => ToolKind::Execute,
        _ => ToolKind::Other,
    }
}

fn permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new("allow-once", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new("allow-always", "Always allow", PermissionOptionKind::AllowAlways),
        PermissionOption::new("reject-once", "Reject", PermissionOptionKind::RejectOnce),
    ]
}

fn build_tool_call_update(kind: &str, a: &[J]) -> ToolCallUpdate {
    if kind == "tool" {
        let call = &a[0];
        let call_id = call.get("id").and_then(|v| v.as_str()).unwrap_or("unknown");
        let name = call.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
        let args = call.get("arguments").cloned().unwrap_or(J::Null);
        let arg = args
            .as_object()
            .and_then(|o| o.get("path").or_else(|| o.get("command")))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let title = if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") };
        let fields = ToolCallUpdateFields::new()
            .title(title)
            .kind(acp_tool_kind(name))
            .status(ToolCallStatus::Pending)
            .raw_input(args);
        ToolCallUpdate::new(call_id.to_string(), fields)
    } else {
        let req = &a[0];
        let host = match (req.get("host").and_then(|v| v.as_str()), req.get("port").and_then(|p| p.as_u64())) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => "unknown".to_string(),
        };
        let fields = ToolCallUpdateFields::new()
            .title(format!("network {host}"))
            .kind(ToolKind::Fetch)
            .status(ToolCallStatus::Pending)
            .raw_input(req.clone());
        ToolCallUpdate::new(format!("net:{host}"), fields)
    }
}

/// Install `tool/approval-host` and `net/approval-host` host-answer listeners on `host.kernel` that
/// forward approval requests to the ACP client via `session/request_permission`.
/// Fail-closed: disconnect, error, or cancellation denies the request.
pub(super) fn install(
    host: &Arc<Host>,
    session_id: &str,
    conn: &ConnectionTo<Client>,
    session_cancel: CancellationToken,
) -> anyhow::Result<()> {
    let lua = host.lua();
    let ctx = mare_kernel::root_ctx(&host.kernel)?;
    let ctx_id = ctx.borrow::<mare_kernel::Ctx>()?.id;
    for (event, kind) in [("tool/approval-host", "tool"), ("net/approval-host", "network")] {
        let conn = conn.clone();
        let sid = session_id.to_string();
        let session_cancel = session_cancel.clone();
        let f = lua.create_async_function(move |lua, args: MultiValue| {
            let conn = conn.clone();
            let sid = sid.clone();
            let session_cancel = session_cancel.clone();
            async move {
                let vote = |decision: &str, grant: Option<&str>, abort: bool, reason: Option<&str>| {
                    let t = lua.create_table()?;
                    t.set("decision", decision)?;
                    if let Some(g) = grant {
                        t.set("grant", g)?;
                    }
                    if abort {
                        t.set("abort", true)?;
                    }
                    if let Some(r) = reason {
                        t.set("reason", r)?;
                    }
                    Ok(Value::Table(t))
                };
                let unavailable = |reason: &str| -> mlua::Result<Value> {
                    let t = lua.create_table()?;
                    t.set("decision", "deny")?;
                    t.set("unavailable", true)?;
                    t.set("reason", reason)?;
                    Ok(Value::Table(t))
                };
                let cancel = args.get(3).and_then(|v| match v {
                    Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                    _ => None,
                });
                let mut a: Vec<J> = args.into_iter().take(3).map(|v| lua_to_json(&lua, v).unwrap_or(J::Null)).collect();
                a.resize(3, J::Null);
                let tool_call = build_tool_call_update(kind, &a);
                let req = RequestPermissionRequest::new(sid, tool_call, permission_options());
                let fut = conn.send_request(req).block_task();
                let res = if let Some(cancel) = cancel {
                    tokio::select! {
                        biased;
                        _ = session_cancel.cancelled() => return unavailable("ACP session closed"),
                        _ = cancel.cancelled() => return unavailable("approval request cancelled"),
                        r = fut => r,
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = session_cancel.cancelled() => return unavailable("ACP session closed"),
                        r = fut => r,
                    }
                };
                match res {
                    Ok(resp) => match resp.outcome {
                        RequestPermissionOutcome::Selected(sel) => match sel.option_id.0.as_ref() {
                            "allow-once" => vote("allow", Some("allow"), false, None),
                            "allow-always" => vote("allow", Some("allow_session"), false, None),
                            _ => vote("deny", None, false, Some("rejected by ACP client")),
                        },
                        RequestPermissionOutcome::Cancelled => {
                            vote("deny", None, true, Some("cancelled by ACP client"))
                        }
                        _ => vote("deny", None, false, Some("unknown permission outcome")),
                    },
                    Err(e) => unavailable(&format!("ACP client permission request failed: {e}")),
                }
            }
        })?;
        host.kernel.on(ctx_id, event, f, 0)?;
    }
    Ok(())
}
