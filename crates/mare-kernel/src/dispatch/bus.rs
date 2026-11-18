//! The Rust emitters' half of the one event bus (cke-interface.md "One bus on the tree"): after the
//! blocked-turn check, `record_event` and the taps, every `Kernel::emit*` / `bail*` / `waterfall*`
//! dispatches on the cordis tree's root events service through `mare_kernel/bus.lua`, the same bus
//! native plugins (and, after the legacy half, every plugin) listen on. Until the tree is booted
//! there is nothing to dispatch to.

use mlua::{Function, MultiValue, Table, Value};

use crate::Kernel;

const BOOTED: &str = "mare.cordis_boot";
/// `[id] = withdraw`: the Rust-side registrations on the bus (Kernel::listen)
const REGISTRATIONS: &str = "mare.bus.registrations";

/// How a Rust-side registrant listens (`Kernel::listen`).
#[derive(Default, Clone)]
pub struct ListenOptions {
    /// the registrant's order (transitional, until CK-3 moves these sites to ordered
    /// registrations of their owners' services, cke-interface.md "Ordered chains"): higher runs
    /// first, equal keeps registration order, a native listener counts as 0 — the old engine's
    /// order, kept inside the bus only
    pub priority: i64,
    /// ahead of every listener, whatever its priority (the host's persistence writer)
    pub first: bool,
    /// removed before its first call
    pub once: bool,
    /// the event's process-local channel (`emit_local` & co.)
    pub local: bool,
    /// a decision point's slot: only the earliest registered voter of a slot decides
    pub slot: Option<String>,
    /// a voter's answer time; `None` = none (one that waits for a person)
    pub timeout: Option<std::time::Duration>,
}

