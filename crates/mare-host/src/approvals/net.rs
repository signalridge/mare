//! Network approval: a sandboxed process asking for a host outside the allow list.

use std::sync::Arc;

use mlua::{MultiValue, Value};

use crate::Host;

async fn recheck_net_policy(
    h: &Host,
    host: &str,
    port: u16,
    reply: &mut tokio::sync::oneshot::Sender<bool>,
    session_cancel: &tokio_util::sync::CancellationToken,
) -> bool {
    for _ in 0..4 {
        if session_cancel.is_cancelled() {
            return true;
        }
        let check_epoch = h.kernel.policy_epoch();
        if h.kernel.voter_count("net/approval") > 0 {
            let lua = h.lua();
            let Ok(t) = lua.create_table() else {
                return true;
            };
            let _ = t.set("host", host);
            let _ = t.set("port", port);
            let check = h.kernel.policy("net/approval", MultiValue::from_vec(vec![Value::Table(t)]));
            let denied = tokio::select! {
                biased;
                _ = reply.closed() => true,
                _ = session_cancel.cancelled() => true,
                res = check => match res {
                    Ok(vote) => {
                        let d = vote.get::<String>("decision").map(|d| d == "deny").unwrap_or(true);
                        d || net_vote_violates_sandbox(lua, &vote, host, port, &h.cwd).unwrap_or(true)
                    }
                    Err(_) => true,
                },
            };
            if denied {
                return true;
            }
        }
        if h.kernel.policy_epoch() == check_epoch {
            return session_cancel.is_cancelled();
        }
    }
    true
}

