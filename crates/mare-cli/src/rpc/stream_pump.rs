//! Per-connection event stream pump, kernel connection listeners, and session-subscription updates.

use super::*;

/// Attach per-connection kernel event listeners (`ui/markdown-changed`, `fs/watch-event`,
/// `session/deleted`) onto one session's connection fiber. `fiber_uid` is this host VM's own
/// fiber uid (never shared across independent Host VMs).
pub(super) fn attach_connection_listeners_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    ctx_id: u64,
    fiber_uid: Option<u64>,
) {
    // `ui/markdown-changed` is declared `expose = "process"` (carries internal `owner` fiber uid) so it bypasses taps;
    // deliver it only to the connection fiber that owns the document, projecting secrets on exit.
    let Ok(ctx) = super::tree_hooks::connection_table_on(host, ctx_id) else {
        return;
    };
    let md_conn = Rc::downgrade(conn);
    if let Ok(listener) = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |lua, payload: mlua::Value| {
        let Some(conn) = md_conn.upgrade() else {
            return Ok(());
        };
        let Ok(ev_json) = mare_shared::lua::lua_to_json(lua, payload) else {
            return Ok(());
        };
        if fiber_uid.is_some_and(|uid| ev_json.get("owner").and_then(J::as_u64) == Some(uid))
            && let Some(presentation) = ev_json.get("presentation")
        {
            conn.notify(methods::MARKDOWN_CHANGED, presentation.clone());
        }
        Ok(())
    }) && let Err(error) =
        host.kernel.host_on(&ctx, ctx_id, "ui/markdown-changed", listener, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc markdown-changed listener: {error}");
    }
    let fs_conn = Rc::downgrade(conn);
    if let Ok(fs_listener) = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |lua, payload: mlua::Value| {
        let Some(conn) = fs_conn.upgrade() else {
            return Ok(());
        };
        let Ok(ev_json) = mare_shared::lua::lua_to_json(lua, payload) else {
            return Ok(());
        };
        if fiber_uid.is_some_and(|uid| ev_json.get("owner").and_then(J::as_u64) == Some(uid))
            && let Some(watch_id) = ev_json.get("watch_id").and_then(J::as_str)
        {
            let changed_paths: Vec<String> = ev_json
                .get("changed_paths")
                .and_then(J::as_array)
                .map(|arr| arr.iter().filter_map(J::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let truncated = ev_json.get("truncated").and_then(J::as_bool).unwrap_or(false);
            let note = proto::FsChangedNotification { watch_id: watch_id.to_string(), changed_paths, truncated };
            let params = serde_json::to_value(note).unwrap_or(J::Null);
            let mut pending = conn.pending_registration_notes.borrow_mut();
            if let Some(buf) = pending.get_mut(watch_id) {
                buf.push((methods::FS_CHANGED.to_owned(), params));
            } else {
                drop(pending);
                conn.notify(methods::FS_CHANGED, params);
            }
        }
        Ok(())
    }) && let Err(error) =
        host.kernel.host_on(&ctx, ctx_id, "fs/watch-event", fs_listener, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc fs-changed listener: {error}");
    }
    let del_host = Arc::downgrade(host);
    let del_conn = Rc::downgrade(conn);
    let sid_fallback = session_id.to_owned();
    if let Ok(on_deleted) = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |lua, payload: mlua::Value| {
        let Ok(ev) = mare_shared::lua::lua_to_json(lua, payload) else {
            return Ok(());
        };
        let sid = ev.get("session_id").and_then(J::as_str).unwrap_or(sid_fallback.as_str());
        if let Some(host) = del_host.upgrade() {
            host.prompt_receipts.remove_session(sid);
            if let Some(orch) = host.orchestrator() {
                orch.remove_receipts_for_session(sid);
            }
            if let Some(conn) = del_conn.upgrade()
                && conn.subscriptions.borrow_mut().remove(sid).is_some()
            {
                host.kernel.taps_changed();
            }
        }
        Ok(())
    }) && let Err(error) =
        host.kernel.host_on(&ctx, ctx_id, "session/deleted", on_deleted, mare_kernel::HostOn::default())
    {
        tracing::warn!("rpc session/deleted listener: {error}");
    }
}

