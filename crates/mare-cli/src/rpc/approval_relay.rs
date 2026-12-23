//! Approval relay and answerer handover: the host-scoped [`ApprovalRelay`] that keeps the
//! approval policy voters alive across a dropped transport or a live answerer handover, and the
//! [`RpcRuntime`] side that parks interactive waits until an answerer reattaches.

use super::*;

const DEFAULT_APPROVAL_RECONNECT_GRACE: Duration = Duration::from_secs(5);

pub(super) fn default_approval_reconnect_grace() -> Duration {
    std::env::var("MARE_APPROVAL_RECONNECT_GRACE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_APPROVAL_RECONNECT_GRACE)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AnswererWaitKind {
    Approval,
    Ui,
}

pub(super) struct ParkedAnswererWait {
    kind: AnswererWaitKind,
    host: SyncWeak<Host>,
    pub(super) session_id: String,
    deadline: tokio::time::Instant,
    claimed: RefCell<Option<(Rc<Conn>, u64)>>,
    pub(super) aborted: Cell<bool>,
    pub(super) notify: Rc<tokio::sync::Notify>,
}

pub(super) struct AnswererActivationHold {
    pub(super) conn: Weak<Conn>,
    pub(super) armed: Cell<bool>,
}

impl AnswererActivationHold {
    pub(super) fn disarm(&self) {
        if self.armed.replace(false)
            && let Some(c) = self.conn.upgrade()
        {
            let cur = c.answerer_activation_inflight.get();
            let next = cur.saturating_sub(1);
            c.answerer_activation_inflight.set(next);
            if next == 0 && !c.closed.get() {
                c.rpc.resume_parked_answerers(c.id);
            }
        }
    }
}

impl Drop for AnswererActivationHold {
    fn drop(&mut self) {
        self.disarm();
    }
}

#[derive(Clone)]
pub(super) struct RelayConnTarget {
    id: mare_host::ConnId,
    pub(super) conn: Weak<Conn>,
    pub(super) cap_revision: u64,
}

/// Host-scoped owner/fiber holding the registered `tool/approval-host` and `net/approval-host`
/// policy voters so a dropped client transport or live answerer handover does not dispose/re-register
/// voters (bumping the kernel policy epoch) while an interactive approval waits inside grace/handover.
pub(super) struct ApprovalRelay {
    rpc: Weak<RpcRuntime>,
    host: SyncWeak<Host>,
    pub(super) host_key: usize,
    pub(super) ctx_id: u64,
    target: RefCell<Option<RelayConnTarget>>,
    pub(super) active_approvals: Cell<usize>,
    can_park_on_grace: Cell<bool>,
    pub(super) releases: RefCell<Vec<mlua::Function>>,
    released: Cell<bool>,
}

impl ApprovalRelay {
    pub(super) fn rpc(&self) -> Option<Rc<RpcRuntime>> {
        self.rpc.upgrade()
    }

    pub(super) fn host(&self) -> Option<Arc<Host>> {
        self.host.upgrade()
    }

    pub(super) fn bind_conn(&self, conn: &Rc<Conn>) {
        *self.target.borrow_mut() =
            Some(RelayConnTarget { id: conn.id, conn: Rc::downgrade(conn), cap_revision: conn.cap_revision.get() });
        self.can_park_on_grace.set(false);
    }

    pub(super) fn current_target(&self) -> Option<RelayConnTarget> {
        self.target.borrow().clone()
    }

    pub(super) fn has_target(&self) -> bool {
        self.target.borrow().as_ref().is_some_and(|t| t.conn.strong_count() > 0)
    }

    pub(super) fn parkable_on_grace(&self) -> bool {
        self.can_park_on_grace.get()
    }

    pub(super) fn on_conn_released(&self, rpc: Option<&RpcRuntime>, conn_id: mare_host::ConnId, conn: Option<&Conn>) {
        if self.released.get() {
            return;
        }
        if !self.target.borrow().as_ref().is_some_and(|t| t.id == conn_id) {
            return;
        }
        *self.target.borrow_mut() = None;
        let host_replacing = self.host.upgrade().is_some_and(|h| h.answerer.is_replacing());
        let replacing_approvals = host_replacing
            && rpc.is_some_and(|r| r.rpc_replacing_hosts.borrow().get(&self.host_key).is_some_and(|(a, _)| *a));
        let preserve_for_disconnect = rpc.is_some_and(|rpc| {
            conn.is_some_and(|c| c.transport_dropped.get() && !c.approvals_revoked_on(self.host_key))
                && self.active_approvals.get() > 0
                && !rpc.approval_reconnect_grace.get().is_zero()
        });
        if preserve_for_disconnect || replacing_approvals {
            self.can_park_on_grace.set(preserve_for_disconnect || self.active_approvals.get() > 0);
            return;
        }
        self.can_park_on_grace.set(false);
        if let Some(rpc) = rpc {
            self.release_now(rpc);
        } else {
            self.release_voters_sync();
        }
    }

    pub(super) fn release_voters_sync(&self) {
        if self.released.replace(true) {
            return;
        }
        *self.target.borrow_mut() = None;
        self.can_park_on_grace.set(false);
        for release in self.releases.borrow_mut().drain(..) {
            if let Err(e) = release.call::<()>(()) {
                tracing::warn!("approval voter release: {e}");
            }
        }
    }

    pub(super) fn release_now(&self, rpc: &RpcRuntime) {
        let already_released = self.released.get();
        self.release_voters_sync();
        {
            let mut relays = rpc.approval_relays.borrow_mut();
            if let Some(cur) = relays.get(&self.host_key)
                && std::ptr::eq(Rc::as_ptr(cur), self)
            {
                relays.remove(&self.host_key);
            }
        }
        if !already_released
            && let Some(host) = self.host.upgrade()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let ctx_id = self.ctx_id;
            tokio::task::spawn_local(async move {
                tree_hooks::disconnect_host(&host, ctx_id).await;
                let _ = host.kernel.dispose_ctx(ctx_id).await;
            });
        }
    }
}

