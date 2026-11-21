//! Per-connection event stream pump, kernel connection listeners, and session-subscription updates.

use super::*;

/// Attach per-connection kernel event listeners (`ui/markdown-changed`, `fs/watch-event`,
/// `session/deleted`) onto this connection's fiber.
pub(super) fn attach_connection_listeners(conn: &Rc<Conn>) {
    // `ui/markdown-changed` is PROCESS_ONLY (carries internal `owner` fiber uid) so it bypasses taps;
    // deliver it only to the connection fiber that owns the document, projecting secrets on exit.
    let Ok(ctx) = super::tree_hooks::connection_table(conn) else {
        return;
    };
    let md_conn = Rc::downgrade(conn);
    if let Ok(listener) = conn.host.lua().create_function(move |lua, payload: mlua::Value| {
        let Some(conn) = md_conn.upgrade() else {
            return Ok(());
        };
        let Ok(ev_json) = mare_shared::lua::lua_to_json(lua, payload) else {
            return Ok(());
        };
        if conn.fiber_uid.get().is_some_and(|uid| ev_json.get("owner").and_then(J::as_u64) == Some(uid))
            && let Some(presentation) = ev_json.get("presentation")
        {
            let mut projected = presentation.clone();
            if let Ok(projector) = mare_binding::projection::JsonProjector::from_lua(lua) {
                projector.project_json(&mut projected);
            }
            conn.notify(methods::MARKDOWN_CHANGED, projected);
        }
        Ok(())
    }) && let Err(error) =
        conn.host.kernel.host_on(&ctx, conn.ctx_id, "ui/markdown-changed", listener, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc markdown-changed listener: {error}");
    }
    let fs_conn = Rc::downgrade(conn);
    if let Ok(fs_listener) = conn.host.lua().create_function(move |lua, payload: mlua::Value| {
        let Some(conn) = fs_conn.upgrade() else {
            return Ok(());
        };
        let Ok(ev_json) = mare_shared::lua::lua_to_json(lua, payload) else {
            return Ok(());
        };
        if conn.fiber_uid.get().is_some_and(|uid| ev_json.get("owner").and_then(J::as_u64) == Some(uid))
            && let Some(watch_id) = ev_json.get("watch_id").and_then(J::as_str)
        {
            let changed_paths: Vec<String> = ev_json
                .get("changed_paths")
                .and_then(J::as_array)
                .map(|arr| arr.iter().filter_map(J::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let truncated = ev_json.get("truncated").and_then(J::as_bool).unwrap_or(false);
            let note = proto::FsChangedNotification { watch_id: watch_id.to_string(), changed_paths, truncated };
            conn.notify(methods::FS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
        }
        Ok(())
    }) && let Err(error) =
        conn.host.kernel.host_on(&ctx, conn.ctx_id, "fs/watch-event", fs_listener, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc fs-changed listener: {error}");
    }
    let del_host = Arc::downgrade(&conn.host);
    let del_conn = Rc::downgrade(conn);
    if let Ok(on_deleted) = conn.host.lua().create_function(move |lua, payload: mlua::Value| {
        if let Ok(ev) = mare_shared::lua::lua_to_json(lua, payload)
            && let Some(sid) = ev.get("session_id").and_then(J::as_str)
        {
            if let Some(host) = del_host.upgrade() {
                host.prompt_receipts.remove_session(sid);
            }
            if let Some(conn) = del_conn.upgrade() {
                if conn.session_id.borrow().as_deref() == Some(sid) {
                    *conn.session_id.borrow_mut() = None;
                }
                if conn.subscriptions.borrow_mut().remove(&mare_kernel::SessionTarget::Exact(sid.to_string())).is_some()
                {
                    conn.host.kernel.taps_changed();
                }
            }
        }
        Ok(())
    }) && let Err(error) =
        conn.host.kernel.host_on(&ctx, conn.ctx_id, "session/deleted", on_deleted, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc session/deleted listener: {error}");
    }
}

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

fn drain_all(ev_conn: &Rc<Conn>, tracking_cursor: &mut mare_kernel::EventCursor) -> bool {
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
}

/// Spawn the background local task that drains validation and subscribed event cursors.
pub(super) fn spawn_event_pump(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    mut event_barriers: mpsc::Receiver<oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    // Dedicated tracking cursor for `status/changed` validation across all sessions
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
    let sub_wake = conn.sub_wake.clone();
    tokio::task::spawn_local(async move {
        loop {
            let notified = sub_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !drain_all(&ev_conn, &mut tracking_cursor) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {}
                barrier = event_barriers.recv() => {
                    if !drain_all(&ev_conn, &mut tracking_cursor) {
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

pub(super) fn track_active_session(conn: &Conn, info: &J) {
    if let Some(id) = info.get("session_id").or_else(|| info.get("id")).and_then(J::as_str) {
        *conn.session_id.borrow_mut() = Some(id.to_string());
    }
}

fn finish_session_switch(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    info: &J,
    subscribe: Option<bool>,
    activations: &mut Vec<PendingActivation>,
) {
    track_active_session(conn, info);
    if subscribe != Some(false)
        && access::events_stream_allowed(conn)
        && !conn.subscriptions.borrow().contains_key(&mare_kernel::SessionTarget::Any)
    {
        let target: mare_kernel::SessionTarget = conn.session_id.borrow().clone().into();
        let (_, cur_epoch) = host.kernel.event_log().session_identity();
        let filter = conn.default_filter.borrow().clone();
        match conn.open_subscription(target, Some(&cur_epoch), Some(0), false, filter, false) {
            Ok((_, _, _, activation)) => activations.push(activation),
            Err(e) => tracing::warn!("baseline subscribe on session switch failed: {}", e.message()),
        }
    }
}

pub(super) fn maybe_finish_session_switch(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    service: &str,
    operation: &str,
    arguments: Option<&J>,
    value: &J,
    activations: &mut Vec<PendingActivation>,
) {
    if service == "session" && matches!(operation, "create" | "load" | "fork") {
        let subscribe = arguments.and_then(|a| a.get("subscribe")).and_then(J::as_bool);
        finish_session_switch(conn, host, value, subscribe, activations);
    }
}

pub(super) fn handle_events_subscribe(
    conn: &Rc<Conn>,
    host: &Arc<Host>,
    ep: proto::EventsSubscribeParams,
    activations: &mut Vec<PendingActivation>,
) -> Result<proto::EventsSubscribeResult, proto::RpcError> {
    access::check_events_subscribe(conn, ep.include.as_deref(), &ep.exclude.clone().unwrap_or_default())?;
    let current_open = host.kernel.event_log().session_identity().0;
    if let Some(ref requested) = ep.session_id
        && current_open.as_deref() != Some(requested.as_str())
    {
        return Err(proto::RpcError::coded(
            "unknown_session",
            format!("session `{requested}` is not open in this process"),
        ));
    }

    let filter_only = ep.session_id.is_none() && ep.session_epoch.is_none() && ep.last_seq.is_none();
    let new_filter = EventFilter { include: ep.include, exclude: ep.exclude.unwrap_or_default() };
    let has_any = conn.subscriptions.borrow().contains_key(&mare_kernel::SessionTarget::Any);
    let target: mare_kernel::SessionTarget = if ep.scope == Some(proto::RegistrationScopeKind::All)
        || (ep.scope.is_none() && ep.session_id.is_none() && has_any)
    {
        mare_kernel::SessionTarget::Any
    } else {
        ep.session_id.or(current_open).into()
    };

    if filter_only && conn.subscriptions.borrow().contains_key(&target) {
        let (cur_epoch, cur_tail) = host.kernel.event_log().session_tail(&target);
        activations.push(PendingActivation::Filter { target, filter: new_filter });
        return Ok(proto::EventsSubscribeResult {
            mode: proto::SubscribeMode::Live,
            session_epoch: cur_epoch,
            seq: cur_tail + 1,
        });
    }

    let (mode, session_epoch, seq, activation) =
        conn.open_subscription(target, ep.session_epoch.as_deref(), ep.last_seq, filter_only, new_filter, filter_only)?;
    activations.push(activation);
    Ok(proto::EventsSubscribeResult { mode, session_epoch, seq })
}
