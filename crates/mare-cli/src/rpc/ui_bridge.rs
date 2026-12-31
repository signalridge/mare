//! External UI attachment, component takeover, and editor state sync.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mare_host::SessionRuntime;
use mare_protocol::{self as proto, methods};
use mlua::{LuaSerdeExt, Value};
use serde_json::{Value as J, json};

use super::*;

fn invalid(e: String) -> proto::RpcError {
    proto::RpcError::core(proto::ErrorCode::InvalidArguments, e)
}

fn denied(msg: &str) -> proto::RpcError {
    proto::RpcError::coded("denied", msg)
}

#[cfg(test)]
pub(super) fn denied_for_test(msg: &str) -> proto::RpcError {
    denied(msg)
}

async fn apply_viewport(host: &Arc<Host>, v: &proto::UiViewport) {
    let mut changed = false;
    if let Some(w) = v.width
        && host.ui.width.swap(w, Ordering::Relaxed) != w
    {
        changed = true;
    }
    if let Some(h) = v.height
        && host.ui.height.swap(h, Ordering::Relaxed) != h
    {
        changed = true;
    }
    if changed {
        host.kernel.emit_json("ui/resize", json!({})).await;
    }
}

fn validate_image_marker(marker: &str) -> Result<(), proto::RpcError> {
    let trimmed = marker.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(invalid("invalid editor image marker".into()));
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("file://")
        || (trimmed.len() >= 3 && trimmed.as_bytes()[1] == b':' && matches!(trimmed.as_bytes()[2], b'/' | b'\\'))
    {
        return Err(invalid("editor image markers cannot carry local filesystem paths".into()));
    }
    Ok(())
}

pub(super) fn validate_editor_attachments(
    markers: Option<&[String]>,
    attachments: Option<&[proto::UiEditorAttachment]>,
) -> Result<(), proto::RpcError> {
    if let Some(list) = markers {
        if list.len() > 64 {
            return Err(invalid("too many editor image markers (max 64)".into()));
        }
        for m in list {
            validate_image_marker(m)?;
        }
    }
    if let Some(list) = attachments {
        if list.len() > 64 {
            return Err(invalid("too many editor attachments (max 64)".into()));
        }
        for a in list {
            validate_image_marker(&a.attachment_id)?;
            if let Some(label) = &a.label {
                validate_image_marker(label)?;
            }
        }
    }
    Ok(())
}

async fn release_ui_detach_registrations_for(conn: &Conn, session_id: &str, host: &Host) {
    let reg_ids = conn.global_registrations.borrow_mut().take_ui_detach_ids(session_id);
    if reg_ids.is_empty() {
        return;
    }
    let Some(ctx_id) = conn.session_ctxs.borrow().get(session_id).map(|(_, cid)| *cid) else {
        return;
    };
    for reg_id in reg_ids {
        let _ = host.kernel.release_registration(ctx_id, &reg_id).await;
    }
}

fn release_ui_responder_for_session(conn: &Conn, session_id: &str, host: &Host, reason: &str) {
    conn.mark_ui_revoked(host);
    host.shell.clear_responder(conn.id);
    if !conn.is_answerer_on(host) {
        return;
    }
    conn.cancel_ui_pending_for_session(session_id, reason);
    let caps = conn.caps.borrow().clone();
    if !caps.approvals && !caps.elicitation {
        host.answerer.release(host.lua(), conn.id, reason);
    } else {
        host.answerer.restore_ui(host.lua(), conn.id);
    }
}

pub(super) async fn detach_shell_and_restore_viewport(
    rpc: &RpcRuntime,
    conn_id: mare_host::ConnId,
    rt: &SessionRuntime,
) {
    let (removed, editor_changed) = rt.host.shell.detach(conn_id, Some(&rt.session_id));
    rt.host.ui.set_shell_viewers(!rt.host.shell.attached_conns().is_empty());
    if let Some(ed) = editor_changed {
        rpc.broadcast_editor_state(&rt.session_id, &rt.host, &ed);
    }
    if removed.as_ref().and_then(|att| att.viewport.as_ref()).is_some()
        && rt.host.mode != mare_plugin::Mode::Tui
        && let Some(vp) = rt.host.shell.active_viewport()
    {
        apply_viewport(&rt.host, &vp).await;
    }
    if removed.is_some() {
        rpc.notify_viewers_changed();
    }
}

