//! [`Conn`] outgoing side: active wire projectors, the bounded output queue, event flushing and stream
//! failure.

use super::*;

impl Conn {
    /// Queue one outgoing line. The queue is bounded ([`OUT_QUEUE`]): a host that stops reading
    /// while the session keeps producing is disconnected instead of growing memory without limit
    /// .
    pub(super) fn fail_stream(&self) {
        if !self.overflowed.replace(true) {
            if !self.owns_process_lifecycle && !self.shutdown_requested.get() && !self.shutdown.get() {
                self.transport_dropped.set(true);
            }
            self.closed.set(true);
            if let Some(code) = &self.ws_close_code {
                code.store(1013, std::sync::atomic::Ordering::Release);
            }
            // This control record bypasses the normal admission check. If the output queue is
            // itself full, disconnect/EOF is the only available incomplete-stream signal.
            if let Ok(line) = serde_json::to_string(&Message::notification(
                methods::STREAM_FAILED,
                json!({"error": "event delivery failed; stream is incomplete"}),
            )) {
                let _ = self.queue_line(line);
            }
            self.overflow_notify.notify_one();
        }
    }

    pub(super) fn has_tap_failure(&self) -> bool {
        self.tracking_failures.borrow().values().any(|rx| rx.borrow().is_some())
            || self.subscriptions.borrow().values().any(|s| s.failure.borrow().is_some())
    }

    pub(super) fn active_projectors(&self) -> Vec<mare_shared::wire_projection::WireProjector> {
        let mut out = Vec::new();
        let mut seen: Option<std::collections::HashSet<usize>> = None;
        let mut push_host = |host: &Arc<Host>| {
            let Some(proj) = mare_shared::wire_projection::active_projector(host.lua()) else {
                return;
            };
            let ptr = Arc::as_ptr(host) as usize;
            let seen_set = seen.get_or_insert_with(std::collections::HashSet::new);
            if seen_set.insert(ptr) {
                out.push(proj);
            }
        };
        push_host(&self.host);
        self.rpc.manager.for_each_session(|rt| push_host(&rt.host));
        if let Some(anchor) = self.rpc.anchor_host() {
            push_host(&anchor);
        }
        if let Some(fallback) = self.rpc.fallback_host.borrow().as_ref() {
            push_host(fallback);
        }
        for (weak_host, _) in self.session_ctxs.borrow().values() {
            if let Some(host) = weak_host.upgrade() {
                push_host(&host);
            }
        }
        out
    }

    pub(super) fn send(&self, m: &Message) -> bool {
        if self.has_tap_failure() {
            self.fail_stream();
        }
        if self.overflowed.get() {
            return false;
        }
        let projectors = self.active_projectors();
        let projected;
        let outbound = if !projectors.is_empty() {
            projected = project_message_all(m, &projectors);
            &projected
        } else {
            m
        };
        let Ok(s) = serde_json::to_string(outbound) else {
            self.fail_stream();
            return false;
        };
        if !self.queue_line(s) {
            self.fail_stream();
            return false;
        }
        true
    }

    pub(super) fn send_raw_event(&self, params_json: &str) {
        if self.has_tap_failure() {
            self.fail_stream();
        }
        if self.overflowed.get() {
            return;
        }
        let projectors = self.active_projectors();
        let projected_params;
        let params = if projectors.len() > 1 || (!projectors.is_empty() && self.rpc.manager.len() > 1) {
            if let Ok(mut val) = serde_json::from_str::<J>(params_json) {
                for proj in &projectors {
                    proj.project_json(&mut val);
                }
                if let Ok(serialized) = serde_json::to_string(&val) {
                    projected_params = serialized;
                    projected_params.as_str()
                } else {
                    params_json
                }
            } else {
                params_json
            }
        } else {
            params_json
        };
        let line = format!(r#"{{"jsonrpc":"2.0","method":"event","params":{params}}}"#);
        if !self.queue_line(line) {
            self.fail_stream();
        }
    }

    fn queue_line(&self, text: String) -> bool {
        let Some(bytes) = text.len().checked_add(1).and_then(|n| u32::try_from(n).ok()) else { return false };
        let Ok(slot) = self.out_slots.clone().try_acquire_owned() else { return false };
        let Ok(permit) = self.out_budget.clone().try_acquire_many_owned(bytes) else { return false };
        self.out.try_send(OutLine { text, _budget: permit, _slot: slot }).is_ok()
    }

    pub(super) async fn flush_events(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        if self.event_barrier.send(tx).await.is_err() || self.closed.get() {
            return false;
        }
        let delivered = rx.await.is_ok();
        if self.closed.get() {
            return false;
        }
        if !delivered {
            self.fail_stream();
            return false;
        }
        #[cfg(test)]
        {
            let barrier = self.test_flush_barrier.borrow().clone();
            if let Some((entered, release)) = barrier {
                entered.notify_one();
                release.notified().await;
            }
        }
        true
    }

    pub(super) fn notify(&self, method: &str, params: J) {
        self.send(&Message::notification(method, params));
    }
}
