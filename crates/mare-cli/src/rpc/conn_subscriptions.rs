//! Per-connection event subscriptions: event filters, subscription slots, and the post-reply
//! activations (cursor/filter updates, registration notes, baseline snapshots) of [`Conn`].

use super::*;

#[derive(Clone, Default)]
pub(super) struct EventFilter {
    pub(super) include: Option<Vec<String>>,
    pub(super) exclude: Vec<String>,
}

pub(super) struct SubscriptionSlot {
    pub(super) host: SyncWeak<Host>,
    pub(super) ctx_id: u64,
    pub(super) cursor: mare_kernel::EventCursor,
    pub(super) filter: Arc<std::sync::RwLock<EventFilter>>,
    pub(super) failure: tokio::sync::watch::Receiver<Option<String>>,
}

/// RAII guard suppressing `stream_pump` auto-subscription while a session's activation is queued
/// in an in-flight request's `REQUEST_ACTIVATIONS` scope.
pub(super) struct DeferredSubscriptionGuard {
    conn: Weak<Conn>,
    session_id: String,
}

impl Drop for DeferredSubscriptionGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.upgrade() {
            let mut wake = false;
            {
                let mut map = conn.deferred_subscriptions.borrow_mut();
                if let Some(count) = map.get_mut(&self.session_id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        map.remove(&self.session_id);
                        wake = true;
                    }
                }
            }
            if wake {
                conn.sub_wake.notify_one();
            }
        }
    }
}

/// Queued cursor replacement/addition or filter update activated strictly *after* the JSON-RPC
/// response line is sent so replay/snapshot records never precede the reply frame.
pub(super) enum PendingActivation {
    Cursor {
        session_id: String,
        slot: Box<SubscriptionSlot>,
        default_filter: Option<EventFilter>,
        narrow_to_session: bool,
        snapshot: Option<proto::BaselineSnapshotParams>,
        deferred: Option<DeferredSubscriptionGuard>,
    },
    Filter {
        session_ids: Vec<String>,
        filter: EventFilter,
        default_subscribe_all: Option<bool>,
        narrow_to_session: Option<String>,
    },
    UiReady(Arc<Host>),
    ResumeAnswerer(Option<AnswererActivationHold>),
    UiAttach {
        host: Arc<Host>,
        session_id: String,
    },
    RegistrationNotes(PendingRegistrationDelivery),
    TeardownHostLua(Arc<Host>),
}

/// Owns a pending registration + buffered initial notifications from pre-invocation through reply
/// delivery: if the call cancels, fails, or drops before the reply is queued, removes buffered
/// notes and immediately releases any committed registration.
pub(super) struct PendingRegistrationDelivery {
    conn: std::rc::Weak<Conn>,
    targets: Vec<(Arc<Host>, u64)>,
    id: Option<String>,
    scoped: bool,
    superseded: Vec<(String, bool)>,
    delivered: bool,
}

pub(super) struct ActivatedRegistration {
    id: String,
    targets: Vec<(Arc<Host>, u64)>,
    superseded: Vec<(String, bool)>,
}

fn push_unique_target(targets: &mut Vec<(Arc<Host>, u64)>, host: Arc<Host>, ctx_id: u64) {
    if !targets.iter().any(|(h, cid)| *cid == ctx_id && Arc::ptr_eq(h, &host)) {
        targets.push((host, ctx_id));
    }
}

impl PendingRegistrationDelivery {
    pub(super) fn new(conn: &Rc<Conn>, host: Arc<Host>, ctx_id: u64, id: String) -> Self {
        conn.pending_registration_notes.borrow_mut().insert(id.clone(), Vec::new());
        Self {
            conn: Rc::downgrade(conn),
            targets: vec![(host, ctx_id)],
            id: Some(id),
            scoped: false,
            superseded: Vec::new(),
            delivered: false,
        }
    }