async fn detach_from_runtime(conn: &Rc<Conn>, rt: &Rc<SessionRuntime>) {
    detach_shell_and_restore_viewport(&conn.rpc, conn.id, rt).await;
    release_ui_responder_for_session(conn, &rt.session_id, &rt.host, "ui detached");
    release_ui_detach_registrations_for(conn, &rt.session_id, &rt.host).await;
}

pub(super) async fn cleanup_conn(conn: &Rc<Conn>) {
    for rt in conn.rpc.active_sessions() {
        detach_from_runtime(conn, &rt).await;
    }
    conn.global_registrations.borrow_mut().clear_ui_detach_ids();
}

pub(super) fn is_live_ui_responder(conn: &Conn, host: &Host) -> bool {
    let host_key = std::ptr::from_ref(host) as usize;
    host.shell.is_responder(conn.id)
        && conn.is_answerer_on(host)
        && !conn.ui_revoked_on(host_key)
        && host.answerer.has_saved_ui(conn.id)
        && access::authorize(conn, host, access::Op::Answerer).is_allowed()
}

pub(super) async fn handle_ui_attach(
    conn: &Rc<Conn>,
    p: &Option<J>,
    activations: &mut Vec<super::PendingActivation>,
) -> Result<J, proto::RpcError> {
    let ap: proto::UiAttachParams = params_req(p).map_err(invalid)?;
    let (rt, identity) = resolve_session_target(conn, &ap.session_id, None).await?;
    if !access::authorize(conn, &rt.host, access::Op::Protocol(methods::UI_ATTACH)).is_allowed() {
        return Err(denied("not authorized to attach UI to this session"));
    }
    let takeover_vec = mare_protocol::validate_takeovers(&ap.takeover).map_err(invalid)?;
    if let Some(ref vp) = ap.viewport {
        vp.validate().map_err(|m| invalid(m.into()))?;
    }

    forward_ui::install_shell_mirror_on(&conn.rpc, &rt.session_id, &rt.host).map_err(|e| failure(e.into()))?;

    // identity/lease: claiming the UI responder lease requires owner authority
    let was_responder = rt.host.shell.is_responder(conn.id);
    let answerer = access::authorize(conn, &rt.host, access::Op::Answerer);
    let can_answer = answerer.is_allowed();
    let wants_responder = ap.responder.unwrap_or_else(|| can_answer && (conn.caps.borrow().ui || was_responder));
    if wants_responder {
        answerer.into_error("ui responder")?;
    }

    if wants_responder {
        conn.clear_ui_declined(&rt.host);
    } else if ap.responder == Some(false) {
        conn.mark_ui_declined(&rt.host);
    }
    let mut responder_reply_hold = None;
    if wants_responder {
        let _permit = conn
            .cap_gate
            .acquire()
            .await
            .map_err(|_| proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"))?;
        if conn.closed.get() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
        if conn.closed.get() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        let cur_answerer = access::authorize(conn, &rt.host, access::Op::Answerer);
        if !cur_answerer.is_allowed() {
            return cur_answerer.into_error("ui responder").map(|_| J::Null);
        }
        let caps_snapshot = conn.caps.borrow().clone();
        let approval_relay = if caps_snapshot.approvals {
            let relay = conn.rpc.ensure_approval_relay(&rt.host).await?;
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
        let hold = conn.begin_answerer_activation();
        super::install_answerer_leases_on(
            conn,
            &rt.session_id,
            &rt.host,
            ctx_id,
            approval_relay.as_ref(),
            true,
            caps_snapshot.approvals,
            caps_snapshot.elicitation,
        )?;
        responder_reply_hold = Some(hold);
    } else if ap.responder == Some(false) || was_responder {
        let _permit = conn
            .cap_gate
            .acquire()
            .await
            .map_err(|_| proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"))?;
        if conn.closed.get() {
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        if !can_answer {
            conn.mark_ui_revoked(&rt.host);
            conn.mark_approvals_revoked(&rt.host);
            rt.host.shell.clear_responder(conn.id);
            conn.cancel_ui_pending_for_session(&rt.session_id, "answerer authority revoked");
            rt.host.answerer.release(rt.host.lua(), conn.id, "answerer authority revoked");
        } else {
            release_ui_responder_for_session(conn, &rt.session_id, &rt.host, "ui responder released");
        }
    }

    let att = mare_host::UiAttachment {
        conn_id: conn.id,
        responder: wants_responder,
        takeover: takeover_vec.into_iter().collect(),
        viewport: ap.viewport.clone(),
    };
    if rt.host.mode == mare_plugin::Mode::Tui
        && let Some(snap) = rt.host.ui.editor_bridge_snapshot()
    {
        let cursor = mare_shared::ui::cursor_byte_offset(&snap.text, snap.cursor);
        let markers = snap.image_markers.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        rt.host.shell.sync_editor_state(Some(&rt.session_id), snap.text, cursor, snap.shell_mode, markers);
    }
    let (accepted_takeover, snapshot) = rt.host.shell.attach(att, Some(&rt.session_id));
    rt.host.ui.set_shell_viewers(!rt.host.shell.attached_conns().is_empty());
    conn.rpc.notify_viewers_changed();
    let snapshot = if rt.host.mode == mare_plugin::Mode::Tui {
        // Never mutate the TUI host's terminal size or emit `ui/resize` from a remote viewport.
        snapshot
    } else if let Some(ref vp) = ap.viewport {
        apply_viewport(&rt.host, vp).await;
        if conn.closed.get() {
            detach_from_runtime(conn, &rt).await;
            return Err(proto::RpcError::core(proto::ErrorCode::InvalidRequest, "connection closed"));
        }
        let cur_identity = super::SessionIdentity::current(&rt.host).await;
        if cur_identity.as_ref().is_none_or(|cur| cur.id != identity.id || cur.session_epoch != identity.session_epoch)
        {
            detach_from_runtime(conn, &rt).await;
            return Err(proto::RpcError::coded("stale_session", "the session changed while attaching UI viewport"));
        }
        match rt.host.shell.snapshot_if_attached(conn.id, Some(&rt.session_id)) {
            Some(snap) => snap,
            None => {
                return Err(proto::RpcError::coded("cancelled", "UI client detached while applying viewport"));
            }
        }
    } else {
        snapshot
    };

    let responder = wants_responder && is_live_ui_responder(conn, &rt.host);

    if responder {
        super::queue_ui_ready_for_conn(conn, &rt.host, activations);
        activations.push(super::PendingActivation::ResumeAnswerer(responder_reply_hold));
        activations
            .push(super::PendingActivation::UiAttach { host: rt.host.clone(), session_id: rt.session_id.clone() });
    } else {
        drop(responder_reply_hold);
    }

    Ok(serde_json::to_value(proto::UiAttachResult {
        session_id: rt.session_id.clone(),
        session_epoch: identity.session_epoch,
        responder,
        takeover: accepted_takeover,
        snapshot,
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_ui_detach(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let dp: proto::UiDetachParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, &dp.session_id, None).await?;
    if !access::authorize(conn, &rt.host, access::Op::Protocol(methods::UI_DETACH)).is_allowed() {
        return Err(denied("not authorized to detach UI"));
    }
    detach_from_runtime(conn, &rt).await;
    conn.mark_ui_declined(&rt.host);
    conn.explicit_sessions.borrow_mut().remove(&rt.session_id);
    if !conn.default_subscribe_all.get() {
        let mut removed = false;
        {
            let mut subs = conn.subscriptions.borrow_mut();
            subs.retain(|k, slot| {
                let drop_slot = k == &rt.session_id || slot.host.upgrade().is_some_and(|h| Arc::ptr_eq(&h, &rt.host));
                if drop_slot {
                    removed = true;
                }
                !drop_slot
            });
        }
        if removed {
            rt.host.kernel.taps_changed();
            conn.sub_wake.notify_one();
        }
    }
    conn.rpc.promote_fallback_answerer(&rt.host, &rt.session_id, Some(conn.id), false).await;
    Ok(serde_json::to_value(proto::UiDetachResult { session_id: rt.session_id.clone() }).unwrap_or(J::Null))
}

pub(super) async fn handle_ui_close_overlay(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let cp: proto::UiCloseOverlayParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, &cp.session_id, None).await?;
    let d = access::authorize(conn, &rt.host, access::Op::Protocol(methods::UI_CLOSE_OVERLAY));
    access::audit_remote_protocol(conn, &rt.host, methods::UI_CLOSE_OVERLAY, d);
    d.into_protocol_error(methods::UI_CLOSE_OVERLAY)?;
    access::authorize(conn, &rt.host, access::Op::Answerer).into_error("ui responder")?;
    if !rt.host.shell.is_responder(conn.id) {
        return Err(denied("ui.close_overlay requires active UI responder"));
    }
    if let Some(closed) =
        rt.host.shell.close_overlay(Some(&rt.session_id), cp.title.as_deref(), cp.opening_id.as_deref())
    {
        let payload = serde_json::to_value(&closed).unwrap_or(J::Null);
        conn.rpc.broadcast_component(&rt.session_id, &rt.host, Some(methods::UI_OVERLAY), "overlay", payload);
        return Ok(serde_json::to_value(proto::UiCloseOverlayResult {
            session_id: rt.session_id.clone(),
            closed: true,
            title: Some(closed.title),
            opening_id: closed.opening_id,
        })
        .unwrap_or(J::Null));
    }
    Ok(serde_json::to_value(proto::UiCloseOverlayResult {
        session_id: rt.session_id.clone(),
        closed: false,
        title: None,
        opening_id: None,
    })
    .unwrap_or(J::Null))
}

fn coded_result(code: &str, message: impl Into<String>) -> J {
    json!({ "error": { "code": code, "message": message.into() } })
}

#[derive(serde::Deserialize)]
struct ContractAttachmentInput {
    attachment_id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

fn contract_atts_to_proto(raw: Option<J>) -> Result<Option<Vec<proto::UiEditorAttachment>>, String> {
    let Some(val) = raw else { return Ok(None) };
    if val.is_null() {
        return Ok(None);
    }
    let parsed: Vec<ContractAttachmentInput> = serde_json::from_value(val).map_err(|e| e.to_string())?;
    Ok(Some(
        parsed
            .into_iter()
            .map(|a| proto::UiEditorAttachment {
                attachment_id: a.attachment_id,
                label: a.label,
                mime_type: a.mime_type,
                width: a.width,
                height: a.height,
            })
            .collect(),
    ))
}

pub(super) fn rpc_update_editor(rpc: &RpcRuntime, host: &Host, session_id: &str, text: String, opts: J) -> J {
    let obj = opts.as_object();
    let offset = obj.and_then(|o| o.get("offset")).and_then(J::as_u64).map(|n| n as usize);
    let shell_mode = obj.and_then(|o| o.get("shell_mode")).and_then(J::as_bool);
    let image_markers: Option<Vec<String>> =
        obj.and_then(|o| o.get("image_markers")).and_then(|v| serde_json::from_value(v.clone()).ok());
    let attachments = match contract_atts_to_proto(obj.and_then(|o| o.get("attachments")).cloned()) {
        Ok(a) => a,
        Err(e) => return coded_result("invalid_arguments", e),
    };
    if let Err(err) = validate_editor_attachments(image_markers.as_deref(), attachments.as_deref()) {
        return coded_result("invalid_arguments", err.message());
    }
    let next =
        match host.shell.update_editor_input(Some(session_id), text, offset, shell_mode, image_markers, attachments) {
            Ok(st) => st,
            Err(msg) => return coded_result("busy", msg),
        };
    rpc.broadcast_editor_state(session_id, host, &next);
    json!({
        "value": {
            "text": next.text,
            "offset": next.cursor,
            "shell_mode": next.shell_mode,
            "image_markers": next.image_markers,
            "attachments": next.attachments,
            "external_editor_running": next.external_editor_running,
            "revision": next.revision,
        }
    })
}

fn restore_cleared_draft_if_unchanged(
    rpc: &RpcRuntime,
    host: &Host,
    session_id: &str,
    cleared_draft: Option<(String, Vec<String>, Vec<proto::UiEditorAttachment>, u64)>,
) {
    if let Some((saved_text, saved_markers, saved_atts, cleared_rev)) = cleared_draft
        && let Some(restored) =
            host.shell.restore_editor_if_revision(Some(session_id), cleared_rev, saved_text, saved_markers, saved_atts)
    {
        rpc.broadcast_editor_state(session_id, host, &restored);
    }
}

async fn editor_content_parts(
    conn: &Conn,
    host: &Host,
    text: &str,
    attachments: &[proto::Attachment],
) -> Result<J, proto::RpcError> {
    let mut parts = Vec::with_capacity(attachments.len() + 1);
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for a in attachments {
        let media_kind = a.media_kind();
        if let Some(data) = &a.data {
            if a.kind == Some(proto::AttachmentKind::File) {
                return Err(super::dispatch::rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    "file attachment requires `path`",
                ));
            }
            if let Some(mk) = media_kind {
                let mut part = json!({ "type": mk.capability(), "data": data });
                if let Some(mime) = a.mime.as_deref().filter(|s| !s.is_empty()) {
                    part["mime"] = J::String(mime.to_owned());
                }
                if let Some(name) = a.name.as_deref().filter(|s| !s.is_empty()) {
                    part["name"] = J::String(name.to_owned());
                }
                if let Some(path) = a.path.as_deref().filter(|s| !s.is_empty()) {
                    part["path"] = J::String(path.to_owned());
                }
                parts.push(part);
            } else {
                parts.push(json!({
                    "type": "image",
                    "data": data,
                    "mime": a.mime.clone().unwrap_or_else(|| "image/png".into()),
                }));
            }
        } else if let Some(url) = &a.url
            && a.path.is_none()
        {
            let Some(rest) = url.strip_prefix("data:") else {
                return Err(super::dispatch::rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    "attachment `url` only supports `data:image/...`, `data:audio/...`, or `data:video/...` URIs; use `path` or base64 `data`",
                ));
            };
            let Some((meta, b64)) = rest.split_once(";base64,") else {
                return Err(super::dispatch::rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    "attachment `url` only supports `data:image/...`, `data:audio/...`, or `data:video/...` URIs; use `path` or base64 `data`",
                ));
            };
            let lower = meta.to_ascii_lowercase();
            let part_type = if lower.starts_with("image/") {
                "image"
            } else if lower.starts_with("audio/") {
                "audio"
            } else if lower.starts_with("video/") {
                "video"
            } else {
                return Err(super::dispatch::rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    "attachment `url` only supports `data:image/...`, `data:audio/...`, or `data:video/...` URIs; use `path` or base64 `data`",
                ));
            };
            let mut part = json!({ "type": part_type, "data": b64, "mime": meta });
            if part_type != "image"
                && let Some(name) = a.name.as_deref().filter(|s| !s.is_empty())
            {
                part["name"] = J::String(name.to_owned());
            }
            parts.push(part);
        } else if let Some(p) = &a.path {
            if a.kind == Some(proto::AttachmentKind::File) {
                let mut part = json!({ "type": "file", "path": p });
                if let Some(name) = a.name.as_deref().filter(|s| !s.is_empty()) {
                    part["name"] = J::String(name.to_owned());
                }
                if let Some(mime) = a.mime.as_deref().filter(|s| !s.is_empty()) {
                    part["mime"] = J::String(mime.to_owned());
                }
                parts.push(part);
            } else if let Some(mk) = media_kind {
                let mut part = json!({ "type": mk.capability(), "path": p });
                if let Some(data) = super::dispatch::read_policy_media(conn, host, p, mk).await? {
                    part["data"] = J::String(data);
                }
                if let Some(mime) = a.mime.as_deref().filter(|s| !s.is_empty()) {
                    part["mime"] = J::String(mime.to_owned());
                }
                if let Some(name) = a.name.as_deref().filter(|s| !s.is_empty()) {
                    part["name"] = J::String(name.to_owned());
                }
                parts.push(part);
            } else {
                let encoded = super::dispatch::read_policy_image(conn, host, p).await?;
                parts.push(json!({ "type": "image", "data": encoded.data, "mime": encoded.mime }));
            }
        } else {
            return Err(super::dispatch::rpc_err(
                proto::ErrorCode::InvalidArguments,
                "attachment requires `path`, `data`, or `url`",
            ));
        }
    }
    Ok(J::Array(parts))
}

/// Convert RPC editor string markers (`["[Image #1]", ...]`) into canonical agent-queue /
/// `input/submit` marker objects (`[{ text, offset }, ...]`) when each marker matches the
/// submitted text in order and the count matches `image_count`. Returns empty otherwise so
/// callers never pass non-contract string arrays into `agent:prompt` / `validate_inbox`.
fn build_submit_image_markers(text: &str, markers: &[String], image_count: usize) -> Vec<J> {
    if markers.is_empty() || markers.len() != image_count {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(markers.len());
    let mut cursor = 0usize;
    for m in markers {
        if m.is_empty() {
            return Vec::new();
        }
        let Some(rel) = text[cursor..].find(m.as_str()) else {
            return Vec::new();
        };
        let offset = cursor + rel;
        out.push(json!({ "text": m, "offset": offset }));
        cursor = offset + m.len();
    }
    out
}

fn live_session_identity(host: &Host, fallback_session_id: &str) -> (String, String) {
    let (sid, epoch) = host.kernel.event_log().session_identity();
    (sid.filter(|s| !s.is_empty()).unwrap_or_else(|| fallback_session_id.to_owned()), epoch)
}

pub(super) fn rpc_claim_draft(host: &Host, session_id: &str, draft_id: &str) -> J {
    if draft_id.trim().is_empty() {
        return coded_result("invalid_arguments", "draft_id must not be empty");
    }
    let (live_sid, live_epoch) = live_session_identity(host, session_id);
    let claimed = host.shell.claim_draft(&live_sid, &live_epoch, &mare_host::ui_shell::DraftId(draft_id.to_owned()));
    json!({ "value": { "claimed": claimed } })
}

pub(super) fn rpc_settle_draft(rpc: &RpcRuntime, host: &Host, session_id: &str, draft_id: &str, action: &str) -> J {
    if draft_id.trim().is_empty() {
        return coded_result("invalid_arguments", "draft_id must not be empty");
    }
    let parsed_action = match action {
        "restore" => mare_host::ui_shell::DraftAction::Restore,
        "discard" => mare_host::ui_shell::DraftAction::Discard,
        _ => return coded_result("invalid_arguments", format!("unknown settle_draft action `{action}`")),
    };
    let (live_sid, live_epoch) = live_session_identity(host, session_id);
    let settlement = match host.shell.settle_draft(
        &live_sid,
        &live_epoch,
        &mare_host::ui_shell::DraftId(draft_id.to_owned()),
        parsed_action,
    ) {
        Ok(Some(s)) => s,
        Ok(None) => return json!({ "value": { "settled": false } }),
        Err(mare_host::ui_shell::EditorError::Busy(msg)) => return coded_result("busy", msg),
    };
    if let mare_host::ui_shell::DraftSettlement::Restored(restored) = settlement {
        rpc.broadcast_ui(
            host,
            methods::UI_SET_EDITOR,
            serde_json::to_value(proto::UiSetEditorParams {
                session_id: Some(restored.session_id.clone()),
                text: restored.text,
                keep_draft: false,
                prepend: true,
            })
            .unwrap_or(J::Null),
        );
        rpc.broadcast_editor_state(&restored.session_id, host, &restored.state);
    }
    json!({ "value": { "settled": true } })
}

pub(super) async fn rpc_send_editor(
    rpc: &RpcRuntime,
    host: &Arc<Host>,
    session_id: &str,
    text: Option<String>,
    mode: Option<String>,
    raw_attachments: Option<J>,
    allow_empty_from_keymap: bool,
) -> J {
    let caller_conn = super::services::CALL_CONN.try_with(std::rc::Weak::clone).ok().and_then(|w| w.upgrade());
    let sp_attachments: Vec<proto::Attachment> = match raw_attachments {
        Some(v) if !v.is_null() => match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => return coded_result("invalid_arguments", format!("invalid attachments: {e}")),
        },
        _ => Vec::new(),
    };
    let (draft_text, draft_atts, peeked_rev) = host.shell.peek_editor_with_revision();
    let uses_shared_draft = text.is_none();
    let preview_text = text.as_deref().unwrap_or(draft_text.as_str());
    if uses_shared_draft && !draft_atts.is_empty() && sp_attachments.is_empty() {
        return coded_result(
            "invalid_arguments",
            "editor submission with staged attachments requires attachment payloads (`attachments`)",
        );
    }
    if preview_text.trim().is_empty() && sp_attachments.is_empty() {
        if allow_empty_from_keymap {
            return json!({ "empty_reason": "editor buffer is empty" });
        }
        return coded_result("invalid_arguments", "submitted editor text must not be empty");
    }
    let built_parts = if !sp_attachments.is_empty() {
        let Some(ref conn) = caller_conn else {
            return coded_result("invalid_arguments", "attachment resolution requires an RPC connection");
        };
        match editor_content_parts(conn, host, preview_text, &sp_attachments).await {
            Ok(p) => Some(p),
            Err(err) => {
                let code = err.error_code().unwrap_or("invalid_arguments");
                return coded_result(code, err.message());
            }
        }
    } else {
        None
    };

    let submitted = preview_text.to_owned();
    let mut opts = json!({
        "source": if caller_conn.as_ref().is_some_and(|c| !c.is_owner()) { "peer" } else { "rpc" }
    });

    // Clear the shared draft only if unchanged since peek, right before `input/submit` so
    // handlers calling `set_editor(..., { keep_draft = true | prepend = true })` observe an
    // empty buffer and their restored text is preserved; on agent submit failure, roll back
    // only if no handler or other client mutated the editor in the meantime.
    let cleared_draft = if uses_shared_draft {
        if let Some((saved_text, saved_markers, saved_atts, next)) =
            host.shell.take_editor_draft_if_revision(Some(session_id), peeked_rev)
        {
            rpc.broadcast_editor_state(session_id, host, &next);
            Some((saved_text, saved_markers, saved_atts, next.revision))
        } else {
            return coded_result("busy", "editor buffer changed while resolving submission; retry");
        }
    } else {
        None
    };

    let lua = host.lua();
    let Ok(ev) = lua.create_table() else {
        restore_cleared_draft_if_unchanged(rpc, host, session_id, cleared_draft);
        return coded_result("internal", "lua error");
    };
    let _ = ev.set("text", submitted.as_str());
    if let Some(ref m) = mode {
        let _ = ev.set("mode", m.as_str());
    }
    let _ = ev.set("handled", false);
    if let Some(ref parts) = built_parts
        && let Ok(lua_parts) = lua.to_value(parts)
    {
        let _ = ev.set("content", lua_parts);
    }
    let image_count = built_parts
        .as_ref()
        .and_then(J::as_array)
        .map(|arr| arr.iter().filter(|p| p.get("type").and_then(J::as_str) == Some("image")).count())
        .unwrap_or(0);
    if let Some((_, ref saved_markers, _, _)) = cleared_draft {
        let submit_markers = build_submit_image_markers(&submitted, saved_markers, image_count);
        if !submit_markers.is_empty()
            && let Ok(lua_markers) = lua.to_value(&submit_markers)
        {
            let _ = ev.set("image_markers", lua_markers);
        }
    }
    struct DraftOfferGuard<'a> {
        rpc: &'a RpcRuntime,
        host: &'a Host,
        session_id: &'a str,
        draft_id: Option<mare_host::ui_shell::DraftId>,
        cleared_draft: Option<(String, Vec<String>, Vec<proto::UiEditorAttachment>, u64)>,
    }

    impl<'a> DraftOfferGuard<'a> {
        fn disarm(mut self) -> Option<(String, Vec<String>, Vec<proto::UiEditorAttachment>, u64)> {
            if let Some(id) = self.draft_id.take() {
                self.host.shell.expire_unclaimed_draft(&id);
            }
            self.cleared_draft.take()
        }
    }

    impl Drop for DraftOfferGuard<'_> {
        fn drop(&mut self) {
            if let Some(id) = self.draft_id.take()
                && self.host.shell.expire_unclaimed_draft(&id)
            {
                restore_cleared_draft_if_unchanged(self.rpc, self.host, self.session_id, self.cleared_draft.take());
            }
        }
    }

    let offer_guard = if let Some((ref saved_text, ref saved_markers, ref saved_atts, cleared_rev)) = cleared_draft {
        let (live_sid, live_epoch) = live_session_identity(host, session_id);
        let id = host.shell.record_pending_draft(
            live_sid,
            live_epoch,
            cleared_rev,
            saved_text.clone(),
            saved_markers.clone(),
            saved_atts.clone(),
        );
        let _ = ev.set("draft_id", id.0.as_str());
        DraftOfferGuard { rpc, host, session_id, draft_id: Some(id), cleared_draft }
    } else {
        DraftOfferGuard { rpc, host, session_id, draft_id: None, cleared_draft: None }
    };
    let _ = host.kernel.emit("input/submit", mlua::MultiValue::from_vec(vec![Value::Table(ev.clone())])).await;
    let cleared_draft = offer_guard.disarm();
    let handled = ev.get::<Option<bool>>("handled").ok().flatten().unwrap_or(false);
    let result = if handled {
        ev.get::<Value>("result").ok().filter(|v| !matches!(v, Value::Nil)).and_then(|v| lua.from_value::<J>(v).ok())
    } else {
        let raw_input = built_parts.unwrap_or_else(|| json!(submitted));
        let service_method = match mode.as_deref() {
            None | Some("prompt") => "prompt",
            Some("steer") => "steer",
            Some("follow_up") => {
                if let Some(obj) = opts.as_object_mut() {
                    obj.insert("when_busy".into(), J::String("queue".into()));
                }
                "prompt"
            }
            Some(other) => {
                restore_cleared_draft_if_unchanged(rpc, host, session_id, cleared_draft);
                return coded_result("invalid_arguments", format!("unknown editor submit mode `{other}`"));
            }
        };
        let req_cancel = request_cancel();
        let session_cancel = host.session_cancel_token();
        let submit_res = match mare_shared::cancel::or_cancel_both(
            host.invoke_agent_submit(service_method, raw_input, opts),
            &req_cancel,
            Some(&session_cancel),
        )
        .await
        {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(err)) => Err(failure(coded(host.lua(), err))),
            Err(_) => Err(proto::RpcError::core(
                proto::ErrorCode::Cancelled,
                format!("editor submit `{service_method}` cancelled"),
            )),
        };
        match submit_res {
            Ok(res) => Some(res),
            Err(err) => {
                restore_cleared_draft_if_unchanged(rpc, host, session_id, cleared_draft);
                let code = err.error_code().unwrap_or("invalid_arguments");
                return coded_result(code, err.message());
            }
        }
    };
    let revision = host.shell.editor_revision();
    let mut out = json!({
        "revision": revision,
        "handled": handled,
    });
    if let Some(res) = result
        && res.is_object()
    {
        out["result"] = res;
    }
    json!({ "value": out })
}

