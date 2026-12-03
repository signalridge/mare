//! Per-session runtime state held by `Host` and `SessionRuntime`:
//! - `AnswererSlot`: exclusive UI/approval/elicitation answerer lease
//! - `InboundHeld`: per-session inbound peer message hold quota (replaces process-global `HELD`)
//! - `SessionPromptReceipts`: per-session prompt idempotency cache

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use lru::LruCache;
use mlua::{Function, Lua, Table, Value};
use serde_json::Value as J;
use sha2::Digest;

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

struct PromptRequestEntry {
    fingerprint: [u8; 32],
    answer: J,
    bytes: usize,
}

struct SessionPromptRequests {
    entries: HashMap<String, PromptRequestEntry>,
    order: VecDeque<String>,
    bytes: usize,
}

pub struct PromptRequestCache {
    per_session_max: usize,
    max_sessions: usize,
    max_total_entries: usize,
    max_total_bytes: usize,
    total_entries: usize,
    total_bytes: usize,
    sessions: LruCache<String, SessionPromptRequests>,
}

pub const PROMPT_REQUESTS_MAX: usize = 4096;
pub const PROMPT_REQUEST_SESSIONS_MAX: usize = 64;
pub const PROMPT_REQUESTS_TOTAL_MAX: usize = 16_384;
pub const PROMPT_REQUESTS_TOTAL_BYTES_MAX: usize = 16 * 1024 * 1024;
const PROMPT_REQUEST_ENTRY_OVERHEAD: usize = 2 * std::mem::size_of::<String>() + 16;
const _: () = assert!(2 * mare_protocol::PROMPT_REQUEST_ID_MAX_BYTES + 4096 < PROMPT_REQUESTS_TOTAL_BYTES_MAX);

pub fn prompt_content_fingerprint(content: &str) -> [u8; 32] {
    sha2::Sha256::digest(content.as_bytes()).into()
}

fn json_estimated_bytes(v: &J) -> usize {
    match v {
        J::Null => 4,
        J::Bool(_) => 5,
        J::Number(_) => 16,
        J::String(s) => s.len() + 2,
        J::Array(items) => 2 + items.iter().map(json_estimated_bytes).sum::<usize>(),
        J::Object(map) => 2 + map.iter().map(|(k, val)| k.len() + 4 + json_estimated_bytes(val)).sum::<usize>(),
    }
}

pub fn prompt_entry_bytes(rid: &str, answer: &J) -> usize {
    std::mem::size_of::<PromptRequestEntry>()
        + PROMPT_REQUEST_ENTRY_OVERHEAD
        + 2 * rid.len()
        + json_estimated_bytes(answer)
}

impl PromptRequestCache {
    pub fn new(per_session_max: usize, max_sessions: usize, max_total_entries: usize, max_total_bytes: usize) -> Self {
        Self {
            per_session_max,
            max_sessions,
            max_total_entries,
            max_total_bytes,
            total_entries: 0,
            total_bytes: 0,
            sessions: LruCache::unbounded(),
        }
    }

    pub fn remove_session(&mut self, sid: &str) -> bool {
        if let Some(removed) = self.sessions.pop(sid) {
            self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            true
        } else {
            false
        }
    }

    fn evict_lru_session_except(&mut self, keep_sid: Option<&str>) -> bool {
        let removed = match keep_sid {
            None => self.sessions.pop_lru().map(|(_, removed)| removed),
            Some(keep) if self.sessions.peek_lru().is_some_and(|(s, _)| s != keep) => {
                self.sessions.pop_lru().map(|(_, removed)| removed)
            }
            Some(keep) => {
                let Some(evict_sid) =
                    self.sessions.iter().rev().find(|(s, _)| s.as_str() != keep).map(|(s, _)| s.clone())
                else {
                    return false;
                };
                self.sessions.pop(&evict_sid)
            }
        };
        let Some(removed) = removed else {
            return false;
        };
        self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        true
    }

    fn pop_oldest_in_session(&mut self, sid: &str) -> bool {
        let Some(session) = self.sessions.peek_mut(sid) else {
            return false;
        };
        while let Some(oldest) = session.order.pop_front() {
            if let Some(removed) = session.entries.remove(&oldest) {
                session.bytes = session.bytes.saturating_sub(removed.bytes);
                self.total_entries = self.total_entries.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                return true;
            }
        }
        false
    }

