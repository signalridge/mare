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
    /// before the ones registered earlier (cordis `prepend`, §14: no numeric priority)
    pub prepend: bool,
    /// removed before its first call
    pub once: bool,
    /// a decision point's slot: only the earliest registered voter of a slot decides
    pub slot: Option<String>,
    /// a voter's answer time; `None` = none (one that waits for a person)
    pub timeout: Option<std::time::Duration>,
}

/// A Rust host listener's options (`Kernel::host_on`, CK-3 step 4).
#[derive(Default, Clone, Copy)]
pub struct HostOn {
    /// before the listeners registered earlier (cordis `prepend`, §14: no numeric order)
    pub prepend: bool,
}

/// A Rust host voter's options (`Kernel::host_voter`).
#[derive(Default, Clone, Copy)]
pub struct HostVoter {
    pub prepend: bool,
    /// the answer time: `None` = the default policy timeout, `Some(Duration::ZERO)` = none (a
    /// host that waits for a person)
    pub timeout: Option<std::time::Duration>,
}

impl Kernel {
    /// `booted.hostFiber` (mare_kernel/host_fiber.lua): the host's own fiber on the tree.
    fn host_fiber(&self) -> mlua::Result<Table> {
        self.cordis_boot()?.get("hostFiber")
    }

    /// The host fiber's cordis ctx (`<root>`): the native successor of the old root Ctx.
    pub fn host_ctx(&self) -> mlua::Result<Table> {
        self.host_fiber()?.get::<Function>("ctx")?.call(())
    }

    /// The host's owner record (`<root>`): what the host's listeners and registrations are
    /// attributed to.
    pub fn host_owner(&self) -> mlua::Result<u64> {
        self.host_fiber()?.get::<Function>("owner")?.call(())
    }

    /// The old-style ctx over the host fiber: the caller of a plain-table (legacy) service.
    /// Step 7 deletes it with legacy.
    pub fn host_compat(&self) -> mlua::Result<Table> {
        self.host_fiber()?.get::<Function>("compat")?.call(())
    }

    /// A Rust host listener (CK-3 step 4): `ctx:on` on `ctx` — the host's fiber
    /// ([`Kernel::host_ctx`]) or an RPC connection's — made as `owner`. It runs in the context it
    /// registered in (X1) whoever emits and goes with its fiber. Returns its release.
    pub fn host_on(
        &self,
        ctx: &Table,
        owner: u64,
        event: &str,
        func: Function,
        opts: HostOn,
    ) -> mlua::Result<Function> {
        let o = self.lua().create_table()?;
        o.set("prepend", opts.prepend)?;
        self.host_fiber()?.get::<Function>("on")?.call((ctx.clone(), owner, event, func, o))
    }

    /// A Rust host voter: `policy:voter(point, ...)` read through `ctx`, made as `owner`. Returns
    /// its release.
    pub fn host_voter(
        &self,
        ctx: &Table,
        owner: u64,
        point: &str,
        func: Function,
        opts: HostVoter,
    ) -> mlua::Result<Function> {
        let o = self.lua().create_table()?;
        o.set("prepend", opts.prepend)?;
        if let Some(t) = opts.timeout {
            o.set("timeout_ms", t.as_millis() as f64)?;
        }
        self.host_fiber()?.get::<Function>("voter")?.call((ctx.clone(), owner, point, func, o))
    }

    /// Listen to `event` on the tree's bus for `ctx` (its plugin is named in reports): on a
    /// decision point a voter / rewriter of the policy service, otherwise a listener of the
    /// event's channel. Returns the id [`Kernel::off`] withdraws; closing `ctx` withdraws it too.
    /// Its registrants run in the emitter's context (bus.lua's legacy branch). No production caller
    /// is left (CK-3 step 4: [`Kernel::host_on`] / [`Kernel::host_voter`]); the tests remain (B8),
    /// and step 7 deletes it.
    pub fn listen(&self, ctx: u64, event: &str, func: Function, opts: ListenOptions) -> mlua::Result<u64> {
        self.listen_ordered(ctx, event, func, opts, None)
    }

    /// [`Kernel::listen`] for a legacy registration (prims.events.on), `Some` with the old
    /// engine's numeric `priority` (higher first, equal in registration order); it goes with
    /// legacy. `None`: the host's own registration.
    pub(crate) fn listen_ordered(
        &self,
        ctx: u64,
        event: &str,
        func: Function,
        opts: ListenOptions,
        priority: Option<i64>,
    ) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let plugin = self.st().ctxs.get(&ctx).map(|c| c.plugin.clone()).unwrap_or_default();
        let lua = self.lua();
        let on: Function = self.cordis_boot()?.get::<Table>("bus")?.get("on")?;
        let t = lua.create_table()?;
        t.set("priority", priority.unwrap_or(0))?;
        // set here only: no plugin's options reach this table's `host`
        t.set("host", priority.is_none())?;
        t.set("prepend", opts.prepend)?;
        t.set("once", opts.once)?;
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
    pub(crate) fn bus_listener_count(&self, event: &str) -> usize {
        self.bus("listener_count").and_then(|f| f.call::<usize>(event).ok()).unwrap_or(0)
    }

    /// Who would vote on decision point `point`: the policy service's voters of a listed point, or
    /// the bus listeners of an unlisted one (they vote, bus.voters). Unlike `listener_count`, a
    /// plain observer of a listed point (a native `ctx:on`, init.lua's `mare.on`) is not a voter
    /// (a-rnh4: an observer of net/approval made its approval run an empty vote).
    pub fn voter_count(&self, point: &str) -> usize {
        if super::policy::POLICY_POINTS.contains(&point) {
            self.service_voter_count(point)
        } else {
            self.bus_listener_count(point)
        }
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

    fn with_event(&self, event: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        let mut all = MultiValue::new();
        all.push_back(Value::String(self.lua().create_string(event)?));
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
    pub(crate) async fn tree_emit(&self, event: &str, args: MultiValue) {
        let result = match self.with_event(event, args) {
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
    pub(crate) async fn tree_emit_checked(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        let Some(mut out) = self.bus_call("emit_checked", self.with_event(event, args)?).await? else {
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
    pub(crate) async fn tree_bail(&self, event: &str, before: Option<Function>, args: MultiValue) -> Value {
        let result = match self.with_event(event, args) {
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
        value: Value,
        extra: MultiValue,
        checked: bool,
    ) -> mlua::Result<Value> {
        let mut args = MultiValue::new();
        args.push_back(value.clone());
        args.extend(extra);
        let method = if checked { "waterfall_checked" } else { "waterfall" };
        let out = match self.bus_call(method, self.with_event(event, args)?).await {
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
