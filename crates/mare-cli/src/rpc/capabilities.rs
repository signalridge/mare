//! Client capability application: answerer lease install/release on each session host, the
//! connection-wide capability transition, and injection of global registrations into sessions.

use super::*;

fn release_answerer_leases(
    conn: &Conn,
    host: &Host,
    release_ui: bool,
    release_approvals: bool,
    release_elicitation: bool,
    release_slot: bool,
) {
    if release_ui {
        conn.mark_ui_revoked(host);
        host.answerer.restore_ui(host.lua(), conn.id);
    }
    if release_approvals {
        conn.mark_approvals_revoked(host);
        for release in host.answerer.take_approval_voters(conn.id) {
            if let Err(e) = release.call::<()>(()) {
                tracing::warn!("approval voter release: {e}");
            }
        }
    }
    if release_elicitation
        && let Some(release) = host.answerer.take_elicitation_release(conn.id)
        && let Err(e) = release.call::<()>(())
    {
        tracing::warn!("elicitation listener release: {e}");
    }
    if release_slot {
        host.answerer.release(host.lua(), conn.id, "answerer capabilities withdrawn");
    }
}

/// Atomically (zero `.await` points) acquire the single-answerer lease on `host` when any answerer
/// capability (`ui`, `approvals`, `elicitation`) is enabled and synchronously bind UI forwarding,
/// approval voters (`ApprovalRelay`), and MCP elicitation together so concurrent attaches never
/// leave an answerer without voters or UI hooks.
#[allow(clippy::too_many_arguments)]
pub(super) fn install_answerer_leases_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    ctx_id: u64,
    approval_relay: Option<&Rc<ApprovalRelay>>,
    ui: bool,
    approvals: bool,
    elicitation: bool,
) -> Result<(), proto::RpcError> {
    let wants_answerer = ui || approvals || elicitation;
    if wants_answerer {
        struct RpcReplacingGuard<'a> {
            rpc: &'a RpcRuntime,
            host_key: usize,
        }
        impl Drop for RpcReplacingGuard<'_> {
            fn drop(&mut self) {
                self.rpc.rpc_replacing_hosts.borrow_mut().remove(&self.host_key);
            }
        }
        let host_key = Arc::as_ptr(host) as usize;
        conn.rpc.rpc_replacing_hosts.borrow_mut().insert(host_key, (approvals, ui));
        let _replacing_guard = RpcReplacingGuard { rpc: &conn.rpc, host_key };
        conn.acquire_answerer(host, session_id);
        drop(_replacing_guard);
        if ui {
            conn.clear_ui_revoked(host);
            forward_ui::forward_ui_on(conn, session_id, host, ctx_id).map_err(|e| failure(e.into()))?;
        } else {
            conn.mark_ui_revoked(host);
            host.answerer.restore_ui(host.lua(), conn.id);
        }
        if approvals {
            conn.clear_approvals_revoked(host);
        } else {
            conn.mark_approvals_revoked(host);
        }
        forward_approvals::set_approvals_on(conn, session_id, host, approval_relay, approvals)
            .map_err(|e| failure(e.into()))?;
        if !approvals {
            conn.rpc.release_unclaimed_relay_if_needed(host);
        }
        mcp::set_elicitation_on(conn, session_id, host, ctx_id, elicitation).map_err(|e| failure(e.into()))?;
    } else {
        conn.mark_ui_revoked(host);
        conn.mark_approvals_revoked(host);
        host.answerer.restore_ui(host.lua(), conn.id);
        forward_approvals::set_approvals_on(conn, session_id, host, None, false).map_err(|e| failure(e.into()))?;
        mcp::set_elicitation_on(conn, session_id, host, ctx_id, false).map_err(|e| failure(e.into()))?;
        host.answerer.release(host.lua(), conn.id, "answerer capabilities withdrawn");
        conn.rpc.release_unclaimed_relay_if_needed(host);
    }
    Ok(())
}

