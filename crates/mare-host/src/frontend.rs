//! What frontends call: services, prompt / steer / abort / submit, events and the state snapshot.

use anyhow::{Context, Result};
use mlua::{Function, MultiValue, Value};

use crate::Host;

pub(crate) const AGENT_SERVICE: &str = "agent";

#[derive(serde::Deserialize)]
struct AgentStatusReply {
    status: Option<String>,
    turn_id: Option<String>,
}

#[derive(serde::Serialize)]
struct ContinueStatusReply {
    status: &'static str,
    error: &'static str,
}

impl Host {
    fn resolve_service_call(&self, service: &str, method: &str, args: MultiValue) -> Result<(Function, MultiValue)> {
        // a mare.Service, called on the service itself: its caller is the traced ctx
        // (ck2-interface §14.4)
        let Some(Value::Table(t)) = self.kernel.service(service) else {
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
        if (service == AGENT_SERVICE
            && matches!(
                method,
                "prompt"
                    | "submit"
                    | "continue"
                    | "resume"
                    | "steer"
                    | "steer_input"
                    | "update_queued"
                    | "rewrite_queued"
                    | "delete_queued"
                    | "append"
                    | "notify"
            ))
            || (service == "session" && matches!(method, "new" | "load" | "fork" | "record"))
            || service == "tools"
        {
            mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        }
        let (f, a) = self.resolve_service_call(service, method, args)?;
        match f.call_async::<MultiValue>(a).await {
            Ok(values) => Ok(values),
            Err(err) => {
                if let Some(msg) = mare_shared::lua_error::recall_code_message(self.lua(), &err) {
                    anyhow::bail!("{msg}");
                }
                Err(err.into())
            }
        }
    }

    async fn call_agent(&self, method: &str, args: serde_json::Value) -> Result<serde_json::Value> {
        self.call_agent_with_cancel(method, args, None).await
    }

    async fn call_agent_with_cancel(
        &self,
        method: &str,
        mut args: serde_json::Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<serde_json::Value> {
        if matches!(method, "prompt" | "continue")
            && self.kernel.service_method(AGENT_SERVICE, method).is_none()
            && let Some(reason) = self.blocked_reason()
        {
            return Ok(serde_json::json!({ "text": "", "error": reason, "not_sent": true }));
        }
        if let Some(obj) = args.as_object_mut()
            && let Some(schema) = obj.get("output_schema").filter(|s| !s.is_null())
        {
            let _ = obj.insert("output_schema".to_string(), serde_json::to_value(schema)?);
        }
        let owner = self.kernel.host_owner()?;
        let token = cancel.unwrap_or_default();
        self.kernel
            .call_service_export(owner, None, AGENT_SERVICE, method, args, token)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn has_internal_agent_opts(opts: &serde_json::Value) -> bool {
        opts.as_object().is_some_and(|obj| {
            [
                "turn_id",
                "peer_message",
                "image_markers",
                "input_context",
                "transition_id",
                "custom_message",
                "queued",
                "images",
                "content",
                "messages",
                "history_model",
                "queue_only",
            ]
            .iter()
            .any(|k| obj.contains_key(*k))
        })
    }

    async fn call_agent_internal(
        &self,
        method: &str,
        input: Option<&str>,
        opts: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut mv = MultiValue::new();
        if let Some(text) = input {
            mv.push_back(Value::String(self.lua().create_string(text)?));
        }
        mv.push_back(mare_shared::lua::json_to_lua_lossless(self.lua(), &opts)?);
        let reply = self.call_service(AGENT_SERVICE, method, mv).await?;
        let first = reply.into_iter().next().unwrap_or(Value::Nil);
        Ok(mare_shared::lua::lua_to_json(self.lua(), first)?)
    }

    async fn wait_if_started(&self, reply: serde_json::Value, wait: bool) -> Result<serde_json::Value> {
        let parsed: Option<AgentStatusReply> = serde_json::from_value(reply.clone()).ok();
        if wait
            && let Some(parsed) = parsed
            && (parsed.status.as_deref() == Some("started") || parsed.status.is_none())
            && let Some(turn_id) = parsed.turn_id
        {
            return self.call_agent("wait", serde_json::json!({ "turn_id": turn_id })).await;
        }
        Ok(reply)
    }

    /// Run one prompt to completion (returns Turn). When `opts.wait == Some(false)` returns accepted immediately.
    pub async fn prompt(&self, text: &str, mut opts: serde_json::Value) -> Result<serde_json::Value> {
        let wait = opts.as_object_mut().and_then(|o| o.remove("wait")).and_then(|v| v.as_bool()).unwrap_or(true);
        let reply = if Self::has_internal_agent_opts(&opts) {
            if self.kernel.service_method(AGENT_SERVICE, "prompt").is_none()
                && let Some(reason) = self.blocked_reason()
            {
                return Ok(serde_json::json!({ "text": "", "error": reason, "not_sent": true }));
            }
            self.call_agent_internal("submit", Some(text), opts).await?
        } else {
            let mut args = opts.as_object().cloned().unwrap_or_default();
            args.insert("input".into(), serde_json::Value::String(text.to_string()));
            self.call_agent("prompt", serde_json::Value::Object(args)).await?
        };
        self.wait_if_started(reply, wait).await
    }

    /// Continue an interrupted turn from the existing context (no new user message).
    pub async fn continue_turn(&self) -> Result<serde_json::Value> {
        self.continue_turn_with(serde_json::json!({})).await
    }

    /// Continue an interrupted turn from the existing context with prompt options.
    pub async fn continue_turn_with(&self, mut opts: serde_json::Value) -> Result<serde_json::Value> {
        let wait = opts.as_object_mut().and_then(|o| o.remove("wait")).and_then(|v| v.as_bool()).unwrap_or(true);
        let reply_res = if Self::has_internal_agent_opts(&opts) {
            if self.kernel.service_method(AGENT_SERVICE, "continue").is_none()
                && let Some(reason) = self.blocked_reason()
            {
                return Ok(serde_json::json!({ "text": "", "error": reason, "not_sent": true }));
            }
            self.call_agent_internal("resume", None, opts).await
        } else {
            let args = opts.as_object().cloned().unwrap_or_default();
            self.call_agent("continue", serde_json::Value::Object(args)).await
        };
        let reply = match reply_res {
            Ok(reply) => reply,
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("no_pending_work") || msg.contains("nothing to continue") {
                    return Ok(serde_json::to_value(ContinueStatusReply {
                        status: "no_pending_work",
                        error: "nothing to continue",
                    })?);
                }
                return Err(err);
            }
        };
        if serde_json::from_value::<AgentStatusReply>(reply.clone()).ok().and_then(|r| r.status).as_deref()
            == Some("no_pending_work")
        {
            return Ok(serde_json::to_value(ContinueStatusReply {
                status: "no_pending_work",
                error: "nothing to continue",
            })?);
        }
        self.wait_if_started(reply, wait).await
    }

    pub async fn steer(&self, text: &str) -> Result<()> {
        self.steer_with(text, serde_json::json!({})).await
    }

    /// Queue a steering message with explicit options (e.g. `source`).
    pub async fn steer_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        if Self::has_internal_agent_opts(&opts) {
            let reply = self.call_agent_internal("steer_input", Some(text), opts).await?;
            if let Some(error) = reply.get("error") {
                anyhow::bail!("agent.steer: {error}");
            }
            return Ok(());
        }
        let mut args = opts.as_object().cloned().unwrap_or_default();
        args.insert("input".into(), serde_json::Value::String(text.to_string()));
        self.call_agent("steer", serde_json::Value::Object(args)).await.map(|_| ())
    }

    /// `steer_with`, abandoned when `cancel` fires.
    pub async fn steer_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        tokio::select! {
            _ = self.kernel.reload_barrier() => {}
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        }
        if Self::has_internal_agent_opts(&opts) {
            let reply = self.call_agent_internal("steer_input", Some(text), opts).await?;
            if let Some(error) = reply.get("error") {
                anyhow::bail!("agent.steer: {error}");
            }
            return Ok(());
        }
        let mut args = opts.as_object().cloned().unwrap_or_default();
        args.insert("input".into(), serde_json::Value::String(text.to_string()));
        self.call_agent_with_cancel("steer", serde_json::Value::Object(args), Some(cancel)).await.map(|_| ())
    }

