//! What frontends call: services, prompt / steer / abort / submit, events and the state snapshot.

use anyhow::{Context, Result};
use mlua::{Function, MultiValue, Value};

use crate::Host;

impl Host {
    fn resolve_service_call(&self, service: &str, method: &str, args: MultiValue) -> Result<(Function, MultiValue)> {
        // a mare.Service (CK-3) comes back from service_proxy as it is (no caller-inserting proxy):
        // called on the service itself, its caller is the traced ctx (ck2-interface §14.4)
        // a plain-table (legacy) provider takes the host compat ctx as its caller (step 7 deletes
        // both)
        let proxy = self.kernel.service_proxy(service, Value::Table(self.kernel.host_compat()?))?;
        let Value::Table(t) = proxy else {
            anyhow::bail!("service `{service}` is not available");
        };
        let f: Function = t.get(method).with_context(|| format!("{service}:{method}"))?;
        let mut a = MultiValue::new();
        a.push_back(Value::Table(t));
        a.extend(args);
        Ok((f, a))
    }

    /// Call `service:method(...)` with the root ctx as caller.
    pub async fn call_service(&self, service: &str, method: &str, args: MultiValue) -> Result<MultiValue> {
        if (service == "agent" && matches!(method, "prompt" | "continue" | "steer" | "follow_up" | "append" | "notify"))
            || (service == "session" && matches!(method, "new" | "load" | "fork" | "record"))
            || service == "tools"
        {
            mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        }
        // CK-2 §13: a deferred plugin's service is waited for, not reported missing
        self.kernel.await_deferred_service(service).await;
        let (f, a) = self.resolve_service_call(service, method, args)?;
        Ok(f.call_async::<MultiValue>(a).await?)
    }

    /// Call `service:method(...)` with the root ctx as caller inside a frozen execution context
    /// that enforces the session's active sandbox policy.
    pub async fn call_service_confined(&self, service: &str, method: &str, args: MultiValue) -> Result<MultiValue> {
        // CK-2 §13: a deferred plugin's service is waited for, not reported missing
        self.kernel.await_deferred_service(service).await;
        let (f, a) = self.resolve_service_call(service, method, args)?;
        Ok(mare_binding::exec_ctx::run_host_query(self.lua(), &self.cwd, f, a).await?)
    }

    /// Call `service:method(...)` with the root ctx as caller inside an `ephemeral-read-only`
    /// frozen execution context (read-only, no network).
    pub async fn call_service_ephemeral(&self, service: &str, method: &str, args: MultiValue) -> Result<MultiValue> {
        // CK-2 §13: a deferred plugin's service is waited for, not reported missing
        self.kernel.await_deferred_service(service).await;
        let (f, a) = self.resolve_service_call(service, method, args)?;
        Ok(mare_binding::exec_ctx::run_host_ephemeral_query(self.lua(), &self.cwd, f, a).await?)
    }

    fn json(&self, v: &serde_json::Value) -> Result<Value> {
        Ok(mare_shared::lua::json_to_lua(self.lua(), v)?)
    }

    // Frontend contract (dsh-style): the host does not know which plugin runs the agent loop.
    // It speaks `frontend/*` events — prompt / steer / follow-up / abort / busy / state — and
    // whichever plugin implements the contract (the builtin `agent`) answers them.

    async fn frontend(&self, event: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.frontend_with_cancel(event, payload, None).await
    }

