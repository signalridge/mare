//! Approvals answered by the host: policy listeners that forward to `approval.request`.

use super::*;

struct ActiveApprovalGuard {
    relay: Weak<ApprovalRelay>,
}

impl ActiveApprovalGuard {
    fn enter(relay: &Rc<ApprovalRelay>) -> Self {
        relay.active_approvals.set(relay.active_approvals.get() + 1);
        Self { relay: Rc::downgrade(relay) }
    }
}

impl Drop for ActiveApprovalGuard {
    fn drop(&mut self) {
        let Some(relay) = self.relay.upgrade() else {
            return;
        };
        let prev = relay.active_approvals.get();
        relay.active_approvals.set(prev.saturating_sub(1));
        if relay.active_approvals.get() == 0
            && !relay.has_target()
            && let Some(rpc) = relay.rpc()
        {
            relay.release_now(&rpc);
        }
    }
}

/// Collect preview text (unified diffs and text preview blocks) from the shared
/// `info.approval_detail.preview` payload for RPC clients.
fn approval_detail_preview_text(info: &J) -> Option<String> {
    let blocks = info.pointer("/approval_detail/preview").and_then(J::as_array)?;
    let mut parts = Vec::new();
    for block in blocks {
        match block.get("type").and_then(J::as_str) {
            Some("diff") => {
                if let Some(unified) = block.get("unified").and_then(J::as_str).filter(|s| !s.is_empty()) {
                    parts.push(unified.to_string());
                }
            }
            Some("text") => {
                if let Some(text) = block.get("text").and_then(J::as_str).filter(|s| !s.is_empty()) {
                    parts.push(text.to_string());
                }
            }
            _ => {}
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn non_empty_origin_field(v: &J, key: &str) -> Option<String> {
    v.get(key).and_then(J::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn extract_approval_origin(raw: Option<&J>) -> Option<proto::ApprovalOrigin> {
    let v = raw.filter(|v| v.is_object())?;
    let origin = proto::ApprovalOrigin {
        subagent_id: non_empty_origin_field(v, "subagent_id"),
        agent_id: non_empty_origin_field(v, "agent_id"),
        name: non_empty_origin_field(v, "name"),
        label: non_empty_origin_field(v, "label"),
        task: non_empty_origin_field(v, "task"),
        run_id: non_empty_origin_field(v, "run_id"),
        phase: non_empty_origin_field(v, "phase"),
        parent_session_id: non_empty_origin_field(v, "parent_session_id"),
        parent_session_epoch: non_empty_origin_field(v, "parent_session_epoch"),
    };
    (origin != proto::ApprovalOrigin::default()).then_some(origin)
}

fn format_origin_who(o: &proto::ApprovalOrigin) -> String {
    let primary = o
        .label
        .as_deref()
        .or(o.name.as_deref())
        .or(o.agent_id.as_deref())
        .or(o.subagent_id.as_deref())
        .unwrap_or("sub-agent");
    let mut parts = vec![primary.to_string()];
    let mut add = |v: Option<String>| {
        if let Some(s) = v
            && !parts.iter().any(|p| p == &s)
        {
            parts.push(s);
        }
    };
    add(o.run_id.as_deref().map(|r| format!("run {r}")));
    add(o.phase.clone());
    add(o.task.clone());
    parts.join(" · ")
}

fn approval_wait_title(params: &proto::ApprovalRequestParams) -> String {
    let base = if params.kind == "network" {
        match params.host.as_deref().filter(|s| !s.is_empty()) {
            Some(host) => format!("Allow network {host}?"),
            None => "Allow network?".to_string(),
        }
    } else {
        let tool = params.tool.as_deref().filter(|s| !s.is_empty()).unwrap_or("tool");
        format!("Allow {tool}?")
    };
    match params.origin.as_ref() {
        Some(origin) => format!("[{}] {base}", format_origin_who(origin)),
        None => base,
    }
}

/// Prefer the tool-authored `approval_detail.preview` over raw arguments so a tool with an
/// ordinary `arguments.input` description and a real preview never sends `input` as a diff.
fn resolve_approval_diff(args: &J, info: &J) -> Option<String> {
    let s = |v: &J, k: &str| v.get(k).and_then(J::as_str).filter(|x| !x.is_empty()).map(str::to_string);
    approval_detail_preview_text(info).or_else(|| s(args, "patch")).or_else(|| s(args, "diff"))
}

/// `capabilities.approvals` as (re-)`initialize` sets it: the forwarding voters are registered
/// when it turns on and released when it turns off; an unchanged value keeps what is there.
/// Turning it off also ends the approvals the host is being asked right now: each ends
/// unanswered, a deny.
pub(super) fn set_approvals_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    relay: Option<&Rc<ApprovalRelay>>,
    on: bool,
) -> mlua::Result<()> {
    if !on {
        if !host.answerer.has_approval_voters(conn.id) {
            return Ok(());
        }
        for release in host.answerer.take_approval_voters(conn.id) {
            if let Err(e) = release.call::<()>(()) {
                tracing::warn!("approval voter release: {e}");
            }
        }
        conn.cancel_pending_for_session(Some(methods::APPROVAL_REQUEST), session_id, "approvals capability withdrawn");
        return Ok(());
    }
    let Some(relay) = relay else {
        return Err(mlua::Error::runtime("missing approval relay for host"));
    };
    if host.answerer.has_approval_voters(conn.id) {
        relay.bind_conn(conn);
        return Ok(());
    }
    subscribe_approvals_on(conn, session_id, host, relay)
}

/// The host answers approvals (`capabilities.approvals`, primary connection): a `tool/approval-host`
/// (fallback after policy/hook `tool/approval` listeners, and required for human-only approvals)
/// and a `net/approval` policy listener on the relay ctx forward to `approval.request`.
/// Fail-closed: no answer / invalid answer / disconnect = deny.
fn subscribe_approvals_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    relay: &Rc<ApprovalRelay>,
) -> mlua::Result<()> {
    let lua = host.lua();
    let install_voters = relay.releases.borrow().is_empty();
    let ctx = if install_voters { Some(super::tree_hooks::connection_table_on(host, relay.ctx_id)?) } else { None };
    relay.bind_conn(conn);
    if let Some(ctx) = ctx {
        for (event, kind) in [("tool/approval-host", "tool"), ("net/approval-host", "network")] {
            let weak_relay = Rc::downgrade(relay);
            let sid = session_id.to_owned();
            let f = mare_shared::lua::reg::internal_async_fn(lua, move |lua, args: MultiValue| {
                let weak_relay = weak_relay.clone();
                let sid = sid.clone();
                async move {
                    // the host's answer (five approval decisions) as a policy vote:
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
                        t.set("source", "user")?;
                        t.set("reason", reason)?;
                        Ok(Value::Table(t))
                    };
                    // nobody can answer: `unavailable`
                    let unavailable = |reason: &str| -> mlua::Result<Value> {
                        let t = lua.create_table()?;
                        t.set("decision", "deny")?;
                        t.set("unavailable", true)?;
                        t.set("source", "none")?;
                        t.set("reason", reason)?;
                        Ok(Value::Table(t))
                    };
                    let Some(relay) = weak_relay.upgrade() else {
                        return unavailable("RPC host disconnected");
                    };
                    let (Some(rpc), Some(host)) = (relay.rpc(), relay.host()) else {
                        return unavailable("RPC host disconnected");
                    };
                    let _active_guard = ActiveApprovalGuard::enter(&relay);
                    let identity = host.kernel.event_log().session_identity();
                    let sid = identity.0.clone().filter(|s| !s.is_empty()).unwrap_or(sid);
                    let host_key = relay.host_key;
                    let can_park = |c: &Conn, rev: u64| {
                        !c.approvals_revoked_on(host_key)
                            && ((c.transport_dropped.get() && c.cap_revision.get() == rev) || c.replaced_on(host_key))
                    };
                    enum EntryState {
                        Live(Rc<Conn>, u64),
                        Park(Option<mare_host::ConnId>),
                    }
                    let entry_state = match relay.current_target() {
                        Some(t) => match t.conn.upgrade() {
                            Some(c)
                                if !c.closed.get()
                                    && c.cap_revision.get() == t.cap_revision
                                    && c.is_answerer_on(&host)
                                    && c.caps.borrow().approvals
                                    && access::authorize(&c, &host, access::Op::Answerer).is_allowed() =>
                            {
                                EntryState::Live(c, t.cap_revision)
                            }
                            Some(c)
                                if can_park(&c, t.cap_revision) && !rpc.approval_reconnect_grace.get().is_zero() =>
                            {
                                EntryState::Park(Some(c.id))
                            }
                            Some(c)
                                if !c.is_answerer_on(&host)
                                    || !c.caps.borrow().approvals
                                    || !access::authorize(&c, &host, access::Op::Answerer).is_allowed() =>
                            {
                                return unavailable("RPC host withdrew capabilities.approvals");
                            }
                            _ => return unavailable("RPC host disconnected"),
                        },
                        None => {
                            if relay.parkable_on_grace() && !rpc.approval_reconnect_grace.get().is_zero() {
                                EntryState::Park(None)
                            } else {
                                return unavailable("RPC host disconnected");
                            }
                        }
                    };
                    let args = mare_kernel::strip_event_envelope(args);
                    if kind != "tool" && args.len() > 1 {
                        return vote("deny", Some(format!("{kind} approval accepts at most 1 arguments")), None);
                    }
                    let event = format!("{kind}/approval");
                    let projected = match mare_kernel::project_event_args_on(&host.kernel, &event, args) {
                        Ok(projected) => projected,
                        Err(e) => {
                            return vote("deny", Some(format!("approval argument conversion failed: {e}")), None);
                        }
                    };
                    let cancel = projected.cancel_token;
                    let mut a = projected.json_args;
                    a.resize(3, J::Null);
                    let s = |v: &J, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
                    let approval_id = a[0]
                        .get("approval_binding")
                        .and_then(|binding| binding.get("request"))
                        .and_then(|id| id.as_str())
                        .filter(|id| !id.is_empty())
                        .map(str::to_string);
                    let turn_id = match s(&a[0], "turn_id").filter(|id| !id.is_empty()) {
                        Some(id) => Some(id),
                        None => {
                            let state = if let Some(c) = cancel.as_ref() {
                                tokio::select! {
                                    biased;
                                    _ = c.cancelled() => None,
                                    s = host.state() => Some(s),
                                }
                            } else {
                                Some(host.state().await)
                            };
                            state
                                .as_ref()
                                .and_then(|st| st.get("turn_id"))
                                .and_then(J::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                        }
                    };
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
                            match info
                                .pointer("/approval_detail/scope/permission_scope")
                                .and_then(J::as_str)
                                .map(str::to_string)
                                .or_else(|| s(verdict, "permission_scope"))
                                .or_else(|| s(&args, "scope"))
                            {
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
                        let command_argv = info
                            .pointer("/approval_detail/command_argv")
                            .and_then(J::as_array)
                            .map(|arr| arr.iter().filter_map(J::as_str).map(str::to_string).collect::<Vec<_>>())
                            .filter(|v| !v.is_empty());
                        let command = command_argv
                            .as_deref()
                            .and_then(mare_binding::approval::format_argv)
                            .or_else(|| {
                                info.pointer("/approval_detail/command")
                                    .and_then(J::as_str)
                                    .filter(|v| !v.is_empty())
                                    .map(str::to_string)
                            })
                            .or_else(|| s(&args, "command"));
                        let diff = resolve_approval_diff(&args, info);
                        proto::ApprovalRequestParams {
                            session_id: sid.clone(),
                            turn_id,
                            kind: kind.into(),
                            approval_id,
                            tool_call_id: s(call, "id"),
                            tool: s(call, "name"),
                            command,
                            command_argv,
                            diff,
                            requested_permissions,
                            scope,
                            arguments: args,
                            cwd: s(call, "cwd").unwrap_or_else(|| host.cwd.to_string_lossy().into()),
                            environment: mare_binding::approval::approval_environment(info),
                            reason: s(verdict, "reason"),
                            side_effect: s(info, "side_effect"),
                            unconfined: info.get("unconfined").and_then(|v| v.as_bool()).unwrap_or(false),
                            proposed_amendment: verdict.get("amendment").cloned().filter(|v| !v.is_null()),
                            session_allowed: Some(mare_binding::approval::session_allowed(call, info, verdict)),
                            origin: extract_approval_origin(call.get("origin").or_else(|| info.get("origin"))),
                            host: None,
                        }
                    } else {
                        // ({host, port, reason?})
                        let req = &a[0];
                        let peer_host = match (s(req, "host"), req.get("port").and_then(|p| p.as_u64())) {
                            (Some(h), Some(p)) => Some(format!("{h}:{p}")),
                            (h, _) => h,
                        };
                        proto::ApprovalRequestParams {
                            session_id: sid.clone(),
                            turn_id,
                            kind: kind.into(),
                            approval_id,
                            host: peer_host,
                            cwd: host.cwd.to_string_lossy().into(),
                            reason: s(req, "reason"),
                            origin: extract_approval_origin(req.get("origin")),
                            // A network `allow_session` is always cached for the session.
                            session_allowed: Some(true),
                            ..Default::default()
                        }
                    };
                    let wait_title = approval_wait_title(&params);
                    let params_json = match serde_json::to_value(params) {
                        Ok(v) => v,
                        Err(e) => {
                            return vote("deny", Some(format!("approval params serialization failed: {e}")), None);
                        }
                    };
                    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                        return unavailable("RPC host: no answer to approval.request");
                    }
                    if host.kernel.event_log().session_identity() != identity {
                        return unavailable("session changed before approval.request");
                    }
                    // One wait spans parking, flushing, sending, and any reconnect resends so
                    // `status/changed` stays `blocked` until this approval finishes on any path.
                    let wait_guard = host.begin_ui_wait("approval", Some(wait_title)).await;
                    let out = async {
                        let (mut cur_conn, mut cur_cap_rev) = match entry_state {
                            EntryState::Live(conn, rev) => (conn, rev),
                            EntryState::Park(exclude) => {
                                if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                    return unavailable("RPC host: no answer to approval.request");
                                }
                                if host.kernel.event_log().session_identity() != identity {
                                    return unavailable("session changed before approval.request");
                                }
                                let Some(pair) = rpc
                                    .wait_for_reattached_answerer(
                                        AnswererWaitKind::Approval,
                                        &host,
                                        &sid,
                                        &identity,
                                        exclude,
                                        cancel.as_ref(),
                                    )
                                    .await
                                else {
                                    return unavailable("RPC host disconnected");
                                };
                                pair
                            }
                        };
                        let v = loop {
                            // Drain already-queued kernel tap events (notably `approval/requested`) onto the
                            // wire before emitting the `approval.request` callback so clients observe the
                            // lifecycle event before the interactive prompt.
                            let flushed = if let Some(c) = cancel.as_ref() {
                                tokio::select! {
                                    biased;
                                    _ = c.cancelled() => false,
                                    ok = cur_conn.flush_events() => ok,
                                }
                            } else {
                                cur_conn.flush_events().await
                            };
                            #[cfg(test)]
                            tests::wait_flush_gate().await;
                            if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return unavailable("RPC host: no answer to approval.request");
                            }
                            if host.kernel.event_log().session_identity() != identity {
                                return unavailable("session changed before approval.request");
                            }
                            if !flushed {
                                if can_park(&cur_conn, cur_cap_rev)
                                    && let Some((next_conn, next_rev)) = rpc
                                        .wait_for_reattached_answerer(
                                            AnswererWaitKind::Approval,
                                            &host,
                                            &sid,
                                            &identity,
                                            Some(cur_conn.id),
                                            cancel.as_ref(),
                                        )
                                        .await
                                {
                                    cur_conn = next_conn;
                                    cur_cap_rev = next_rev;
                                    continue;
                                }
                                return unavailable("RPC host: no answer to approval.request");
                            }
                            if cur_conn.closed.get()
                                || cur_conn.cap_revision.get() != cur_cap_rev
                                || !cur_conn.is_answerer_on(&host)
                                || !cur_conn.caps.borrow().approvals
                                || !access::authorize(&cur_conn, &host, access::Op::Answerer).is_allowed()
                            {
                                if can_park(&cur_conn, cur_cap_rev)
                                    && let Some((next_conn, next_rev)) = rpc
                                        .wait_for_reattached_answerer(
                                            AnswererWaitKind::Approval,
                                            &host,
                                            &sid,
                                            &identity,
                                            Some(cur_conn.id),
                                            cancel.as_ref(),
                                        )
                                        .await
                                {
                                    cur_conn = next_conn;
                                    cur_cap_rev = next_rev;
                                    continue;
                                }
                                return unavailable("RPC host withdrew capabilities.approvals");
                            }
                            let request = cur_conn.call_result_tagged(
                                methods::APPROVAL_REQUEST,
                                Some(sid.clone()),
                                None,
                                params_json.clone(),
                                cur_conn.approval_timeout.get(),
                            );
                            let result = if let Some(c) = cancel.as_ref() {
                                tokio::select! {
                                    biased;
                                    _ = c.cancelled() => None,
                                    value = request => if c.is_cancelled() { None } else { Some(value) },
                                }
                            } else {
                                Some(request.await)
                            };
                            if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return unavailable("RPC host: no answer to approval.request");
                            }
                            if host.kernel.event_log().session_identity() != identity {
                                return unavailable("session changed during approval.request");
                            }
                            match result {
                                Some(Ok(v)) => {
                                    if cur_conn.closed.get()
                                        || cur_conn.cap_revision.get() != cur_cap_rev
                                        || !cur_conn.is_answerer_on(&host)
                                        || !cur_conn.caps.borrow().approvals
                                        || !access::authorize(&cur_conn, &host, access::Op::Answerer).is_allowed()
                                    {
                                        if can_park(&cur_conn, cur_cap_rev)
                                            && let Some((next_conn, next_rev)) = rpc
                                                .wait_for_reattached_answerer(
                                                    AnswererWaitKind::Approval,
                                                    &host,
                                                    &sid,
                                                    &identity,
                                                    Some(cur_conn.id),
                                                    cancel.as_ref(),
                                                )
                                                .await
                                        {
                                            cur_conn = next_conn;
                                            cur_cap_rev = next_rev;
                                            continue;
                                        }
                                        return unavailable("RPC host withdrew capabilities.approvals");
                                    }
                                    break v;
                                }
                                Some(Err(mare_kernel::ServiceCallError::CallbackTimeout)) => {
                                    if cur_conn.closed.get()
                                        || cur_conn.cap_revision.get() != cur_cap_rev
                                        || !cur_conn.is_answerer_on(&host)
                                        || !cur_conn.caps.borrow().approvals
                                        || !access::authorize(&cur_conn, &host, access::Op::Answerer).is_allowed()
                                    {
                                        return unavailable("RPC host withdrew capabilities.approvals");
                                    }
                                    return unavailable("RPC host: no answer to approval.request");
                                }
                                Some(Err(_)) | None => {
                                    if can_park(&cur_conn, cur_cap_rev)
                                        && let Some((next_conn, next_rev)) = rpc
                                            .wait_for_reattached_answerer(
                                                AnswererWaitKind::Approval,
                                                &host,
                                                &sid,
                                                &identity,
                                                Some(cur_conn.id),
                                                cancel.as_ref(),
                                            )
                                            .await
                                    {
                                        cur_conn = next_conn;
                                        cur_cap_rev = next_rev;
                                        continue;
                                    }
                                    if cur_conn.closed.get()
                                        || cur_conn.cap_revision.get() != cur_cap_rev
                                        || !cur_conn.is_answerer_on(&host)
                                        || !cur_conn.caps.borrow().approvals
                                        || !access::authorize(&cur_conn, &host, access::Op::Answerer).is_allowed()
                                    {
                                        return unavailable("RPC host withdrew capabilities.approvals");
                                    }
                                    return unavailable("RPC host: no answer to approval.request");
                                }
                            }
                        };
                        match serde_json::from_value::<proto::ApprovalRequestResult>(v) {
                            Ok(r) => {
                                let decision = r.decision.as_str().to_string();
                                let reason = if matches!(decision.as_str(), "deny" | "abort") {
                                    let trimmed = r.reason.as_deref().map(str::trim).unwrap_or("");
                                    if trimmed.is_empty() {
                                        Some("declined by the user".to_string())
                                    } else if trimmed.starts_with("declined by the user") {
                                        Some(trimmed.to_string())
                                    } else {
                                        Some(format!("declined by the user: {trimmed}"))
                                    }
                                } else {
                                    r.reason
                                };
                                let result = vote(&decision, reason, r.amendment)?;
                                if let Value::Table(ref t) = result {
                                    t.set("source", "host")?;
                                    if matches!(decision.as_str(), "allow" | "allow_session" | "allow_amend")
                                        && let Some(binding) = a[0]
                                            .get("approval_binding")
                                            .and_then(mare_binding::approval::Binding::from_json)
                                    {
                                        let arguments = if kind == "tool" {
                                            a[0].get("arguments").cloned().unwrap_or(J::Null)
                                        } else {
                                            J::Null
                                        };
                                        let token = mare_binding::approval::issue(&lua, binding, arguments, &decision);
                                        t.set("human_approval", token)?;
                                    }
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
                    .await;
                    wait_guard.finish().await;
                    out
                }
            })?;
            let opts = mare_kernel::HostVoter { timeout: Some(std::time::Duration::ZERO), ..Default::default() };
            match host.kernel.host_voter(&ctx, relay.ctx_id, event, f, opts) {
                Ok(release) => relay.releases.borrow_mut().push(release),
                Err(err) => {
                    relay.release_now(&conn.rpc);
                    return Err(err);
                }
            }
        }
    }
    let weak_relay = Rc::downgrade(relay);
    let weak_rpc = Rc::downgrade(&conn.rpc);
    let weak_conn = Rc::downgrade(conn);
    let conn_id = conn.id;
    let release_hook = mare_shared::lua::reg::internal_sync_fn(lua, move |_, _: MultiValue| {
        if let Some(relay) = weak_relay.upgrade() {
            relay.on_conn_released(weak_rpc.upgrade().as_deref(), conn_id, weak_conn.upgrade().as_deref());
        }
        Ok(())
    })?;
    if !host.answerer.push_approval_voter(conn.id, release_hook) {
        relay.on_conn_released(Some(&conn.rpc), conn.id, Some(conn));
        return Err(mlua::Error::runtime("connection does not hold host answerer slot"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use tokio::sync::oneshot;

    std::thread_local! {
        static FLUSH_GATE: std::cell::RefCell<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) async fn wait_flush_gate() {
        let pair = FLUSH_GATE.with(|cell| cell.borrow_mut().take());
        if let Some((entered, release)) = pair {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    pub(in crate::rpc) fn arm_flush_gate() -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        FLUSH_GATE.with(|cell| {
            *cell.borrow_mut() = Some((entered_tx, release_rx));
        });
        (entered_rx, release_tx)
    }

    pub(in crate::rpc) fn clear_flush_gate() {
        FLUSH_GATE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    #[test]
    fn resolve_approval_diff_prefers_preview_text_and_diff_over_plain_input_argument() {
        let args = serde_json::json!({ "input": "Plain description of what to change" });
        let info_text_preview = serde_json::json!({
            "approval_detail": {
                "preview": [
                    { "type": "text", "text": "--- a/file.txt\n+++ b/file.txt\n-old\n+new" }
                ]
            }
        });
        assert_eq!(
            super::resolve_approval_diff(&args, &info_text_preview).as_deref(),
            Some("--- a/file.txt\n+++ b/file.txt\n-old\n+new"),
            "RPC diff must use tool text preview instead of arbitrary arguments.input"
        );

        let info_diff_preview = serde_json::json!({
            "approval_detail": {
                "preview": [
                    { "type": "diff", "path": "/repo/file.txt", "unified": "@@ -1 +1 @@\n-a\n+b" }
                ]
            }
        });
        assert_eq!(
            super::resolve_approval_diff(&args, &info_diff_preview).as_deref(),
            Some("@@ -1 +1 @@\n-a\n+b"),
            "RPC diff must use unified diff preview ahead of arguments.input"
        );

        assert_eq!(
            super::resolve_approval_diff(&args, &serde_json::json!({})),
            None,
            "arbitrary arguments.input without preview must not be treated as a diff"
        );
        assert_eq!(
            super::resolve_approval_diff(&serde_json::json!({ "patch": "--- a/x\n+++ b/x" }), &serde_json::json!({}))
                .as_deref(),
            Some("--- a/x\n+++ b/x"),
            "explicit patch argument still falls back when no preview is present"
        );
    }
}
