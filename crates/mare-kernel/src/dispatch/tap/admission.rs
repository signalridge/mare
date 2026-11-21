//! Event admission into the bounded session log (lossy coalescing & required backpressure).

use mare_protocol::event_registry::{self, EventDelivery};
use mare_protocol::headless;
use serde_json::Value;

use super::EventLog;
use super::log::{
    CommitOutcome, PendingRetained, ProjectedPayload, commit_entry_locked, encode_wire_event, evict_unpinned,
    fail_next_blocking_fixed_consumer, flush_retained_locked, has_room, project_payload,
    record_drop_for_matching_locked, record_retained_locked,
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
    pub async fn admit_json(&self, event: &str, mut payload: Value) -> Result<(), String> {
        if headless::is_process_only(event) {
            return Ok(());
        }
        let encoded = {
            let mut st = self.lock();
            let public = headless::is_public_with(event, &st.public_extra);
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
                return Ok(());
            }
            let def = event_registry::find(event);
            let required = def.map(|d| d.delivery == EventDelivery::Required).unwrap_or(headless_required);
            let retain = def.is_some_and(|d| d.retain);
            let ignorable = def.is_some_and(|d| d.ignorable);
            let mut projected = None;
            project_payload(&st, &payload, &mut projected);
            payload = projected.as_ref().expect("projection cache initialized").value.clone();
            let turn_id = super::log::derive_turn_id(&st, event, &payload);
            let wire_json = match encode_wire_event(&st, event, st.next_seq, turn_id.as_deref(), ignorable, &payload) {
                Ok(wire_json) => wire_json,
                Err(err) => {
                    record_drop_for_matching_locked(&mut st, event);
                    return Err(err);
                }
            };
            if wire_json.len() > st.limits.max_event_bytes {
                record_drop_for_matching_locked(&mut st, event);
                return Ok(());
            }
            if retain {
                record_retained_locked(&mut st, event, projected.as_ref().expect("projection cache initialized"));
            }
            (required, retain, ignorable, wire_json.len(), projected)
        };
        let (required, retain, ignorable, encoded_bytes, projected) = encoded;

        if !required {
            self.admit_lossy(event, payload, encoded_bytes, retain, ignorable, projected);
            return Ok(());
        }

        let _req_guard = self.inner.required_gate.lock().await;
        self.admit_required(event, &payload, ignorable, projected).await
    }

    fn admit_lossy(
        &self,
        event: &str,
        payload: Value,
        mut encoded_bytes: usize,
        retain: bool,
        ignorable: bool,
        mut projected: Option<ProjectedPayload>,
    ) {
        let mut st = self.lock();
        let limit_cap = st.limits.capacity;
        let limit_bytes = st.limits.max_bytes;
        // S4: yield ring capacity to waiting Required events rather than stealing slots on wake.
        if st.pending_required_waiters == 0 && encoded_bytes <= limit_bytes {
            evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
            if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                flush_retained_locked(&mut st, Some(encoded_bytes));
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    match commit_entry_locked(&mut st, event, &payload, ignorable, None, &mut projected) {
                        CommitOutcome::Committed | CommitOutcome::Dropped => return,
                        CommitOutcome::Full(needed) => encoded_bytes = needed,
                    }
                }
            }
        }
        // Full, pinned, or yielding to Required: never wait and never consume `seq`.
        let session_epoch = st.session_epoch.clone();
        if retain {
            if let Some(existing) = st.pending_retained.iter_mut().find(|r| r.name == event) {
                existing.payload = payload;
                existing.session_epoch = session_epoch;
                existing.ignorable = ignorable;
                existing.encoded_bytes = encoded_bytes;
                existing.projected = projected;
            } else {
                st.pending_retained.push(PendingRetained {
                    name: event.to_string(),
                    payload,
                    session_epoch,
                    ignorable,
                    encoded_bytes,
                    projected,
                });
            }
        } else {
            record_drop_for_matching_locked(&mut st, event);
        }
    }

    async fn admit_required(
        &self,
        event: &str,
        payload: &Value,
        ignorable: bool,
        mut projected: Option<ProjectedPayload>,
    ) -> Result<(), String> {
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
        loop {
            let notified = self.inner.space_wake.notified();
            {
                let mut st = self.lock();
                match commit_entry_locked(&mut st, event, payload, ignorable, None, &mut projected) {
                    CommitOutcome::Committed | CommitOutcome::Dropped => {
                        if waiter.active {
                            st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                            waiter.active = false;
                        }
                        flush_retained_locked(&mut st, None);
                        return Ok(());
                    }
                    CommitOutcome::Full(_) => {}
                }
                if tokio::time::Instant::now() >= deadline {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    // Fail blocking fixed consumers until unpinned eviction frees enough room.
                    loop {
                        if !fail_next_blocking_fixed_consumer(&mut st) {
                            record_drop_for_matching_locked(&mut st, event);
                            break;
                        }
                        match commit_entry_locked(&mut st, event, payload, ignorable, None, &mut projected) {
                            CommitOutcome::Committed | CommitOutcome::Dropped => {
                                flush_retained_locked(&mut st, None);
                                break;
                            }
                            CommitOutcome::Full(_) => {}
                        }
                    }
                    return Ok(());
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