    async fn frontend_with_cancel(
        &self,
        event: &str,
        payload: serde_json::Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<serde_json::Value> {
        if matches!(event, "frontend/prompt" | "frontend/continue" | "frontend/steer" | "frontend/follow-up") {
            mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        }
        // queued input waits out a reload in progress; a prompt or continue does not (a reload in
        // progress refuses it: the request gate, SPEC §3.6), nor do abort, abort-turn, busy and
        // state (a turn must stay cancellable while a reload runs)
        if matches!(event, "frontend/steer" | "frontend/follow-up") {
            match &cancel {
                Some(cancel) => tokio::select! {
                    _ = self.kernel.reload_barrier() => {}
                    _ = cancel.cancelled() => anyhow::bail!("cancelled"),
                },
                None => self.kernel.reload_barrier().await,
            }
        }
        if self.kernel.listener_count(event) == 0 {
            // requests are blocked (a core plugin failed) and the agent waits for what failed
            // (PENDING on the tree): answer as the agent would have, not sent (SPEC §3.3)
            if matches!(event, "frontend/prompt" | "frontend/continue")
                && let Some(reason) = self.blocked_reason()
            {
                return Ok(serde_json::json!({ "text": "", "error": reason, "not_sent": true }));
            }
            anyhow::bail!("no plugin implements `{event}` (is the agent plugin disabled?)");
        }
        let v = self.json(&payload)?;
        if let Some(schema) = payload.get("opts").and_then(|o| o.get("output_schema")).filter(|s| !s.is_null())
            && let Value::Table(t) = &v
            && let Ok(Value::Table(opts_t)) = t.get::<Value>("opts")
        {
            opts_t.raw_set("output_schema", mare_shared::lua::json_to_lua_lossless(self.lua(), schema)?)?;
        }
        if let (Some(token), Value::Table(tbl)) = (cancel, &v) {
            let opts = match tbl.get::<Value>("opts")? {
                Value::Table(t) => t,
                _ => {
                    let t = self.lua().create_table()?;
                    tbl.set("opts", t.clone())?;
                    t
                }
            };
            opts.set("cancel", self.lua().create_userdata(mare_binding::task::Token(token))?)?;
        }
        let r = self.kernel.bail(event, MultiValue::from_vec(vec![v])).await;
        Ok(mare_shared::lua::lua_to_json(self.lua(), r)?)
    }

    /// Run one prompt to completion. Returns `{text, messages, usage, error?}` as JSON.
    pub async fn prompt(&self, text: &str, opts: serde_json::Value) -> Result<serde_json::Value> {
        self.frontend("frontend/prompt", serde_json::json!({ "text": text, "opts": opts })).await
    }

    /// Continue an interrupted turn from the existing context (no new user message).
    pub async fn continue_turn(&self) -> Result<serde_json::Value> {
        self.continue_turn_with(serde_json::json!({})).await
    }

    /// Continue an interrupted turn from the existing context with prompt options.
    pub async fn continue_turn_with(&self, opts: serde_json::Value) -> Result<serde_json::Value> {
        self.frontend("frontend/continue", serde_json::json!({ "opts": opts })).await
    }

    pub async fn steer(&self, text: &str) -> Result<()> {
        self.steer_with(text, serde_json::json!({})).await
    }

    /// Queue a steering message with explicit options (e.g. `source`).
    pub async fn steer_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        self.frontend_ack_with_cancel("frontend/steer", serde_json::json!({ "text": text, "opts": opts }), None)
            .await
            .map(|_| ())
    }

