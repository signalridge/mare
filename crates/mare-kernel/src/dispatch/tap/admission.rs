//! Event admission into the bounded session log (lossy coalescing & required backpressure).

use std::sync::Arc;

use mare_protocol::event_registry::{self, EventDelivery};
use mare_protocol::headless;
use serde_json::Value;

use super::EventLog;
use super::log::{
    PendingRetained, commit_entry_locked, encode_wire_event, evict_unpinned, fail_next_blocking_fixed_consumer,
    flush_retained_locked, has_room, is_external_in_map, payload_turn_id, record_drop_for_matching_locked,
    record_retained_locked,
};

impl EventLog {
    pub(super) fn record_refusal_drop(&self, event: &str) {
        let mut st = self.lock();
        record_drop_for_matching_locked(&mut st, event);
    }

    /// Admit a JSON event into the session log, projecting through the VM wire projector if active.
    ///
    /// Oversized or unencodable events never enter the log and take no `seq`: instead every
    /// matching external stream consumer receives `Dropped { count }`, and `Err` is returned only
    /// on JSON serialization failure so the kernel can record a diagnostic without throwing to
    /// the emitter.
    pub async fn admit_json(&self, event: &str, payload: Value) -> Result<(), String> {
        self.admit_json_scoped(event, payload, None).await
    }

    pub(crate) async fn admit_json_scoped(
        &self,
        event: &str,
        payload: Value,
        scope: Option<mare_protocol::EventScope>,
    ) -> Result<(), String> {
        self.admit_json_scoped_seq(event, payload, scope).await.map(|_| ())
    }

    pub(crate) async fn admit_json_scoped_seq(
        &self,
        event: &str,
        mut payload: Value,
        scope: Option<mare_protocol::EventScope>,
    ) -> Result<Option<u64>, String> {
        if headless::is_process_only(event) {
            return Ok(None);
        }
        let encoded = {
            let contract_meta =
                self.inner.contract_events.read().unwrap_or_else(|e| e.into_inner()).get(event).copied();
            let public = {
                let map = self.inner.contract_events.read().unwrap_or_else(|e| e.into_inner());
                is_external_in_map(&map, event)
            };
            let mut st = self.lock();
            let resolved_scope = scope
                .or_else(|| event_registry::scope_of(event))
                .or_else(|| contract_meta.map(|m| m.scope))
                .unwrap_or(mare_protocol::EventScope::Session);
            if resolved_scope == mare_protocol::EventScope::Turn
                && payload.get("turn_id").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty())
            {
                record_drop_for_matching_locked(&mut st, event);
                return Err(format!("turn-scoped event `{event}` requires non-empty string `turn_id`"));
            }
            let mut filter_wants = false;
            let mut headless_required = false;
            for c in &st.consumers {
                if !c.alive {
                    continue;
                }
                if c.target.matches(st.session_id.as_deref())
                    && let Some((_, req_hint)) = c.filter.select(event)
                {
                    filter_wants = true;
                    if req_hint == Some(true) {
                        headless_required = true;
                    }
                }
            }
            if !public && !filter_wants {
                return Ok(None);
            }
            let def = event_registry::find(event);
            let required = def
                .map(|d| d.delivery == EventDelivery::Required)
                .or_else(|| contract_meta.map(|m| m.delivery == EventDelivery::Required))
                .unwrap_or(headless_required);
            let retain = def.map(|d| d.retain).or_else(|| contract_meta.map(|m| m.retain)).unwrap_or(false);
            let ignorable = def.map(|d| d.ignorable).or_else(|| contract_meta.map(|m| m.ignorable)).unwrap_or(false);
            if let Some(proj) = st.wire_projector.active() {
                proj.project_json(&mut payload);
            }
            let turn_id = payload_turn_id(&payload);
            let wire_json =
                match encode_wire_event(&st, event, st.next_seq, turn_id.as_deref(), ignorable, &payload, false) {
                    Ok(wire_json) => wire_json,
                    Err(err) => {
                        record_drop_for_matching_locked(&mut st, event);
                        return Err(err);
                    }
                };
            if wire_json.len() > st.limits.max_event_bytes {
                record_drop_for_matching_locked(&mut st, event);
                return Ok(None);
            }
            if retain {
                record_retained_locked(&mut st, event, &payload);
            }
            (required, retain, ignorable, st.session_epoch.clone(), st.next_seq, wire_json)
        };
        let (required, retain, ignorable, encoded_epoch, encoded_seq, wire_json) = encoded;