pub(super) async fn apply_capabilities_on_session(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    caps: &proto::ClientCapabilities,
) -> Result<(), proto::RpcError> {
    let ctx_id = conn.ensure_session_ctx(session_id, host).await?;
    forward_ui::install_shell_mirror_on(&conn.rpc, session_id, host).map_err(|e| failure(e.into()))?;
    // Never displace an existing live answerer holder across unrelated active sessions in
    // multi-session mode, or an attached UI responder in single-host mode (`ui.attach` handles
    // explicit UI handover); unattached passive fallback slots on single-host RPC may still rotate.
    let should_preserve_holder = |h: &Arc<Host>| {
        h.answerer.holder().is_some_and(|holder_id| {
            holder_id != conn.id && (conn.rpc.attached_host.is_none() || h.shell.is_responder(holder_id))
        })
    };
    if !should_preserve_holder(host) {
        let can_answer = access::authorize(conn, host, access::Op::Answerer).is_allowed();
        let ui = (caps.ui || host.shell.is_responder(conn.id)) && can_answer;
        let approvals = caps.approvals && can_answer;
        let elicitation = caps.elicitation && can_answer;
        let approval_relay = if approvals {
            let relay = conn.rpc.ensure_approval_relay(host).await?;
            if conn.closed.get() {
                if relay.releases.borrow().is_empty() && !relay.has_target() && relay.active_approvals.get() == 0 {
                    relay.release_now(&conn.rpc);
                }
                return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
            }
            Some(relay)
        } else {
            None
        };
        if conn.closed.get() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        if !should_preserve_holder(host) {
            install_answerer_leases_on(
                conn,
                session_id,
                host,
                ctx_id,
                approval_relay.as_ref(),
                ui,
                approvals,
                elicitation,
            )?;
        } else if let Some(relay) = approval_relay
            && relay.releases.borrow().is_empty()
            && !relay.has_target()
            && relay.active_approvals.get() == 0
        {
            relay.release_now(&conn.rpc);
        }
    }
    host.kernel.set_callback_channel(ctx_id, caps.callbacks.then(|| services::callback_channel(conn, session_id)));
    Ok(())
}

