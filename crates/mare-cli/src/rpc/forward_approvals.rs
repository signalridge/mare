//! Approvals answered by the host: policy listeners that forward to `approval.request`.

use super::*;

/// The host answers approvals (`capabilities.approvals`, primary connection): a `tool/approval`
/// and a `net/approval` policy listener on the connection ctx forward to `approval.request`.
/// Fail-closed: no answer / invalid answer / disconnect = deny (SPEC §3.6).
pub(super) fn subscribe_approvals(conn: &Rc<Conn>) -> mlua::Result<()> {
    let lua = conn.host.lua();
    for (event, kind) in [("tool/approval", "tool"), ("net/approval", "network")] {
        let weak = Rc::downgrade(conn);
        let f = lua.create_async_function(move |lua, args: MultiValue| {
            let weak = weak.clone();
            async move {
                // the host's answer (five approval decisions) as a policy vote (SPEC §3.2/§3.6):
                // allow-class → {decision = "allow", grant}, abort → {decision = "deny", abort}
                let vote = |d: &str, reason: Option<String>, amendment: Option<J>| -> mlua::Result<Value> {
                    let t = lua.create_table()?;
                    match d {
                        "allow" | "allow_session" | "allow_amend" => {
                            t.set("decision", "allow")?;
                            t.set("grant", d)?;
                            if let Some(a) = amendment.filter(|a| a.is_object()) {
                                t.set("amendment", json_to_lua(&lua, &a)?)?;
                            }
                        }
                        "abort" => {
                            t.set("decision", "deny")?;
                            t.set("abort", true)?;
                        }
                        _ => t.set("decision", "deny")?,
                    }
                    t.set("reason", reason)?;
                    Ok(Value::Table(t))
                };
                // nobody can answer: `unavailable` (a deny that's recorded as such, SPEC §3.2)
                let unavailable = |reason: &str| -> mlua::Result<Value> {
                    let t = lua.create_table()?;
                    t.set("decision", "deny")?;
                    t.set("unavailable", true)?;
                    t.set("reason", reason)?;
                    Ok(Value::Table(t))
                };
                let Some(conn) = weak.upgrade() else {
                    return unavailable("RPC host disconnected");
                };
                let cancel = args.get(3).and_then(|v| match v {
                    Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                    _ => None,
                });
                let mut a: Vec<J> = args.into_iter().take(3).map(|v| lua_to_json(&lua, v).unwrap_or(J::Null)).collect();
                a.resize(3, J::Null);
                let s = |v: &J, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
                let params = if kind == "tool" {
                    // (call, info, verdict)
                    let (call, info, verdict) = (&a[0], &a[1], &a[2]);
                    let args = call.get("arguments").cloned().unwrap_or(J::Null);
                    proto::ApprovalRequestParams {
                        kind: kind.into(),
                        call_id: s(call, "id"),
                        tool: s(call, "name"),
                        command: s(&args, "command"),
                        diff: s(&args, "patch").or_else(|| s(&args, "input")).or_else(|| s(&args, "diff")),
                        arguments: args,
                        cwd: s(call, "cwd").unwrap_or_else(|| conn.host.cwd.to_string_lossy().into()),
                        reason: s(verdict, "reason"),
                        side_effect: s(info, "side_effect"),
                        unconfined: info.get("unconfined").and_then(|v| v.as_bool()).unwrap_or(false),
                        proposed_amendment: verdict.get("amendment").cloned().filter(|v| !v.is_null()),
                        host: None,
                    }
                } else {
                    // ({host, port, reason?})
                    let req = &a[0];
                    let host = match (s(req, "host"), req.get("port").and_then(|p| p.as_u64())) {
                        (Some(h), Some(p)) => Some(format!("{h}:{p}")),
                        (h, _) => h,
                    };
                    proto::ApprovalRequestParams {
                        kind: kind.into(),
                        host,
                        cwd: conn.host.cwd.to_string_lossy().into(),
                        reason: s(req, "reason"),
                        ..Default::default()
                    }
                };
                let request = conn.call_with_timeout(
                    methods::APPROVAL_REQUEST,
                    serde_json::to_value(params).unwrap_or(J::Null),
                    conn.approval_timeout.get(),
                );
                let result = if let Some(cancel) = cancel {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        value = request => if cancel.is_cancelled() { None } else { value },
                    }
                } else {
                    request.await
                };
                let Some(v) = result else {
                    return unavailable("RPC host: no answer to approval.request");
                };
                match serde_json::from_value::<proto::ApprovalRequestResult>(v) {
                    Ok(r) => vote(r.decision.as_str(), r.reason, r.amendment),
                    Err(e) => vote("deny", Some(format!("RPC host: invalid approval answer: {e}")), None),
                }
            }
        })?;
        conn.host.kernel.on(conn.ctx_id, event, f, 0)?;
    }
    Ok(())
}