    pub async fn follow_up(&self, text: &str) -> Result<()> {
        self.follow_up_with(text, serde_json::json!({})).await
    }

    /// Queue a follow-up via `agent.prompt` (queues when busy).
    pub async fn follow_up_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        if Self::has_internal_agent_opts(&opts) {
            let mut internal_opts = opts.as_object().cloned().unwrap_or_default();
            internal_opts.insert("when_busy".into(), serde_json::Value::String("queue".to_string()));
            self.call_agent_internal("submit", Some(text), serde_json::Value::Object(internal_opts)).await.map(|_| ())
        } else {
            let mut args = opts.as_object().cloned().unwrap_or_default();
            args.insert("input".into(), serde_json::Value::String(text.to_string()));
            args.insert("when_busy".into(), serde_json::Value::String("queue".to_string()));
            self.call_agent("prompt", serde_json::Value::Object(args)).await.map(|_| ())
        }
    }

    pub async fn follow_up_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        tokio::select! {
            _ = self.kernel.reload_barrier() => {}
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        }
        if Self::has_internal_agent_opts(&opts) {
            let mut internal_opts = opts.as_object().cloned().unwrap_or_default();
            internal_opts.insert("when_busy".into(), serde_json::Value::String("queue".to_string()));
            self.call_agent_internal("submit", Some(text), serde_json::Value::Object(internal_opts)).await.map(|_| ())
        } else {
            let mut args = opts.as_object().cloned().unwrap_or_default();
            args.insert("input".into(), serde_json::Value::String(text.to_string()));
            args.insert("when_busy".into(), serde_json::Value::String("queue".to_string()));
            self.call_agent_with_cancel("prompt", serde_json::Value::Object(args), Some(cancel)).await.map(|_| ())
        }
    }

    pub async fn abort(&self) -> Result<()> {
        self.abort_with_inputs().await.map(|_| ())
    }

    /// Return the complete durable inputs removed by cancellation.
    pub async fn abort_with_inputs(&self) -> Result<serde_json::Value> {
        self.abort_with_inputs_for(None).await
    }

    /// Cancel the current turn via `agent.cancel` with `clear_queue = true`.
    pub async fn abort_with_inputs_for(&self, request_id: Option<&str>) -> Result<serde_json::Value> {
        let mut args = serde_json::json!({ "clear_queue": true });
        if let Some(rid) = request_id.filter(|r| !r.is_empty()) {
            args["request_id"] = serde_json::Value::String(rid.to_string());
        }
        self.call_agent("cancel", args).await
    }

    /// Abort only the named turn via `agent.cancel`.
    pub async fn abort_turn(&self, turn_id: &str) -> Result<()> {
        self.call_agent("cancel", serde_json::json!({ "turn_id": turn_id, "clear_queue": false })).await.map(|_| ())
    }

    pub async fn is_busy(&self) -> bool {
        matches!(
            self.call_agent("get", serde_json::json!({}))
                .await
                .ok()
                .and_then(|v| v.get("busy").and_then(|b| b.as_bool())),
            Some(true)
        )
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

    /// Snapshot of agent state for internal callers and `state.get`.
    pub async fn state(&self) -> serde_json::Value {
        self.call_agent("get", serde_json::json!({}))
            .await
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }))
    }
}