/// Apply `desired` capabilities across the connection under `conn.cap_gate` (already held by caller).
/// Immediately enforces `old ∩ new` before awaiting, bumps `cap_revision` on changes, keeps policy
/// voters active (failing closed to deny when callbacks are withdrawn), and rolls back strictly to
/// `old ∩ new` on any failure or disconnect — never re-enabling withdrawn capabilities.
pub(super) async fn apply_connection_capabilities(
    conn: &Rc<Conn>,
    mut desired: proto::ClientCapabilities,
) -> Result<proto::ClientCapabilities, proto::RpcError> {
    let is_owner = conn.is_owner();
    let anchor = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
    let can_answer = access::authorize(conn, &anchor, access::Op::Answerer).is_allowed();
    if conn.is_viewer() {
        desired.callbacks = false;
    }
    desired.ui &= can_answer;
    desired.approvals &= can_answer;
    desired.elicitation &= can_answer;

    let old_caps = conn.caps.borrow().clone();
    let safe_caps = proto::ClientCapabilities {
        callbacks: old_caps.callbacks && desired.callbacks,
        ui: old_caps.ui && desired.ui,
        approvals: old_caps.approvals && desired.approvals,
        elicitation: old_caps.elicitation && desired.elicitation,
    };
    if desired != old_caps {
        conn.cap_revision.set(conn.cap_revision.get().wrapping_add(1));
    }

    // Withdraw before any await so in-flight callbacks/approvals/UI/elicitation fail closed immediately.
    *conn.caps.borrow_mut() = safe_caps.clone();
    let withdraw_ui = old_caps.ui && !desired.ui;
    let withdraw_approvals = old_caps.approvals && !desired.approvals;
    let withdraw_elicitation = old_caps.elicitation && !desired.elicitation;
    let withdraw_callbacks = old_caps.callbacks && !desired.callbacks;

    if withdraw_ui {
        conn.mark_ui_revoked(&anchor);
        for rt in conn.rpc.active_sessions() {
            conn.mark_ui_revoked(&rt.host);
        }
        for (h, _) in conn.all_host_ctxs() {
            conn.mark_ui_revoked(&h);
        }
        for m in UI_PROMPT_METHODS {
            conn.cancel_pending(Some(m), "ui capability withdrawn");
        }
    }
    if withdraw_approvals {
        conn.mark_approvals_revoked(&anchor);
        for rt in conn.rpc.active_sessions() {
            conn.mark_approvals_revoked(&rt.host);
        }
        for (h, _) in conn.all_host_ctxs() {
            conn.mark_approvals_revoked(&h);
        }
        conn.cancel_pending(Some(methods::APPROVAL_REQUEST), "approvals capability withdrawn");
    }
    if withdraw_elicitation {
        conn.cancel_pending(Some(methods::MCP_ELICITATION), "elicitation capability withdrawn");
    }
    let withdraw_reg_permit = if withdraw_callbacks { conn.reg_gate.acquire().await.ok() } else { None };
    let withdrawn_callback_ids = if withdraw_callbacks {
        conn.cancel_pending_with(
            Some(methods::CALLBACK_CALL),
            proto::RpcError::coded("unsupported", "this connection no longer answers callback.call"),
        );
        tokio::task::yield_now().await;
        conn.global_registrations.borrow_mut().take_withdrawn_callback_ids()
    } else {
        Vec::new()
    };

    let mut ctx_hosts: Vec<(Arc<Host>, u64)> = conn.all_host_ctxs();
    for rt in conn.rpc.active_sessions() {
        if !ctx_hosts.iter().any(|(h, _)| Arc::ptr_eq(h, &rt.host))
            && let Some(cid) = conn.ctx_id_for_host(&rt.host)
        {
            ctx_hosts.push((rt.host.clone(), cid));
        }
    }
    if withdraw_ui || !can_answer {
        for (h, _) in &ctx_hosts {
            h.shell.clear_responder(conn.id);
        }
    }
    for (h, cid) in &ctx_hosts {
        let keep_attached_ui = !withdraw_ui && can_answer && h.shell.is_responder(conn.id);
        let release_slot = !desired.ui && !desired.approvals && !desired.elicitation && !keep_attached_ui;
        release_answerer_leases(conn, h, withdraw_ui, withdraw_approvals, withdraw_elicitation, release_slot);
        if withdraw_callbacks {
            h.kernel.set_callback_channel(*cid, None);
            for id in h.kernel.owner_registrations_matching(*cid, "service:") {
                let _ = h.kernel.release_registration(*cid, &id).await;
            }
            for id in &withdrawn_callback_ids {
                let _ = h.kernel.release_registration(*cid, id).await;
            }
        }
    }
    drop(withdraw_reg_permit);

    let mut applied: Vec<(String, Arc<Host>)> = Vec::new();
    let install_result: Result<(), proto::RpcError> = async {
        if is_owner {
            let sessions = conn.rpc.active_sessions();
            if sessions.is_empty() {
                let anchor = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
                applied.push((String::new(), anchor.clone()));
                apply_capabilities_on_session(conn, "", &anchor, &desired).await?;
            } else {
                for rt in sessions {
                    if conn.closed.get() {
                        return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
                    }
                    applied.push((rt.session_id.clone(), rt.host.clone()));
                    apply_capabilities_on_session(conn, &rt.session_id, &rt.host, &desired).await?;
                }
            }
        } else {
            for (sid, h, cid) in conn.all_session_host_ctxs() {
                if conn.closed.get() {
                    return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
                }
                h.kernel.set_callback_channel(cid, desired.callbacks.then(|| services::callback_channel(conn, &sid)));
            }
        }
        if conn.closed.get() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        Ok(())
    }
    .await;

    if let Err(err) = install_result {
        if safe_caps != old_caps || desired != safe_caps {
            conn.cap_revision.set(conn.cap_revision.get().wrapping_add(1));
        }
        if conn.closed.get() {
            *conn.caps.borrow_mut() = Default::default();
            if is_owner {
                for (sid, h) in applied {
                    h.shell.clear_responder(conn.id);
                    release_answerer_leases(conn, &h, true, true, true, true);
                    conn.cancel_answerer_pending_for_session(&sid, "connection closed");
                }
            }
            return Err(err);
        }
        *conn.caps.borrow_mut() = safe_caps.clone();
        if is_owner {
            for (sid, h) in applied {
                let _ = apply_capabilities_on_session(conn, &sid, &h, &safe_caps).await;
            }
        } else {
            for (sid, h, cid) in conn.all_session_host_ctxs() {
                h.kernel.set_callback_channel(cid, safe_caps.callbacks.then(|| services::callback_channel(conn, &sid)));
            }
        }
        return Err(err);
    }

    *conn.caps.borrow_mut() = desired.clone();
    Ok(desired)
}

pub(super) fn queue_ui_ready_for_conn(conn: &Conn, host: &Arc<Host>, activations: &mut Vec<PendingActivation>) {
    if !forward_ui::ui_unavailable(conn, host) {
        activations.push(PendingActivation::UiReady(host.clone()));
    }
}

pub(super) fn queue_ui_ready_active(conn: &Conn, activations: &mut Vec<PendingActivation>) {
    let sessions = conn.rpc.active_sessions();
    if sessions.is_empty() {
        let host = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
        queue_ui_ready_for_conn(conn, &host, activations);
    } else {
        for rt in sessions {
            queue_ui_ready_for_conn(conn, &rt.host, activations);
        }
    }
}

