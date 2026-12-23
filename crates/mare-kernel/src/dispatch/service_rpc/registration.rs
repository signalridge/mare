//! Registration slots: reserving a kernel registration id, committing a provider's disposer,
//! the `mare.RegistrationContext` commit/abort hooks, and releasing, queueing and retrying
//! held registrations.
use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use mlua::{Function, Lua, Table, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::Kernel;

use super::{ServiceCallError, callbacks::normalize_callable};

// A connection may hold registrations in several independent Host kernels, and release is
// routed to all of them. Per-kernel counters would let one release remove another Host's entry.
pub fn next_registration_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("registration id space exhausted");
    format!("registration-{id}")
}

tokio::task_local! {
    static ACTIVE_RELEASE_SLOTS: RefCell<Vec<usize>>;
}

pub(crate) enum RegistrationPhase {
    Pending,
    Committed(Function),
    Releasing { dispose: Function, done: Rc<tokio::sync::Notify> },
    Released,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseOutcome {
    Released,
    AlreadyReleased,
    Pending,
    Reentrant,
}

pub(crate) struct RegistrationSlot {
    pub(super) phase: RegistrationPhase,
}

impl RegistrationSlot {
    pub(crate) fn new(initial: Option<Function>) -> Self {
        Self {
            phase: match initial {
                Some(dispose) => RegistrationPhase::Committed(dispose),
                None => RegistrationPhase::Pending,
            },
        }
    }
}

#[derive(Default)]
pub(crate) struct RegHooksState {
    committed: bool,
    aborted: bool,
    on_abort: Vec<Function>,
    on_commit: Vec<Function>,
}

pub(crate) type RegistrationHooks = Rc<RefCell<RegHooksState>>;

pub(crate) fn build_registration_context_table(lua: &Lua, id: &str, hooks: &RegistrationHooks) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set("id", id)?;
    let hooks_abort = Rc::clone(hooks);
    tbl.set(
        "on_abort",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (_self, cb): (Value, Value)| {
            let Value::Function(cb) = normalize_callable(lua, cb)? else {
                return Err(mlua::Error::runtime("registration:on_abort expects a function"));
            };
            let run_now = {
                let mut st = hooks_abort.borrow_mut();
                if st.aborted {
                    true
                } else if st.committed {
                    false
                } else {
                    st.on_abort.push(cb.clone());
                    false
                }
            };
            if run_now && let Some(async_cleanup) = cb.call::<Option<Function>>(())? {
                let lua_async = lua.clone();
                tokio::task::spawn_local(async move {
                    let _ = release_disposer(&lua_async, async_cleanup).await;
                });
            }
            Ok(())
        })?,
    )?;
    let hooks_commit = Rc::clone(hooks);
    tbl.set(
        "on_commit",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (_self, cb): (Value, Value)| {
            let Value::Function(cb) = normalize_callable(lua, cb)? else {
                return Err(mlua::Error::runtime("registration:on_commit expects a function"));
            };
            let run_now = {
                let mut st = hooks_commit.borrow_mut();
                if st.committed {
                    true
                } else if st.aborted {
                    false
                } else {
                    st.on_commit.push(cb.clone());
                    false
                }
            };
            if run_now {
                cb.call::<()>(())?;
            }
            Ok(())
        })?,
    )?;
    Ok(tbl)
}

pub(crate) fn fire_commit_hooks(hooks: &RegistrationHooks) -> mlua::Result<()> {
    let cbs = {
        let mut st = hooks.borrow_mut();
        st.committed = true;
        st.on_abort.clear();
        std::mem::take(&mut st.on_commit)
    };
    for cb in cbs {
        cb.call::<()>(())?;
    }
    Ok(())
}

pub(crate) fn fire_abort_hooks(lua: &Lua, kernel: Option<&Kernel>, hooks: &RegistrationHooks) {
    let cbs = {
        let mut st = hooks.borrow_mut();
        if st.committed || st.aborted {
            return;
        }
        st.aborted = true;
        st.on_commit.clear();
        std::mem::take(&mut st.on_abort)
    };
    for cb in cbs {
        match cb.call::<Option<Function>>(()) {
            Ok(Some(async_cleanup)) => {
                let lua_async = lua.clone();
                let k = kernel.cloned();
                tokio::task::spawn_local(async move {
                    if let Err(err) = release_disposer(&lua_async, async_cleanup).await
                        && let Some(kernel) = k
                    {
                        kernel.notify_error("registration", "registration abort cleanup", &err.to_string());
                    }
                });
            }
            Ok(None) => {}
            Err(err) => {
                if let Some(kernel) = kernel {
                    kernel.notify_error("registration", "registration abort cleanup", &err.to_string());
                }
            }
        }
    }
}