fn forward_record(ev_conn: &Rc<Conn>, rec: mare_kernel::WireCursorRecord) -> bool {
    match rec {
        mare_kernel::WireCursorRecord::Lagged { .. } => {
            // Subscription lag must be handled together with its new baseline below.
            ev_conn.fail_stream();
            false
        }
        mare_kernel::WireCursorRecord::Dropped { count, session_id, session_epoch } => {
            ev_conn.notify(
                methods::DROPPED,
                serde_json::to_value(proto::headless::Dropped {
                    count,
                    session_id,
                    session_epoch: Some(session_epoch),
                })
                .unwrap_or(J::Null),
            );
            true
        }
        mare_kernel::WireCursorRecord::Event { event: ev, selected } => {
            if (selected || ev.name == proto::event_registry::EVENT_STATUS_CHANGED)
                && let Some(error) = ev.protocol_error.as_deref()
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

pub(super) fn sync_session_tracking(
    conn: &Rc<Conn>,
    tracking: &mut HashMap<String, (Arc<Host>, mare_kernel::EventCursor)>,
) -> Vec<Rc<SessionRuntime>> {
    let active = conn.rpc.active_sessions();
    let active_hosts: HashMap<&str, &Arc<Host>> = active.iter().map(|r| (r.session_id.as_str(), &r.host)).collect();
    tracking.retain(|sid, (host, _)| active_hosts.get(sid.as_str()).is_some_and(|cur| Arc::ptr_eq(host, cur)));
    for rt in &active {
        rt.host.kernel.add_service_wake(Arc::downgrade(&conn.sub_wake));
        if !tracking.contains_key(&rt.session_id) {
            let cur = rt.host.kernel.open_cursor_with_wake(
                Arc::new(|name| (name == proto::event_registry::EVENT_STATUS_CHANGED).then_some(false)),
                Some(conn.sub_wake.clone()),
            );
            tracking.insert(rt.session_id.clone(), (rt.host.clone(), cur));
        }
    }
    let mut failures = conn.tracking_failures.borrow_mut();
    *failures = tracking.iter().map(|(sid, (_, cur))| (sid.clone(), cur.failure())).collect();
    active
}

fn slot_key_for_host(subs: &HashMap<String, SubscriptionSlot>, sid: &str, host: &Arc<Host>) -> Option<String> {
    if subs.get(sid).is_some_and(|slot| slot.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host))) {
        return Some(sid.to_owned());
    }
    subs.iter().find_map(|(key, slot)| slot.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)).then(|| key.clone()))
}

fn existing_slot_key_for_host(conn: &Conn, sid: &str, host: &Arc<Host>) -> Option<String> {
    slot_key_for_host(&conn.subscriptions.borrow(), sid, host)
}

fn activate_new_default_subs(conn: &Rc<Conn>, new_subs: Vec<(String, SubscriptionSlot, Arc<Host>)>) {
    if new_subs.is_empty() {
        return;
    }
    let mut hosts = Vec::new();
    {
        let mut subs = conn.subscriptions.borrow_mut();
        for (sid, slot, h) in new_subs {
            if subs.contains_key(&sid) || slot_key_for_host(&subs, &sid, &h).is_some() {
                continue;
            }
            subs.insert(sid, slot);
            hosts.push(h);
        }
    }
    for h in hosts {
        h.kernel.taps_changed();
    }
}

fn reconcile_session_cursors_initial(
    conn: &Rc<Conn>,
    tracking: &mut HashMap<String, (Arc<Host>, mare_kernel::EventCursor)>,
) {
    let active = sync_session_tracking(conn, tracking);
    let mut new_subs: Vec<(String, SubscriptionSlot, Arc<Host>)> = Vec::new();
    for rt in &active {
        if conn.default_subscribe_all.get()
            && access::authorize(conn, &rt.host, access::Op::EventsStream).is_allowed()
            && existing_slot_key_for_host(conn, &rt.session_id, &rt.host).is_none()
            && !conn.suppressed_subscriptions.borrow().contains(&rt.session_id)
            && !conn.deferred_subscriptions.borrow().contains_key(&rt.session_id)
            && let Some(ctx_id) = conn.ctx_id_for_host(&rt.host)
        {
            let filter = conn.default_filter.borrow().clone();
            if let Ok((_, _, _, PendingActivation::Cursor { session_id, slot, .. })) =
                conn.open_subscription_on(&rt.session_id, &rt.host, ctx_id, None, None, true, filter, false, false)
            {
                new_subs.push((session_id, *slot, rt.host.clone()));
            }
        }
    }
    activate_new_default_subs(conn, new_subs);
}