pub(super) fn rpc_set_external_editor(
    rpc: &RpcRuntime,
    host: &Host,
    session_id: &str,
    action: &str,
    text: Option<String>,
) -> J {
    let conn_id = super::services::CALL_CONN
        .try_with(std::rc::Weak::clone)
        .ok()
        .and_then(|w| w.upgrade())
        .map_or(mare_host::ConnId(0), |c| c.id);
    let state = match action {
        "start" => match host.shell.start_external_editor(Some(session_id), conn_id) {
            Ok(st) => st,
            Err(msg) => return coded_result("busy", msg),
        },
        "commit" => match host.shell.commit_external_editor(Some(session_id), conn_id, text) {
            Ok(st) => st,
            Err(msg) => return coded_result("invalid_arguments", msg),
        },
        "cancel" => match host.shell.cancel_external_editor(Some(session_id), conn_id) {
            Ok(st) => st,
            Err(msg) => return coded_result("invalid_arguments", msg),
        },
        other => return coded_result("invalid_arguments", format!("unknown external editor action `{other}`")),
    };
    rpc.broadcast_editor_state(session_id, host, &state);
    let program = (action == "start").then(|| crate::editor_cmd::program(host));
    let mut out = json!({
        "running": state.external_editor_running,
        "text": state.text,
        "revision": state.revision,
    });
    if let Some(p) = program {
        out["program"] = J::String(p);
    }
    json!({ "value": out })
}
