//! The listener registry and emit / bail / waterfall dispatch; recent event names.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mlua::{Function, MultiValue, Table, Value};

use crate::dispatch::timing::timed;
use crate::{Kernel, Listener};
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
    pub fn on(&self, ctx: u64, event: &str, func: Function, priority: i64) -> mlua::Result<u64> {
        self.on_with(ctx, event, func, priority, None)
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

    pub fn set_listener_local(&self, id: u64) {
        let channel = self.st().listeners.iter().find_map(|(event, listeners)| {
            listeners.iter().find(|listener| listener.id == id).map(|listener| (listener.ctx, event.clone()))
        });
        if let Some((ctx, event)) = channel {
            self.declare_local_event(ctx, &event);
        }
        for listeners in self.st().listeners.values_mut() {
            if let Some(listener) = listeners.iter_mut().find(|listener| listener.id == id) {
                listener.local_only = true;
            }
        }
    }

    /// Install a root-owned persistence listener ahead of even equally high-priority plugins.
    /// Later registrations retain their ordinary priority order behind it.
    pub fn on_host_first(&self, ctx: u64, event: &str, func: Function) -> mlua::Result<u64> {
        if !self.st().ctxs.get(&ctx).is_some_and(|c| c.plugin == "<root>") {
            return Err(mlua::Error::runtime("host-first listener requires the root context"));
        }
        let id = self.on(ctx, event, func, i64::MAX)?;
        let mut st = self.st();
        let listeners = st.listeners.get_mut(event).expect("listener was just installed");
        if let Some(at) = listeners.iter().position(|listener| listener.id == id) {
            let listener = listeners.remove(at);
            listeners.insert(0, listener);
        }
        Ok(id)
    }

    /// `on` with a policy timeout (SPEC §3.6: a policy listener that doesn't answer in time
    /// denies).
    pub fn on_with(
        &self,
        ctx: u64,
        event: &str,
        func: Function,
        priority: i64,
        timeout: Option<std::time::Duration>,
    ) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let mut st = self.st();
        let id = st.next_id;
        st.next_id += 1;
        let v = st.listeners.entry(event.to_string()).or_default();
        v.push(Listener {
            local_only: false,
            id,
            ctx,
            priority,
            func,
            checked_func: None,
            policy_func: None,
            timeout,
            slot: None,
            once: false,
        });
        // higher priority first; stable for equal priorities (registration order)
        v.sort_by_key(|l| std::cmp::Reverse(l.priority));
        drop(st);
        self.bump_policy_epoch_for([event]);
        Ok(id)
    }

    /// Register a transport listener with a callback selected by the dispatch category:
    /// `func` for ordinary observation (`emit`/`bail`/`waterfall`), `checked_func` for
    /// fail-closed checked/rewrite dispatch (`emit_checked`/`rewrite`), and `policy_func`
    /// for policy dispatch (`policy`/`policy_with`), even for events unknown to the host.
    pub fn on_dispatch(
        &self,
        ctx: u64,
        event: &str,
        func: Function,
        checked_func: Function,
        policy_func: Function,
        priority: i64,
    ) -> mlua::Result<u64> {
        let id = self.on(ctx, event, func, priority)?;
        let mut st = self.st();
        let listener = st.listeners.get_mut(event).unwrap().iter_mut().find(|l| l.id == id).unwrap();
        listener.checked_func = Some(checked_func);
        listener.policy_func = Some(policy_func);
        Ok(id)
    }

    pub(crate) fn checked_function(&self, event: &str, id: u64, ordinary: Function) -> Function {
        self.st()
            .listeners
            .get(event)
            .and_then(|v| v.iter().find(|l| l.id == id))
            .and_then(|l| l.checked_func.clone())
            .unwrap_or(ordinary)
    }

    pub(crate) fn policy_function(&self, event: &str, id: u64, ordinary: Function) -> Function {
        self.st()
            .listeners
            .get(event)
            .and_then(|v| v.iter().find(|l| l.id == id))
            .and_then(|l| l.policy_func.clone())
            .unwrap_or(ordinary)
    }

    /// Put a listener in a policy decision slot (first registered listener of a slot decides).
    pub fn set_listener_slot(&self, id: u64, slot: &str) {
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            if let Some(l) = v.iter_mut().find(|l| l.id == id) {
                l.slot = Some(slot.to_string());
            }
        }
    }

    /// Make a listener fire once (it is removed before its first call).
    pub fn set_listener_once(&self, id: u64) {
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            if let Some(l) = v.iter_mut().find(|l| l.id == id) {
                l.once = true;
            }
        }
    }

    /// Before calling a listener: a `once` listener is removed, so it never runs twice even
    /// when its call re-enters the same event.
    pub(crate) fn consume(&self, event: &str, id: u64) {
        let mut removed = false;
        {
            let mut st = self.st();
            if let Some(v) = st.listeners.get_mut(event)
                && v.iter().any(|l| l.id == id && l.once)
            {
                v.retain(|l| l.id != id);
                removed = true;
            }
        }
        if removed {
            self.bump_policy_epoch_for([event]);
        }
    }

    pub fn off(&self, id: u64) {
        let removed = self.remove_listeners(|l| l.id == id);
        self.bump_policy_epoch_for(removed.iter().map(String::as_str));
    }

    /// Remove the listeners `which` selects; returns the events they were on.
    pub(crate) fn remove_listeners(&self, which: impl Fn(&Listener) -> bool) -> Vec<String> {
        let mut st = self.st();
        let mut events = vec![];
        for (event, v) in st.listeners.iter_mut() {
            let before = v.len();
            v.retain(|l| !which(l));
            if v.len() != before {
                events.push(event.clone());
            }
        }
        events
    }

    pub fn policy_epoch(&self) -> u64 {
        self.0.policy_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn bump_policy_epoch(&self) {
        self.0.policy_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

    /// Snapshot of listeners (id, fn, plugin). Dispatch re-checks `alive(id)` before each call
    /// so listeners removed mid-dispatch are skipped (Cordis events.ts).
    pub(crate) fn listeners(&self, event: &str) -> Vec<(u64, Function, String)> {
        self.listeners_channel(event, false)
    }

    fn listeners_channel(&self, event: &str, local_only: bool) -> Vec<(u64, Function, String)> {
        let st = self.st();
        st.listeners
            .get(event)
            .map(|v| {
                v.iter()
                    .filter(|l| l.local_only == local_only)
                    .map(|l| (l.id, l.func.clone(), st.ctxs.get(&l.ctx).map(|c| c.plugin.clone()).unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn listener_timeout(&self, event: &str, id: u64) -> Option<std::time::Duration> {
        self.st().listeners.get(event).and_then(|v| v.iter().find(|l| l.id == id)).and_then(|l| l.timeout)
    }

    pub(crate) fn alive(&self, event: &str, id: u64) -> bool {
        self.st().listeners.get(event).is_some_and(|v| v.iter().any(|l| l.id == id))
    }

    pub fn listener_count(&self, event: &str) -> usize {
        self.listeners(event).len()
    }

    pub fn local_listener_count(&self, event: &str) -> usize {
        self.listeners_channel(event, true).len()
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

    /// Notify every listener in order; return values are ignored.
    pub async fn emit(&self, event: &str, args: MultiValue) {
        // a notification's answers are ignored: never a replacement, even inside a waterfall
        REPLACING.scope(false, self.emit_dispatch(event, args, false)).await
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn emit_local(&self, event: &str, args: MultiValue) {
        REPLACING.scope(false, self.emit_dispatch(event, args, true)).await
    }

    async fn emit_dispatch(&self, event: &str, args: MultiValue, local_only: bool) {
        if self.blocked_turn(event).is_some() {
            return;
        }
        record_event(event);
        if !local_only {
            self.tap_event(event, &args).await;
        }
        for (id, f, plugin) in self.listeners_channel(event, local_only) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let span = if local_only { None } else { self.begin_hook(event, &plugin, "emit").await };
            let (r, busy) = timed(mare_shared::lua::call_async::<()>(self.lua(), &f, args.clone())).await;
            self.record_slow_callback(event, &plugin, busy);
            match r {
                Ok(()) => self.finish_hook(span, "completed", None).await,
                Err(e) => {
                    self.report(event, &plugin, &e);
                    self.finish_hook(span, "error", Some(&e.to_string())).await;
                }
            }
        }
    }

    /// Like `emit`, but stop and return an error when a listener fails. Use this for preparation
    /// whose failure must prevent the caller from proceeding (ordinary notifications remain best
    /// effort). Listener order and once/disposal semantics match `emit`.
    pub async fn emit_checked(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        REPLACING.scope(false, self.emit_checked_dispatch(event, args, false)).await
    }

    /// Dispatch only to in-process listeners; values never enter frontend event streams.
    pub async fn emit_checked_local(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        REPLACING.scope(false, self.emit_checked_dispatch(event, args, true)).await
    }

    async fn emit_checked_dispatch(&self, event: &str, args: MultiValue, local_only: bool) -> mlua::Result<()> {
        if let Some(reason) = self.blocked_turn(event) {
            return Err(mlua::Error::runtime(reason));
        }
        record_event(event);
        if !local_only {
            self.tap_event(event, &args).await;
        }
        for (id, f, plugin) in self.listeners_channel(event, local_only) {
            if !self.alive(event, id) {
                continue;
            }
            let f = self.checked_function(event, id, f);
            self.consume(event, id);
            let span = if local_only { None } else { self.begin_hook(event, &plugin, "emit").await };
            let call = mare_shared::lua::call_async::<()>(self.lua(), &f, args.clone());
            let mut timed_out = false;
            let checked = async {
                match self.listener_timeout(event, id) {
                    Some(duration) => match tokio::time::timeout(duration, call).await {
                        Ok(result) => result,
                        Err(_) => {
                            timed_out = true;
                            Err(mlua::Error::runtime(format!("timed out after {}ms", duration.as_millis())))
                        }
                    },
                    None => call.await,
                }
            };
            let (result, busy) = timed(checked).await;
            self.record_slow_callback(event, &plugin, busy);
            if let Err(error) = result {
                let err_msg = error.to_string();
                self.report(event, &plugin, &error);
                self.finish_hook(span, if timed_out { "timeout" } else { "error" }, Some(&err_msg)).await;
                return Err(mlua::Error::runtime(format!("{event} listener {plugin} failed: {error}")));
            }
            self.finish_hook(span, "completed", None).await;
        }
        Ok(())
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
        for (id, f, plugin) in self.listeners_channel(event, local_only) {
            if !self.alive(event, id) {
                continue;
            }
            if let Some(owner) = &owner
                && let Err(e) = owner.restore(self.lua())
            {
                return self.persistence_dispatch_error(&e);
            }
            self.consume(event, id);
            let span = if local_only { None } else { self.begin_hook(event, &plugin, "bail").await };
            let (r, busy) =
                timed(REPLACING.scope(false, mare_shared::lua::call_async::<Value>(self.lua(), &f, args.clone())))
                    .await;
            self.record_slow_callback(event, &plugin, busy);
            match r {
                Ok(Value::Nil) => self.finish_hook(span, "completed", None).await,
                Ok(v) => {
                    self.finish_hook(span, "bailed", None).await;
                    return v;
                }
                Err(e) => {
                    self.report(event, &plugin, &e);
                    self.finish_hook(span, "error", Some(&e.to_string())).await;
                }
            }
        }
        Value::Nil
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

    /// Each listener receives the current value (plus extra args) and may return a replacement.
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
        mut value: Value,
        extra: MultiValue,
        local_only: bool,
        checked: bool,
    ) -> mlua::Result<Value> {
        record_event(event);
        let mut tapped = MultiValue::new();
        tapped.push_back(value.clone());
        if !local_only {
            self.tap_event(event, &tapped).await;
        }
        for (id, f, plugin) in self.listeners_channel(event, local_only) {
            if !self.alive(event, id) {
                continue;
            }
            let f = if checked { self.checked_function(event, id, f) } else { f };
            self.consume(event, id);
            let mut args = MultiValue::new();
            args.push_back(value.clone());
            args.extend(extra.iter().cloned());
            // Result policies execute on behalf of the tool call. A fresh async callback
            // must inherit its frozen sandbox instead of silently becoming host code.
            let inherited = mare_shared::exec_ctx::inherit_thread(self.lua(), f);
            let span = if local_only { None } else { self.begin_hook(event, &plugin, "waterfall").await };
            let (r, busy) = match inherited {
                Ok(thread) => {
                    let guard = mare_shared::exec_ctx::ThreadGuard::new(self.lua(), thread.clone());
                    match guard {
                        Ok(_guard) => match thread.into_async::<Value>(args) {
                            Ok(future) => timed(REPLACING.scope(true, future)).await,
                            Err(error) => (Err(error), std::time::Duration::ZERO),
                        },
                        Err(error) => (Err(error), std::time::Duration::ZERO),
                    }
                }
                Err(error) => (Err(error), std::time::Duration::ZERO),
            };
            self.record_slow_callback(event, &plugin, busy);
            match r {
                Ok(Value::Nil) => self.finish_hook(span, "completed", None).await,
                Ok(v) => {
                    value = v;
                    self.finish_hook(span, "completed", None).await;
                }
                Err(e) => {
                    self.report(event, &plugin, &e);
                    self.finish_hook(span, "error", Some(&e.to_string())).await;
                    if checked {
                        return Err(mlua::Error::runtime(format!("{event} listener {plugin} failed: {e}")));
                    }
                }
            }
        }
        Ok(value)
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

    fn in_hook_lifecycle() -> bool {
        IN_HOOK_LIFECYCLE.try_with(|active| *active).unwrap_or(false)
    }

    pub(crate) async fn begin_hook(&self, event: &str, plugin: &str, mode: &'static str) -> Option<HookSpan> {
        if matches!(event, "hook/start" | "hook/end") || Self::in_hook_lifecycle() {
            return None;
        }
        let seq = HOOK_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("hook-{seq}");
        let payload = serde_json::json!({
            "id": id,
            "event": event,
            "plugin": plugin,
            "mode": mode,
        });
        self.emit_hook_lifecycle("hook/start", payload).await;
        Some(HookSpan {
            id,
            event: event.to_string(),
            plugin: plugin.to_string(),
            mode,
            started: std::time::Instant::now(),
        })
    }

    pub(crate) async fn finish_hook(&self, span: Option<HookSpan>, status: &str, error: Option<&str>) {
        let Some(span) = span else { return };
        let duration_ms = span.started.elapsed().as_secs_f64() * 1000.0;
        let mut payload = serde_json::json!({
            "id": span.id,
            "event": span.event,
            "plugin": span.plugin,
            "mode": span.mode,
            "status": status,
            "duration_ms": duration_ms,
        });
        if let Some(err) = error
            && let Some(obj) = payload.as_object_mut()
        {
            // Public events reach RPC clients and other plugins: listener failures (error/timeout)
            // carry raw Lua error text and tracebacks, so publish a stable message instead. Full
            // detail stays on the internal `report` / tracing path. Policy denial reasons are
            // intentional author-written text and pass through.
            let public = match status {
                "error" => "listener failed".to_string(),
                "timeout" => timeout_text(err),
                _ => err.to_string(),
            };
            obj.insert("error".to_string(), serde_json::Value::String(public));
        }
        self.emit_hook_lifecycle("hook/end", payload).await;
    }

    async fn emit_hook_lifecycle(&self, hook_event: &str, payload: serde_json::Value) {
        if Self::in_hook_lifecycle() {
            return;
        }
        let lifecycle = IN_HOOK_LIFECYCLE.scope(true, async move {
            record_event(hook_event);
            let Ok(arg) = json_to_lua(self.lua(), &payload) else {
                return;
            };
            let args = MultiValue::from_vec(vec![arg]);
            self.tap_event(hook_event, &args).await;
            for (id, f, plugin) in self.listeners_channel(hook_event, false) {
                if !self.alive(hook_event, id) {
                    continue;
                }
                self.consume(hook_event, id);
                let (r, busy) = timed(f.call_async::<()>(args.clone())).await;
                if let Err(e) = r {
                    self.report(hook_event, &plugin, &e);
                }
                self.record_slow_callback(hook_event, &plugin, busy);
            }
        });
        REPLACING.scope(false, lifecycle).await;
    }

    pub async fn bail_local_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        let v = json_to_lua(self.lua(), &payload).ok()?;
        match self.bail_local(event, MultiValue::from_vec(vec![v])).await {
            Value::Nil => None,
            v => lua_to_json(self.lua(), v).ok(),
        }
    }
}

static HOOK_SEQ: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    static IN_HOOK_LIFECYCLE: bool;
    /// set while a listener runs for a waterfall: its answer replaces the argument
    static REPLACING: bool;
}

/// Whether the listener now running was called by a waterfall, whose answer replaces the
/// dispatched value (a bail result, a vote or a rewrite is its own value): what the producer
/// dispatched, not what a subscriber declared.
pub fn dispatch_replaces() -> bool {
    REPLACING.try_with(|v| *v).unwrap_or(false)
}

/// Run a listener whose answer is its own value (a vote, a rewrite), never a replacement, even
/// when dispatched from inside a waterfall listener.
pub(crate) fn scoped_answer<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
    REPLACING.scope(false, f)
}

pub(crate) struct HookSpan {
    id: String,
    event: String,
    plugin: String,
    mode: &'static str,
    started: std::time::Instant,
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

/// Public timeout text: keeps only the (non-sensitive) duration from a `timed out after Nms` error.
fn timeout_text(err: &str) -> String {
    err.find("timed out after ")
        .and_then(|i| {
            let rest = &err[i + "timed out after ".len()..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0 && rest[digits..].starts_with("ms"))
                .then(|| format!("listener timed out after {}ms", &rest[..digits]))
        })
        .unwrap_or_else(|| "listener timed out".to_string())
}

#[cfg(test)]
mod hook_reentrancy_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use mlua::{Lua, MultiValue, Table};

    use crate::{Kernel, root_ctx};

    #[test]
    fn timeout_text_keeps_only_the_duration() {
        use super::timeout_text;
        assert_eq!(timeout_text("timed out after 5000ms"), "listener timed out after 5000ms");
        assert_eq!(
            timeout_text("policy check by p failed: runtime error: x\nstack traceback:\n\ttimed out after 7ms"),
            "listener timed out after 7ms"
        );
        assert_eq!(timeout_text("SECRET boom"), "listener timed out");
    }

    async fn setup() -> (Kernel, u64) {
        let k = Kernel::new(Lua::new(), serde_json::json!({})).expect("kernel");
        let ctx = root_ctx(&k).expect("root ctx");
        let ctx_id = ctx.borrow::<crate::Ctx>().expect("ctx borrow").id;
        (k, ctx_id)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hook_start_listener_does_not_emit_reentrant_lifecycle_events() {
        let (k, ctx_id) = setup().await;

        let outer_runs = Arc::new(AtomicUsize::new(0));
        let inner_runs = Arc::new(AtomicUsize::new(0));
        let after_runs = Arc::new(AtomicUsize::new(0));
        let start_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let end_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let k_start = k.clone();
        let start_log = Arc::clone(&start_events);
        k.on(
            ctx_id,
            "hook/start",
            k.lua()
                .create_async_function(move |_, payload: Table| {
                    let k = k_start.clone();
                    let start_log = Arc::clone(&start_log);
                    async move {
                        let ev: String = payload.get("event")?;
                        start_log.lock().unwrap().push(ev.clone());
                        if ev == "outer" {
                            k.emit("inner", MultiValue::new()).await;
                        }
                        Ok(())
                    }
                })
                .unwrap(),
            0,
        )
        .unwrap();

        let end_log = Arc::clone(&end_events);
        k.on(
            ctx_id,
            "hook/end",
            k.lua()
                .create_function(move |_, payload: Table| {
                    let ev: String = payload.get("event")?;
                    end_log.lock().unwrap().push(ev);
                    Ok(())
                })
                .unwrap(),
            0,
        )
        .unwrap();

        for (name, counter) in [("outer", &outer_runs), ("inner", &inner_runs), ("after", &after_runs)] {
            let counter = Arc::clone(counter);
            k.on(
                ctx_id,
                name,
                k.lua()
                    .create_function(move |_, ()| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                    .unwrap(),
                0,
            )
            .unwrap();
        }

        k.emit("outer", MultiValue::new()).await;
        assert_eq!(outer_runs.load(Ordering::Relaxed), 1);
        assert_eq!(inner_runs.load(Ordering::Relaxed), 1);
        assert_eq!(*start_events.lock().unwrap(), vec!["outer"]);
        assert_eq!(*end_events.lock().unwrap(), vec!["outer"]);

        k.emit("after", MultiValue::new()).await;
        assert_eq!(after_runs.load(Ordering::Relaxed), 1);
        assert_eq!(*start_events.lock().unwrap(), vec!["outer", "after"]);
        assert_eq!(*end_events.lock().unwrap(), vec!["outer", "after"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hook_end_listener_does_not_emit_reentrant_lifecycle_events() {
        let (k, ctx_id) = setup().await;

        let outer_runs = Arc::new(AtomicUsize::new(0));
        let inner_runs = Arc::new(AtomicUsize::new(0));
        let after_runs = Arc::new(AtomicUsize::new(0));
        let start_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let end_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let start_log = Arc::clone(&start_events);
        k.on(
            ctx_id,
            "hook/start",
            k.lua()
                .create_function(move |_, payload: Table| {
                    let ev: String = payload.get("event")?;
                    start_log.lock().unwrap().push(ev);
                    Ok(())
                })
                .unwrap(),
            0,
        )
        .unwrap();

        let k_end = k.clone();
        let end_log = Arc::clone(&end_events);
        k.on(
            ctx_id,
            "hook/end",
            k.lua()
                .create_async_function(move |_, payload: Table| {
                    let k = k_end.clone();
                    let end_log = Arc::clone(&end_log);
                    async move {
                        let ev: String = payload.get("event")?;
                        end_log.lock().unwrap().push(ev.clone());
                        if ev == "outer" {
                            k.emit("inner", MultiValue::new()).await;
                        }
                        Ok(())
                    }
                })
                .unwrap(),
            0,
        )
        .unwrap();

        for (name, counter) in [("outer", &outer_runs), ("inner", &inner_runs), ("after", &after_runs)] {
            let counter = Arc::clone(counter);
            k.on(
                ctx_id,
                name,
                k.lua()
                    .create_function(move |_, ()| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                    .unwrap(),
                0,
            )
            .unwrap();
        }

        k.emit("outer", MultiValue::new()).await;
        assert_eq!(outer_runs.load(Ordering::Relaxed), 1);
        assert_eq!(inner_runs.load(Ordering::Relaxed), 1);
        assert_eq!(*start_events.lock().unwrap(), vec!["outer"]);
        assert_eq!(*end_events.lock().unwrap(), vec!["outer"]);

        k.emit("after", MultiValue::new()).await;
        assert_eq!(after_runs.load(Ordering::Relaxed), 1);
        assert_eq!(*start_events.lock().unwrap(), vec!["outer", "after"]);
        assert_eq!(*end_events.lock().unwrap(), vec!["outer", "after"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_hooks_in_separate_tasks_both_emit_lifecycle_events() {
        let (k, ctx_id) = setup().await;

        let first_runs = Arc::new(AtomicUsize::new(0));
        let second_runs = Arc::new(AtomicUsize::new(0));
        let start_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let end_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let first_entered_start = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());

        let start_log = Arc::clone(&start_events);
        let entered = Arc::clone(&first_entered_start);
        let release = Arc::clone(&release_first);
        k.on(
            ctx_id,
            "hook/start",
            k.lua()
                .create_async_function(move |_, payload: Table| {
                    let start_log = Arc::clone(&start_log);
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    async move {
                        let ev: String = payload.get("event")?;
                        start_log.lock().unwrap().push(ev.clone());
                        if ev == "first" {
                            entered.notify_one();
                            release.notified().await;
                        }
                        Ok(())
                    }
                })
                .unwrap(),
            0,
        )
        .unwrap();

        let end_log = Arc::clone(&end_events);
        k.on(
            ctx_id,
            "hook/end",
            k.lua()
                .create_function(move |_, payload: Table| {
                    let ev: String = payload.get("event")?;
                    end_log.lock().unwrap().push(ev);
                    Ok(())
                })
                .unwrap(),
            0,
        )
        .unwrap();

        for (name, counter) in [("first", &first_runs), ("second", &second_runs)] {
            let counter = Arc::clone(counter);
            k.on(
                ctx_id,
                name,
                k.lua()
                    .create_function(move |_, ()| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                    .unwrap(),
                0,
            )
            .unwrap();
        }

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let k_first = k.clone();
                let first_task = mare_shared::authority::spawn_local(async move {
                    k_first.emit("first", MultiValue::new()).await;
                });

                let k_second = k.clone();
                let second_task = mare_shared::authority::spawn_local(async move {
                    first_entered_start.notified().await;
                    k_second.emit("second", MultiValue::new()).await;
                    release_first.notify_one();
                });

                first_task.await.unwrap();
                second_task.await.unwrap();
            })
            .await;

        assert_eq!(first_runs.load(Ordering::Relaxed), 1);
        assert_eq!(second_runs.load(Ordering::Relaxed), 1);
        assert_eq!(*start_events.lock().unwrap(), vec!["first", "second"]);
        assert_eq!(*end_events.lock().unwrap(), vec!["second", "first"]);
    }
}