/// A pre-allocated kernel registration slot held until committed with a disposer or dropped.
pub struct PendingRegistration {
    kernel: Kernel,
    caller: Option<u64>,
    id: String,
    pub(super) slot: crate::Registration,
    hooks: RegistrationHooks,
    committed: bool,
}

impl PendingRegistration {
    /// The kernel-assigned registration identifier reserved by this handle.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Construct the provider-facing `mare.RegistrationContext` table wired to this pending
    /// registration's abort and commit lifecycle hooks.
    pub(crate) fn registration_context(&self) -> mlua::Result<Table> {
        build_registration_context_table(self.kernel.lua(), &self.id, &self.hooks)
    }

    fn remove_reserved_slot_if_matching(&self) {
        let mut state = self.kernel.st();
        match self.caller {
            Some(caller) => {
                if let Some(ctx) = state.ctxs.get_mut(&caller)
                    && ctx.registrations.get(&self.id).is_some_and(|existing| Rc::ptr_eq(existing, &self.slot))
                {
                    ctx.registrations.remove(&self.id);
                }
            }
            None => {
                if state.local_registrations.get(&self.id).is_some_and(|existing| Rc::ptr_eq(existing, &self.slot)) {
                    state.local_registrations.remove(&self.id);
                }
            }
        }
    }

    /// Commit the disposer into the reserved slot; if the caller was already disposed while the
    /// registration was pending, queues & releases the disposer immediately (retaining failures
    /// or cancellations in `pending_releases` for `retry_releases`) and returns `CallerDisposed`.
    /// If a commit hook throws, rolls back and disposes the slot before returning the error.
    pub async fn commit(mut self, dispose: Value) -> Result<String, ServiceCallError> {
        let value =
            normalize_callable(self.kernel.lua(), dispose).map_err(|e| ServiceCallError::Result(e.to_string()))?;
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        let still_live = {
            let state = self.kernel.st();
            match self.caller {
                Some(caller) => state
                    .ctxs
                    .get(&caller)
                    .filter(|ctx| !ctx.disposed)
                    .and_then(|ctx| ctx.registrations.get(&self.id))
                    .is_some_and(|existing| Rc::ptr_eq(existing, &self.slot)),
                None => {
                    state.local_registrations.get(&self.id).is_some_and(|existing| Rc::ptr_eq(existing, &self.slot))
                }
            }
        };
        self.slot.borrow_mut().phase = RegistrationPhase::Committed(dispose);
        if !still_live {
            self.committed = true;
            {
                let mut st = self.hooks.borrow_mut();
                st.aborted = true;
                st.on_commit.clear();
                st.on_abort.clear();
            }
            self.kernel.end_callbacks(&self.id);
            // Queue before awaiting release so future cancellation never drops retry ownership.
            self.kernel.queue_pending_release("registration", &self.slot);
            let _ = self.kernel.release_slot_and_prune("registration", &self.slot).await;
            return Err(ServiceCallError::CallerDisposed);
        }
        if let Err(err) = fire_commit_hooks(&self.hooks) {
            self.committed = true;
            self.kernel.end_callbacks(&self.id);
            self.remove_reserved_slot_if_matching();
            self.kernel.queue_pending_release("registration", &self.slot);
            let _ = self.kernel.release_slot_and_prune("registration", &self.slot).await;
            return Err(ServiceCallError::Result(err.to_string()));
        }
        self.committed = true;
        Ok(self.id.clone())
    }
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        {
            let mut slot = self.slot.borrow_mut();
            if matches!(slot.phase, RegistrationPhase::Pending) {
                slot.phase = RegistrationPhase::Released;
            }
        }
        self.kernel.end_callbacks(&self.id);
        self.remove_reserved_slot_if_matching();
        self.kernel.st().pending_releases.retain(|(_, queued)| !Rc::ptr_eq(queued, &self.slot));
        fire_abort_hooks(self.kernel.lua(), Some(&self.kernel), &self.hooks);
    }
}

/// Call a registration's disposer and wait until the withdrawal is done (on the tree
/// the disposer returns a Future that settles once the effect's cleanup, asynchronous parts
/// included, has run). A plain function's return value is ignored.
pub async fn release_disposer(lua: &Lua, disposer: impl mlua::IntoLua) -> mlua::Result<()> {
    let settle = lua
        .load(
            r#"local d = ...
local r = d()
local ok, cordis = pcall(require, "cordis")
if ok and cordis.future.isThenable(r) then cordis.await(r) end"#,
        )
        .set_name("=release")
        .into_function()?;
    let disposer = disposer.into_lua(lua)?;
    mare_shared::lua::call_async::<()>(lua, &settle, disposer).await
}

