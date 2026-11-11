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
            while let Some(ask) = rx.recv().await {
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
                let key = (sid, ask.host.clone(), ask.port);
                if cache.contains(&key) {
                    let _ = ask.reply.send(true);
                    continue;
                }
                let (allowed, decision) = match h.ask_net(&ask.host, ask.port).await {
                    Ok((d, grant)) => {
                        let ok = d == "allow";
                        if ok && (grant == "allow_session" || grant == "allow_amend") {
                            cache.insert(key);
                        }
                        (ok, if ok { grant } else { d })
                    }
                    Err(_) => (false, "deny".to_string()),
                };
                h.kernel
                    .emit_json(
                        "net/approval-result",
                        serde_json::json!({ "host": ask.host, "port": ask.port, "decision": decision }),
                    )
                    .await;
                let _ = ask.reply.send(allowed);
            }
        });
    }

    async fn ask_net(&self, host: &str, port: u16) -> mlua::Result<(String, String)> {
        // nobody listening: nobody approved it (an empty policy would otherwise mean allow)
        if self.kernel.listener_count("net/approval") == 0 {
            // nobody can answer (SPEC §3.2): refused, reported as `unavailable`
            return Ok(("unavailable".into(), String::new()));
        }
        let lua = self.lua();
        let req = lua.create_table()?;
        req.set("host", host)?;
        req.set("port", port)?;
        let v = self.kernel.policy("net/approval", MultiValue::from_vec(vec![Value::Table(req)])).await?;
        let mut d: String = v.get("decision")?;
        if v.get::<Option<bool>>("unavailable")?.unwrap_or(false) {
            d = "unavailable".into();
        }
        Ok((d, v.get::<Option<String>>("grant")?.unwrap_or_else(|| "allow".into())))
    }
}