    /// `steer_with`, abandoned when `cancel` fires.
    pub async fn steer_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.frontend_ack_with_cancel("frontend/steer", serde_json::json!({ "text": text, "opts": opts }), Some(cancel))
            .await
            .map(|_| ())
    }

    pub async fn follow_up(&self, text: &str) -> Result<()> {
        self.follow_up_with(text, serde_json::json!({})).await
    }

    /// Queue a complete follow-up, including image blocks in `opts.images`.
    pub async fn follow_up_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        self.frontend_ack_with_cancel("frontend/follow-up", serde_json::json!({ "text": text, "opts": opts }), None)
            .await
            .map(|_| ())
    }

    pub async fn follow_up_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.frontend_ack_with_cancel(
            "frontend/follow-up",
            serde_json::json!({ "text": text, "opts": opts }),
            Some(cancel),
        )
        .await
        .map(|_| ())
    }

    async fn frontend_ack_with_cancel(
        &self,
        event: &str,
        payload: serde_json::Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<serde_json::Value> {
        let reply = self.frontend_with_cancel(event, payload, cancel).await?;
        if let Some(error) = reply.get("error") {
            anyhow::bail!("{event}: {error}");
        }
        if reply != serde_json::Value::Bool(true) {
            anyhow::bail!("{event}: missing acknowledgement");
        }
        Ok(reply)
    }

    pub async fn abort(&self) -> Result<()> {
        self.abort_with_inputs().await.map(|_| ())
    }

    /// Return the complete durable inputs removed by cancellation.
    pub async fn abort_with_inputs(&self) -> Result<serde_json::Value> {
        self.abort_with_inputs_for(None).await
    }

    /// Return the complete durable inputs removed by cancellation, optionally keyed by a
    /// stable caller `request_id` for idempotent retry across output loss or restart.
    pub async fn abort_with_inputs_for(&self, request_id: Option<&str>) -> Result<serde_json::Value> {
        let payload = match request_id.filter(|r| !r.is_empty()) {
            Some(rid) => serde_json::json!({ "request_id": rid }),
            None => serde_json::json!({}),
        };
        let reply = self.frontend("frontend/abort", payload).await?;
        if let Some(error) = reply.get("error") {
            if reply.get("conflict").and_then(serde_json::Value::as_bool) == Some(true) {
                anyhow::bail!("REQUEST_ID_CONFLICT: {error}");
            }
            anyhow::bail!("frontend/abort: {error}");
        }
        let Some(entries) = reply.get("cancelled").and_then(serde_json::Value::as_array) else {
            anyhow::bail!("frontend/abort: missing cancelled inputs");
        };
        let mut ids = std::collections::HashSet::new();
        if reply.get("ok") != Some(&serde_json::Value::Bool(true))
            || entries.iter().any(|entry| {
                let id = entry.get("id").and_then(serde_json::Value::as_str);
                id.is_none_or(str::is_empty)
                    || !ids.insert(id.unwrap_or_default())
                    || !entry.get("text").is_some_and(serde_json::Value::is_string)
                    || entry.get("images").is_some_and(|images| !images.is_array())
            })
        {
            anyhow::bail!("frontend/abort: invalid cancelled inputs acknowledgement");
        }
        Ok(reply)
    }

    /// Abort only the named turn. A frontend that cannot verify the ID must decline.
    pub async fn abort_turn(&self, turn_id: &str) -> Result<()> {
        self.frontend("frontend/abort-turn", serde_json::json!({ "turn_id": turn_id })).await.map(|_| ())
    }

    pub async fn is_busy(&self) -> bool {
        matches!(self.frontend("frontend/busy", serde_json::json!({})).await, Ok(serde_json::Value::Bool(true)))
    }

    /// User input from an interactive frontend (commands, steer, prompt...). Handled by plugins.
    pub async fn submit(&self, text: &str) {
        self.submit_with(text, vec![]).await
    }

    /// Submit with image attachments (`{type="image", data, mime}` blocks).
    pub async fn submit_with(&self, text: &str, images: Vec<serde_json::Value>) {
        self.submit_draft(text, images, vec![]).await
    }

    /// Submit a draft with exact attachment marker identities kept separate from model blocks.
    pub async fn submit_draft(
        &self,
        text: &str,
        images: Vec<serde_json::Value>,
        image_markers: Vec<serde_json::Value>,
    ) {
        let _ = self.submit_draft_outcome(text, images, image_markers).await;
    }

    /// Submit a slash command and return the settled outcome (`{ ok, message?, result? }`).
    pub async fn submit_command(&self, text: &str) -> serde_json::Value {
        self.submit_draft_outcome(text, vec![], vec![]).await
    }

    async fn submit_draft_outcome(
        &self,
        text: &str,
        images: Vec<serde_json::Value>,
        image_markers: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        if let Some(reason) = mare_binding::exec_gate::poison_reason(self.lua())
            && !matches!(text.trim(), "/quit" | "/exit" | "/status")
        {
            self.kernel.emit_json("agent/notice", serde_json::json!({"level": "error", "text": reason})).await;
            return serde_json::json!({ "ok": false, "message": reason });
        }
        // a typed command waits out a reload in progress (not /quit, /exit, /status); typed text
        // is a prompt, which a reload in progress refuses (the request gate, SPEC §3.6)
        let command = text.trim_start().starts_with('/');
        if command && !matches!(text.trim(), "/quit" | "/exit" | "/status") {
            self.kernel.reload_barrier().await;
        }
        let t = match self.lua().create_table() {
            Ok(t) => t,
            Err(e) => return serde_json::json!({ "ok": false, "message": e.to_string() }),
        };
        let _ = t.set("text", text);
        if !images.is_empty()
            && let Ok(v) = mare_shared::lua::json_to_lua(self.lua(), &serde_json::Value::Array(images))
        {
            let _ = t.set("images", v);
        }
        if let Ok(markers) = mare_shared::lua::json_to_lua(self.lua(), &serde_json::Value::Array(image_markers)) {
            let _ = t.set("image_markers", markers);
        }
        self.kernel.emit("input/submit", MultiValue::from_vec(vec![Value::Table(t.clone())])).await;
        if !t.get::<bool>("handled").unwrap_or(false) {
            return serde_json::json!({ "ok": false, "message": format!("unhandled command: {text}") });
        }
        if let Ok(v) = t.get::<Value>("result")
            && !v.is_nil()
            && let Ok(json) = mare_shared::lua::lua_to_json(self.lua(), v)
        {
            return json;
        }
        serde_json::json!({ "ok": true })
    }

    pub async fn emit_json(&self, event: &str, payload: serde_json::Value) {
        self.kernel.emit_json(event, payload).await
    }

    pub async fn bail_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        self.kernel.bail_json(event, payload).await
    }

    /// Snapshot of agent state for RPC `get_state`.
    pub async fn state(&self) -> serde_json::Value {
        self.frontend("frontend/state", serde_json::json!({}))
            .await
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }))
    }
}
