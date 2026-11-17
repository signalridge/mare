//! The Rust emitters' entry: the blocked-turn check, the event record and the taps, then dispatch
//! on the cordis tree's bus (dispatch/bus.rs, mare_kernel/bus.lua). Registration: Kernel::listen
//! (bus.rs) and its thin forms here; recent event names.

use std::sync::Mutex;

use mlua::{Function, MultiValue, Table, Value};

use crate::Kernel;
use crate::dispatch::bus::ListenOptions;
use mare_shared::lua::{json_to_lua, lua_to_json};

/// Bind agent-produced persistence events to their original session across yielding listeners.
/// Lua event tables are shared, so keep the owner outside the table while dispatch is active.
struct RecordOwner {
    event: Table,
    id: Value,
    generation: Value,
}

impl RecordOwner {
    fn capture(event: &str, args: &MultiValue) -> mlua::Result<Option<Self>> {
        if !matches!(
            event,
            "agent/persist" | "agent/tool-state" | "agent/request" | "agent/request-end" | "agent/request-aborted"
        ) {
            return Ok(None);
        }
        let Some(Value::Table(payload)) = args.front() else { return Ok(None) };
        match payload.raw_get::<Value>("_session_owner")? {
            Value::Nil => Ok(None), // legacy third-party events without an owner
            Value::Table(owner) => Ok(Some(Self {
                event: payload.clone(),
                id: owner.raw_get("id")?,
                generation: owner.raw_get("generation")?,
            })),
            _ => Err(mlua::Error::runtime("invalid session record owner")),
        }
    }

    fn restore(&self, lua: &mlua::Lua) -> mlua::Result<()> {
        let owner = lua.create_table()?;
        owner.raw_set("id", self.id.clone())?;
        owner.raw_set("generation", self.generation.clone())?;
        self.event.raw_set("_session_owner", owner)
    }
}

impl Kernel {
    /// A listener of `event` for `ctx` (higher `priority` first, see [`ListenOptions::priority`]).
    pub fn on(&self, ctx: u64, event: &str, func: Function, priority: i64) -> mlua::Result<u64> {
        self.listen(ctx, event, func, ListenOptions { priority, ..Default::default() })
    }

    /// `on` with a voter's answer time (SPEC §3.6: a voter that doesn't answer in time denies;
    /// `None` = none, one that waits for a person).
    pub fn on_with(
        &self,
        ctx: u64,
        event: &str,
        func: Function,
        priority: i64,
        timeout: Option<std::time::Duration>,
    ) -> mlua::Result<u64> {
        self.listen(ctx, event, func, ListenOptions { priority, timeout, ..Default::default() })
    }

    /// A root-owned persistence listener ahead of every other.
    pub fn on_host_first(&self, ctx: u64, event: &str, func: Function) -> mlua::Result<u64> {
        if !self.st().ctxs.get(&ctx).is_some_and(|c| c.plugin == "<root>") {
            return Err(mlua::Error::runtime("host-first listener requires the root context"));
        }
        self.listen(ctx, event, func, ListenOptions { priority: i64::MAX, first: true, ..Default::default() })
    }

    /// Declare an in-process channel before lazy producers first emit it.
    pub fn declare_local_event(&self, ctx: u64, event: &str) {
        self.st().event_metadata.entry(event.to_owned()).or_default().local_owners.insert(ctx);
    }

    pub fn is_local_event(&self, event: &str) -> bool {
        self.st().event_metadata.get(event).is_some_and(|metadata| !metadata.local_owners.is_empty())
    }

    pub fn policy_metadata(&self, event: &str) -> crate::PolicyMetadata {
        self.st().event_metadata.get(event).map(|metadata| metadata.policy).unwrap_or_default()
    }

