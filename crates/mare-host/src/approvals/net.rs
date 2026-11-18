//! Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow list.

use std::sync::Arc;

use mlua::{MultiValue, Value};

use crate::Host;

async fn recheck_net_policy(h: &Host, host: &str, port: u16, reply: &mut tokio::sync::oneshot::Sender<bool>) -> bool {
    for _ in 0..4 {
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
            return false;
        }
    }
    true
}

impl Host {
    /// Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow
    /// list becomes a `net/approval` policy vote (fail-closed; nobody listening = refused).
    /// `allow_session` / `allow_amend` are cached per session and host:port (Codex
    /// `HostApprovalKey`); every outcome is reported as `approval/requested` and `approval/resolved`.
    pub(crate) fn install_net_approver(self: &Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<mare_binding::netproxy::NetAsk>(256);
        mare_binding::netproxy::set_approver(self.lua(), Some(mare_binding::netproxy::NetApprover::new(tx)));
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            let mut cache: std::collections::HashSet<(String, String, u16)> = Default::default();
            while let Some(mut ask) = rx.recv().await {
                if ask.reply.is_closed() {
                    continue;
                }
                let Some(h) = weak.upgrade() else {
                    let _ = ask.reply.send(false);
                    continue;
                };
                let sid = h
                    .call_service("session", "info", MultiValue::new())
                    .await
                    .ok()
                    .and_then(|mv| mv.into_iter().next())
                    .and_then(|v| match v {
                        Value::Table(t) => t.get::<Option<String>>("id").ok().flatten(),
                        _ => None,
                    })
                    .unwrap_or_default();
                let revision = match h.service_table("approvals") {
                    Some(service) => {
                        match service.get::<mlua::Function>("version").and_then(|f| f.call::<String>(service)) {
                            Ok(version) => version,
                            Err(_) => {
                                let _ = ask.reply.send(false);
                                continue;
                            }
                        }
                    }
                    None => "disabled".into(),
                };
                let mut epoch = h.kernel.policy_epoch();
                let mut key = (format!("{sid}:{revision}:{epoch}"), ask.host.clone(), ask.port);
                if cache.contains(&key) {
                    // Re-evaluate mandatory net/approval vetoes even on a cached session grant
                    // so dynamic listener state or deny precedence still blocks (Codex cache lock).
                    let vetoed = recheck_net_policy(&h, &ask.host, ask.port, &mut ask.reply).await;
                    if vetoed {
                        let _ = ask.reply.send(false);
                        let approval_id = mare_binding::codec::random_hex(16);
                        h.kernel
                            .emit_json(
                                "approval/requested",
                                serde_json::json!({
                                    "approval_id": approval_id,
                                    "category": "network",
                                    "snapshot": { "host": ask.host, "port": ask.port },
                                }),
                            )
                            .await;
                        h.kernel
                            .emit_json(
                                "approval/resolved",
                                serde_json::json!({
                                    "approval_id": approval_id,
                                    "category": "network",
                                    "result": mare_binding::approval::public_result(&serde_json::json!({
                                        "call": { "id": "", "name": "network" },
                                        "decision": "deny",
                                        "source": "policy",
                                    })),
                                }),
                            )
                            .await;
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
                // If the proxy client disappears, drop the policy wait immediately. Dropping an
                // RPC approval callback also tells the host to dismiss its request.
                let answer = tokio::select! {
                    biased;
                    _ = ask.reply.closed() => None,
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
                if allowed && h.kernel.policy_epoch() != epoch {
                    if recheck_net_policy(&h, &ask.host, ask.port, &mut ask.reply).await {
                        allowed = false;
                        decision = "deny".into();
                        source = "policy".into();
                    } else {
                        epoch = h.kernel.policy_epoch();
                        key.0 = format!("{sid}:{revision}:{epoch}");
                    }
                }
                // A vanished proxy request must never leave a session-wide grant behind.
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
                if !requested_emitted {
                    h.kernel
                        .emit_json(
                            "approval/requested",
                            serde_json::json!({
                                "approval_id": approval_id,
                                "category": "network",
                                "snapshot": { "host": ask.host, "port": ask.port },
                            }),
                        )
                        .await;
                }
                h.kernel
                    .emit_json(
                        "approval/resolved",
                        serde_json::json!({
                            "approval_id": approval_id,
                            "category": "network",
                            "result": mare_binding::approval::public_result(&serde_json::json!({
                                "call": { "id": "", "name": "network" },
                                "decision": decision,
                                "source": source,
                            })),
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
        let check_policy = lua.create_async_function(move |lua, ()| {
            let (kernel, action, captured) = (policy_kernel.clone(), policy_action.clone(), captured_policy.clone());
            async move {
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
            }
        })?;
        let (kernel, host_owned) = (self.kernel.clone(), host.to_string());
        let answer = lua.create_async_function(move |lua, binding: Option<mlua::Table>| {
            let kernel = kernel.clone();
            let policy = policy.borrow().clone();
            // The answerer gets its own request table: the binding must not leak into the
            // action the policy vote re-checks after the answer.
            let action = lua.create_table();
            let host_owned = host_owned.clone();
            async move {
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
            }
        })?;
        let review_action = lua.create_table()?;
        review_action.set("host", host)?;
        review_action.set("port", port)?;
        let history = self
            .call_service("agent", "messages", MultiValue::new())
            .await
            .ok()
            .and_then(|values| values.into_iter().next())
            .unwrap_or(Value::Nil);
        review_action.set("history", history)?;
        let v = if let Some(service) = self.service_table("approvals") {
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
mod tests {
    use super::*;
    use crate::{Host, HostOptions};
    use mare_binding::netauth::{NetPolicy, approver};
    use mare_shared::ui::Mode;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "mare-net-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opts(cwd: std::path::PathBuf, mode: Mode) -> HostOptions {
        HostOptions {
            cwd,
            mode,
            config: serde_json::json!({}),
            load_init: false,
            project_trusted: false,
            args: serde_json::json!({ "no_session": true }),
            no_user_plugins: true,
        }
    }

    #[tokio::test]
    async fn parent_to_child_explicit_net_approver_delegation_is_isolated() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = TempDir::new();
                let p1 = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
                let p2 = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();

                let asked1 = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let asked2 = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

                let a1 = asked1.clone();
                let f1 = p1
                    .lua()
                    .create_function(move |lua, req: mlua::Table| {
                        let host: String = req.get("host")?;
                        a1.lock().unwrap().push(host);
                        let res = lua.create_table()?;
                        res.set("decision", "allow")?;
                        res.set("grant", "allow")?;
                        Ok(res)
                    })
                    .unwrap();
                // a voter of the host's fiber (CK-3 step 3: no root Ctx)
                let (c1, o1) = (p1.kernel.host_ctx().unwrap(), p1.kernel.host_owner().unwrap());
                p1.kernel.host_voter(&c1, o1, "net/approval", f1, mare_kernel::HostVoter::default()).unwrap();

                let a2 = asked2.clone();
                let f2 = p2
                    .lua()
                    .create_function(move |lua, req: mlua::Table| {
                        let host: String = req.get("host")?;
                        a2.lock().unwrap().push(host);
                        let res = lua.create_table()?;
                        res.set("decision", "deny")?;
                        Ok(res)
                    })
                    .unwrap();
                let (c2, o2) = (p2.kernel.host_ctx().unwrap(), p2.kernel.host_owner().unwrap());
                p2.kernel.host_voter(&c2, o2, "net/approval", f2, mare_kernel::HostVoter::default()).unwrap();

                // Child explicitly receives p1's network approver even though p2 was created after p1.
                let scope = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
                let child = Host::new_child(
                    opts(tmp.path().to_path_buf(), Mode::Child),
                    None,
                    Default::default(),
                    scope,
                    approver(p1.lua()),
                )
                .await
                .unwrap();

                let child_approver = approver(child.lua());
                assert!(child_approver.is_some());
                // Use an IP-free public hostname with resolver override so no real DNS is needed.
                mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
                    "delegated.test".to_string(),
                    vec!["93.184.216.34".parse().unwrap()],
                )])));
                let res = NetPolicy::deny_all().authorize("delegated.test", 443, child_approver.as_ref()).await;
                mare_binding::netauth::set_resolver_override(None);
                assert!(res.is_ok(), "{res:?}");
                assert_eq!(*asked1.lock().unwrap(), vec!["delegated.test", "delegated.test"]);
                assert!(asked2.lock().unwrap().is_empty());

                // A child created without an explicit parent approver fails closed.
                let scope2 = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
                let orphan = Host::new_child(
                    opts(tmp.path().to_path_buf(), Mode::Child),
                    None,
                    Default::default(),
                    scope2,
                    None,
                )
                .await
                .unwrap();
                assert!(approver(orphan.lua()).is_none());
                assert!(
                    NetPolicy::deny_all()
                        .authorize("delegated.test", 443, approver(orphan.lua()).as_ref())
                        .await
                        .is_err()
                );

                orphan.shutdown().await;
                child.shutdown().await;
                p2.shutdown().await;
                p1.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn net_cache_hit_rechecks_when_policy_epoch_changes_during_yield() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let tmp = TempDir::new();
                let h = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();

                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                let entered_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(entered_tx)));
                let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
                let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

                let lua = h.lua();
                // voters of the host's fiber (CK-3 step 3: no root Ctx)
                let (hc, ho) = (h.kernel.host_ctx().unwrap(), h.kernel.host_owner().unwrap());
                let c_calls = calls.clone();
                let f = lua
                    .create_async_function(move |lua, ()| {
                        let c_calls = c_calls.clone();
                        let entered_tx = entered_tx.clone();
                        let release_rx = release_rx.clone();
                        async move {
                            let n = c_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            // 1st + 2nd calls populate cache (pre-check + post-check); 3rd call is cache-hit recheck.
                            if n == 2 {
                                if let Some(tx) = entered_tx.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = release_rx.lock().await.take() {
                                    let _ = rx.await;
                                }
                            }
                            let t = lua.create_table()?;
                            t.set("decision", "allow")?;
                            t.set("grant", "allow_session")?;
                            Ok(t)
                        }
                    })
                    .unwrap();
                h.kernel.host_voter(&hc, ho, "net/approval", f, mare_kernel::HostVoter::default()).unwrap();

                mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
                    "epoch-race.test".to_string(),
                    vec!["93.184.216.34".parse().unwrap()],
                )])));
                let ap = mare_binding::netproxy::approver(lua).unwrap();
                let first =
                    mare_binding::netauth::NetPolicy::deny_all().authorize("epoch-race.test", 443, Some(&ap)).await;
                assert!(first.is_ok(), "first request should be cached as allow_session: {first:?}");

                let second = tokio::task::spawn_local({
                    let ap = ap.clone();
                    async move {
                        mare_binding::netauth::NetPolicy::deny_all().authorize("epoch-race.test", 443, Some(&ap)).await
                    }
                });
                entered_rx.await.unwrap();

                // Register a new net/approval deny listener while the cache-hit recheck is yielding.
                let deny_fn = lua
                    .create_function(|lua, ()| {
                        let t = lua.create_table()?;
                        t.set("decision", "deny")?;
                        t.set("reason", "late deny listener")?;
                        Ok(t)
                    })
                    .unwrap();
                h.kernel.host_voter(&hc, ho, "net/approval", deny_fn, mare_kernel::HostVoter::default()).unwrap();
                let _ = release_tx.send(());

                let res = second.await.unwrap();
                mare_binding::netauth::set_resolver_override(None);
                assert!(res.is_err(), "cache-hit recheck must catch newly registered deny listener: {res:?}");
                h.shutdown().await;
            })
            .await;
    }
}
