//! Per-session runtime state held by `Host` and `SessionRuntime`:
//! - `AnswererSlot`: exclusive UI/approval/elicitation answerer lease
//! - `InboundHeld`: per-session inbound peer message hold quota (replaces process-global `HELD`)

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use mlua::{Function, Lua, Table, Value};

/// Stable per-connection identifier assigned when a transport connection opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnId(pub u64);

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a unique [`ConnId`] within this process.
pub fn alloc_conn_id() -> ConnId {
    ConnId(NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed))
}

pub type RevokeFn = Box<dyn FnOnce(&str)>;

struct AnswererState {
    conn_id: ConnId,
    lease_id: u64,
    approval_voters: Vec<Function>,
    saved_ui: Option<(Table, Vec<(&'static str, Value)>)>,
    active_selects: HashMap<String, Function>,
    elicitation_release: Option<Function>,
    on_revoke: Option<RevokeFn>,
}

/// Single-answerer lease for one host/session.
/// At most one connection may hold `approval_voters`, `saved_ui`, and `elicitation` forwarding at
/// a time. Replacing or releasing the holder immediately restores Lua UI, releases voters, and
/// invokes `on_revoke` (recording `is_replacing()` during handover so RPC relays can distinguish
/// lease replacement from explicit capability withdrawal or teardown).
pub struct AnswererSlot {
    inner: RefCell<Option<AnswererState>>,
    next_lease_id: Cell<u64>,
    replacing: Cell<bool>,
}

struct ReplacingGuard<'a>(&'a Cell<bool>);

impl Drop for ReplacingGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Default for AnswererSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl AnswererSlot {
    pub fn new() -> Self {
        Self { inner: RefCell::new(None), next_lease_id: Cell::new(1), replacing: Cell::new(false) }
    }

    pub fn holder(&self) -> Option<ConnId> {
        self.inner.borrow().as_ref().map(|s| s.conn_id)
    }

    pub fn is_holder(&self, conn_id: ConnId) -> bool {
        self.inner.borrow().as_ref().is_some_and(|s| s.conn_id == conn_id)
    }

    pub fn is_replacing(&self) -> bool {
        self.replacing.get()
    }

    /// Acquire the answerer lease for `conn_id`. If another connection holds the lease, it is
    /// revoked first; if `conn_id` already holds it, its revocation callback is refreshed.
    pub fn acquire(&self, lua: &Lua, conn_id: ConnId, on_revoke: RevokeFn) -> u64 {
        {
            let mut guard = self.inner.borrow_mut();
            if let Some(state) = guard.as_mut()
                && state.conn_id == conn_id
            {
                state.on_revoke = Some(on_revoke);
                return state.lease_id;
            }
        }
        self.replacing.set(true);
        let _guard = ReplacingGuard(&self.replacing);
        self.revoke_current(lua, "answerer replaced");
        drop(_guard);
        let lease_id = self.next_lease_id.get();
        self.next_lease_id.set(lease_id.wrapping_add(1));
        *self.inner.borrow_mut() = Some(AnswererState {
            conn_id,
            lease_id,
            approval_voters: Vec::new(),
            saved_ui: None,
            active_selects: HashMap::new(),
            elicitation_release: None,
            on_revoke: Some(on_revoke),
        });
        lease_id
    }

    /// Release the lease if `conn_id` is the current holder.
    pub fn release(&self, lua: &Lua, conn_id: ConnId, reason: &str) -> bool {
        if !self.is_holder(conn_id) {
            return false;
        }
        self.revoke_current(lua, reason)
    }

    fn revoke_current(&self, _lua: &Lua, reason: &str) -> bool {
        let Some(mut state) = self.inner.borrow_mut().take() else {
            return false;
        };
        for release in state.approval_voters.drain(..) {
            if let Err(e) = release.call::<()>(()) {
                tracing::warn!("answerer approval voter release: {e}");
            }
        }
        if let Some(release) = state.elicitation_release.take()
            && let Err(e) = release.call::<()>(())
        {
            tracing::warn!("answerer elicitation release: {e}");
        }
        restore_saved_ui(state.saved_ui);
        state.active_selects.clear();
        if let Some(cb) = state.on_revoke.take() {
            cb(reason);
        }
        true
    }

    pub fn has_approval_voters(&self, conn_id: ConnId) -> bool {
        self.inner.borrow().as_ref().is_some_and(|s| s.conn_id == conn_id && !s.approval_voters.is_empty())
    }

    pub fn push_approval_voter(&self, conn_id: ConnId, release: Function) -> bool {
        let mut guard = self.inner.borrow_mut();
        let Some(state) = guard.as_mut().filter(|s| s.conn_id == conn_id) else {
            return false;
        };
        state.approval_voters.push(release);
        true
    }