        if !required {
            return Ok(self.admit_lossy(event, payload, wire_json, retain, ignorable));
        }

        let _req_guard = self.inner.required_gate.lock().await;
        self.admit_required(event, &payload, wire_json, encoded_epoch, encoded_seq, ignorable).await
    }

    fn admit_lossy(
        &self,
        event: &str,
        payload: Value,
        wire_json: Arc<str>,
        retain: bool,
        ignorable: bool,
    ) -> Option<u64> {
        let mut st = self.lock();
        let encoded_bytes = wire_json.len();
        let limit_cap = st.limits.capacity;
        let limit_bytes = st.limits.max_bytes;
        // S4: yield ring capacity to waiting Required events rather than stealing slots on wake.
        if st.pending_required_waiters == 0 && encoded_bytes <= limit_bytes {
            evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
            if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                flush_retained_locked(&mut st, Some(encoded_bytes));
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    return commit_entry_locked(&mut st, event, &payload, ignorable, Some(wire_json));
                }
            }
        }
        // Full, pinned, or yielding to Required: never wait and never consume `seq`.
        let session_epoch = st.session_epoch.clone();
        let turn_id = payload_turn_id(&payload);
        if retain {
            if let Some(existing) = st.pending_retained.iter_mut().find(|r| r.name == event) {
                existing.payload = payload;
                existing.session_epoch = session_epoch;
                existing.turn_id = turn_id;
                existing.ignorable = ignorable;
                existing.encoded_bytes = encoded_bytes;
            } else {
                st.pending_retained.push(PendingRetained {
                    name: event.to_string(),
                    payload,
                    session_epoch,
                    turn_id,
                    ignorable,
                    encoded_bytes,
                });
            }
        } else {
            record_drop_for_matching_locked(&mut st, event);
        }
        None
    }

    async fn admit_required(
        &self,
        event: &str,
        payload: &Value,
        wire_json: Arc<str>,
        encoded_epoch: String,
        encoded_seq: u64,
        ignorable: bool,
    ) -> Result<Option<u64>, String> {
        struct WaiterGuard<'a> {
            log: &'a EventLog,
            active: bool,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut st = self.log.lock();
                    st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                }
            }
        }
        let block_limit = self.lock().limits.block_limit;
        let deadline = tokio::time::Instant::now() + block_limit;
        let mut waiter = WaiterGuard { log: self, active: false };
        let encoded_bytes = wire_json.len();
        loop {
            let notified = self.inner.space_wake.notified();
            {
                let mut st = self.lock();
                let limit_cap = st.limits.capacity;
                let limit_bytes = st.limits.max_bytes;
                if encoded_bytes > limit_bytes {
                    record_drop_for_matching_locked(&mut st, event);
                    return Ok(None);
                }
                evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    let pre = (st.session_epoch == encoded_epoch && st.next_seq == encoded_seq).then_some(wire_json);
                    let seq = commit_entry_locked(&mut st, event, payload, ignorable, pre);
                    flush_retained_locked(&mut st, None);
                    return Ok(seq);
                }
                if tokio::time::Instant::now() >= deadline {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    // Fail blocking fixed consumers until unpinned eviction frees enough room.
                    while !has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                        evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                        if has_room(&st, encoded_bytes, limit_cap, limit_bytes)
                            || !fail_next_blocking_fixed_consumer(&mut st)
                        {
                            break;
                        }
                    }
                    evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                    let seq = if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                        let pre =
                            (st.session_epoch == encoded_epoch && st.next_seq == encoded_seq).then_some(wire_json);
                        let seq = commit_entry_locked(&mut st, event, payload, ignorable, pre);
                        flush_retained_locked(&mut st, None);
                        seq
                    } else {
                        record_drop_for_matching_locked(&mut st, event);
                        None
                    };
                    return Ok(seq);
                }
                if !waiter.active {
                    st.pending_required_waiters += 1;
                    waiter.active = true;
                }
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}