impl Kernel {
    pub(super) async fn release_undelivered_registration(&self, plugin: &str, registration: bool, value: Value) {
        if !registration {
            return;
        }
        match normalize_callable(self.lua(), value) {
            Ok(Value::Function(dispose)) => {
                if let Err(error) = release_disposer(self.lua(), dispose).await {
                    self.notify_error(plugin, "registration release", &error.to_string());
                }
            }
            Ok(_) => {}
            Err(error) => self.notify_error(plugin, "registration release", &error.to_string()),
        }
    }

    /// A JSON caller keeps a Lua disposer by id. It belongs to the caller's ctx: the kernel
    /// Commit a registration's disposer into a pre-reserved [`PendingRegistration`], so
    /// `registrations.release` and `dispose_ctx` release it when that ctx is disposed.
    pub(super) async fn hold_registration(
        &self,
        pending: PendingRegistration,
        _plugin: &str,
        value: Value,
    ) -> Result<Json, ServiceCallError> {
        let id = pending.commit(value).await?;
        Ok(json!({ "registration_id": id }))
    }

    fn reserve_slot_locked(
        state: &mut crate::State,
        caller: Option<u64>,
        requested_id: Option<String>,
        initial: Option<Function>,
    ) -> Result<(String, crate::Registration), ServiceCallError> {
        if let Some(caller_id) = caller
            && !state.ctxs.get(&caller_id).is_some_and(|context| !context.disposed)
        {
            return Err(ServiceCallError::CallerDisposed);
        }
        let id = requested_id.unwrap_or_else(next_registration_id);
        if state.ctxs.values().any(|ctx| ctx.registrations.contains_key(&id))
            || state.local_registrations.contains_key(&id)
            || state.callback_lifetimes.contains_key(&id)
        {
            return Err(ServiceCallError::Arguments(format!("duplicate registration `{id}`")));
        }
        let slot = Rc::new(RefCell::new(RegistrationSlot::new(initial)));
        match caller {
            Some(caller_id) => {
                let context = state.ctxs.get_mut(&caller_id).expect("checked non-disposed caller above");
                context.registrations.insert(id.clone(), Rc::clone(&slot));
            }
            None => {
                state.local_registrations.insert(id.clone(), Rc::clone(&slot));
            }
        }
        Ok((id, slot))
    }

    pub(crate) fn reserve_registration_optional(
        &self,
        caller: Option<u64>,
        requested_id: Option<String>,
    ) -> Result<PendingRegistration, ServiceCallError> {
        let mut state = self.st();
        let (id, slot) = Self::reserve_slot_locked(&mut state, caller, requested_id, None)?;
        Ok(PendingRegistration {
            kernel: self.clone(),
            caller,
            id,
            slot,
            hooks: Rc::new(RefCell::new(RegHooksState::default())),
            committed: false,
        })
    }

    /// Reserve a registration slot for `caller` ahead of provider execution; dropping the
    /// returned [`PendingRegistration`] without calling [`PendingRegistration::commit`]
    /// runs abort hooks, releases the reservation, and cancels any associated callback lifetime.
    pub fn reserve_registration(
        &self,
        caller: u64,
        requested_id: Option<String>,
    ) -> Result<PendingRegistration, ServiceCallError> {
        self.reserve_registration_optional(Some(caller), requested_id)
    }

    /// Register a connection-owned disposer in the kernel's unified registration table so
    /// `registrations.release { registration_id }` and `dispose_ctx` release it uniformly.
    pub fn insert_connection_registration(
        &self,
        caller: u64,
        id: Option<String>,
        dispose: Value,
        cancel: Option<CancellationToken>,
    ) -> Result<String, ServiceCallError> {
        let value = normalize_callable(self.lua(), dispose).map_err(|e| ServiceCallError::Result(e.to_string()))?;
        let Value::Function(dispose) = value else {
            return Err(ServiceCallError::Result("registration did not return a disposer".into()));
        };
        let mut state = self.st();
        let (id, _) = Self::reserve_slot_locked(&mut state, Some(caller), id, Some(dispose))?;
        if let Some(token) = cancel {
            state.callback_lifetimes.insert(id.clone(), token);
        }
        Ok(id)
    }

