//! [`Conn`] session contexts (per-session Kernel owner ctxs, close and rekey) and per-host
//! answerer state (revoked/declined/replaced hosts, answerer slot acquisition).

use super::*;

impl Conn {
    pub(super) fn is_ready(&self) -> bool {
        self.handshake.get() == HandshakeState::Ready
    }

    pub(super) fn is_owner(&self) -> bool {
        self.principal.is_owner()
    }

    pub(super) fn is_viewer(&self) -> bool {
        self.principal.is_viewer()
    }

    pub(super) fn is_remote_transport(&self) -> bool {
        self.remote_transport
    }

    pub(super) fn is_answerer_on(&self, host: &Host) -> bool {
        host.answerer.is_holder(self.id)
    }

    pub(super) fn ctx_id_for_host(&self, host: &Host) -> Option<u64> {
        self.session_ctxs
            .borrow()
            .values()
            .find_map(|(w, cid)| w.upgrade().filter(|h| std::ptr::eq(Arc::as_ptr(h), host)).map(|_| *cid))
            .or_else(|| {
                self.anchor_ctx
                    .borrow()
                    .as_ref()
                    .and_then(|(w, cid)| w.upgrade().filter(|h| std::ptr::eq(Arc::as_ptr(h), host)).map(|_| *cid))
            })
    }

    pub(super) fn all_session_host_ctxs(&self) -> Vec<(String, Arc<Host>, u64)> {
        let mut out: Vec<(String, Arc<Host>, u64)> = self
            .session_ctxs
            .borrow()
            .iter()
            .filter_map(|(sid, (w, c))| w.upgrade().map(|h| (sid.clone(), h, *c)))
            .collect();
        if let Some((w, c)) = self.anchor_ctx.borrow().as_ref()
            && let Some(h) = w.upgrade()
        {
            out.push((String::new(), h, *c));
        }
        out
    }

    pub(super) fn all_host_ctxs(&self) -> Vec<(Arc<Host>, u64)> {
        self.all_session_host_ctxs().into_iter().map(|(_, h, c)| (h, c)).collect()
    }

    pub(super) fn baseline_host(&self, baseline_id: &str) -> Option<(Arc<Host>, u64)> {
        self.all_host_ctxs().into_iter().find(|(host, ctx_id)| host.kernel.owns_baseline(*ctx_id, baseline_id))
    }

    pub(super) fn drain_all_ctxs(&self) -> Vec<(SyncWeak<Host>, u64)> {
        let mut out: Vec<(SyncWeak<Host>, u64)> = self.session_ctxs.borrow_mut().drain().map(|(_, v)| v).collect();
        if let Some(entry) = self.anchor_ctx.borrow_mut().take() {
            out.push(entry);
        }
        out
    }