impl Host {
    /// Network approval: a sandboxed process asking for a host outside the allow
    /// list becomes a `net/approval` policy vote (fail-closed; nobody listening = refused).
    /// `allow_session` / `allow_amend` are cached per session and host:port;
    /// every outcome is reported as `approval/requested` and `approval/resolved`.
    pub(crate) fn install_net_approver(self: &Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<mare_binding::netproxy::NetAsk>(256);
        mare_binding::netproxy::set_approver(self.lua(), Some(mare_binding::netproxy::NetApprover::new(tx)));
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            let mut cache: std::collections::HashSet<(String, String, u16)> = Default::default();
            let origin_matches =
                |current: &(Option<String>, String), origin: Option<&mare_binding::netauth::NetAskOrigin>| match origin
                {
                    Some(o) => o.session_id == current.0 && o.session_epoch == current.1,
                    None => true,
                };
            while let Some(mut ask) = rx.recv().await {
                if ask.reply.is_closed() {
                    continue;
                }
                let Some(h) = weak.upgrade() else {
                    let _ = ask.reply.send(false);
                    continue;
                };
                let current_identity = h.kernel.event_log().session_identity();
                if !origin_matches(&current_identity, ask.origin.as_ref()) {
                    let approval_id = mare_binding::codec::random_hex(16);
                    h.emit_approval_pair(
                        &approval_id,
                        "network",
                        None,
                        Some(serde_json::json!({ "host": ask.host, "port": ask.port })),
                        None,
                        false,
                        &serde_json::json!({
                            "call": { "tool_call_id": "", "name": "network" },
                            "decision": "deny",
                            "source": "cancelled",
                        }),
                    )
                    .await;
                    let _ = ask.reply.send(false);
                    continue;
                }
                let (frozen_sid, frozen_epoch) = match &ask.origin {
                    Some(o) => (o.session_id.as_deref().unwrap_or("").to_string(), o.session_epoch.clone()),
                    None => (current_identity.0.as_deref().unwrap_or("").to_string(), current_identity.1.clone()),
                };
                let revision = match h.service_table(mare_shared::APPROVALS_SERVICE_NAME) {
                    Some(service) => match service.get::<mlua::Function>("version") {
                        Ok(f) => match f.call_async::<String>(service).await {
                            Ok(version) => version,
                            Err(_) => {
                                let _ = ask.reply.send(false);
                                continue;
                            }
                        },
                        Err(_) => {
                            let _ = ask.reply.send(false);
                            continue;
                        }
                    },
                    None => "disabled".into(),
                };
                let perm_revision = async |host: &Self| -> u64 {
                    let Some(service) = host.service_table(mare_shared::PERMISSIONS_SERVICE_NAME) else {
                        return 0;
                    };
                    let Ok(f) = service.get::<mlua::Function>("policy_revision") else {
                        return 0;
                    };
                    f.call_async::<u64>(service).await.unwrap_or(0)
                };
                let mut epoch = h.kernel.policy_epoch();
                let mut perm_rev = perm_revision(&h).await;
                let mut sb_gen = mare_binding::ossandbox::generation(h.lua());
                let mut key = (
                    format!("{frozen_sid}:{frozen_epoch}:{revision}:{epoch}:{perm_rev}:{sb_gen}"),
                    ask.host.clone(),
                    ask.port,
                );
                let session_cancel = h.session_cancel_token();
                if cache.contains(&key) {
                    // Re-evaluate mandatory net/approval vetoes even on a cached session grant
                    // so dynamic listener state or deny precedence still blocks.
                    let vetoed = recheck_net_policy(&h, &ask.host, ask.port, &mut ask.reply, &session_cancel).await;
                    let still_same_session = !session_cancel.is_cancelled()
                        && origin_matches(&h.kernel.event_log().session_identity(), ask.origin.as_ref());
                    if vetoed || !still_same_session {
                        let approval_id = mare_binding::codec::random_hex(16);
                        h.emit_approval_pair(
                            &approval_id,
                            "network",
                            None,
                            Some(serde_json::json!({ "host": ask.host, "port": ask.port })),
                            None,
                            false,
                            &serde_json::json!({
                                "call": { "tool_call_id": "", "name": "network" },
                                "decision": "deny",
                                "source": if still_same_session { "policy" } else { "cancelled" },
                            }),
                        )
                        .await;
                        let _ = ask.reply.send(false);
                        continue;
                    }
                    let _ = ask.reply.send(true);
                    continue;
                }
                let approval_id = mare_binding::codec::random_hex(16);
                let req_opts = h.lua().create_table().ok();
                if let Some(opts) = &req_opts {
                    let _ = opts.set("approval_id", approval_id.as_str());
                    let _ = opts.set("emit_resolved", false);
                }
                // If the proxy client disappears or the originating session switches/cancels,
                // drop the policy wait immediately so stale grants never leak across sessions.
                let answer = tokio::select! {
                    biased;
                    _ = ask.reply.closed() => None,
                    _ = session_cancel.cancelled() => None,
                    answer = h.ask_net(&ask.host, ask.port, req_opts.as_ref()) => Some(answer),
                };
                let (mut allowed, mut decision, mut source) = match answer {
                    Some(Ok((d, grant, src))) => {
                        let ok = matches!(d.as_str(), "allow" | "allow_session" | "allow_amend");
                        (ok, if ok { grant } else { d }, src)
                    }
                    Some(Err(_)) => (false, "deny".to_string(), "error".to_string()),
                    None => (false, "deny".to_string(), "cancelled".to_string()),
                };
                let post_identity = h.kernel.event_log().session_identity();
                if session_cancel.is_cancelled() || !origin_matches(&post_identity, ask.origin.as_ref()) {
                    allowed = false;
                    decision = "deny".into();
                    source = "cancelled".into();
                } else if allowed
                    && (h.kernel.policy_epoch() != epoch
                        || perm_revision(&h).await != perm_rev
                        || mare_binding::ossandbox::generation(h.lua()) != sb_gen)
                {
                    if recheck_net_policy(&h, &ask.host, ask.port, &mut ask.reply, &session_cancel).await
                        || session_cancel.is_cancelled()
                        || !origin_matches(&h.kernel.event_log().session_identity(), ask.origin.as_ref())
                    {
                        allowed = false;
                        decision = "deny".into();
                        source = if !session_cancel.is_cancelled()
                            && origin_matches(&h.kernel.event_log().session_identity(), ask.origin.as_ref())
                        {
                            "policy".into()
                        } else {
                            "cancelled".into()
                        };
                    } else {
                        epoch = h.kernel.policy_epoch();
                        perm_rev = perm_revision(&h).await;
                        sb_gen = mare_binding::ossandbox::generation(h.lua());
                        key.0 = format!("{frozen_sid}:{frozen_epoch}:{revision}:{epoch}:{perm_rev}:{sb_gen}");
                    }
                }
                // A vanished proxy request or switched session must never leave a session-wide grant behind.
                if ask.reply.send(allowed).is_ok() {
                    if allowed && (decision == "allow_session" || decision == "allow_amend") {
                        cache.insert(key);
                    }
                } else {
                    decision = "deny".into();
                    source = "cancelled".into();
                }
                let requested_emitted =
                    req_opts.as_ref().and_then(|t| t.get::<Option<bool>>("requested").ok().flatten()).unwrap_or(false);
                h.emit_approval_pair(
                    &approval_id,
                    "network",
                    None,
                    Some(serde_json::json!({ "host": ask.host, "port": ask.port })),
                    None,
                    requested_emitted,
                    &serde_json::json!({
                        "call": { "tool_call_id": "", "name": "network" },
                        "decision": decision,
                        "source": source,
                    }),
                )
                .await;
            }
        });
    }

    async fn ask_net(
        &self,
        host: &str,
        port: u16,
        req_opts: Option<&mlua::Table>,
    ) -> mlua::Result<(String, String, String)> {
        // The network policy requires an affirmative grant; listener presence alone
        // is not approval (observers can abstain or disappear before dispatch).
        let lua = self.lua();
        let req = lua.create_table()?;
        req.set("host", host)?;
        req.set("port", port)?;
        let policy = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (policy_kernel, policy_action, captured_policy) = (self.kernel.clone(), req.clone(), policy.clone());
        let check_policy = mare_shared::lua::reg::internal_async_fn(lua, move |lua, ()| {
            let (kernel, action, captured) = (policy_kernel.clone(), policy_action.clone(), captured_policy.clone());
            mare_kernel::as_host(async move {
                let vote = if kernel.voter_count("net/approval") > 0 {
                    let vote = kernel
                        .policy_with(
                            "net/approval",
                            MultiValue::from_vec(vec![Value::Table(action)]),
                            mare_kernel::PolicyOptions { require_explicit_approval: true },
                        )
                        .await?;
                    if vote.get::<Option<mlua::Table>>("sandboxes")?.is_none()
                        && let Some(constraints) = vote.get::<Option<mlua::Table>>("sandbox_constraints")?
                    {
                        vote.set("sandboxes", constraints)?;
                    }
                    vote
                } else {
                    let vote = lua.create_table()?;
                    vote.set("decision", "ask")?;
                    vote
                };
                *captured.borrow_mut() = Some(vote.clone());
                Ok(vote)
            })
        })?;
        let (kernel, host_owned) = (self.kernel.clone(), host.to_string());
        let answer = mare_shared::lua::reg::internal_async_fn(lua, move |lua, binding: Option<mlua::Table>| {
            let kernel = kernel.clone();
            let policy = policy.borrow().clone();
            // The answerer gets its own request table: the binding must not leak into the
            // action the policy vote re-checks after the answer.
            let action = lua.create_table();
            let host_owned = host_owned.clone();
            mare_kernel::as_host(async move {
                let action = action?;
                action.set("host", host_owned)?;
                action.set("port", port)?;
                if let Some(binding) = binding {
                    action.set("approval_binding", binding)?;
                }
                let has_host = kernel.voter_count("net/approval-host") > 0;
                if !has_host
                    && let Some(policy) = policy
                    && policy.get::<String>("decision")? == "allow"
                {
                    return Ok(policy);
                }
                kernel
                    .policy_with(
                        "net/approval-host",
                        MultiValue::from_vec(vec![Value::Table(action)]),
                        mare_kernel::PolicyOptions { require_explicit_approval: true },
                    )
                    .await
            })
        })?;
        let review_action = lua.create_table()?;
        review_action.set("host", host)?;
        review_action.set("port", port)?;
        let history = self
            .call_service(mare_shared::AGENT_SERVICE_NAME, "messages", MultiValue::new())
            .await
            .ok()
            .and_then(|values| values.into_iter().next())
            .unwrap_or(Value::Nil);
        review_action.set("history", history)?;
        let v = if let Some(service) = self.service_table(mare_shared::APPROVALS_SERVICE_NAME) {
            let request: mlua::Function = service.get("request")?;
            let (result, receipt): (mlua::Table, Value) = match req_opts {
                Some(opts) => {
                    request
                        .call_async((service, "network", review_action, check_policy, answer, Value::Nil, opts))
                        .await?
                }
                None => request.call_async((service, "network", review_action, check_policy, answer)).await?,
            };
            if !receipt.is_nil() {
                let receipt = mare_shared::lua::lua_to_json(lua, receipt)?;
                if !mare_binding::approval::consume_receipt(lua, &receipt, None, None) {
                    result.set("decision", "deny")?;
                }
            }
            result
        } else {
            let vote = lua.create_table()?;
            vote.set("decision", "deny")?;
            vote.set("unavailable", true)?;
            vote.set("source", "none")?;
            vote
        };
        let mut d: String = v.get("decision")?;
        if v.get::<Option<bool>>("unavailable")?.unwrap_or(false) {
            d = "unavailable".into();
        }
        let mut source = v
            .get::<Option<String>>("source")?
            .unwrap_or_else(|| if d == "unavailable" { "none".into() } else { "policy".into() });
        if matches!(d.as_str(), "allow" | "allow_session" | "allow_amend")
            && net_vote_violates_sandbox(lua, &v, host, port, &self.cwd)?
        {
            // A network answer only grants this host/port. Every policy profile must still
            // permit that network operation; a reviewer cannot erase its network ceiling.
            d = "deny".into();
            source = "policy".into();
        }
        let grant =
            v.get::<Option<String>>("grant")?.unwrap_or_else(|| if d == "allow" { "allow".into() } else { d.clone() });
        Ok((d, grant, source))
    }
}

fn net_vote_violates_sandbox(
    lua: &mlua::Lua,
    vote: &mlua::Table,
    host: &str,
    port: u16,
    cwd: &std::path::Path,
) -> mlua::Result<bool> {
    let target = format!("{host}:{port}");
    for field in ["sandbox_constraints", "sandboxes"] {
        if let Some(constraints) = vote.get::<Option<mlua::Table>>(field)? {
            for constraint in constraints.sequence_values::<Value>() {
                if let Some(policy) = mare_binding::ossandbox::Policy::from_lua(lua, &constraint?, cwd)?
                    && policy.check("network", &target, cwd).is_err()
                {
                    return Ok(true);
                }
            }
        }
    }
    if let Some(sandbox) = vote.get::<Option<Value>>("sandbox")?
        && let Some(policy) = mare_binding::ossandbox::Policy::from_lua(lua, &sandbox, cwd)?
        && policy.check("network", &target, cwd).is_err()
    {
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;
