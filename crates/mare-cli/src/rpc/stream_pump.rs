//! Event-stream pump for an RPC connection: tracking cursor for `status/changed`, initial
//! event subscription, lag baseline re-cut, and flush-barrier synchronization.

use super::*;

fn forward_record(ev_conn: &Rc<Conn>, rec: mare_kernel::CursorRecord) -> bool {
    match rec {
        mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
            ev_conn.notify(
                methods::LAGGED,
                serde_json::to_value(proto::headless::Lagged { from_seq, to_seq }).unwrap_or(J::Null),
            );
            true
        }
        mare_kernel::CursorRecord::Dropped { count } => {
            ev_conn
                .notify(methods::DROPPED, serde_json::to_value(proto::headless::Dropped { count }).unwrap_or(J::Null));
            true
        }
        mare_kernel::CursorRecord::Event { event: ev, selected } => {
            if (selected || ev.name == proto::event_registry::EVENT_STATUS_CHANGED)
                && let Err(error) = proto::events::validate_protocol(&ev.name, &ev.payload)
            {
                tracing::warn!("rpc: invalid built-in event {}: {error}", ev.name);
                ev_conn.fail_stream();
                return false;
            }
            if selected {
                ev_conn.send_raw_event(&ev.wire_json);
            }
            true
        }
    }
}

/// Spawn the per-connection local task draining tracking & subscribed event cursors.
pub(super) fn spawn_event_pump(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    mut event_barriers: mpsc::Receiver<oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    // Dedicated tracking cursor for `status/changed` notifications across all sessions
    // (never emits `event` lines on its own).
    let mut tracking_cursor = host.kernel.open_scoped_cursor(
        mare_kernel::SessionTarget::Any,
        Arc::new(|name| (name == proto::event_registry::EVENT_STATUS_CHANGED).then_some(false)),
        Some(conn.sub_wake.clone()),
    );
    *conn.tracking_failure.borrow_mut() = Some(tracking_cursor.failure());
    if access::events_stream_allowed(conn) {
        let initial_target: mare_kernel::SessionTarget = host.kernel.event_log().session_identity().0.into();
        if let Ok((_, _, _, activation)) =
            conn.open_subscription(initial_target, None, None, true, EventFilter::default(), false)
            && let PendingActivation::Cursor { target, slot, .. } = activation
        {
            conn.subscriptions.borrow_mut().insert(target, slot);
        }
    }

    let ev_conn = conn.clone();
    let mut drain_all = move |ev_conn: &Rc<Conn>| -> bool {
        if ev_conn.has_tap_failure() {
            ev_conn.fail_stream();
            return false;
        }
        loop {
            match tracking_cursor.try_recv() {
                Ok(Some(mare_kernel::CursorRecord::Lagged { .. })) => {}
                Ok(Some(rec)) => {
                    if !forward_record(ev_conn, rec) {
                        return false;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    ev_conn.fail_stream();
                    return false;
                }
            }
        }
        // Snapshot the buffered records out of each subscription without holding `RefCell` across `send`.
        // Stop draining a slot immediately upon `Lagged` so we re-cut a baseline before reading further.
        struct DrainedRecord {
            target: mare_kernel::SessionTarget,
            cursor_id: u64,
            filter: Arc<std::sync::RwLock<EventFilter>>,
            record: mare_kernel::CursorRecord,
        }
        let drained = {
            let mut subs = ev_conn.subscriptions.borrow_mut();
            let mut batch = Vec::new();
            let mut failed = false;
            for (target, slot) in subs.iter_mut() {
                if slot.failure.borrow().is_some() {
                    failed = true;
                    break;
                }
                let cursor_id = slot.cursor.id();
                loop {
                    match slot.cursor.try_recv() {
                        Ok(Some(rec)) => {
                            let is_lagged = matches!(rec, mare_kernel::CursorRecord::Lagged { .. });
                            batch.push(DrainedRecord {
                                target: target.clone(),
                                cursor_id,
                                filter: Arc::clone(&slot.filter),
                                record: rec,
                            });
                            if is_lagged {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    break;
                }
            }
            (batch, failed)
        };
        if drained.1 {
            ev_conn.fail_stream();
            return false;
        }
        let mut need_rewake = false;
        for item in drained.0 {
            match item.record {
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    let retain_filter =
                        |name: &str| event_selected_for_rpc(&ev_conn.host, ev_conn.is_owner(), &item.filter, name);
                    match ev_conn.host.kernel.reanchor_with_baseline(
                        ev_conn.ctx_id,
                        item.target.clone(),
                        item.cursor_id,
                        &retain_filter,
                        ev_conn.baseline_extra_retained(),
                    ) {
                        Ok(Some(snap)) => {
                            ev_conn.notify(
                                methods::LAGGED,
                                serde_json::to_value(proto::headless::Lagged { from_seq, to_seq }).unwrap_or(J::Null),
                            );
                            ev_conn.notify(methods::SNAPSHOT, json!(snap));
                            need_rewake = true;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!("rpc: baseline re-cut after lag failed: {e}");
                            ev_conn.fail_stream();
                            return false;
                        }
                    }
                }
                other => {
                    if !forward_record(ev_conn, other) {
                        return false;
                    }
                }
            }
        }
        if need_rewake {
            ev_conn.sub_wake.notify_one();
        }
        true
    };
    let sub_wake = conn.sub_wake.clone();
    tokio::task::spawn_local(async move {
        loop {
            let notified = sub_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !drain_all(&ev_conn) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {}
                barrier = event_barriers.recv() => {
                    if !drain_all(&ev_conn) {
                        return;
                    }
                    match barrier {
                        Some(tx) => {
                            let _ = tx.send(());
                        }
                        None => return,
                    }
                }
            }
        }
    })
}