    pub fn take_approval_voters(&self, conn_id: ConnId) -> Vec<Function> {
        let mut guard = self.inner.borrow_mut();
        let Some(state) = guard.as_mut().filter(|s| s.conn_id == conn_id) else {
            return Vec::new();
        };
        std::mem::take(&mut state.approval_voters)
    }

    pub fn has_saved_ui(&self, conn_id: ConnId) -> bool {
        self.inner
            .borrow()
            .as_ref()
            .is_some_and(|s| s.conn_id == conn_id && s.saved_ui.as_ref().is_some_and(|(_, v)| !v.is_empty()))
    }

    pub fn set_saved_ui(&self, conn_id: ConnId, ui_table: Table, saved: Vec<(&'static str, Value)>) -> bool {
        let mut guard = self.inner.borrow_mut();
        let Some(state) = guard.as_mut().filter(|s| s.conn_id == conn_id) else {
            return false;
        };
        state.saved_ui = Some((ui_table, saved));
        true
    }

    pub fn restore_ui(&self, _lua: &Lua, conn_id: ConnId) {
        let saved = {
            let mut guard = self.inner.borrow_mut();
            let Some(state) = guard.as_mut().filter(|s| s.conn_id == conn_id) else {
                return;
            };
            state.active_selects.clear();
            state.saved_ui.take()
        };
        restore_saved_ui(saved);
    }

    pub fn insert_active_select(&self, conn_id: ConnId, id: String, cb: Function) {
        if let Some(state) = self.inner.borrow_mut().as_mut().filter(|s| s.conn_id == conn_id) {
            state.active_selects.insert(id, cb);
        }
    }

    pub fn remove_active_select(&self, conn_id: ConnId, id: &str) {
        if let Some(state) = self.inner.borrow_mut().as_mut().filter(|s| s.conn_id == conn_id) {
            state.active_selects.remove(id);
        }
    }

    pub fn get_active_select(&self, conn_id: ConnId, id: &str) -> Option<Function> {
        self.inner.borrow().as_ref().filter(|s| s.conn_id == conn_id).and_then(|s| s.active_selects.get(id).cloned())
    }

    pub fn has_elicitation(&self, conn_id: ConnId) -> bool {
        self.inner.borrow().as_ref().is_some_and(|s| s.conn_id == conn_id && s.elicitation_release.is_some())
    }

    pub fn set_elicitation_release(&self, conn_id: ConnId, release: Function) -> bool {
        let mut guard = self.inner.borrow_mut();
        let Some(state) = guard.as_mut().filter(|s| s.conn_id == conn_id) else {
            return false;
        };
        state.elicitation_release = Some(release);
        true
    }

    pub fn take_elicitation_release(&self, conn_id: ConnId) -> Option<Function> {
        self.inner.borrow_mut().as_mut().filter(|s| s.conn_id == conn_id).and_then(|s| s.elicitation_release.take())
    }
}

fn restore_saved_ui(saved: Option<(Table, Vec<(&'static str, Value)>)>) {
    let Some((ui, entries)) = saved else {
        return;
    };
    for (k, v) in entries {
        let _ = ui.set(k, v);
    }
}

/// Default per-session cap on inbound peer messages waiting for user confirmation.
pub const DEFAULT_MAX_INBOUND_HELD: usize = 32;

/// Per-session counter of inbound peer messages currently waiting for confirmation.
#[derive(Clone)]
pub struct InboundHeld {
    max: usize,
    count: Rc<Cell<usize>>,
}

impl Default for InboundHeld {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_INBOUND_HELD)
    }
}

impl InboundHeld {
    pub fn new(max: usize) -> Self {
        Self { max, count: Rc::new(Cell::new(0)) }
    }

    pub fn max(&self) -> usize {
        self.max
    }

    pub fn count(&self) -> usize {
        self.count.get()
    }

    pub fn try_acquire(&self) -> Option<InboundHeldGuard> {
        let cur = self.count.get();
        if cur >= self.max {
            return None;
        }
        self.count.set(cur + 1);
        Some(InboundHeldGuard { count: self.count.clone() })
    }
}

/// RAII slot released when an inbound peer message is answered or dropped.
pub struct InboundHeldGuard {
    count: Rc<Cell<usize>>,
}

impl Drop for InboundHeldGuard {
    fn drop(&mut self) {
        self.count.set(self.count.get().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_held_instances_are_isolated() {
        let a = InboundHeld::new(2);
        let b = InboundHeld::new(2);
        let _g1 = a.try_acquire().unwrap();
        let _g2 = a.try_acquire().unwrap();
        assert!(a.try_acquire().is_none());
        let g_b = b.try_acquire();
        assert!(g_b.is_some());
        drop(_g1);
        assert!(a.try_acquire().is_some());
    }
}