async fn reconcile_session_cursors(
    conn: &Rc<Conn>,
    tracking: &mut HashMap<String, (Arc<Host>, mare_kernel::EventCursor)>,
) {
    let active = sync_session_tracking(conn, tracking);
    let mut new_subs: Vec<(String, SubscriptionSlot, Arc<Host>)> = Vec::new();
    for rt in &active {
        if conn.default_subscribe_all.get()
            && access::authorize(conn, &rt.host, access::Op::EventsStream).is_allowed()
            && existing_slot_key_for_host(conn, &rt.session_id, &rt.host).is_none()
            && !conn.suppressed_subscriptions.borrow().contains(&rt.session_id)
            && !conn.deferred_subscriptions.borrow().contains_key(&rt.session_id)
            && let Ok(ctx_id) = conn.ensure_session_ctx(&rt.session_id, &rt.host).await
            && !conn.deferred_subscriptions.borrow().contains_key(&rt.session_id)
        {
            let filter = conn.default_filter.borrow().clone();
            if let Ok((_, _, _, PendingActivation::Cursor { session_id, slot, .. })) =
                conn.open_subscription_on(&rt.session_id, &rt.host, ctx_id, None, None, true, filter, false, false)
            {
                new_subs.push((session_id, *slot, rt.host.clone()));
            }
        }
    }
    activate_new_default_subs(conn, new_subs);
}

