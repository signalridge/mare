//! Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow list.

use std::sync::Arc;

use mlua::{MultiValue, Value};

use crate::Host;

impl Host {
    /// Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow
    /// list becomes a `net/approval` policy vote (fail-closed; nobody listening = refused).
    /// `allow_session` / `allow_amend` are cached per session and host:port (Codex
    /// `HostApprovalKey`); every outcome is reported as `net/approval-result`.
    pub(crate) fn install_net_approver(self: &Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<mare_binding::netproxy::NetAsk>();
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
                    Some(service) => match service
                        .get::<mlua::Function>("version")
                        .and_then(|f| f.call::<String>((service, Value::Nil)))
                    {
                        Ok(version) => version,
                        Err(_) => {
                            let _ = ask.reply.send(false);
                            continue;
                        }
                    },
                    None => "disabled".into(),
                };
                let key = (format!("{sid}:{revision}"), ask.host.clone(), ask.port);
                if cache.contains(&key) {
                    let _ = ask.reply.send(true);
                    continue;
                }
                // If the proxy client disappears, drop the policy wait immediately. Dropping an
                // RPC approval callback also tells the host to dismiss its request.
                let answer = tokio::select! {
                    biased;
                    _ = ask.reply.closed() => None,
                    answer = h.ask_net(&ask.host, ask.port) => Some(answer),
                };
                let (allowed, mut decision) = match answer {
                    Some(Ok((d, grant))) => {
                        let ok = d == "allow";
                        (ok, if ok { grant } else { d })
                    }
                    Some(Err(_)) | None => (false, "deny".to_string()),
                };
                // A vanished proxy request must never leave a session-wide grant behind.
                if ask.reply.send(allowed).is_ok() {
                    if allowed && (decision == "allow_session" || decision == "allow_amend") {
                        cache.insert(key);
                    }
                } else {
                    decision = "deny".into();
                }
                h.kernel
                    .emit_json(
                        "net/approval-result",
                        serde_json::json!({ "host": ask.host, "port": ask.port, "decision": decision }),
                    )
                    .await;
            }
        });
    }

    async fn ask_net(&self, host: &str, port: u16) -> mlua::Result<(String, String)> {
        // The network policy requires an affirmative grant; listener presence alone
        // is not approval (observers can abstain or disappear before dispatch).
        let lua = self.lua();
        let req = lua.create_table()?;
        req.set("host", host)?;
        req.set("port", port)?;
        let kernel = self.kernel.clone();
        let action = req.clone();
        let answer = lua.create_async_function(move |_, ()| {
            let kernel = kernel.clone();
            let action = action.clone();
            async move {
                kernel
                    .policy_with(
                        "net/approval",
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
            request.call_async::<mlua::Table>((service, self.root.clone(), "network", review_action, answer)).await?
        } else {
            answer.call_async::<mlua::Table>(()).await?
        };
        let mut d: String = v.get("decision")?;
        if v.get::<Option<bool>>("unavailable")?.unwrap_or(false) {
            d = "unavailable".into();
        }
        Ok((d, v.get::<Option<String>>("grant")?.unwrap_or_else(|| "allow".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Host, HostOptions};
    use mare_binding::netauth::{NetPolicy, approver};
    use mare_shared::ui::Mode;
    use mlua::ObjectLike;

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
            config: serde_json::json!({ "builtins": { "enabled": [] } }),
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
                let on1: mlua::Function = p1.root.get("on").unwrap();
                on1.call::<mlua::Value>((p1.root.clone(), "net/approval", f1)).unwrap();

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
                let on2: mlua::Function = p2.root.get("on").unwrap();
                on2.call::<mlua::Value>((p2.root.clone(), "net/approval", f2)).unwrap();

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
                assert_eq!(*asked1.lock().unwrap(), vec!["delegated.test"]);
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
}