    pub fn policy_epoch(&self) -> u64 {
        self.0.policy_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn bump_policy_epoch(&self) {
        self.0.policy_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether `event`'s listeners take part in a security decision (see `bump_policy_epoch_for`).
    pub(crate) fn is_policy_event(&self, event: &str) -> bool {
        self.st().policy_events.contains(event)
    }

    /// An event is dispatched as policy or rewrite: its listeners now count for the policy epoch.
    pub(crate) fn mark_policy_event(&self, event: &str) {
        let mut st = self.st();
        if !st.policy_events.contains(event) {
            st.policy_events.insert(event.to_owned());
        }
    }

    /// Listeners came or went on `events`: the policy epoch moves only if one of them takes part
    /// in a security decision (a policy point or an event dispatched as policy/rewrite). An
    /// ordinary listener (a deferred plugin starting, a reload) leaves an approval valid.
    pub(crate) fn bump_policy_epoch_for<'a>(&self, events: impl IntoIterator<Item = &'a str>) {
        let policy = {
            let st = self.st();
            events.into_iter().any(|event| st.policy_events.contains(event))
        };
        if policy {
            self.bump_policy_epoch();
        }
    }

    /// Live listeners of `event`: on the bus, plus the policy service's voters of a decision
    /// point.
    pub fn listener_count(&self, event: &str) -> usize {
        self.bus_listener_count(event, false) + self.service_voter_count(event)
    }

    pub fn local_listener_count(&self, event: &str) -> usize {
        self.bus_listener_count(event, true)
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

    /// Notify every listener in order; return values are ignored, a failure is reported and the
    /// rest still run.
    pub async fn emit(&self, event: &str, args: MultiValue) {
        self.emit_dispatch(event, args, false).await
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn emit_local(&self, event: &str, args: MultiValue) {
        self.emit_dispatch(event, args, true).await
    }

    async fn emit_dispatch(&self, event: &str, args: MultiValue, local_only: bool) {
        if self.blocked_turn(event).is_some() {
            return;
        }
        record_event(event);
        if !local_only {
            self.tap_event(event, &args).await;
        }
        self.tree_emit(event, local_only, args).await;
    }

    /// Like `emit`, but stop and return an error when a listener fails. Use this for preparation
    /// whose failure must prevent the caller from proceeding (ordinary notifications remain best
    /// effort).
    pub async fn emit_checked(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        self.emit_checked_dispatch(event, args, false).await
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn emit_checked_local(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        self.emit_checked_dispatch(event, args, true).await
    }

    async fn emit_checked_dispatch(&self, event: &str, args: MultiValue, local_only: bool) -> mlua::Result<()> {
        if let Some(reason) = self.blocked_turn(event) {
            return Err(mlua::Error::runtime(reason));
        }
        record_event(event);
        if !local_only {
            self.tap_event(event, &args).await;
        }
        self.tree_emit_checked(event, local_only, args).await
    }

    /// First listener returning a non-nil value wins.
    pub async fn bail(&self, event: &str, args: MultiValue) -> Value {
        self.bail_dispatch(event, args, false).await
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn bail_local(&self, event: &str, args: MultiValue) -> Value {
        self.bail_dispatch(event, args, true).await
    }

    async fn bail_dispatch(&self, event: &str, args: MultiValue, local_only: bool) -> Value {
        if let Some(reason) = self.blocked_turn(event) {
            if let Ok(result) = self.lua().create_table() {
                let _ = result.set("error", reason);
                return Value::Table(result);
            }
            return Value::Nil;
        }
        let owner = match RecordOwner::capture(event, &args) {
            Ok(owner) => owner,
            Err(e) => return self.persistence_dispatch_error(&e),
        };
        record_event(event);
        if !local_only {
            self.tap_event(event, &args).await;
        }
        // before every listener: the record stays bound to its session
        let before = match owner {
            Some(owner) => match self.lua().create_function(move |lua, ()| owner.restore(lua)) {
                Ok(f) => Some(f),
                Err(e) => return self.persistence_dispatch_error(&e),
            },
            None => None,
        };
        self.tree_bail(event, local_only, before, args).await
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
        self.waterfall_dispatch(event, value, extra, false, false).await.unwrap_or(Value::Nil)
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn waterfall_local(&self, event: &str, value: Value, extra: MultiValue) -> Value {
        self.waterfall_dispatch(event, value, extra, true, false).await.unwrap_or(Value::Nil)
    }

    /// Like `waterfall`, but stop and return an error when a listener fails so callers can fail
    /// closed instead of keeping a pre-hook value.
    pub async fn waterfall_checked(&self, event: &str, value: Value, extra: MultiValue) -> mlua::Result<Value> {
        self.waterfall_dispatch(event, value, extra, false, true).await
    }

    /// Dispatch only to in-process listeners, failing closed when any listener errors.
    pub async fn waterfall_checked_local(&self, event: &str, value: Value, extra: MultiValue) -> mlua::Result<Value> {
        self.waterfall_dispatch(event, value, extra, true, true).await
    }

    async fn waterfall_dispatch(
        &self,
        event: &str,
        value: Value,
        extra: MultiValue,
        local_only: bool,
        checked: bool,
    ) -> mlua::Result<Value> {
        record_event(event);
        if !local_only {
            let mut tapped = MultiValue::new();
            tapped.push_back(value.clone());
            self.tap_event(event, &tapped).await;
        }
        self.tree_waterfall(event, local_only, value, extra, checked).await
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

    pub async fn bail_local_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        let v = json_to_lua(self.lua(), &payload).ok()?;
        match self.bail_local(event, MultiValue::from_vec(vec![v])).await {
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