    pub(super) fn new_scoped(
        conn: &Rc<Conn>,
        targets: Vec<(Arc<Host>, u64)>,
        id: String,
        superseded: Vec<(String, bool)>,
    ) -> Self {
        Self { conn: Rc::downgrade(conn), targets, id: Some(id), scoped: true, superseded, delivered: false }
    }

    pub(super) fn needs_reg_finalize(&self) -> bool {
        self.scoped || !self.superseded.is_empty()
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn mark_delivered_and_take_id(&mut self) -> Option<String> {
        self.delivered = true;
        self.id.take()
    }

    pub(super) async fn abort_now(&mut self) {
        let Some(id) = self.id.clone() else { return };
        let mut targets = std::mem::take(&mut self.targets);
        if let Some(conn) = self.conn.upgrade() {
            conn.pending_registration_notes.borrow_mut().remove(&id);
            conn.global_registrations.borrow_mut().remove(&id);
            if self.scoped {
                for (host, ctx_id) in conn.all_host_ctxs() {
                    push_unique_target(&mut targets, host, ctx_id);
                }
            }
        }
        if !self.delivered {
            for (host, ctx_id) in targets {
                host.kernel.release_or_queue_registration(ctx_id, &id).await;
            }
        }
        self.id = None;
    }
}

impl Drop for PendingRegistrationDelivery {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let mut targets = std::mem::take(&mut self.targets);
            if let Some(conn) = self.conn.upgrade() {
                conn.pending_registration_notes.borrow_mut().remove(&id);
                conn.global_registrations.borrow_mut().remove(&id);
                if self.scoped {
                    for (host, ctx_id) in conn.all_host_ctxs() {
                        push_unique_target(&mut targets, host, ctx_id);
                    }
                }
            }
            if !self.delivered && !targets.is_empty() {
                tokio::task::spawn_local(async move {
                    for (host, ctx_id) in targets {
                        host.kernel.release_or_queue_registration(ctx_id, &id).await;
                    }
                });
            }
        }
    }
}

fn event_selected_for_config(
    tap_config: &Arc<std::sync::Mutex<J>>,
    event_log: &mare_kernel::EventLog,
    owner: bool,
    viewer: bool,
    filter: &Arc<std::sync::RwLock<EventFilter>>,
    name: &str,
) -> bool {
    let cfg = tap_config.lock().unwrap_or_else(|e| e.into_inner());
    let allowed = access::event_allowed_for_role(owner, viewer, &cfg, event_log, name);
    drop(cfg);
    allowed && filter.read().expect("event filter poisoned").wants(event_log, name)
}

pub(super) fn event_selected_for_rpc(
    host: &Arc<Host>,
    owner: bool,
    viewer: bool,
    filter: &Arc<std::sync::RwLock<EventFilter>>,
    name: &str,
) -> bool {
    let tap_config = Arc::clone(&host.kernel.shared_config());
    event_selected_for_config(&tap_config, host.kernel.event_log(), owner, viewer, filter, name)
}

fn build_rpc_filter(
    host: &Arc<Host>,
    owner: bool,
    viewer: bool,
    filter: Arc<std::sync::RwLock<EventFilter>>,
) -> mare_kernel::ReliableFilter {
    let tap_config = Arc::downgrade(&host.kernel.shared_config());
    let event_log = host.kernel.event_log().clone();
    Arc::new(move |name| {
        let tap_config = tap_config.upgrade()?;
        event_selected_for_config(&tap_config, &event_log, owner, viewer, &filter, name).then_some(true)
    })
}
impl EventFilter {
    fn wants(&self, event_log: &mare_kernel::EventLog, event: &str) -> bool {
        let matches = |pat: &String| access::matches_event_glob(pat, event);
        !self.exclude.iter().any(matches)
            && match &self.include {
                Some(include) => include.iter().any(matches),
                None => event_log.is_external_event(event),
            }
    }
}