    /// IDs of registrations currently held for `caller`'s owner matching `prefix`.
    pub fn owner_registrations_matching(&self, caller: u64, prefix: &str) -> Vec<String> {
        let Ok((owner, _)) = self.service_caller(caller) else {
            return Vec::new();
        };
        self.st()
            .ctxs
            .get(&owner)
            .map(|ctx| ctx.registrations.keys().filter(|k| k.starts_with(prefix)).cloned().collect())
            .unwrap_or_default()
    }

    async fn release_slot(&self, handle: &crate::Registration) -> mlua::Result<ReleaseOutcome> {
        let slot_ptr = Rc::as_ptr(handle) as usize;
        if ACTIVE_RELEASE_SLOTS.try_with(|active| active.borrow().contains(&slot_ptr)).unwrap_or(false) {
            return Ok(ReleaseOutcome::Reentrant);
        }

        struct ReleaseGuard<'a> {
            handle: &'a crate::Registration,
            done: Rc<tokio::sync::Notify>,
            armed: bool,
        }
        impl Drop for ReleaseGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let mut slot = self.handle.borrow_mut();
                if let RegistrationPhase::Releasing { dispose, .. } =
                    std::mem::replace(&mut slot.phase, RegistrationPhase::Released)
                {
                    slot.phase = RegistrationPhase::Committed(dispose);
                }
                drop(slot);
                self.done.notify_waiters();
            }
        }

        struct ActiveSlotPop(usize);
        impl Drop for ActiveSlotPop {
            fn drop(&mut self) {
                let _ = ACTIVE_RELEASE_SLOTS.try_with(|active| {
                    let mut stack = active.borrow_mut();
                    if let Some(pos) = stack.iter().rposition(|p| *p == self.0) {
                        stack.remove(pos);
                    }
                });
            }
        }

        enum Step {
            Return(ReleaseOutcome),
            Wait(Rc<tokio::sync::Notify>),
            Run(Function, Rc<tokio::sync::Notify>),
        }

        loop {
            let step = {
                let mut slot = handle.borrow_mut();
                match std::mem::replace(&mut slot.phase, RegistrationPhase::Released) {
                    RegistrationPhase::Pending => {
                        slot.phase = RegistrationPhase::Pending;
                        Step::Return(ReleaseOutcome::Pending)
                    }
                    RegistrationPhase::Released => Step::Return(ReleaseOutcome::AlreadyReleased),
                    RegistrationPhase::Releasing { dispose, done } => {
                        let wait = Rc::clone(&done);
                        slot.phase = RegistrationPhase::Releasing { dispose, done };
                        Step::Wait(wait)
                    }
                    RegistrationPhase::Committed(dispose) => {
                        let done = Rc::new(tokio::sync::Notify::new());
                        slot.phase = RegistrationPhase::Releasing { dispose: dispose.clone(), done: Rc::clone(&done) };
                        Step::Run(dispose, done)
                    }
                }
            };
            let (dispose, done) = match step {
                Step::Return(outcome) => return Ok(outcome),
                Step::Wait(wait) => {
                    wait.notified().await;
                    continue;
                }
                Step::Run(dispose, done) => (dispose, done),
            };

            let mut guard = ReleaseGuard { handle, done: Rc::clone(&done), armed: true };
            let in_scope = ACTIVE_RELEASE_SLOTS
                .try_with(|active| {
                    active.borrow_mut().push(slot_ptr);
                })
                .is_ok();
            let res = if in_scope {
                let _pop = ActiveSlotPop(slot_ptr);
                release_disposer(self.lua(), dispose).await
            } else {
                ACTIVE_RELEASE_SLOTS.scope(RefCell::new(vec![slot_ptr]), release_disposer(self.lua(), dispose)).await
            };
            guard.armed = false;
            match res {
                Ok(()) => {
                    handle.borrow_mut().phase = RegistrationPhase::Released;
                    done.notify_waiters();
                    return Ok(ReleaseOutcome::Released);
                }
                Err(err) => {
                    let mut slot = handle.borrow_mut();
                    if let RegistrationPhase::Releasing { dispose, .. } =
                        std::mem::replace(&mut slot.phase, RegistrationPhase::Released)
                    {
                        slot.phase = RegistrationPhase::Committed(dispose);
                    }
                    drop(slot);
                    done.notify_waiters();
                    return Err(err);
                }
            }
        }
    }

    async fn release_slot_and_prune(&self, plugin: &str, handle: &crate::Registration) -> mlua::Result<ReleaseOutcome> {
        match self.release_slot(handle).await {
            Ok(outcome) => {
                if matches!(outcome, ReleaseOutcome::Released | ReleaseOutcome::AlreadyReleased) {
                    self.st().pending_releases.retain(|(_, queued)| !Rc::ptr_eq(queued, handle));
                }
                Ok(outcome)
            }
            Err(error) => {
                self.notify_error(plugin, "registration release", &error.to_string());
                Err(error)
            }
        }
    }

    async fn release_registration_inner(
        &self,
        caller: Option<u64>,
        id: &str,
        ignore_disposed_caller: bool,
    ) -> Result<bool, ServiceCallError> {
        let (owner, handle) = match caller {
            Some(caller_id) => {
                let owner = match self.service_caller(caller_id) {
                    Ok((owner, _)) => owner,
                    Err(ServiceCallError::CallerDisposed) if ignore_disposed_caller => return Ok(false),
                    Err(err) => return Err(err),
                };
                let handle = self.st().ctxs.get(&owner).and_then(|context| context.registrations.get(id).cloned());
                (Some(owner), handle)
            }
            None => (None, self.st().local_registrations.get(id).cloned()),
        };
        let Some(handle) = handle else { return Ok(false) };
        self.end_callbacks(id);
        let released = self.release_slot(&handle).await? == ReleaseOutcome::Released;
        if released {
            let mut state = self.st();
            match owner {
                Some(owner_id) => {
                    if let Some(context) = state.ctxs.get_mut(&owner_id)
                        && context.registrations.get(id).is_some_and(|existing| Rc::ptr_eq(existing, &handle))
                    {
                        context.registrations.remove(id);
                    }
                }
                None => {
                    if state.local_registrations.get(id).is_some_and(|existing| Rc::ptr_eq(existing, &handle)) {
                        state.local_registrations.remove(id);
                    }
                }
            }
        }
        Ok(released)
    }

    /// Release one registration held for `caller`. Unknown, foreign or already released ids
    /// return false. Independent concurrent releases wait on the in-flight release while reentrant
    /// calls from inside the same disposer return `Ok(false)` without self-deadlock; failures and
    /// mid-await cancellations revert to `Committed` so callers or `retry_releases` can retry.
    pub async fn release_registration(&self, caller: u64, id: &str) -> Result<bool, ServiceCallError> {
        self.release_registration_inner(Some(caller), id, false).await
    }

    /// Release a Lua-caller registration (owner-scoped or ownerless/local) through the unified
    /// kernel release state machine.
    pub(crate) async fn release_registration_for_lua(
        &self,
        owner: Option<u64>,
        id: &str,
    ) -> Result<bool, ServiceCallError> {
        self.release_registration_inner(owner, id, true).await
    }

    /// Move an undelivered/aborted registration into `pending_releases` before awaiting release so
    /// even mid-await cancellation or disposer failure preserves retryable ownership for
    /// [`Kernel::retry_releases`].
    pub async fn release_or_queue_registration(&self, caller: u64, id: &str) {
        let moved = {
            let mut state = self.st();
            let popped = state.ctxs.get_mut(&caller).and_then(|ctx| {
                let handle = ctx.registrations.remove(id)?;
                let plugin = if ctx.plugin.is_empty() { String::from("registration") } else { ctx.plugin.clone() };
                Some((plugin, handle))
            });
            if let Some((ref plugin, ref handle)) = popped {
                drop(state);
                self.queue_pending_release(plugin, handle);
            } else {
                drop(state);
            }
            popped
        };
        if let Some((plugin, handle)) = moved {
            self.end_callbacks(id);
            let _ = self.release_slot_and_prune(&plugin, &handle).await;
        }
    }

    fn queue_pending_release(&self, plugin: &str, handle: &crate::Registration) {
        let mut st = self.st();
        if !st.pending_releases.iter().any(|(_, queued)| Rc::ptr_eq(queued, handle)) {
            st.pending_releases.push((plugin.to_owned(), Rc::clone(handle)));
        }
    }

    /// Release `held` for `plugin`. Every handle is queued first and leaves the queue only once
    /// released, so a release cancelled midway (a shutdown deadline) loses none: the next
    /// `retry_releases` picks them up.
    pub(crate) async fn release_all(&self, plugin: &str, held: Vec<crate::Registration>) {
        for handle in held {
            self.queue_pending_release(plugin, &handle);
        }
        self.retry_releases().await;
    }

    /// Retry the releases that failed when their owners were disposed; returns how many are
    /// still pending.
    pub async fn retry_releases(&self) -> usize {
        // a snapshot to walk; each handle stays queued until its release succeeds
        let pending: Vec<(String, crate::Registration)> = self.st().pending_releases.clone();
        for (plugin, handle) in pending {
            let _ = self.release_slot_and_prune(&plugin, &handle).await;
        }
        self.st().pending_releases.len()
    }
}