pub(super) async fn inject_one_global_registration(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    session_id: &str,
    id: &str,
    kind: &GlobalRegistrationKind,
) -> bool {
    let outcome = match kind {
        GlobalRegistrationKind::Contract { service, method, validated_arguments, callback_names, .. } => {
            services::inject_global_contract_on(
                conn,
                rt,
                session_id,
                id,
                service,
                method,
                validated_arguments,
                callback_names,
            )
            .await
        }
        GlobalRegistrationKind::Service { definition } => {
            services::inject_global_service_on(conn, rt, session_id, id, definition).await
        }
    };
    match outcome {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("rpc global registration `{id}` inject into {session_id}: {err}");
            let plugin_label = match kind {
                GlobalRegistrationKind::Contract { service, .. } => service.as_str(),
                GlobalRegistrationKind::Service { definition } => definition.name.as_str(),
            };
            rt.host.kernel.notify_error(
                plugin_label,
                &format!("global registration `{id}` inject into {session_id}"),
                &err,
            );
            false
        }
    }
}

pub(super) fn prune_session_ctx_for_host(conn: &Conn, host: &Arc<Host>) -> Option<(Arc<Host>, u64)> {
    let mut removed = None;
    conn.session_ctxs.borrow_mut().retain(|_, (w, cid)| {
        if removed.is_none()
            && let Some(h) = w.upgrade()
            && Arc::ptr_eq(&h, host)
        {
            removed = Some((h, *cid));
            return false;
        }
        true
    });
    removed
}

pub(super) fn live_session_for_host(conn: &Conn, rt: &Rc<SessionRuntime>) -> Option<(Rc<SessionRuntime>, String)> {
    if rt.cancel.is_cancelled() {
        return None;
    }
    let live_rt = conn.rpc.active_sessions().into_iter().find(|cur| Arc::ptr_eq(&cur.host, &rt.host))?;
    if live_rt.cancel.is_cancelled() {
        return None;
    }
    let live_sid = conn
        .session_ctxs
        .borrow()
        .iter()
        .find_map(|(sid, (w, _))| w.upgrade().is_some_and(|h| Arc::ptr_eq(&h, &rt.host)).then(|| sid.clone()))
        .or_else(|| rt.host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty()))
        .unwrap_or_else(|| live_rt.session_id.clone());
    Some((live_rt, live_sid))
}

pub(super) fn live_sid_for_host(conn: &Conn, host: &Arc<Host>) -> Option<String> {
    let cur_rt = conn.rpc.active_sessions().into_iter().find(|cur| Arc::ptr_eq(&cur.host, host))?;
    live_session_for_host(conn, &cur_rt).map(|(_, sid)| sid)
}

pub(super) async fn inject_global_registrations_on(conn: &Rc<Conn>, rt: &Rc<SessionRuntime>) {
    let Some((live_rt, _)) = live_session_for_host(conn, rt) else {
        return;
    };
    if !access::authorize(conn, &live_rt.host, access::Op::GlobalRegistrations).is_allowed() {
        return;
    }
    let Ok(_reg_permit) = conn.reg_gate.acquire().await else {
        return;
    };
    if !conn.is_ready() || conn.closed.get() {
        return;
    }
    if live_session_for_host(conn, rt).is_none() {
        return;
    }
    let entries = conn.global_registrations.borrow().all_scoped_entries();
    if entries.is_empty() {
        return;
    }
    for (id, record) in entries {
        if !conn.is_ready() || conn.closed.get() {
            return;
        }
        let Some((cur_rt, cur_sid)) = live_session_for_host(conn, rt) else {
            return;
        };
        if !conn
            .global_registrations
            .borrow()
            .by_id
            .get(&id)
            .is_some_and(|r| r.confirmed && !r.active_session_instances.contains(&cur_sid))
        {
            continue;
        }
        if inject_one_global_registration(conn, &cur_rt, &cur_sid, &id, &record.kind).await {
            if conn.closed.get() {
                return;
            }
            if let Some((_, post_sid)) = live_session_for_host(conn, rt) {
                if let Some(rec) = conn.global_registrations.borrow_mut().by_id.get_mut(&id) {
                    rec.active_session_instances.insert(post_sid);
                }
            } else {
                if let Some((h, cid)) = prune_session_ctx_for_host(conn, &cur_rt.host) {
                    h.kernel.release_or_queue_registration(cid, &id).await;
                }
                return;
            }
        }
    }
}