    pub fn get(&mut self, sid: &str, rid: &str) -> Option<([u8; 32], J)> {
        let found = {
            let entry = self.sessions.peek(sid)?.entries.get(rid)?;
            (entry.fingerprint, entry.answer.clone())
        };
        self.sessions.promote(sid);
        Some(found)
    }

    pub fn insert(&mut self, sid: String, rid: String, fingerprint: [u8; 32], answer: J) {
        if self.per_session_max == 0
            || self.max_sessions == 0
            || self.max_total_entries == 0
            || self.max_total_bytes == 0
        {
            return;
        }
        let entry_bytes = prompt_entry_bytes(&rid, &answer);
        if entry_bytes > self.max_total_bytes {
            return;
        }
        if let Some(session) = self.sessions.peek_mut(&sid)
            && let Some(entry) = session.entries.get_mut(&rid)
        {
            let old_bytes = entry.bytes;
            *entry = PromptRequestEntry { fingerprint, answer, bytes: entry_bytes };
            session.bytes = session.bytes.saturating_sub(old_bytes).saturating_add(entry_bytes);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes).saturating_add(entry_bytes);
            while self.total_bytes > self.max_total_bytes {
                if self.evict_lru_session_except(Some(&sid)) {
                    continue;
                }
                if !self.pop_oldest_in_session(&sid) {
                    break;
                }
            }
            self.sessions.promote(&sid);
            return;
        }
        let mut is_new_session = true;
        if let Some(session) = self.sessions.peek_mut(&sid) {
            is_new_session = false;
            while session.entries.len() >= self.per_session_max {
                if let Some(oldest) = session.order.pop_front() {
                    if let Some(removed) = session.entries.remove(&oldest) {
                        session.bytes = session.bytes.saturating_sub(removed.bytes);
                        self.total_entries = self.total_entries.saturating_sub(1);
                        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                    }
                } else {
                    break;
                }
            }
        }
        if is_new_session {
            while self.sessions.len() >= self.max_sessions {
                if !self.evict_lru_session_except(None) {
                    break;
                }
            }
        }
        while self.total_entries >= self.max_total_entries
            || self.total_bytes.saturating_add(entry_bytes) > self.max_total_bytes
        {
            if self.evict_lru_session_except(Some(&sid)) {
                continue;
            }
            if !self.pop_oldest_in_session(&sid) {
                break;
            }
        }
        let session = self.sessions.get_or_insert_mut(sid, || SessionPromptRequests {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        });
        session.order.push_back(rid.clone());
        session.bytes = session.bytes.saturating_add(entry_bytes);
        session.entries.insert(rid, PromptRequestEntry { fingerprint, answer, bytes: entry_bytes });
        self.total_entries += 1;
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
    }

    #[cfg(test)]
    fn remove(&mut self, sid: &str, rid: &str) {
        let mut become_empty = false;
        if let Some(session) = self.sessions.peek_mut(sid)
            && let Some(removed) = session.entries.remove(rid)
        {
            if let Some(pos) = session.order.iter().position(|id| id == rid) {
                session.order.remove(pos);
            }
            session.bytes = session.bytes.saturating_sub(removed.bytes);
            self.total_entries = self.total_entries.saturating_sub(1);
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            become_empty = session.entries.is_empty();
        }
        if become_empty {
            self.sessions.pop(sid);
        }
    }
}

/// Per-host / per-session prompt idempotency cache.
pub struct SessionPromptReceipts {
    cache: RefCell<PromptRequestCache>,
}

impl Default for SessionPromptReceipts {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionPromptReceipts {
    pub fn new() -> Self {
        Self::with_limits(
            PROMPT_REQUESTS_MAX,
            PROMPT_REQUEST_SESSIONS_MAX,
            PROMPT_REQUESTS_TOTAL_MAX,
            PROMPT_REQUESTS_TOTAL_BYTES_MAX,
        )
    }

    pub fn with_limits(
        per_session_max: usize,
        max_sessions: usize,
        max_total_entries: usize,
        max_total_bytes: usize,
    ) -> Self {
        Self {
            cache: RefCell::new(PromptRequestCache::new(
                per_session_max,
                max_sessions,
                max_total_entries,
                max_total_bytes,
            )),
        }
    }

    pub fn get(&self, sid: &str, rid: &str) -> Option<([u8; 32], J)> {
        self.cache.borrow_mut().get(sid, rid)
    }

    pub fn insert(&self, sid: String, rid: String, fingerprint: [u8; 32], answer: J) {
        self.cache.borrow_mut().insert(sid, rid, fingerprint, answer);
    }

