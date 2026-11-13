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
        mare_binding::netproxy::set_approver(Some(tx));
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
            async move { kernel.policy("net/approval", MultiValue::from_vec(vec![Value::Table(action)])).await }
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