    pub(super) async fn ensure_session_ctx(
        self: &Rc<Self>,
        session_id: &str,
        host: &Arc<Host>,
    ) -> Result<u64, proto::RpcError> {
        let closed_err = || proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed");
        if self.closed.get() {
            return Err(closed_err());
        }
        let cached = if session_id.is_empty() {
            self.anchor_ctx.borrow().as_ref().cloned()
        } else {
            self.session_ctxs.borrow().get(session_id).cloned()
        };
        if let Some((weak, cid)) = cached
            && weak.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host))
        {
            return Ok(cid);
        }
        let ctx_id = host.kernel.open_owner("<root>", "root").map_err(|e| failure(e.into()))?;
        host.kernel.set_caller_access(ctx_id, services::caller_access(self, host));
        let fiber_uid = tree_hooks::connect_host(self, session_id, host, ctx_id).await;
        if self.closed.get() {
            tree_hooks::disconnect_host(host, ctx_id).await;
            let _ = host.kernel.dispose_ctx(ctx_id).await;
            return Err(closed_err());
        }
        let target_sid = if session_id.is_empty() {
            String::new()
        } else {
            host.kernel
                .event_log()
                .session_identity()
                .0
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| session_id.to_owned())
        };
        let existing = if target_sid.is_empty() {
            self.anchor_ctx
                .borrow()
                .as_ref()
                .and_then(|(w, cid)| w.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)).then_some(*cid))
        } else {
            self.session_ctxs
                .borrow()
                .values()
                .find_map(|(w, cid)| w.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)).then_some(*cid))
        };
        if let Some(existing_cid) = existing {
            tree_hooks::disconnect_host(host, ctx_id).await;
            let _ = host.kernel.dispose_ctx(ctx_id).await;
            return Ok(existing_cid);
        }
        stream_pump::attach_connection_listeners_on(self, &target_sid, host, ctx_id, fiber_uid);
        if self.caps.borrow().callbacks {
            host.kernel.set_callback_channel(ctx_id, Some(services::callback_channel(self, &target_sid)));
        }
        let owner = (Arc::downgrade(host), ctx_id);
        if target_sid.is_empty() {
            *self.anchor_ctx.borrow_mut() = Some(owner);
        } else {
            self.session_ctxs.borrow_mut().insert(target_sid, owner);
        }
        self.sub_wake.notify_one();
        Ok(ctx_id)
    }

    pub(super) fn on_session_closed(&self, session_id: &str) {
        let closed_host_key = self
            .session_ctxs
            .borrow_mut()
            .remove(session_id)
            .and_then(|(w, _)| w.upgrade())
            .map(|h| Arc::as_ptr(&h) as usize)
            .or_else(|| {
                self.subscriptions
                    .borrow()
                    .get(session_id)
                    .and_then(|s| s.host.upgrade())
                    .map(|h| Arc::as_ptr(&h) as usize)
            });
        self.explicit_sessions.borrow_mut().remove(session_id);
        self.suppressed_subscriptions.borrow_mut().remove(session_id);
        self.subscriptions.borrow_mut().remove(session_id);
        self.tracking_failures.borrow_mut().remove(session_id);
        if let Some(key) = closed_host_key {
            self.approvals_revoked_hosts.borrow_mut().remove(&key);
            self.ui_revoked_hosts.borrow_mut().remove(&key);
            self.ui_declined_hosts.borrow_mut().remove(&key);
            self.replaced_hosts.borrow_mut().remove(&key);
        }
        self.global_registrations.borrow_mut().on_session_closed(session_id);
        self.cancel_answerer_pending_for_session(session_id, "session closed");
        self.sub_wake.notify_one();
    }

    pub(super) fn live_session_for_host(&self, rt: &Rc<SessionRuntime>) -> Option<(Rc<SessionRuntime>, String)> {
        live_session_for_host(self, rt)
    }

    pub(super) fn remove_session_ctx_if_host(&self, session_id: &str, host: &Arc<Host>) {
        let matched = {
            let mut ctxs = self.session_ctxs.borrow_mut();
            let is_same =
                ctxs.get(session_id).is_some_and(|(weak, _)| weak.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)));
            if is_same {
                ctxs.remove(session_id);
            }
            is_same
        };
        if matched {
            self.cancel_answerer_pending_for_session(session_id, "session load failed");
        }
    }

    pub(super) fn rekey_session(&self, old_sid: &str, new_sid: &str, host: &Arc<Host>) {
        if old_sid == new_sid {
            return;
        }
        let mut matched_host = host.shell.is_attached(self.id);
        {
            let mut ctxs = self.session_ctxs.borrow_mut();
            if ctxs.get(old_sid).is_some_and(|(w, _)| w.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)))
                && let Some(entry) = ctxs.remove(old_sid)
            {
                ctxs.insert(new_sid.to_owned(), entry);
                matched_host = true;
            }
        }
        {
            let mut subs = self.subscriptions.borrow_mut();
            if subs.get(old_sid).is_some_and(|s| s.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)))
                && let Some(slot) = subs.remove(old_sid)
            {
                subs.insert(new_sid.to_owned(), slot);
                matched_host = true;
            }
        }
        if matched_host {
            self.cancel_answerer_pending_for_session(old_sid, "session changed");
        }
        let mut migrated = false;
        {
            let mut explicit = self.explicit_sessions.borrow_mut();
            if explicit.remove(old_sid) {
                explicit.insert(new_sid.to_owned());
                migrated = true;
            }
        }
        {
            let mut suppressed = self.suppressed_subscriptions.borrow_mut();
            if suppressed.remove(old_sid) {
                suppressed.insert(new_sid.to_owned());
                migrated = true;
            }
        }
        {
            let mut failures = self.tracking_failures.borrow_mut();
            if let Some(fail) = failures.remove(old_sid) {
                failures.insert(new_sid.to_owned(), fail);
                migrated = true;
            }
        }
        for rec in self.global_registrations.borrow_mut().by_id.values_mut() {
            if matches!(&rec.scope, ResolvedRegistrationScope::Session(sid) if sid == old_sid) {
                rec.scope = ResolvedRegistrationScope::Session(new_sid.to_owned());
                migrated = true;
            }
            if rec.active_session_instances.remove(old_sid) {
                rec.active_session_instances.insert(new_sid.to_owned());
                migrated = true;
            }
        }
        if matched_host || migrated {
            self.sub_wake.notify_one();
        }
    }

    pub(super) fn begin_answerer_activation(self: &Rc<Self>) -> AnswererActivationHold {
        self.answerer_activation_inflight.set(self.answerer_activation_inflight.get().saturating_add(1));
        AnswererActivationHold { conn: Rc::downgrade(self), armed: Cell::new(true) }
    }

    pub(super) fn approvals_revoked_on(&self, host_key: usize) -> bool {
        self.approvals_revoked_hosts.borrow().contains(&host_key)
    }

    pub(super) fn ui_revoked_on(&self, host_key: usize) -> bool {
        self.ui_revoked_hosts.borrow().contains(&host_key)
    }

    pub(super) fn ui_declined_on(&self, host_key: usize) -> bool {
        self.ui_declined_hosts.borrow().contains(&host_key)
    }

    pub(super) fn replaced_on(&self, host_key: usize) -> bool {
        self.replaced_hosts.borrow().contains(&host_key)
    }

    pub(super) fn mark_approvals_revoked(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.approvals_revoked_hosts.borrow_mut().insert(key);
    }

    pub(super) fn clear_approvals_revoked(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.approvals_revoked_hosts.borrow_mut().remove(&key);
    }

    pub(super) fn mark_ui_revoked(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.ui_revoked_hosts.borrow_mut().insert(key);
    }

    pub(super) fn clear_ui_revoked(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.ui_revoked_hosts.borrow_mut().remove(&key);
    }

    pub(super) fn mark_ui_declined(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.ui_declined_hosts.borrow_mut().insert(key);
    }

    pub(super) fn clear_ui_declined(&self, host: &Host) {
        let key = std::ptr::from_ref(host) as usize;
        self.ui_declined_hosts.borrow_mut().remove(&key);
    }

    pub(super) fn acquire_answerer(self: &Rc<Self>, host: &Arc<Host>, session_id: &str) {
        let host_key = Arc::as_ptr(host) as usize;
        self.replaced_hosts.borrow_mut().remove(&host_key);
        let sid_for_revoke = session_id.to_owned();
        let weak = Rc::downgrade(self);
        let weak_host = Arc::downgrade(host);
        host.answerer.acquire(
            host.lua(),
            self.id,
            Box::new(move |reason| {
                if let Some(c) = weak.upgrade() {
                    let mut was_shell_responder = false;
                    let host_replacing = weak_host.upgrade().is_some_and(|h| {
                        was_shell_responder = h.shell.is_responder(c.id);
                        h.shell.clear_responder(c.id);
                        h.answerer.is_replacing()
                    });
                    let rpc_replacing =
                        host_replacing.then(|| c.rpc.rpc_replacing_hosts.borrow().get(&host_key).copied()).flatten();
                    if let Some((next_approvals, next_ui)) = rpc_replacing {
                        c.replaced_hosts.borrow_mut().insert(host_key);
                        if !next_approvals {
                            c.approvals_revoked_hosts.borrow_mut().insert(host_key);
                        }
                        if !next_ui {
                            c.ui_revoked_hosts.borrow_mut().insert(host_key);
                        }
                    } else if !c.transport_dropped.get() {
                        c.approvals_revoked_hosts.borrow_mut().insert(host_key);
                        c.ui_revoked_hosts.borrow_mut().insert(host_key);
                    }
                    let sid = weak_host
                        .upgrade()
                        .and_then(|h| h.kernel.event_log().session_identity().0)
                        .filter(|sid| !sid.is_empty())
                        .unwrap_or_else(|| sid_for_revoke.clone());
                    if was_shell_responder && !c.closed.get() && !c.transport_dropped.get() && !sid.is_empty() {
                        c.notify(
                            methods::UI_RESPONDER_CHANGED,
                            serde_json::to_value(proto::UiResponderChangedParams {
                                session_id: sid.clone(),
                                responder: false,
                            })
                            .unwrap_or(J::Null),
                        );
                    }
                    c.cancel_answerer_pending_for_session(&sid, reason);
                }
            }),
        );
    }
}
