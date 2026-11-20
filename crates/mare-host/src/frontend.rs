//! What frontends call: services, prompt / steer / abort / submit, events and the state snapshot.

use anyhow::{Context, Result};
use mlua::{Function, MultiValue, Value};

use crate::Host;

const AGENT_SERVICE: &str = "agent";
pub(crate) const SESSION_SERVICE: &str = "session";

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
            && matches!(method, "prompt" | "continue" | "steer" | "follow_up" | "append" | "notify"))
            || (service == SESSION_SERVICE && matches!(method, "new" | "load" | "fork" | "record"))
            || service == "tools"
        {
            mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        }
        let (f, a) = self.resolve_service_call(service, method, args)?;
        Ok(f.call_async::<MultiValue>(a).await?)
    }

    fn json(&self, v: &serde_json::Value) -> Result<Value> {
        Ok(mare_shared::lua::json_to_lua(self.lua(), v)?)
    }

    /// Whether the active `agent` service supports conditional turn-scoped cancellation.
    pub fn supports_abort_turn(&self) -> bool {
        self.service_table(AGENT_SERVICE).and_then(|t| t.get::<Function>("abort_turn").ok()).is_some()
    }

    fn prepare_agent_opts(
        &self,
        opts: serde_json::Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<Value> {
        let output_schema = opts.get("output_schema").filter(|s| !s.is_null()).cloned();
        let v = self.json(&opts)?;
        if let Some(schema) = output_schema
            && let Value::Table(opts_t) = &v
        {
            opts_t.raw_set("output_schema", mare_shared::lua::json_to_lua_lossless(self.lua(), &schema)?)?;
        }
        if let Some(token) = cancel {
            let tbl = match v {
                Value::Table(t) => t,
                _ => self.lua().create_table()?,
            };
            tbl.set("cancel", self.lua().create_userdata(mare_binding::task::Token(token))?)?;
            return Ok(Value::Table(tbl));
        }
        Ok(v)
    }

    async fn wait_reload_with_cancel(&self, cancel: Option<&tokio_util::sync::CancellationToken>) -> Result<()> {
        match cancel {
            Some(cancel) => tokio::select! {
                _ = self.kernel.reload_barrier() => Ok(()),
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            },
            None => {
                self.kernel.reload_barrier().await;
                Ok(())
            }
        }
    }

    async fn run_agent_turn(
        &self,
        method: &str,
        text: Option<&str>,
        opts: serde_json::Value,
    ) -> Result<serde_json::Value> {
        mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        if self.service_table(AGENT_SERVICE).is_none() {
            if let Some(reason) = self.blocked_reason() {
                return Ok(serde_json::json!({ "text": "", "error": reason, "not_sent": true }));
            }
            anyhow::bail!("no plugin implements `agent` service (is the agent plugin disabled?)");
        }
        let opts_val = self.prepare_agent_opts(opts, None)?;
        let mut args = MultiValue::new();
        if let Some(text) = text {
            args.push_back(Value::String(self.lua().create_string(text)?));
        }
        args.push_back(opts_val);
        let res = self.call_service(AGENT_SERVICE, method, args).await?;
        let first = res.into_iter().next().unwrap_or(Value::Nil);
        Ok(mare_shared::lua::lua_to_json(self.lua(), first)?)
    }

    async fn queue_agent_input(
        &self,
        method: &str,
        text: &str,
        opts: serde_json::Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<()> {
        mare_binding::exec_gate::check_unpoisoned(self.lua())?;
        self.wait_reload_with_cancel(cancel.as_ref()).await?;
        if self.service_table(AGENT_SERVICE).is_none() {
            anyhow::bail!("no plugin implements `agent` service (is the agent plugin disabled?)");
        }
        let opts_val = self.prepare_agent_opts(opts, cancel)?;
        let args = MultiValue::from_vec(vec![Value::String(self.lua().create_string(text)?), opts_val]);
        let res = self.call_service(AGENT_SERVICE, method, args).await?;
        let first = res.into_iter().next().unwrap_or(Value::Nil);
        let reply = mare_shared::lua::lua_to_json(self.lua(), first)?;
        if let Some(error) = reply.get("error") {
            anyhow::bail!("agent.{method}: {error}");
        }
        if reply != serde_json::Value::Bool(true) {
            anyhow::bail!("agent.{method}: missing acknowledgement");
        }
        Ok(())
    }

    /// Run one prompt to completion. Returns `{text, messages, usage, error?}` as JSON.
    pub async fn prompt(&self, text: &str, opts: serde_json::Value) -> Result<serde_json::Value> {
        self.run_agent_turn("prompt", Some(text), opts).await
    }

    /// Continue an interrupted turn from the existing context (no new user message).
    pub async fn continue_turn(&self) -> Result<serde_json::Value> {
        self.continue_turn_with(serde_json::json!({})).await
    }

    /// Continue an interrupted turn from the existing context with prompt options.
    pub async fn continue_turn_with(&self, opts: serde_json::Value) -> Result<serde_json::Value> {
        self.run_agent_turn("continue", None, opts).await
    }

    pub async fn steer(&self, text: &str) -> Result<()> {
        self.steer_with(text, serde_json::json!({})).await
    }

    /// Queue a steering message with explicit options (e.g. `source`).
    pub async fn steer_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        self.queue_agent_input("steer", text, opts, None).await
    }

    /// `steer_with`, abandoned when `cancel` fires.
    pub async fn steer_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.queue_agent_input("steer", text, opts, Some(cancel)).await
    }

    pub async fn follow_up(&self, text: &str) -> Result<()> {
        self.follow_up_with(text, serde_json::json!({})).await
    }

    /// Queue a complete follow-up, including image blocks in `opts.images`.
    pub async fn follow_up_with(&self, text: &str, opts: serde_json::Value) -> Result<()> {
        self.queue_agent_input("follow_up", text, opts, None).await
    }

    pub async fn follow_up_with_cancel(
        &self,
        text: &str,
        opts: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.queue_agent_input("follow_up", text, opts, Some(cancel)).await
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
        let args = MultiValue::from_vec(vec![self.json(&payload)?]);
        let mut iter = self.call_service(AGENT_SERVICE, "abort", args).await?.into_iter();
        let first = iter.next().unwrap_or(Value::Nil);
        let reply = if let Value::Table(tbl) = &first
            && (tbl.contains_key("ok")? || tbl.contains_key("error")?)
        {
            mare_shared::lua::lua_to_json(self.lua(), first)?
        } else {
            let err_val = iter.next().unwrap_or(Value::Nil);
            let conflict_val = iter.next().unwrap_or(Value::Nil);
            let replayed_val = iter.next().unwrap_or(Value::Nil);
            if matches!(first, Value::Nil | Value::Boolean(false)) {
                let err_str = match err_val {
                    Value::String(s) => s.to_string_lossy(),
                    Value::Nil => "nil".to_owned(),
                    other => mare_shared::lua::lua_to_json(self.lua(), other)
                        .map(|j| j.to_string())
                        .unwrap_or_else(|_| "unknown error".into()),
                };
                serde_json::json!({
                    "error": err_str,
                    "conflict": matches!(conflict_val, Value::Boolean(true)),
                })
            } else {
                let cancelled = mare_shared::lua::lua_to_json(self.lua(), first)?;
                let Some(_) = cancelled.as_array() else {
                    anyhow::bail!("agent.abort: missing cancelled inputs");
                };
                let mut obj = serde_json::json!({
                    "ok": true,
                    "cancelled": cancelled,
                });
                if matches!(replayed_val, Value::Boolean(true)) {
                    obj["replayed"] = serde_json::Value::Bool(true);
                }
                obj
            }
        };
        if let Some(error) = reply.get("error") {
            if reply.get("conflict").and_then(serde_json::Value::as_bool) == Some(true) {
                anyhow::bail!("REQUEST_ID_CONFLICT: {error}");
            }
            anyhow::bail!("agent.abort: {error}");
        }
        let Some(entries) = reply.get("cancelled").and_then(serde_json::Value::as_array) else {
            anyhow::bail!("agent.abort: missing cancelled inputs");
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
            anyhow::bail!("agent.abort: invalid cancelled inputs acknowledgement");
        }
        Ok(reply)
    }

    /// Abort only the named turn. A frontend that cannot verify the ID must decline.
    pub async fn abort_turn(&self, turn_id: &str) -> Result<()> {
        let args = MultiValue::from_vec(vec![self.json(&serde_json::json!({ "turn_id": turn_id }))?]);
        self.call_service(AGENT_SERVICE, "abort_turn", args).await.map(|_| ())
    }

    pub async fn is_busy(&self) -> bool {
        let Ok(res) = self.call_service(AGENT_SERVICE, "busy", MultiValue::new()).await else {
            return false;
        };
        matches!(res.into_iter().next(), Some(Value::Boolean(true)))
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
            self.kernel.emit_json("notice", serde_json::json!({"level": "error", "text": reason})).await;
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
        let Ok(res) = self.call_service(AGENT_SERVICE, "state", MultiValue::new()).await else {
            return serde_json::json!({ "error": "agent service is not available" });
        };
        let first = res.into_iter().next().unwrap_or(Value::Nil);
        mare_shared::lua::lua_to_json(self.lua(), first)
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }))
    }
}