impl Conn {
    pub(super) fn defer_subscription(self: &Rc<Self>, session_id: String) -> DeferredSubscriptionGuard {
        *self.deferred_subscriptions.borrow_mut().entry(session_id.clone()).or_insert(0) += 1;
        DeferredSubscriptionGuard { conn: Rc::downgrade(self), session_id }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_subscription_on(
        &self,
        session_id: &str,
        host: &Arc<Host>,
        ctx_id: u64,
        requested_epoch: Option<&str>,
        last_seq: Option<u64>,
        live_only: bool,
        event_filter: EventFilter,
        update_default: bool,
        narrow_to_session: bool,
    ) -> Result<(proto::SubscribeMode, String, u64, PendingActivation), proto::RpcError> {
        let default_filter = update_default.then(|| event_filter.clone());
        let filter = Arc::new(std::sync::RwLock::new(event_filter));
        let wants = build_rpc_filter(host, self.is_owner(), self.is_viewer(), Arc::clone(&filter));
        let (outcome, snapshot) = if live_only {
            (host.kernel.subscribe_cursor(requested_epoch, last_seq, true, wants, Some(self.sub_wake.clone())), None)
        } else {
            let retain_filter =
                |name: &str| event_selected_for_rpc(host, self.is_owner(), self.is_viewer(), &filter, name);
            let (extra, include_state, page_access) = self.baseline_access(host);
            host.kernel
                .subscribe_with_baseline(
                    ctx_id,
                    requested_epoch,
                    last_seq,
                    false,
                    wants,
                    Some(self.sub_wake.clone()),
                    &retain_filter,
                    extra,
                    include_state,
                    page_access,
                )
                .map_err(|e| failure(anyhow::anyhow!("failed to cut baseline snapshot: {e}")))?
        };
        let mode = outcome.mode;
        let session_epoch = outcome.session_epoch;
        let seq = outcome.seq;
        let activation = PendingActivation::Cursor {
            session_id: session_id.to_owned(),
            slot: Box::new(SubscriptionSlot {
                host: Arc::downgrade(host),
                ctx_id,
                failure: outcome.cursor.failure(),
                cursor: outcome.cursor,
                filter,
            }),
            default_filter,
            narrow_to_session,
            snapshot,
            deferred: None,
        };
        Ok((mode, session_epoch, seq, activation))
    }

    /// Re-align `filter_only` reply `(session_epoch, seq)` and `ui.attach` `responder` ownership
    /// to live state right after `flush_events().await` and before sending the response so the
    /// reply never trails flushed events or claims ownership already revoked during the flush.
    pub(super) fn refresh_post_flush_filter_outcome(
        &self,
        outcome: &mut Result<J, proto::RpcError>,
        activations: &mut Vec<PendingActivation>,
    ) {
        let Ok(value) = outcome else { return };
        let anchor_sid = self.rpc.anchor_session_id.borrow().clone();
        let mut stale_ui_hosts: Vec<Arc<Host>> = Vec::new();
        for act in activations.iter() {
            match act {
                PendingActivation::Filter { session_ids, .. } => {
                    if let Some(sid) = anchor_sid
                        .as_deref()
                        .filter(|d| session_ids.iter().any(|s| s == d))
                        .or_else(|| session_ids.first().map(String::as_str))
                        && let Some(host) = self
                            .rpc
                            .manager
                            .session(sid)
                            .ok()
                            .map(|rt| rt.host.clone())
                            .or_else(|| self.rpc.attached_host.clone())
                    {
                        let (cur_epoch, cur_tail) = host.kernel.event_log().session_tail();
                        *value = serde_json::to_value(proto::EventsSubscribeResult {
                            mode: proto::SubscribeMode::Live,
                            session_epoch: cur_epoch,
                            seq: cur_tail + 1,
                        })
                        .unwrap_or(J::Null);
                    }
                }
                PendingActivation::UiAttach { host, session_id } => {
                    let still_responder = ui_bridge::is_live_ui_responder(self, host)
                        && host
                            .kernel
                            .event_log()
                            .session_identity()
                            .0
                            .as_deref()
                            .is_none_or(|id| id == session_id.as_str());
                    if !still_responder {
                        if let Some(obj) = value.as_object_mut() {
                            obj.insert("responder".to_owned(), J::Bool(false));
                        }
                        stale_ui_hosts.push(host.clone());
                    }
                }
                _ => {}
            }
        }
        if !stale_ui_hosts.is_empty() {
            activations.retain(|act| match act {
                PendingActivation::UiReady(h) | PendingActivation::UiAttach { host: h, .. } => {
                    !stale_ui_hosts.iter().any(|stale| Arc::ptr_eq(h, stale))
                }
                PendingActivation::ResumeAnswerer(_) => false,
                _ => true,
            });
        }
    }

    pub(super) fn activate_subscriptions(&self, activations: Vec<PendingActivation>) -> Vec<ActivatedRegistration> {
        if activations.is_empty() {
            return Vec::new();
        }
        let mut snapshots = Vec::new();
        let mut registration_notes = Vec::new();
        let mut activated_regs = Vec::new();
        let mut touched_hosts: Vec<Arc<Host>> = Vec::new();
        {
            let mut subs = self.subscriptions.borrow_mut();
            for act in activations {
                match act {
                    PendingActivation::Cursor {
                        session_id,
                        slot,
                        default_filter,
                        narrow_to_session,
                        snapshot,
                        deferred,
                    } => {
                        if let Some(df) = default_filter {
                            *self.default_filter.borrow_mut() = df;
                        }
                        if narrow_to_session {
                            self.default_subscribe_all.set(false);
                            let mut explicit = self.explicit_sessions.borrow_mut();
                            explicit.insert(session_id.clone());
                            subs.retain(|k, old| {
                                let keep = k == &session_id || explicit.contains(k);
                                if !keep && let Some(h) = old.host.upgrade() {
                                    touched_hosts.push(h);
                                }
                                keep
                            });
                        }
                        if let Some(h) = slot.host.upgrade() {
                            let mut explicit = self.explicit_sessions.borrow_mut();
                            subs.retain(|k, old| {
                                if old.host.upgrade().is_some_and(|old_h| Arc::ptr_eq(&old_h, &h)) {
                                    if k != &session_id {
                                        explicit.remove(k);
                                    }
                                    return false;
                                }
                                true
                            });
                            if let Some(snap) = snapshot {
                                snapshots.push((h.clone(), slot.ctx_id, snap));
                            }
                            touched_hosts.push(h);
                        }
                        subs.insert(session_id, *slot);
                        drop(deferred);
                    }
                    PendingActivation::Filter { session_ids, filter, default_subscribe_all, narrow_to_session } => {
                        *self.default_filter.borrow_mut() = filter.clone();
                        if let Some(all) = default_subscribe_all {
                            self.default_subscribe_all.set(all);
                            if all {
                                self.explicit_sessions.borrow_mut().clear();
                            }
                        }
                        if let Some(ref target_sid) = narrow_to_session {
                            self.default_subscribe_all.set(false);
                            let mut explicit = self.explicit_sessions.borrow_mut();
                            explicit.insert(target_sid.clone());
                            subs.retain(|k, old| {
                                let keep = k == target_sid || explicit.contains(k);
                                if !keep && let Some(h) = old.host.upgrade() {
                                    touched_hosts.push(h);
                                }
                                keep
                            });
                        }
                        for sid in session_ids {
                            if let Some(slot) = subs.get(&sid) {
                                *slot.filter.write().expect("event filter poisoned") = filter.clone();
                                slot.cursor.clear_decisions();
                                if let Some(h) = slot.host.upgrade() {
                                    touched_hosts.push(h);
                                }
                            }
                        }
                    }
                    PendingActivation::UiReady(host) => {
                        tokio::task::spawn_local(async move {
                            host.emit_ui_ready_once().await;
                        });
                    }
                    PendingActivation::ResumeAnswerer(hold) => {
                        if let Some(hold) = hold {
                            hold.disarm();
                        }
                        self.rpc.resume_parked_answerers(self.id);
                    }
                    PendingActivation::UiAttach { .. } => {}
                    PendingActivation::TeardownHostLua(host) => {
                        mare_host::session_orchestrator::teardown_closed_host_lua(&host);
                    }
                    PendingActivation::RegistrationNotes(mut delivery) => {
                        let superseded = std::mem::take(&mut delivery.superseded);
                        let targets = std::mem::take(&mut delivery.targets);
                        if let Some(reg_id) = delivery.mark_delivered_and_take_id() {
                            if let Some(notes) = self.pending_registration_notes.borrow_mut().remove(&reg_id) {
                                registration_notes.extend(notes);
                            }
                            if let Some(rec) = self.global_registrations.borrow_mut().by_id.get_mut(&reg_id) {
                                rec.confirmed = true;
                            }
                            if !superseded.is_empty() {
                                activated_regs.push(ActivatedRegistration { id: reg_id, targets, superseded });
                            }
                        }
                    }
                }
            }
        }
        for (method, params) in registration_notes {
            self.notify(&method, params);
        }
        for h in touched_hosts {
            h.kernel.taps_changed();
        }
        for (host, ctx_id, snap) in snapshots {
            self.send_snapshot_on(&host, ctx_id, snap);
        }
        self.sub_wake.notify_one();
        activated_regs
    }

    /// Must be called while holding `self.reg_gate` BEFORE sending the registration `Ok` reply
    /// so any concurrently opened sessions already observe confirmed scoped registrations.
    pub(super) async fn prepare_scoped_registrations(self: &Rc<Self>, activations: &mut [PendingActivation]) {
        if self.closed.get() {
            return;
        }
        for act in activations {
            let PendingActivation::RegistrationNotes(delivery) = act else {
                continue;
            };
            if !delivery.scoped {
                continue;
            }
            let Some(reg_id) = delivery.id.clone() else {
                continue;
            };
            let Some(rec) = self.global_registrations.borrow().by_id.get(&reg_id).cloned() else {
                continue;
            };
            if !matches!(rec.scope, ResolvedRegistrationScope::All) {
                continue;
            }
            for rt in self.rpc.active_sessions() {
                if self.closed.get() {
                    return;
                }
                let Some((live_rt, live_sid)) = live_session_for_host(self, &rt) else {
                    continue;
                };
                let Some((kind, already_installed)) = self
                    .global_registrations
                    .borrow()
                    .by_id
                    .get(&reg_id)
                    .filter(|r| matches!(r.scope, ResolvedRegistrationScope::All))
                    .map(|r| (r.kind.clone(), r.active_session_instances.contains(&live_sid)))
                else {
                    break;
                };
                if already_installed {
                    continue;
                }
                if !access::authorize(self, &live_rt.host, access::Op::GlobalRegistrations).is_allowed() {
                    continue;
                }
                if inject_one_global_registration(self, &live_rt, &live_sid, &reg_id, &kind).await {
                    if self.closed.get() {
                        return;
                    }
                    if let Some((_, post_sid)) = live_session_for_host(self, &live_rt) {
                        let ctx_opt = self.session_ctxs.borrow().values().find_map(|(w, cid)| {
                            w.upgrade().filter(|h| Arc::ptr_eq(h, &live_rt.host)).map(|h| (h, *cid))
                        });
                        if let Some((h, cid)) = ctx_opt {
                            push_unique_target(&mut delivery.targets, h, cid);
                        }
                        if let Some(live) = self.global_registrations.borrow_mut().by_id.get_mut(&reg_id) {
                            live.active_session_instances.insert(post_sid);
                        }
                    } else if let Some((h, cid)) = prune_session_ctx_for_host(self, &live_rt.host) {
                        h.kernel.release_or_queue_registration(cid, &reg_id).await;
                    }
                }
            }
        }
    }

    /// Must be called while still holding `self.reg_gate` right after `activate_subscriptions`
    /// so superseded `old_id`s are released before any subsequent `registrations.release`.
    pub(super) async fn release_superseded_registrations(self: &Rc<Self>, activated: Vec<ActivatedRegistration>) {
        for reg in activated {
            let live_sids: std::collections::BTreeSet<String> = self
                .global_registrations
                .borrow()
                .by_id
                .get(&reg.id)
                .map(|r| r.active_session_instances.clone())
                .unwrap_or_default();
            for (old_id, fully_replaced) in reg.superseded {
                if fully_replaced {
                    for (host, cid) in self.all_host_ctxs() {
                        let _ = host.kernel.release_registration(cid, &old_id).await;
                    }
                    self.global_registrations.borrow_mut().remove(&old_id);
                } else {
                    let mut released_sids = live_sids.clone();
                    for (sid, host, cid) in self.all_session_host_ctxs() {
                        let matched = reg.targets.iter().any(|(h, c)| *c == cid && Arc::ptr_eq(h, &host))
                            || released_sids.contains(&sid);
                        if matched {
                            let _ = host.kernel.release_registration(cid, &old_id).await;
                            released_sids.insert(sid);
                            if let Some(post_sid) = live_sid_for_host(self, &host) {
                                released_sids.insert(post_sid);
                            }
                        }
                    }
                    for (host, cid) in &reg.targets {
                        let _ = host.kernel.release_registration(*cid, &old_id).await;
                        if let Some(post_sid) = live_sid_for_host(self, host) {
                            released_sids.insert(post_sid);
                        }
                    }
                    if let Some(old_rec) = self.global_registrations.borrow_mut().by_id.get_mut(&old_id) {
                        for sid in &released_sids {
                            old_rec.active_session_instances.remove(sid);
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn abort_activations(&self, activations: Vec<PendingActivation>) {
        for act in activations {
            match act {
                PendingActivation::RegistrationNotes(mut delivery) => delivery.abort_now().await,
                PendingActivation::ResumeAnswerer(hold) => drop(hold),
                _ => {}
            }
        }
        self.rpc.resume_parked_answerers(self.id);
    }

    pub(super) fn send_snapshot_on(&self, host: &Host, ctx_id: u64, mut snap: proto::BaselineSnapshotParams) {
        if !access::authorize(self, host, access::Op::EventsStream).is_allowed() {
            snap.retained.retain(|name, _| name == "events");
            if let Some(events) = snap.retained.get_mut("events").and_then(J::as_object_mut) {
                events.retain(|name, _| access::PEER_DEFAULT_EVENTS.contains(&name.as_str()));
            }
            snap.baseline_id = None;
            snap.parts.clear();
        } else if snap.baseline_id.as_deref().is_some_and(|id| !host.kernel.owns_baseline(ctx_id, id)) {
            snap.baseline_id = None;
            snap.parts.clear();
        }
        self.notify(methods::SNAPSHOT, json!(snap));
    }

    pub(super) fn baseline_access(
        &self,
        host: &Host,
    ) -> (std::collections::BTreeMap<String, J>, bool, Option<mare_kernel::BaselineAccess>) {
        let include_state = access::authorize(self, host, access::Op::EventsStream).is_allowed();
        let extra = if include_state { self.baseline_extra_retained() } else { Default::default() };
        (extra, include_state, access::baseline_page_access(self, host))
    }

    fn baseline_extra_retained(&self) -> std::collections::BTreeMap<String, J> {
        let mut pending_approvals = Vec::new();
        let mut pending_interactions = Vec::new();
        for (id, req) in self.pending.borrow().iter() {
            let item = json!({ "id": id, "method": req.method, "params": req.params });
            if req.method == methods::APPROVAL_REQUEST {
                pending_approvals.push(item);
            } else if UI_PROMPT_METHODS.contains(&req.method.as_str()) || req.method == methods::MCP_ELICITATION {
                pending_interactions.push(item);
            }
        }
        let mut map = std::collections::BTreeMap::new();
        map.insert("pending_approvals".to_string(), J::Array(pending_approvals));
        map.insert("pending_interactions".to_string(), J::Array(pending_interactions));
        map
    }
}