    pub fn remove_session(&self, sid: &str) -> bool {
        self.cache.borrow_mut().remove_session(sid)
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

    #[test]
    fn prompt_receipts_instances_are_isolated() {
        let r1 = SessionPromptReceipts::new();
        let r2 = SessionPromptReceipts::new();
        let fp = prompt_content_fingerprint("hello");
        r1.insert("same-sid".into(), "rid-1".into(), fp, serde_json::json!({"started": true}));
        assert!(r1.get("same-sid", "rid-1").is_some());
        assert!(r2.get("same-sid", "rid-1").is_none());
    }

    #[test]
    fn prompt_entry_bytes_counts_both_key_copies_and_container_overhead() {
        let answer = serde_json::json!({"turnId": "t1"});
        let base = prompt_entry_bytes("", &answer);
        assert_eq!(
            base,
            std::mem::size_of::<PromptRequestEntry>() + PROMPT_REQUEST_ENTRY_OVERHEAD + json_estimated_bytes(&answer)
        );
        assert_eq!(prompt_entry_bytes("abcd", &answer) - base, 8);
        // The longest accepted requestId always fits the global budget, so it is always cached.
        let longest = "r".repeat(mare_protocol::PROMPT_REQUEST_ID_MAX_BYTES);
        let mut cache = PromptRequestCache::new(16, 16, 1024, PROMPT_REQUESTS_TOTAL_BYTES_MAX);
        cache.insert("s1".into(), longest.clone(), fp("c1"), answer.clone());
        assert_eq!(cache.get("s1", &longest).unwrap().1, answer);
        assert_eq!(cache.total_bytes, prompt_entry_bytes(&longest, &answer));
    }

    fn fp(s: &str) -> [u8; 32] {
        prompt_content_fingerprint(s)
    }

    #[test]
    fn prompt_request_cache_evicts_per_session_without_touching_other_sessions() {
        let mut cache = PromptRequestCache::new(3, 8, 5, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), serde_json::json!({"turn": 1}));
        cache.insert("s2".into(), "r1".into(), fp("other-1"), serde_json::json!({"turn": 10}));
        cache.insert("s2".into(), "r2".into(), fp("other-2"), serde_json::json!({"turn": 11}));

        cache.insert("s1".into(), "r2".into(), fp("c2"), serde_json::json!({"turn": 2}));
        cache.insert("s1".into(), "r3".into(), fp("c3"), serde_json::json!({"turn": 3}));
        cache.insert("s1".into(), "r4".into(), fp("c4"), serde_json::json!({"turn": 4}));

        assert!(cache.get("s1", "r1").is_none());
        assert_eq!(cache.get("s1", "r2").unwrap().1, serde_json::json!({"turn": 2}));
        assert_eq!(cache.get("s1", "r3").unwrap().1, serde_json::json!({"turn": 3}));
        assert_eq!(cache.get("s1", "r4").unwrap().1, serde_json::json!({"turn": 4}));
        assert_eq!(cache.get("s2", "r1").unwrap().1, serde_json::json!({"turn": 10}));
        assert_eq!(cache.get("s2", "r2").unwrap().1, serde_json::json!({"turn": 11}));
        assert_eq!(cache.total_entries, 5);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_session_limit() {
        let mut cache = PromptRequestCache::new(4, 2, 16, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), serde_json::json!({"turn": 1}));
        cache.insert("s2".into(), "r1".into(), fp("c2"), serde_json::json!({"turn": 2}));
        assert_eq!(cache.get("s1", "r1").unwrap().1, serde_json::json!({"turn": 1}));

        cache.insert("s3".into(), "r1".into(), fp("c3"), serde_json::json!({"turn": 3}));
        assert!(cache.get("s2", "r1").is_none());
        assert_eq!(cache.get("s1", "r1").unwrap().1, serde_json::json!({"turn": 1}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, serde_json::json!({"turn": 3}));
        assert_eq!(cache.sessions.len(), 2);
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_total_entry_budget() {
        let mut cache = PromptRequestCache::new(4, 10, 4, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), serde_json::json!({"turn": 1}));
        cache.insert("s1".into(), "r2".into(), fp("c2"), serde_json::json!({"turn": 2}));
        cache.insert("s1".into(), "r3".into(), fp("c3"), serde_json::json!({"turn": 3}));
        cache.insert("s2".into(), "r1".into(), fp("d1"), serde_json::json!({"turn": 10}));
        assert_eq!(cache.total_entries, 4);

        cache.insert("s3".into(), "r1".into(), fp("e1"), serde_json::json!({"turn": 20}));
        assert!(cache.get("s1", "r1").is_none());
        assert_eq!(cache.get("s2", "r1").unwrap().1, serde_json::json!({"turn": 10}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, serde_json::json!({"turn": 20}));
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_byte_budget() {
        let small = serde_json::json!({"turn": 1});
        let single_bytes = prompt_entry_bytes("r1", &small);
        let max_bytes = single_bytes * 2 + 16;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);

        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());
        cache.insert("s2".into(), "r1".into(), fp("c2"), small.clone());
        assert_eq!(cache.total_entries, 2);
        assert!(cache.total_bytes <= max_bytes);
        assert!(cache.get("s1", "r1").is_some());

        cache.insert("s3".into(), "r1".into(), fp("c3"), small);
        assert!(cache.get("s2", "r1").is_none());
        assert!(cache.get("s1", "r1").is_some());
        assert!(cache.get("s3", "r1").is_some());
        assert!(cache.total_bytes <= max_bytes);
    }

    #[test]
    fn prompt_request_cache_skips_oversized_entry_without_evicting_existing() {
        let small = serde_json::json!({"turn": 1});
        let max_bytes = prompt_entry_bytes("r1", &small) + 32;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);
        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());