impl Kernel {
    /// Listen to `event` on the tree's bus for `ctx` (its plugin is named in reports): on a
    /// decision point a voter / rewriter of the policy service, otherwise a listener of the
    /// event's channel. Returns the id [`Kernel::off`] withdraws; closing `ctx` withdraws it too.
    pub fn listen(&self, ctx: u64, event: &str, func: Function, opts: ListenOptions) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let plugin = self.st().ctxs.get(&ctx).map(|c| c.plugin.clone()).unwrap_or_default();
        let lua = self.lua();
        let on: Function = self.cordis_boot()?.get::<Table>("bus")?.get("on")?;
        let t = lua.create_table()?;
        t.set("priority", opts.priority)?;
        t.set("first", opts.first)?;
        t.set("once", opts.once)?;
        t.set("local", opts.local)?;
        t.set("slot", opts.slot)?;
        t.set("timeout_ms", opts.timeout.map(|d| d.as_millis() as f64).unwrap_or(0.0))?;
        t.set("owner", plugin)?;
        let withdraw: Function = on.call((event, func, t))?;
        let id = {
            let mut st = self.st();
            let id = st.next_id;
            st.next_id += 1;
            st.bus_registrations.insert(id, ctx);
            id
        };
        self.registrations()?.raw_set(id, withdraw)?;
        Ok(id)
    }

    fn registrations(&self) -> mlua::Result<Table> {
        let lua = self.lua();
        if let Ok(t) = lua.named_registry_value::<Table>(REGISTRATIONS) {
            return Ok(t);
        }
        let t = lua.create_table()?;
        lua.set_named_registry_value(REGISTRATIONS, t.clone())?;
        Ok(t)
    }

    /// Withdraw one registration made with [`Kernel::listen`].
    pub fn off(&self, id: u64) {
        if self.st().bus_registrations.remove(&id).is_none() {
            return;
        }
        let Ok(registrations) = self.registrations() else { return };
        if let Ok(withdraw) = registrations.raw_get::<Function>(id) {
            let _ = registrations.raw_set(id, Value::Nil);
            if let Err(e) = withdraw.call::<()>(()) {
                tracing::warn!("withdrawing listener {id}: {e}");
            }
        }
    }

    /// Withdraw every registration `ctx` made (its owner closed).
    pub(crate) fn off_owner(&self, ctx: u64) {
        let ids: Vec<u64> =
            self.st().bus_registrations.iter().filter(|(_, owner)| **owner == ctx).map(|(id, _)| *id).collect();
        for id in ids {
            self.off(id);
        }
    }

    /// `booted.bus[method]`, once the tree is booted (an emit never boots it).
    pub(crate) fn bus(&self, method: &str) -> Option<Function> {
        let booted: Table = self.lua().named_registry_value(BOOTED).ok()?;
        booted.get::<Table>("bus").ok()?.get(method).ok()
    }

    /// The plugins taking part in `event`, in the order they run: a decision point's voters /
    /// rewriters, else its bus listeners (diagnostics and order tests).
    pub fn listener_owners(&self, event: &str) -> Vec<String> {
        let kind = if super::policy::POLICY_POINTS.contains(&event) {
            Some("voters")
        } else if super::policy::REWRITE_POINTS.contains(&event) {
            Some("rewriters")
        } else {
            None
        };
        match kind {
            Some(kind) => super::policy_prims::service_list(self, kind, event)
                .map(|list| list.into_iter().map(|v| v.owner).collect())
                .unwrap_or_default(),
            None => self.bus("owners").and_then(|f| f.call::<Vec<String>>(event).ok()).unwrap_or_default(),
        }
    }

    /// `bus.listener_count(event)`: 0 before the tree is booted.
    pub(crate) fn bus_listener_count(&self, event: &str, local_only: bool) -> usize {
        self.bus("listener_count").and_then(|f| f.call::<usize>(&*Self::channel(event, local_only)).ok()).unwrap_or(0)
    }

    /// The policy service's live voters of `event` (0 if it is not one of its decision points;
    /// an unlisted point's voters are the bus listeners, counted by [`Self::bus_listener_count`]).
    pub(crate) fn service_voter_count(&self, event: &str) -> usize {
        if !super::policy::POLICY_POINTS.contains(&event) {
            return 0;
        }
        super::policy_prims::service_list(self, "voters", event).map(|v| v.len()).unwrap_or(0)
    }

    async fn bus_call(&self, method: &str, args: MultiValue) -> mlua::Result<Option<MultiValue>> {
        let Some(f) = self.bus(method) else { return Ok(None) };
        mare_shared::lua::call_async::<MultiValue>(self.lua(), &f, args).await.map(Some)
    }

    /// The bus's name of `event`'s channel: the process-local one is `local:<event>`
    /// (`bus.local_event`), so a `*_local` dispatch reaches only the listeners that asked for it.
    fn channel(event: &str, local_only: bool) -> std::borrow::Cow<'_, str> {
        if local_only { format!("local:{event}").into() } else { event.into() }
    }

    fn with_event(&self, event: &str, local_only: bool, args: MultiValue) -> mlua::Result<MultiValue> {
        let mut all = MultiValue::new();
        all.push_back(Value::String(self.lua().create_string(&*Self::channel(event, local_only))?));
        all.extend(args);
        Ok(all)
    }

    /// Report the `{ {plugin, message}, ... }` failures a bus dispatch returned.
    fn report_failures(&self, event: &str, failures: Value) {
        let Value::Table(failures) = failures else { return };
        for failure in failures.sequence_values::<Table>().flatten() {
            let plugin: String = failure.get(1).unwrap_or_default();
            let message: String = failure.get(2).unwrap_or_default();
            self.report(event, &plugin, &mlua::Error::runtime(message));
        }
    }

    /// `emit`: every tree listener, a failing one reported and the rest still run.
    pub(crate) async fn tree_emit(&self, event: &str, local_only: bool, args: MultiValue) {
        let result = match self.with_event(event, local_only, args) {
            Ok(args) => self.bus_call("emit", args).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(Some(mut out)) => self.report_failures(event, out.pop_front().unwrap_or(Value::Nil)),
            Ok(None) => {}
            Err(e) => self.report(event, "bus", &e),
        }
    }

    /// `emit_checked`: the first failing tree listener fails the dispatch.
    pub(crate) async fn tree_emit_checked(&self, event: &str, local_only: bool, args: MultiValue) -> mlua::Result<()> {
        let Some(mut out) = self.bus_call("emit_checked", self.with_event(event, local_only, args)?).await? else {
            return Ok(());
        };
        let Value::String(plugin) = out.pop_front().unwrap_or(Value::Nil) else { return Ok(()) };
        let plugin = plugin.to_string_lossy();
        let message = match out.pop_front() {
            Some(Value::String(m)) => m.to_string_lossy(),
            _ => String::new(),
        };
        let error = mlua::Error::runtime(message);
        self.report(event, &plugin, &error);
        Err(mlua::Error::runtime(format!("{event} listener {plugin} failed: {error}")))
    }

    /// `bail`: the first non-nil result of the tree's (synchronous) listeners.
    pub(crate) async fn tree_bail(
        &self,
        event: &str,
        local_only: bool,
        before: Option<Function>,
        args: MultiValue,
    ) -> Value {
        let result = match self.with_event(event, local_only, args) {
            Ok(mut args) => {
                args.push_front(before.map(Value::Function).unwrap_or(Value::Nil));
                self.bus_call("bail_each", args).await
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(Some(mut out)) => {
                let value = out.pop_front().unwrap_or(Value::Nil);
                self.report_failures(event, out.pop_front().unwrap_or(Value::Nil));
                value
            }
            Ok(None) => Value::Nil,
            Err(e) => {
                self.report(event, "bus", &e);
                Value::Nil
            }
        }
    }

    /// `waterfall`: the value through the tree's listeners. Unchecked, a failure is reported and
    /// the value as it came in is kept; checked, it fails the dispatch.
    pub(crate) async fn tree_waterfall(
        &self,
        event: &str,
        local_only: bool,
        value: Value,
        extra: MultiValue,
        checked: bool,
    ) -> mlua::Result<Value> {
        let mut args = MultiValue::new();
        args.push_back(value.clone());
        args.extend(extra);
        let method = if checked { "waterfall_checked" } else { "waterfall" };
        let out = match self.bus_call(method, self.with_event(event, local_only, args)?).await {
            Ok(Some(out)) => out,
            Ok(None) => return Ok(value),
            Err(e) if checked => return Err(e),
            Err(e) => {
                self.report(event, "bus", &e);
                return Ok(value);
            }
        };
        let mut out = out.into_iter();
        let result = out.next().unwrap_or(Value::Nil);
        let failure = out.next().unwrap_or(Value::Nil);
        if failure.is_nil() {
            // a listener that returns nil passes the value on unchanged (the legacy fold)
            return Ok(if result.is_nil() { value } else { result });
        }
        if checked {
            let plugin = match failure {
                Value::String(p) => p.to_string_lossy(),
                _ => "?".into(),
            };
            let message = match out.next() {
                Some(Value::String(m)) => m.to_string_lossy(),
                _ => String::new(),
            };
            let error = mlua::Error::runtime(message);
            self.report(event, &plugin, &error);
            return Err(mlua::Error::runtime(format!("{event} listener {plugin} failed: {error}")));
        }
        // unchecked: the failing listeners were skipped, the rest of the chain's value is kept
        self.report_failures(event, failure);
        Ok(if result.is_nil() { value } else { result })
    }
}