impl RpcRuntime {
    pub(super) fn release_unclaimed_relay_if_needed(&self, host: &Arc<Host>) {
        let key = Arc::as_ptr(host) as usize;
        let maybe_relay = self.approval_relays.borrow().get(&key).cloned();
        if let Some(relay) = maybe_relay
            && !relay.released.get()
            && !relay.has_target()
            && relay.active_approvals.get() == 0
            && !relay.parkable_on_grace()
        {
            relay.release_now(self);
        }
    }

    pub(super) async fn ensure_approval_relay(
        self: &Rc<Self>,
        host: &Arc<Host>,
    ) -> Result<Rc<ApprovalRelay>, proto::RpcError> {
        let key = Arc::as_ptr(host) as usize;
        if let Some(existing) = { self.approval_relays.borrow().get(&key).cloned() } {
            if !existing.released.get() && existing.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)) {
                return Ok(existing);
            }
            existing.release_now(self);
        }
        let ctx_id = host.kernel.open_owner("<root>", "root").map_err(|e| failure(e.into()))?;
        tree_hooks::connect_relay_host(host, ctx_id).await;
        if let Some(existing) = { self.approval_relays.borrow().get(&key).cloned() } {
            if !existing.released.get() && existing.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)) {
                tree_hooks::disconnect_host(host, ctx_id).await;
                let _ = host.kernel.dispose_ctx(ctx_id).await;
                return Ok(existing);
            }
            existing.release_now(self);
        }
        let relay = Rc::new(ApprovalRelay {
            rpc: Rc::downgrade(self),
            host: Arc::downgrade(host),
            host_key: key,
            ctx_id,
            target: RefCell::new(None),
            active_approvals: Cell::new(0),
            can_park_on_grace: Cell::new(false),
            releases: RefCell::new(Vec::new()),
            released: Cell::new(false),
        });
        self.approval_relays.borrow_mut().insert(key, Rc::clone(&relay));
        Ok(relay)
    }

    pub(super) fn release_relays_for_closed_session(&self, session_id: &str) {
        let active_hosts: Vec<Arc<Host>> = self.active_sessions().into_iter().map(|rt| rt.host.clone()).collect();
        let fallback = self.fallback_host.borrow().clone();
        let matching: Vec<Rc<ApprovalRelay>> = self
            .approval_relays
            .borrow()
            .values()
            .filter(|relay| match relay.host.upgrade() {
                None => true,
                Some(h) => {
                    h.kernel.event_log().session_identity().0.as_deref() == Some(session_id)
                        || (!active_hosts.iter().any(|ah| Arc::ptr_eq(ah, &h))
                            && fallback.as_ref().is_none_or(|fh| !Arc::ptr_eq(fh, &h)))
                }
            })
            .cloned()
            .collect();
        for relay in matching {
            relay.release_now(self);
        }
    }

    #[cfg(test)]
    pub(super) fn set_approval_reconnect_grace(&self, grace: Duration) {
        self.approval_reconnect_grace.set(grace);
    }

    fn park_wait(
        &self,
        kind: AnswererWaitKind,
        host: &Arc<Host>,
        session_id: &str,
        grace: Duration,
    ) -> Rc<ParkedAnswererWait> {
        let entry = Rc::new(ParkedAnswererWait {
            kind,
            host: Arc::downgrade(host),
            session_id: session_id.to_owned(),
            deadline: tokio::time::Instant::now() + grace,
            claimed: RefCell::new(None),
            aborted: Cell::new(false),
            notify: Rc::new(tokio::sync::Notify::new()),
        });
        let mut list = self.parked_waits.borrow_mut();
        list.retain(|w| w.strong_count() > 0);
        list.push(Rc::downgrade(&entry));
        entry
    }

    pub(super) async fn promote_fallback_answerer(
        &self,
        host: &Arc<Host>,
        session_id: &str,
        exclude_conn: Option<mare_host::ConnId>,
        allow_unattached_ui: bool,
    ) {
        if host.answerer.holder().is_some() {
            return;
        }
        let host_key = Arc::as_ptr(host) as usize;
        let mut conns: Vec<Rc<Conn>> = self.connections.borrow().values().filter_map(Weak::upgrade).collect();
        conns.sort_by_key(|c| {
            let caps = c.caps.borrow();
            let ui_declined = c.ui_declined_on(host_key);
            // The slot answers approvals too: a client that can answer them comes before an
            // attached UI-only one, which would leave every approval unavailable.
            let attached_ui = host.shell.is_attached(c.id) && !ui_declined && caps.ui;
            let tier = match (attached_ui, caps.approvals) {
                (true, true) => 0u8,
                (false, true) => 1,
                (true, false) => 2,
                (false, false) if caps.elicitation => 3,
                (false, false) => 4,
            };
            (tier, c.id.0)
        });
        for conn in conns {
            if exclude_conn.is_some_and(|id| id == conn.id) || !conn.is_owner() {
                continue;
            }
            let Ok(_permit) = conn.cap_gate.acquire().await else { continue };
            let (live_host, live_sid) = if !session_id.is_empty() && self.attached_host.is_none() {
                let Some(rt) = self.manager.session(session_id).ok().filter(|rt| Arc::ptr_eq(&rt.host, host)) else {
                    break;
                };
                match live_session_for_host(&conn, &rt) {
                    Some((live_rt, live_sid)) => (live_rt.host.clone(), live_sid),
                    None => break,
                }
            } else {
                let sid = if session_id.is_empty() {
                    host.kernel.event_log().session_identity().0.unwrap_or_default()
                } else {
                    session_id.to_owned()
                };
                (host.clone(), sid)
            };
            if !conn.is_ready() || conn.closed.get() || live_host.answerer.holder().is_some() {
                continue;
            }
            let mut caps = conn.caps.borrow().clone();
            let ui_declined = conn.ui_declined_on(host_key);
            let promote_attached_ui = live_host.shell.is_attached(conn.id) && !ui_declined && caps.ui;
            let wants_answerer = promote_attached_ui
                || caps.approvals
                || caps.elicitation
                || (allow_unattached_ui && !ui_declined && caps.ui);
            if !wants_answerer || !access::authorize(&conn, &live_host, access::Op::Answerer).is_allowed() {
                continue;
            }
            if promote_attached_ui {
                live_host.shell.set_responder(conn.id, true);
            } else if ui_declined {
                caps.ui = false;
            }
            if apply_capabilities_on_session(&conn, &live_sid, &live_host, &caps).await.is_ok() {
                if promote_attached_ui && live_host.shell.is_responder(conn.id) && !live_sid.is_empty() {
                    conn.notify(
                        methods::UI_RESPONDER_CHANGED,
                        serde_json::to_value(proto::UiResponderChangedParams {
                            session_id: live_sid.clone(),
                            responder: true,
                        })
                        .unwrap_or(J::Null),
                    );
                    if !forward_ui::ui_unavailable(&conn, &live_host) {
                        let ready_host = live_host.clone();
                        tokio::task::spawn_local(async move {
                            ready_host.emit_ui_ready_once().await;
                        });
                    }
                }
                self.resume_parked_answerers(conn.id);
                break;
            }
        }
    }

    fn conn_ready_for_kind(c: &Conn, host: &Arc<Host>, kind: AnswererWaitKind) -> bool {
        if c.closed.get()
            || !c.is_ready()
            || c.answerer_activation_inflight.get() > 0
            || !c.is_answerer_on(host)
            || !access::authorize(c, host, access::Op::Answerer).is_allowed()
        {
            return false;
        }
        match kind {
            AnswererWaitKind::Approval => c.caps.borrow().approvals,
            AnswererWaitKind::Ui => {
                (c.caps.borrow().ui || host.shell.is_responder(c.id)) && host.answerer.has_saved_ui(c.id)
            }
        }
    }

    fn find_ready_answerer(
        &self,
        kind: AnswererWaitKind,
        host: &Arc<Host>,
        exclude_conn: Option<mare_host::ConnId>,
    ) -> Option<(Rc<Conn>, u64)> {
        self.connections.borrow().values().filter_map(Weak::upgrade).find_map(|c| {
            (exclude_conn.is_none_or(|id| c.id != id) && Self::conn_ready_for_kind(&c, host, kind))
                .then(|| (c.clone(), c.cap_revision.get()))
        })
    }

    pub(super) fn resume_parked_answerers(&self, conn_id: mare_host::ConnId) {
        let Some(conn) = self.connections.borrow().get(&conn_id).and_then(Weak::upgrade) else {
            return;
        };
        if conn.closed.get() || conn.answerer_activation_inflight.get() > 0 {
            return;
        }
        let now = tokio::time::Instant::now();
        let mut list = self.parked_waits.borrow_mut();
        list.retain(|w| {
            let Some(entry) = w.upgrade() else { return false };
            if entry.aborted.get() || now >= entry.deadline {
                return false;
            }
            if entry.claimed.borrow().is_some() {
                return true;
            }
            let Some(host) = entry.host.upgrade() else {
                return false;
            };
            if host.kernel.event_log().session_identity().0.as_deref() != Some(entry.session_id.as_str()) {
                entry.aborted.set(true);
                entry.notify.notify_waiters();
                return false;
            }
            if Self::conn_ready_for_kind(&conn, &host, entry.kind) {
                *entry.claimed.borrow_mut() = Some((Rc::clone(&conn), conn.cap_revision.get()));
                entry.notify.notify_waiters();
                return false;
            }
            true
        });
    }

    pub(super) fn cancel_parked_waits_for_session(&self, session_id: &str) {
        let entries: Vec<Rc<ParkedAnswererWait>> = self
            .parked_waits
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|e| e.session_id == session_id)
            .collect();
        for entry in entries {
            entry.aborted.set(true);
            entry.notify.notify_waiters();
        }
        self.parked_waits
            .borrow_mut()
            .retain(|w| w.upgrade().is_some_and(|e| e.session_id != session_id && !e.aborted.get()));
    }

    pub(super) async fn wait_for_reattached_answerer(
        self: &Rc<Self>,
        kind: AnswererWaitKind,
        host: &Arc<Host>,
        sid: &str,
        identity: &(Option<String>, String),
        exclude_conn: Option<mare_host::ConnId>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Option<(Rc<Conn>, u64)> {
        self.wait_for_reattached_answerer_with_close(kind, host, sid, identity, exclude_conn, cancel, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn wait_for_reattached_answerer_with_close(
        self: &Rc<Self>,
        kind: AnswererWaitKind,
        host: &Arc<Host>,
        sid: &str,
        identity: &(Option<String>, String),
        exclude_conn: Option<mare_host::ConnId>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        select_close: Option<(&Cell<bool>, &tokio::sync::Notify)>,
    ) -> Option<(Rc<Conn>, u64)> {
        let grace = self.approval_reconnect_grace.get();
        if grace.is_zero() {
            return None;
        }
        if select_close.is_some_and(|(open, _)| !open.get()) {
            return None;
        }
        struct WaitDropGuard {
            rpc: Weak<RpcRuntime>,
            entry: Weak<ParkedAnswererWait>,
        }
        impl Drop for WaitDropGuard {
            fn drop(&mut self) {
                if let (Some(rpc), Some(entry)) = (self.rpc.upgrade(), self.entry.upgrade()) {
                    entry.aborted.set(true);
                    rpc.parked_waits.borrow_mut().retain(|w| w.upgrade().is_some_and(|cur| !Rc::ptr_eq(&cur, &entry)));
                }
            }
        }
        let entry = self.park_wait(kind, host, sid, grace);
        let _park_guard = WaitDropGuard { rpc: Rc::downgrade(self), entry: Rc::downgrade(&entry) };
        if let Some((next_conn, next_rev)) = self.find_ready_answerer(kind, host, exclude_conn) {
            return Some((next_conn, next_rev));
        }
        loop {
            if let Some((next_conn, next_rev)) = entry.claimed.borrow_mut().take() {
                return Some((next_conn, next_rev));
            }
            if entry.aborted.get()
                || cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                || select_close.is_some_and(|(open, _)| !open.get())
                || host.kernel.event_log().session_identity() != *identity
            {
                return None;
            }
            let sleep = tokio::time::sleep_until(entry.deadline);
            tokio::pin!(sleep);
            let close_notified = select_close.map(|(_, n)| n.notified());
            tokio::pin!(close_notified);
            if select_close.is_some_and(|(open, _)| !open.get()) {
                return None;
            }
            tokio::select! {
                biased;
                _ = async {
                    if let Some(c) = cancel {
                        c.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => return None,
                _ = async {
                    if let Some(f) = close_notified.as_pin_mut() {
                        f.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => return None,
                _ = &mut sleep => return None,
                _ = entry.notify.notified() => {}
            }
        }
    }
}