        let huge_answer = serde_json::json!({"turn": 2, "note": "x".repeat(max_bytes)});
        cache.insert("s2".into(), "r2".into(), fp("c2"), huge_answer);

        assert_eq!(cache.get("s1", "r1").unwrap().1, small);
        assert!(cache.get("s2", "r2").is_none());
        assert!(cache.total_bytes <= max_bytes);
    }

    #[test]
    fn prompt_request_cache_stores_fixed_fingerprint_for_large_content() {
        let answer = serde_json::json!({"turnId": "t1", "duplicate": true});
        let max_bytes = prompt_entry_bytes("r1", &answer) + 64;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);
        let large_prompt = "a".repeat(1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp(&large_prompt), answer.clone());

        let (stored_fp, stored_answer) = cache.get("s1", "r1").unwrap();
        assert_eq!(stored_fp, fp(&large_prompt));
        assert_ne!(stored_fp, fp("different"));
        assert_eq!(stored_answer, answer);
        assert_eq!(cache.total_bytes, prompt_entry_bytes("r1", &answer));
    }

    #[test]
    fn prompt_request_cache_remove_session_clears_entries_and_frees_budget() {
        let mut cache = PromptRequestCache::new(4, 2, 4, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), serde_json::json!({"turn": 1}));
        cache.insert("s1".into(), "r2".into(), fp("c2"), serde_json::json!({"turn": 2}));
        cache.insert("s2".into(), "r1".into(), fp("d1"), serde_json::json!({"turn": 10}));
        assert_eq!(cache.total_entries, 3);
        let before_bytes = cache.total_bytes;

        assert!(cache.remove_session("s1"));
        assert!(!cache.remove_session("s1"));
        assert!(cache.get("s1", "r1").is_none());
        assert_eq!(cache.total_entries, 1);
        assert!(cache.total_bytes < before_bytes);
        assert_eq!(cache.sessions.len(), 1);
        assert_eq!(cache.get("s2", "r1").unwrap().1, serde_json::json!({"turn": 10}));

        cache.insert("s3".into(), "r1".into(), fp("e1"), serde_json::json!({"turn": 20}));
        assert_eq!(cache.get("s2", "r1").unwrap().1, serde_json::json!({"turn": 10}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, serde_json::json!({"turn": 20}));
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_remove_cleans_order_and_bounds_capacity() {
        let mut cache = PromptRequestCache::new(4, 4, 16, PROMPT_REQUESTS_TOTAL_BYTES_MAX);
        let answer = serde_json::json!({"started": true, "turnId": "t1"});
        for i in 0..100 {
            let rid = format!("r-{i}");
            cache.insert("s1".into(), rid.clone(), prompt_content_fingerprint(&rid), answer.clone());
            cache.remove("s1", &rid);
        }
        assert!(cache.sessions.is_empty(), "empty session must be removed after all entries removed");
        assert!(cache.sessions.peek_lru().is_none(), "LRU list must be empty when session becomes empty");
        assert_eq!(cache.total_entries, 0);
        assert_eq!(cache.total_bytes, 0);

        // Removing and re-inserting the same rid must not leave a stale order entry that evicts it early.
        cache.insert("s1".into(), "reused".into(), prompt_content_fingerprint("reused"), answer.clone());
        cache.remove("s1", "reused");
        cache.insert("s1".into(), "a".into(), prompt_content_fingerprint("a"), answer.clone());
        cache.insert("s1".into(), "b".into(), prompt_content_fingerprint("b"), answer.clone());
        cache.insert("s1".into(), "c".into(), prompt_content_fingerprint("c"), answer.clone());
        cache.insert("s1".into(), "reused".into(), prompt_content_fingerprint("reused"), answer.clone());
        assert!(cache.get("s1", "reused").is_some(), "reused rid must not be prematurely evicted");
    }

    #[test]
    fn prompt_request_cache_miss_does_not_promote_session_and_hit_keeps_inner_fifo() {
        let mut cache = PromptRequestCache::new(2, 2, 16, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), serde_json::json!({"turn": 1}));
        cache.insert("s1".into(), "r2".into(), fp("c2"), serde_json::json!({"turn": 2}));
        cache.insert("s2".into(), "r1".into(), fp("d1"), serde_json::json!({"turn": 10}));

        // A miss on an existing LRU session must not promote it ahead of s2.
        assert!(cache.get("s1", "missing").is_none());
        cache.insert("s3".into(), "r1".into(), fp("e1"), serde_json::json!({"turn": 20}));
        assert!(cache.get("s1", "r1").is_none(), "miss must not have promoted s1");
        assert!(cache.get("s2", "r1").is_some());
        assert!(cache.get("s3", "r1").is_some());

        // A hit on the oldest request in s2 promotes s2 in outer session LRU,
        // while keeping r1 oldest in s2's inner FIFO queue.
        cache.insert("s2".into(), "r2".into(), fp("d2"), serde_json::json!({"turn": 11}));
        assert!(cache.get("s3", "r1").is_some()); // order: s2 (LRU), s3 (MRU)
        assert_eq!(cache.get("s2", "r1").unwrap().1, serde_json::json!({"turn": 10})); // order: s3 (LRU), s2 (MRU)

        // Evicting at session limit drops s3 (LRU), proving the hit promoted s2.
        cache.insert("s4".into(), "r1".into(), fp("f1"), serde_json::json!({"turn": 30}));
        assert!(cache.get("s3", "r1").is_none());
        assert!(cache.get("s2", "r1").is_some());

        // Inserting a 3rd entry into s2 evicts r1 (FIFO oldest), even though r1 was just hit.
        cache.insert("s2".into(), "r3".into(), fp("d3"), serde_json::json!({"turn": 12}));
        assert!(cache.get("s2", "r1").is_none(), "inner per-session eviction must remain FIFO");
        assert_eq!(cache.get("s2", "r2").unwrap().1, serde_json::json!({"turn": 11}));
        assert_eq!(cache.get("s2", "r3").unwrap().1, serde_json::json!({"turn": 12}));
    }

    #[test]
    fn prompt_request_cache_update_keeps_target_session_and_remove_does_not_promote() {
        let small = serde_json::json!({"turn": 1});
        let big = serde_json::json!({"turn": 1, "note": "x".repeat(256)});
        let max_bytes = prompt_entry_bytes("r1", &big) + 16;
        let mut cache = PromptRequestCache::new(4, 2, 16, max_bytes);

        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());
        cache.insert("s2".into(), "r1".into(), fp("d1"), small.clone());
        // s1 is LRU, s2 is MRU. Updating s1/r1 to exceed budget must evict s2, keeping s1.
        cache.insert("s1".into(), "r1".into(), fp("c1-big"), big.clone());
        assert!(cache.get("s2", "r1").is_none());
        assert_eq!(cache.get("s1", "r1").unwrap().1, big);
        assert_eq!(cache.total_entries, 1);
        assert_eq!(cache.total_bytes, prompt_entry_bytes("r1", &big));

        // Removing one entry from a multi-entry LRU session must not promote it.
        let mut cache = PromptRequestCache::new(4, 2, 16, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());
        cache.insert("s1".into(), "r2".into(), fp("c2"), small.clone());
        cache.insert("s2".into(), "r1".into(), fp("d1"), small.clone());
        cache.remove("s1", "r2");
        cache.insert("s3".into(), "r1".into(), fp("e1"), small);
        assert!(cache.get("s1", "r1").is_none(), "partial remove must not promote s1");
        assert!(cache.get("s2", "r1").is_some());
        assert!(cache.get("s3", "r1").is_some());
    }
}
