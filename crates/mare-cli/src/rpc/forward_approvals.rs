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
                let max_args = if kind == "tool" { 4 } else { 1 };
                if args.len() > max_args {
                    return vote("deny", Some(format!("{kind} approval accepts at most {max_args} arguments")), None);
                }
                let cancel = if kind == "tool" {
                    match args.get(3) {
                        None | Some(Value::Nil) => None,
                        Some(Value::UserData(ud)) => match ud.borrow::<mare_binding::task::Token>() {
                            Ok(t) => Some(t.0.clone()),
                            Err(_) => {
                                return vote(
                                    "deny",
                                    Some("tool/approval 4th argument must be nil or task token".into()),
                                    None,
                                );
                            }
                        },
                        Some(_) => {
                            return vote(
                                "deny",
                                Some("tool/approval 4th argument must be nil or task token".into()),
                                None,
                            );
                        }
                    }
                } else {
                    None
                };
                let mut a = Vec::with_capacity(3);
                for v in args.into_iter().take(3) {
                    let json = match v {
                        Value::Nil => J::Null,
                        other => match mare_shared::lua::strict_lua_to_json(&lua, other) {
                            Ok(j) => j,
                            Err(e) => {
                                return vote("deny", Some(format!("approval argument conversion failed: {e}")), None);
                            }
                        },
                    };
                    a.push(json);
                }
                a.resize(3, J::Null);
                let s = |v: &J, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
                let params = if kind == "tool" {
                    // (call, info, verdict)
                    let (call, info, verdict) = (&a[0], &a[1], &a[2]);
                    let args = call.get("arguments").cloned().unwrap_or(J::Null);
                    let profile = verdict
                        .get("requested_permissions")
                        .filter(|v| !v.is_null())
                        .or_else(|| args.get("additional_permissions"));
                    let requested_permissions = match profile {
                        Some(value) => match serde_json::from_value::<proto::PermissionProfile>(value.clone()) {
                            Ok(profile) => Some(profile),
                            Err(e) => return vote("deny", Some(format!("invalid permission request: {e}")), None),
                        },
                        None => None,
                    };
                    let scope = if requested_permissions.is_some() {
                        match s(verdict, "permission_scope").or_else(|| s(&args, "scope")) {
                            Some(scope) => {
                                match serde_json::from_value::<proto::PermissionGrantScope>(J::String(scope)) {
                                    Ok(scope) => Some(scope),
                                    Err(e) => {
                                        return vote("deny", Some(format!("invalid permission scope: {e}")), None);
                                    }
                                }
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    proto::ApprovalRequestParams {
                        kind: kind.into(),
                        call_id: s(call, "id"),
                        tool: s(call, "name"),
                        command: s(&args, "command"),
                        diff: s(&args, "patch").or_else(|| s(&args, "input")).or_else(|| s(&args, "diff")),
                        requested_permissions,
                        scope,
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
                let params_json = match serde_json::to_value(params) {
                    Ok(v) => v,
                    Err(e) => {
                        return vote("deny", Some(format!("approval params serialization failed: {e}")), None);
                    }
                };
                let request =
                    conn.call_with_timeout(methods::APPROVAL_REQUEST, params_json, conn.approval_timeout.get());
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
                    Ok(r) => {
                        let result = vote(r.decision.as_str(), r.reason, r.amendment)?;
                        if let Value::Table(ref t) = result {
                            if let Some(permissions) = r.permissions {
                                t.set(
                                    "permissions",
                                    json_to_lua(
                                        &lua,
                                        &serde_json::to_value(permissions).map_err(mlua::Error::external)?,
                                    )?,
                                )?;
                            }
                            if let Some(scope) = r.scope {
                                t.set("scope", scope.as_str())?;
                            }
                        }
                        Ok(result)
                    }
                    Err(e) => vote("deny", Some(format!("RPC host: invalid approval answer: {e}")), None),
                }
            }
        })?;
        conn.host.kernel.on(conn.ctx_id, event, f, 0)?;
    }
    Ok(())
}
