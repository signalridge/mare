//! The Rust emitters' entry: the blocked-turn check, the event record and the taps, then dispatch
//! on the cordis tree's bus (dispatch/bus.rs, mare_kernel/bus.lua); recent event names. A Rust host
//! listens with Kernel::host_on / host_voter (bus.rs).

use std::sync::Mutex;

use mlua::{MultiValue, Value};

use crate::Kernel;
use mare_shared::lua::{json_to_lua, lua_to_json};

impl Kernel {
    pub fn policy_metadata(&self, event: &str) -> crate::PolicyMetadata {
        self.st().event_metadata.get(event).copied().unwrap_or_default()
    }

    pub fn policy_epoch(&self) -> u64 {
        self.0.policy_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn bump_policy_epoch(&self) {
        self.0.policy_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Live listeners of `event`: on the bus, plus the policy service's voters of a decision
    /// point.
    pub fn listener_count(&self, event: &str) -> usize {
        self.bus_listener_count(event) + self.voter_count(event)
    }

    pub(crate) fn report(&self, event: &str, plugin: &str, e: &mlua::Error) {
        self.handler_failed(plugin, &format!("listener for `{event}`"), Some(event), &e.to_string());
    }

    fn blocked_turn(&self, event: &str) -> Option<String> {
        if matches!(event, "frontend/prompt" | "frontend/continue" | "frontend/steer" | "frontend/follow-up") {
            mare_shared::session_barrier::barrier(self.lua()).reason()
        } else {
            None
        }
    }

    /// Notify every listener in order; log admission errors are reported to `kernel/error` and
    /// stop dispatch so invalid/oversized events never enter the log.
    pub async fn emit(&self, event: &str, args: MultiValue) {
        if let Err(e) = self.emit_dispatch(event, args).await {
            self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &e.to_string());
        }
    }

    /// Like `emit`, but propagate event-log admission errors (oversized / unencodable) to the caller.
    pub async fn try_emit(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        self.emit_dispatch(event, args).await
    }

    async fn emit_dispatch(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        if self.blocked_turn(event).is_some() {
            return Ok(());
        }
        record_event(event);
        self.tap_event(event, &args).await?;
        self.tree_emit(event, args).await;
        Ok(())
    }

    /// Like `emit`, but stop and return an error when a listener fails. Use this for preparation
    /// whose failure must prevent the caller from proceeding (ordinary notifications remain best
    /// effort).
    pub async fn emit_checked(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        if let Some(reason) = self.blocked_turn(event) {
            return Err(mlua::Error::runtime(reason));
        }
        record_event(event);
        self.tap_event(event, &args).await?;
        self.tree_emit_checked(event, args).await
    }

    /// First listener returning a non-nil value wins.
    pub async fn bail(&self, event: &str, args: MultiValue) -> Value {
        match self.bail_dispatch(event, args).await {
            Ok(v) => v,
            Err(e) => {
                self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &e.to_string());
                self.persistence_dispatch_error(&e)
            }
        }
    }

    pub async fn try_bail(&self, event: &str, args: MultiValue) -> mlua::Result<Value> {
        self.bail_dispatch(event, args).await
    }

    async fn bail_dispatch(&self, event: &str, args: MultiValue) -> mlua::Result<Value> {
        if let Some(reason) = self.blocked_turn(event) {
            if let Ok(result) = self.lua().create_table() {
                let _ = result.set("error", reason);
                return Ok(Value::Table(result));
            }
            return Ok(Value::Nil);
        }
        record_event(event);
        self.tap_event(event, &args).await?;
        Ok(self.tree_bail(event, None, args).await)
    }

    fn persistence_dispatch_error(&self, error: &mlua::Error) -> Value {
        match self.lua().create_table() {
            Ok(result) => {
                let _ = result.raw_set("error", error.to_string());
                Value::Table(result)
            }
            Err(_) => Value::Nil, // no acknowledgement, so persistent writes fail closed
        }
    }

    /// Each listener receives the current value (plus extra args) and may pass on a replacement.
    pub async fn waterfall(&self, event: &str, value: Value, extra: MultiValue) -> Value {
        match self.waterfall_dispatch(event, value.clone(), extra, false).await {
            Ok(v) => v,
            Err(e) => {
                self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &e.to_string());
                value
            }
        }
    }

    /// Like `waterfall`, propagating log admission errors to callers.
    pub async fn try_waterfall(&self, event: &str, value: Value, extra: MultiValue) -> mlua::Result<Value> {
        self.waterfall_dispatch(event, value, extra, false).await
    }

    /// Like `waterfall`, but stop and return an error when a listener fails so callers can fail
    /// closed instead of keeping a pre-hook value.
    pub async fn waterfall_checked(&self, event: &str, value: Value, extra: MultiValue) -> mlua::Result<Value> {
        self.waterfall_dispatch(event, value, extra, true).await
    }

    async fn waterfall_dispatch(
        &self,
        event: &str,
        value: Value,
        extra: MultiValue,
        checked: bool,
    ) -> mlua::Result<Value> {
        record_event(event);
        let mut tapped = MultiValue::new();
        tapped.push_back(value.clone());
        self.tap_event(event, &tapped).await?;
        self.tree_waterfall(event, value, extra, checked).await
    }

    /// Convenience for Rust frontends: emit with a JSON payload, propagating admission errors.
    pub async fn try_emit_json(&self, event: &str, payload: serde_json::Value) -> mlua::Result<()> {
        let v = json_to_lua(self.lua(), &payload)?;
        self.try_emit(event, MultiValue::from_vec(vec![v])).await
    }

    /// Convenience for Rust frontends: emit with a JSON payload.
    pub async fn emit_json(&self, event: &str, payload: serde_json::Value) {
        match json_to_lua(self.lua(), &payload) {
            Ok(v) => self.emit(event, MultiValue::from_vec(vec![v])).await,
            Err(e) => tracing::warn!("emit_json {event}: {e}"),
        }
    }

    pub async fn bail_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        let v = json_to_lua(self.lua(), &payload).ok()?;
        match self.bail(event, MultiValue::from_vec(vec![v])).await {
            Value::Nil => None,
            v => lua_to_json(self.lua(), v).ok(),
        }
    }
}

// recent event names, for crash reports
static RECENT: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

pub(crate) fn record_event(name: &str) {
    if let Ok(mut r) = RECENT.lock() {
        if r.len() >= 50 {
            r.pop_front();
        }
        r.push_back(name.to_string());
    }
}

/// The last ~50 kernel event names (oldest first).
pub fn recent_events() -> Vec<String> {
    RECENT.lock().map(|r| r.iter().cloned().collect()).unwrap_or_default()
}