fn drain_all(ev_conn: &Rc<Conn>, tracking: &mut HashMap<String, (Arc<Host>, mare_kernel::EventCursor)>) -> bool {
    if ev_conn.has_tap_failure() {
        ev_conn.fail_stream();
        return false;
    }
    for (_, tracking_cursor) in tracking.values_mut() {
        loop {
            match tracking_cursor.try_recv_wire() {
                Ok(Some(mare_kernel::WireCursorRecord::Lagged { .. })) => {}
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
    }
    // Snapshot the buffered records out of each subscription without holding `RefCell` across `send`.
    // Stop draining a slot immediately upon `Lagged` so we re-cut a baseline before reading further.
    struct DrainedRecord {
        host: SyncWeak<Host>,
        ctx_id: u64,
        cursor_id: u64,
        filter: Arc<std::sync::RwLock<EventFilter>>,
        record: mare_kernel::WireCursorRecord,
    }
    let drained = {
        let mut subs = ev_conn.subscriptions.borrow_mut();
        let mut batch = Vec::new();
        let mut failed = false;
        for slot in subs.values_mut() {
            if slot.failure.borrow().is_some() {
                failed = true;
                break;
            }
            let cursor_id = slot.cursor.id();
            loop {
                match slot.cursor.try_recv_wire() {
                    Ok(Some(rec)) => {
                        let is_lagged = matches!(rec, mare_kernel::WireCursorRecord::Lagged { .. });
                        batch.push(DrainedRecord {
                            host: slot.host.clone(),
                            ctx_id: slot.ctx_id,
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
            mare_kernel::WireCursorRecord::Lagged { from_seq, to_seq } => {
                let Some(slot_host) = item.host.upgrade() else { continue };
                let retain_filter =
                    |name: &str| event_selected_for_rpc(&slot_host, ev_conn.is_owner(), &item.filter, name);
                let (extra, include_state, page_access) = ev_conn.baseline_access(&slot_host);
                match slot_host.kernel.reanchor_with_baseline(
                    item.ctx_id,
                    item.cursor_id,
                    &retain_filter,
                    extra,
                    include_state,
                    page_access,
                ) {
                    Ok(Some(snap)) => {
                        ev_conn.notify(
                            methods::LAGGED,
                            serde_json::to_value(proto::headless::Lagged {
                                from_seq,
                                to_seq,
                                session_id: snap.session_id.clone(),
                                session_epoch: Some(snap.session_epoch.clone()),
                            })
                            .unwrap_or(J::Null),
                        );
                        ev_conn.send_snapshot_on(&slot_host, item.ctx_id, snap);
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
                if let mare_kernel::WireCursorRecord::Event { ref event, selected: true } = other
                    && !item
                        .host
                        .upgrade()
                        .is_some_and(|h| access::authorize(ev_conn, &h, access::Op::Event(&event.name)).is_allowed())
                {
                    continue;
                }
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionPanelFingerprint {
    can_read: bool,
    readiness: Vec<mare_host::web_registry::PanelReadinessFingerprint>,
}

#[derive(Default)]
struct WebChangeTracker {
    initialized: bool,
    last_assets_rev: u64,
    last_panels_rev: u64,
    emitted_panels_rev: u64,
    last_anchor_sid: Option<String>,
    last_has_session_panels: bool,
    last_session_readiness: std::collections::BTreeMap<String, SessionPanelFingerprint>,
}

impl WebChangeTracker {
    fn collect_targets(
        conn: &Rc<Conn>,
        anchor_sid: &Option<String>,
        anchor_host: &Option<Arc<Host>>,
    ) -> std::collections::BTreeMap<String, Arc<Host>> {
        let mut targets = std::collections::BTreeMap::new();
        {
            let subs = conn.subscriptions.borrow();
            for (sid, slot) in subs.iter() {
                if let Some(host) = slot.host.upgrade() {
                    targets.insert(sid.clone(), host);
                }
            }
        }
        if targets.is_empty()
            && let Some(host) = anchor_host
        {
            targets.insert(anchor_sid.clone().unwrap_or_default(), Arc::clone(host));
        }
        targets
    }

    fn session_fingerprint(
        conn: &Rc<Conn>,
        host: &Arc<Host>,
        web: &mare_host::WebRegistry,
        panel_service: &str,
        panel_method: &str,
    ) -> SessionPanelFingerprint {
        let caller_id = conn.ctx_id_for_host(host);
        let can_read = conn.is_owner()
            || (caller_id.is_some()
                && access::authorize(
                    conn,
                    host,
                    access::Op::Contract { service: panel_service, method: panel_method },
                )
                .is_allowed());
        if !can_read {
            return SessionPanelFingerprint { can_read: false, readiness: Vec::new() };
        }
        let remote_admin = access::authorize(conn, host, access::Op::RemoteAdmin).is_allowed();
        let readiness = web.panel_readiness_fingerprint_for_caller(Some(&host.kernel), remote_admin, caller_id);
        SessionPanelFingerprint { can_read: true, readiness }
    }

    fn poll(&mut self, conn: &Rc<Conn>) {
        if !conn.is_ready() || conn.closed.get() {
            return;
        }
        let anchor_rt = conn.rpc.anchor_session().ok();
        let anchor_host = anchor_rt.as_ref().map(|r| r.host.clone()).or_else(|| conn.rpc.anchor_host());
        let anchor_sid = anchor_rt.as_ref().map(|r| r.session_id.clone());
        let web = conn.rpc.manager.web();
        let (panel_service, panel_method) = web.panel_list_contract();
        let targets = Self::collect_targets(conn, &anchor_sid, &anchor_host);
        for host in targets.values() {
            host.kernel.add_service_wake(Arc::downgrade(&conn.sub_wake));
        }
        let (assets_rev, panels_rev) = web.current_revisions();
        let mut session_readiness = std::collections::BTreeMap::new();
        for (sid, host) in &targets {
            session_readiness
                .insert(sid.clone(), Self::session_fingerprint(conn, host, web, panel_service, panel_method));
        }
        let has_session_panels = anchor_host.as_ref().is_some_and(|h| {
            let caller_id = conn.ctx_id_for_host(h);
            let can_read = conn.is_owner()
                || (caller_id.is_some()
                    && access::authorize(
                        conn,
                        h,
                        access::Op::Contract { service: panel_service, method: panel_method },
                    )
                    .is_allowed());
            if !can_read {
                return false;
            }
            let remote_admin = access::authorize(conn, h, access::Op::RemoteAdmin).is_allowed();
            web.list_panels_for_caller(Some(&h.kernel), remote_admin, caller_id).iter().any(|p| p.is_session_scoped())
        });

        if !self.initialized {
            self.initialized = true;
            self.last_assets_rev = assets_rev;
            self.last_panels_rev = panels_rev;
            self.emitted_panels_rev = panels_rev;
            self.last_anchor_sid = anchor_sid;
            self.last_has_session_panels = has_session_panels;
            self.last_session_readiness = session_readiness;
            return;
        }

        if conn.is_owner() && assets_rev > self.last_assets_rev {
            self.last_assets_rev = assets_rev;
            if let Some(ch) = web.last_assets_change() {
                let note = proto::WebserverAssetsChangedParams {
                    revision: ch.revision,
                    asset_epoch: ch.asset_epoch,
                    plugin: ch.plugin,
                    prefix: ch.prefix,
                    dist_digest: ch.dist_digest,
                    reason: ch.reason,
                };
                conn.notify(methods::WEBSERVER_ASSETS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
            }
        }

        if panels_rev > self.last_panels_rev {
            self.last_panels_rev = panels_rev;
            self.emitted_panels_rev = self.emitted_panels_rev.saturating_add(1).max(panels_rev);
            let ch = web.last_panels_change();
            let note = proto::WebserverPanelsChangedParams {
                revision: self.emitted_panels_rev,
                session_id: ch.as_ref().and_then(|c| c.session_id.clone()),
                reason: ch.as_ref().and_then(|c| c.reason.clone()),
                asset_epoch: ch.as_ref().and_then(|c| c.asset_epoch.clone()),
            };
            conn.notify(methods::WEBSERVER_PANELS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
        } else {
            let mut changed_sids: Vec<String> = Vec::new();
            for (sid, fp) in &session_readiness {
                if let Some(prev_fp) = self.last_session_readiness.get(sid)
                    && prev_fp != fp
                {
                    changed_sids.push(sid.clone());
                }
            }
            for sid in &changed_sids {
                self.emitted_panels_rev = self.emitted_panels_rev.saturating_add(1);
                let note = proto::WebserverPanelsChangedParams {
                    revision: self.emitted_panels_rev,
                    session_id: (!sid.is_empty()).then(|| sid.clone()),
                    reason: Some("services_changed".to_string()),
                    asset_epoch: None,
                };
                conn.notify(methods::WEBSERVER_PANELS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
            }
            if anchor_sid != self.last_anchor_sid
                && (has_session_panels || self.last_has_session_panels)
                && anchor_sid.as_ref().is_none_or(|sid| !changed_sids.contains(sid))
            {
                self.emitted_panels_rev = self.emitted_panels_rev.saturating_add(1);
                let note = proto::WebserverPanelsChangedParams {
                    revision: self.emitted_panels_rev,
                    session_id: anchor_sid.clone(),
                    reason: Some("session_switched".to_string()),
                    asset_epoch: None,
                };
                conn.notify(methods::WEBSERVER_PANELS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
            }
        }

        self.last_anchor_sid = anchor_sid;
        self.last_has_session_panels = has_session_panels;
        self.last_session_readiness = session_readiness;
    }
}

/// Spawn the background local task that drains validation and subscribed event cursors across
/// every active `SessionRuntime`.
pub(super) fn spawn_event_pump(
    conn: &Rc<Conn>,
    _host: &Arc<Host>,
    mut event_barriers: mpsc::Receiver<oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    let mut tracking: HashMap<String, (Arc<Host>, mare_kernel::EventCursor)> = HashMap::new();
    reconcile_session_cursors_initial(conn, &mut tracking);

    let ev_conn = conn.clone();
    let sub_wake = conn.sub_wake.clone();
    let mut wake_rx = conn.rpc.event_wake.subscribe();
    let mut web_rx = conn.rpc.manager.web().subscribe_changes();
    let mut web_tracker = WebChangeTracker::default();
    tokio::task::spawn_local(async move {
        reconcile_session_cursors(&ev_conn, &mut tracking).await;
        loop {
            let notified = sub_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !drain_all(&ev_conn, &mut tracking) {
                break;
            }
            web_tracker.poll(&ev_conn);
            tokio::select! {
                biased;
                _ = &mut notified => {}
                res = wake_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    let _ = wake_rx.borrow_and_update();
                    reconcile_session_cursors(&ev_conn, &mut tracking).await;
                    web_tracker.poll(&ev_conn);
                }
                res = web_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    let _ = web_rx.borrow_and_update();
                    web_tracker.poll(&ev_conn);
                }
                barrier = event_barriers.recv() => {
                    reconcile_session_cursors(&ev_conn, &mut tracking).await;
                    if !drain_all(&ev_conn, &mut tracking) {
                        return;
                    }
                    web_tracker.poll(&ev_conn);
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

pub(super) async fn handle_events_subscribe(
    conn: &Rc<Conn>,
    ep: proto::EventsSubscribeParams,
    activations: &mut Vec<PendingActivation>,
) -> Result<proto::EventsSubscribeResult, proto::RpcError> {
    let scope = validate_registration_scope(conn, ep.scope, ep.session_id.as_deref(), true).await?;
    let anchor = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
    let perm_host = match &scope {
        ResolvedRegistrationScope::Session(sid) => {
            let (rt, _) = resolve_session_target(conn, sid, None).await?;
            rt.host.clone()
        }
        ResolvedRegistrationScope::All => anchor.clone(),
    };
    access::authorize(
        conn,
        &perm_host,
        access::Op::EventsSubscribe { include: ep.include.as_deref(), exclude: ep.exclude.as_deref().unwrap_or(&[]) },
    )
    .into_error(methods::EVENTS_SUBSCRIBE)?;
    let new_filter = EventFilter { include: ep.include.clone(), exclude: ep.exclude.clone().unwrap_or_default() };
    let filter_change = ep.include.is_some() || ep.exclude.is_some();
    let filter_only = ep.session_epoch.is_none() && ep.last_seq.is_none();

    match scope {
        ResolvedRegistrationScope::Session(requested) => {
            let (rt, identity) = resolve_session_target(conn, &requested, None).await?;
            let target_sid = &identity.id;
            let ctx_id = conn.ensure_session_ctx(target_sid, &rt.host).await?;
            if filter_only && filter_change && conn.subscriptions.borrow().contains_key(target_sid) {
                let (cur_epoch, cur_tail) = rt.host.kernel.event_log().session_tail();
                activations.push(PendingActivation::Filter {
                    session_ids: vec![target_sid.clone()],
                    filter: new_filter,
                    default_subscribe_all: Some(false),
                    narrow_to_session: Some(target_sid.clone()),
                });
                return Ok(proto::EventsSubscribeResult {
                    mode: proto::SubscribeMode::Live,
                    session_epoch: cur_epoch,
                    seq: cur_tail + 1,
                });
            }
            let (mode, session_epoch, seq, activation) = conn.open_subscription_on(
                target_sid,
                &rt.host,
                ctx_id,
                ep.session_epoch.as_deref(),
                ep.last_seq,
                false,
                new_filter,
                filter_only,
                true,
            )?;
            activations.push(activation);
            Ok(proto::EventsSubscribeResult { mode, session_epoch, seq })
        }
        ResolvedRegistrationScope::All => {
            if !filter_only {
                return Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_epoch and last_seq require an explicit session_id",
                ));
            }
            let sessions = conn.rpc.active_sessions();
            let preferred_sid =
                conn.rpc.anchor_session_id.borrow().clone().or_else(|| sessions.first().map(|f| f.session_id.clone()));
            let mut reply: Option<proto::EventsSubscribeResult> = None;
            let mut filter_ids = Vec::new();
            for rt in &sessions {
                let is_preferred = preferred_sid.as_deref() == Some(rt.session_id.as_str());
                if let Some(existing_key) = existing_slot_key_for_host(conn, &rt.session_id, &rt.host) {
                    if !filter_ids.contains(&existing_key) {
                        filter_ids.push(existing_key);
                    }
                    if reply.is_none() && is_preferred {
                        let (cur_epoch, cur_tail) = rt.host.kernel.event_log().session_tail();
                        reply = Some(proto::EventsSubscribeResult {
                            mode: proto::SubscribeMode::Live,
                            session_epoch: cur_epoch,
                            seq: cur_tail + 1,
                        });
                    }
                } else {
                    let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
                    let (mode, session_epoch, seq, activation) = conn.open_subscription_on(
                        &rt.session_id,
                        &rt.host,
                        ctx_id,
                        None,
                        None,
                        true,
                        new_filter.clone(),
                        true,
                        false,
                    )?;
                    activations.push(activation);
                    if reply.is_none() && is_preferred {
                        reply = Some(proto::EventsSubscribeResult { mode, session_epoch, seq });
                    }
                }
            }
            if reply.is_none()
                && let Some(rt) = sessions.first()
            {
                let (cur_epoch, cur_tail) = rt.host.kernel.event_log().session_tail();
                reply = Some(proto::EventsSubscribeResult {
                    mode: proto::SubscribeMode::Live,
                    session_epoch: cur_epoch,
                    seq: cur_tail + 1,
                });
            }
            if !filter_ids.is_empty() {
                activations.push(PendingActivation::Filter {
                    session_ids: filter_ids,
                    filter: new_filter,
                    default_subscribe_all: Some(true),
                    narrow_to_session: None,
                });
            } else {
                *conn.default_filter.borrow_mut() = new_filter;
                conn.default_subscribe_all.set(true);
                conn.explicit_sessions.borrow_mut().clear();
            }
            if let Some(r) = reply {
                return Ok(r);
            }
            let (_, cur_epoch) = anchor.kernel.event_log().session_identity();
            Ok(proto::EventsSubscribeResult { mode: proto::SubscribeMode::Live, session_epoch: cur_epoch, seq: 1 })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::rpc_harness::{EnvGuard, HOST_LOCK, rpc_read, rpc_send};
    use crate::rpc::serve::serve_manager;

    fn test_web_build_manifest(plugin: &str, dist_dir: &std::path::Path) -> String {
        use sha2::Digest as _;
        let mut entries = Vec::new();
        let mut raw_entries: Vec<(String, u64, [u8; 32])> = Vec::new();
        let mut stack = vec![(dist_dir.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            let mut paths: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                let name = p.file_name().unwrap().to_str().unwrap().to_string();
                let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                if p.is_dir() {
                    stack.push((p, rel));
                } else {
                    let bytes = std::fs::read(&p).unwrap();
                    let raw: [u8; 32] = sha2::Sha256::digest(&bytes).into();
                    entries.push(
                        json!({ "path": rel, "size": bytes.len(), "sha256": format!("sha256:{}", hex::encode(raw)) }),
                    );
                    raw_entries.push((rel, bytes.len() as u64, raw));
                }
            }
        }
        let dist_digest =
            mare_host::web_assets::compute_dist_digest(raw_entries.iter().map(|(p, sz, h)| (p.as_str(), *sz, h)));
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "plugin": plugin,
            "dist_digest": dist_digest,
            "files": entries,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn web_change_tracker_emits_session_id_for_optional_method_change_in_subscribed_non_anchor_session() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _guard = HOST_LOCK.lock().await;
                let home = tempfile::tempdir().unwrap();
                let _home_guard = EnvGuard::set("MARE_HOME", home.path());
                let dir = tempfile::tempdir().unwrap();
                let plugin_dir = dir.path().join(".mare/plugins/session-panel");
                let dist_dir = plugin_dir.join("dist");
                std::fs::create_dir_all(dist_dir.join("panels")).unwrap();
                std::fs::write(dist_dir.join("index.html"), "<html>idx</html>").unwrap();
                std::fs::write(dist_dir.join("panels/panel.html"), "<html>session-panel</html>").unwrap();
                std::fs::write(
                    plugin_dir.join("mare-plugin.toml"),
                    r#"
name = "session-panel"
[web]
dir = "dist"
build_manifest = "web-build.json"
"#,
                )
                .unwrap();
                std::fs::write(plugin_dir.join("web-build.json"), test_web_build_manifest("session-panel", &dist_dir))
                    .unwrap();
                std::fs::write(
                    plugin_dir.join("init.lua"),
                    r#"
return {
    name = "session-panel",
    provide = { "panel_ops" },
    contracts = {
        panel_ops = {
            methods = {
                snapshot = { doc = "read", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object", properties = { ok = { type = "boolean" } } } },
                inspect = { doc = "inspect", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object", properties = { detail = { type = "boolean" } } } },
            },
        },
    },
    apply = function(ctx)
        require("mare_lib").service(ctx, "panel_ops", {
            snapshot = function() return { ok = true } end,
            inspect = function() return { detail = true } end,
        })
    end,
}
"#,
                )
                .unwrap();

                let opts = mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Rpc,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } },
                        "peer": {
                            "allow": ["webserver.list_panels", "panel_ops.snapshot", "panel_ops.inspect"]
                        }
                    }),
                    load_init: false,
                    project_trusted: true,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                };
                let manager = mare_host::HostManager::new();
                let rt1 = manager.create_session(opts.clone()).await.unwrap();
                let s1 = rt1.session_id.clone();
                let rt2 = manager.create_session(opts.clone()).await.unwrap();
                let s2 = rt2.session_id.clone();
                assert_ne!(s1, s2);
                assert!(rt2.host.kernel.problems().is_empty(), "problems: {:?}", rt2.host.kernel.problems());
                let rpc = RpcRuntime::new(manager.clone(), opts, rt1.host.clone(), Some(s1.clone()), false);
                rpc.on_session_opened(&rt2, None, false).await;

                // Register a panel ONLY on `s2` with required `snapshot` and optional `inspect`.
                let _reg_id = rpc
                    .manager
                    .web()
                    .register_panel(
                        rt2.host.instance_id,
                        Some(&rt2.host.kernel),
                        "session-panel",
                        mare_shared::web_panel::PanelSpecV1 {
                            panel_id: "main".to_string(),
                            title: "Session Panel".to_string(),
                            icon: None,
                            slot: "sidebar".to_string(),
                            entry: "panels/panel.html".to_string(),
                            scope: mare_shared::web_panel::PanelScope::Session,
                            requires_services: vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "panel_ops".to_string(),
                                methods: vec!["snapshot".to_string()],
                                optional_methods: vec!["inspect".to_string()],
                                capabilities: Vec::new(),
                            }],
                            requires_remote_admin: false,
                            order: 1,
                        },
                    )
                    .unwrap();

                // Connect owner (on s1 anchor) and a peer subscribed ONLY to non-anchor session `s2`.
                let (oc, os) = tokio::io::duplex(65536);
                let (osr, osw) = tokio::io::split(os);
                let ot = tokio::task::spawn_local(serve_manager(rpc.clone(), osr, osw, true, None, std::future::pending()));
                let (ocr, mut ocw) = tokio::io::split(oc);
                let mut ocr = BufReader::new(ocr);
                rpc_send(&mut ocw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
                while rpc_read(&mut ocr).await["id"] != 1 {}

                let (pc, ps) = tokio::io::duplex(65536);
                let (psr, psw) = tokio::io::split(ps);
                let pt = tokio::task::spawn_local(super::serve::serve_peer_manager(rpc.clone(), psr, psw, None));
                let (pcr, mut pcw) = tokio::io::split(pc);
                let mut pcr = BufReader::new(pcr);
                rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
                while rpc_read(&mut pcr).await["id"] != 1 {}

                // Subscribe peer explicitly to `s2` (note global `anchor_session_id` remains `s1`).
                rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"session_id":s2,"include":["status/changed"]}})).await;
                loop {
                    let m = rpc_read(&mut pcr).await;
                    if m["id"] == 2 {
                        assert!(m["error"].is_null(), "{m}");
                        break;
                    }
                }
                // Drain baseline snapshot notification from events.subscribe.
                rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":3,"method":"events.list","params":{}})).await;
                while rpc_read(&mut pcr).await["id"] != 3 {}

                // Revoke optional `panel_ops.inspect` ONLY on `s2`: peer MUST receive `webserver/panels-changed`
                // citing `session_id = s2` even though global anchor is still `s1`.
                rpc_send(
                    &mut ocw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "options.set",
                        "params": { "session_id": s2, "values": { "peer": { "allow": ["webserver.list_panels", "panel_ops.snapshot"] } } }
                    }),
                )
                .await;
                while rpc_read(&mut ocr).await["id"] != 2 {}

                let notif = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let m = rpc_read(&mut pcr).await;
                        if m["method"] == methods::WEBSERVER_PANELS_CHANGED
                            && m["params"]["reason"] == "services_changed"
                        {
                            break m;
                        }
                    }
                })
                .await
                .expect("expected webserver/panels-changed for subscribed non-anchor session s2");
                assert_eq!(notif["params"]["session_id"], s2, "{notif}");

                drop((pcw, pcr, ocw, ocr));
                let _ = tokio::time::timeout(Duration::from_secs(3), pt).await;
                let _ = tokio::time::timeout(Duration::from_secs(3), ot).await;
                tokio::time::timeout(Duration::from_secs(3), manager.shutdown_all()).await.unwrap();
            })
            .await;
    }
}
