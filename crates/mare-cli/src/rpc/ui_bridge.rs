//! External UI attachment, component takeover, keymap editor/dispatch, and editor state sync (`C9-4`..`C9-6b`).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mare_binding::ui::keymap_rpc;
use mare_host::SessionRuntime;
use mare_protocol::{self as proto, methods};
use mlua::Value;
use serde_json::{Value as J, json};

use super::*;

fn invalid(e: String) -> proto::RpcError {
    proto::RpcError::core(proto::ErrorCode::InvalidArguments, e)
}

fn denied(msg: &str) -> proto::RpcError {
    proto::RpcError::coded("permission_denied", msg)
}

fn validate_viewport(v: &proto::UiViewport) -> Result<(), proto::RpcError> {
    if v.width.is_some_and(|w| w == 0 || w > 10000) || v.height.is_some_and(|h| h == 0 || h > 10000) {
        return Err(invalid("invalid viewport size (expected 1..=10000)".into()));
    }
    Ok(())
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
            validate_image_marker(&a.id)?;
            if let Some(label) = &a.label {
                validate_image_marker(label)?;
            }
        }
    }
    Ok(())
}

async fn emit_keymap_changed(
    host: &Host,
    session_id: &str,
    context: Option<&str>,
    key: Option<&str>,
    action: Option<&str>,
) {
    host.kernel
        .emit_json(
            "keymap/changed",
            json!({
                "context": context,
                "key": key,
                "action": action,
                "session_id": session_id,
            }),
        )
        .await;
}

pub(super) fn release_keymap_handles_for(conn: &Conn, session_id: &str) -> bool {
    let Some(handles) = conn.keymap_handles.borrow_mut().remove(session_id) else {
        return false;
    };
    let mut removed_any = false;
    for (weak_h, handle) in handles {
        if let Some(host) = weak_h.upgrade()
            && keymap_rpc::remove_handle(host.lua(), handle).is_ok()
        {
            removed_any = true;
        }
    }
    removed_any
}

async fn detach_from_runtime(conn: &Rc<Conn>, rt: &Rc<SessionRuntime>) {
    let (_removed, editor_changed) = rt.host.shell.detach(conn.id, Some(&rt.session_id));
    if let Some(ed) = editor_changed {
        let payload = serde_json::to_value(&ed).unwrap_or(J::Null);
        conn.rpc.broadcast_ui(&rt.host, methods::UI_EDITOR_STATE, payload.clone());
        conn.rpc.broadcast_takeover(&rt.session_id, &rt.host, "editor", payload);
    }
    if conn.is_answerer_on(&rt.host) {
        rt.host.answerer.release(rt.host.lua(), conn.id, "ui detached");
    }
    if release_keymap_handles_for(conn, &rt.session_id) {
        emit_keymap_changed(&rt.host, &rt.session_id, None, None, None).await;
    }
}

pub(super) async fn cleanup_conn(conn: &Rc<Conn>) {
    for rt in conn.rpc.active_sessions() {
        detach_from_runtime(conn, &rt).await;
    }
    let leftover: Vec<String> = conn.keymap_handles.borrow().keys().cloned().collect();
    for sid in leftover {
        release_keymap_handles_for(conn, &sid);
    }
}

pub(super) async fn handle_ui_attach(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let ap: proto::UiAttachParams = params(p).map_err(invalid)?;
    let (rt, identity) = resolve_session_target(conn, ap.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::UI_ATTACH) {
        return Err(denied("not authorized to attach UI to this session"));
    }
    let takeover_vec = mare_protocol::validate_takeovers(&ap.takeover).map_err(invalid)?;
    if let Some(ref vp) = ap.viewport {
        validate_viewport(vp)?;
    }

    let wants_responder = ap.responder.unwrap_or_else(|| conn.is_owner() && conn.caps.borrow().ui);
    if wants_responder && !conn.is_owner() {
        return Err(denied("only the primary owner may claim UI responder lease"));
    }

    if wants_responder {
        let ctx_id = conn.ensure_session_ctx(&rt.session_id, &rt.host).await?;
        {
            let mut caps = conn.caps.borrow_mut();
            caps.ui = true;
        }
        let weak = Rc::downgrade(conn);
        let sid_for_revoke = rt.session_id.clone();
        rt.host.answerer.acquire(
            rt.host.lua(),
            conn.id,
            Box::new(move |reason| {
                if let Some(c) = weak.upgrade() {
                    c.cancel_answerer_pending_for_session(&sid_for_revoke, reason);
                    let mut c_caps = c.caps.borrow_mut();
                    c_caps.ui = false;
                    c_caps.approvals = false;
                    c_caps.elicitation = false;
                }
            }),
        );
        forward_ui::forward_ui_on(conn, &rt.session_id, &rt.host, ctx_id).map_err(|e| failure(e.into()))?;
    }

    let att = mare_host::UiAttachment {
        conn_id: conn.id,
        responder: wants_responder,
        takeover: takeover_vec.into_iter().collect(),
        viewport: ap.viewport.clone(),
    };
    let (accepted_takeover, snapshot) = rt.host.shell.attach(att, Some(&rt.session_id));
    if let Some(ref vp) = ap.viewport {
        apply_viewport(&rt.host, vp).await;
    }
    let snapshot = if ap.viewport.is_some() {
        rt.host
            .shell
            .attach(
                mare_host::UiAttachment {
                    conn_id: conn.id,
                    responder: wants_responder,
                    takeover: accepted_takeover.iter().cloned().collect(),
                    viewport: ap.viewport,
                },
                Some(&rt.session_id),
            )
            .1
    } else {
        snapshot
    };

    Ok(serde_json::to_value(proto::UiAttachResult {
        ok: true,
        session_id: rt.session_id.clone(),
        session_epoch: identity.session_epoch,
        responder: wants_responder,
        takeover: accepted_takeover,
        snapshot,
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_ui_detach(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let dp: proto::UiDetachParams = params(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, dp.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::UI_DETACH) {
        return Err(denied("not authorized to detach UI"));
    }
    detach_from_runtime(conn, &rt).await;
    Ok(serde_json::to_value(proto::UiDetachResult { ok: true, session_id: rt.session_id.clone() }).unwrap_or(J::Null))
}

pub(super) async fn handle_ui_invalidate(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let ip: proto::UiInvalidateParams = params(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, ip.session_id.as_deref(), None).await?;
    if !conn.is_owner() && !rt.host.shell.is_attached(conn.id) {
        return Err(denied("must be owner or attached to invalidate UI"));
    }
    if let Some(ref vp) = ip.viewport {
        validate_viewport(vp)?;
        rt.host.shell.set_viewport(conn.id, vp.clone());
        apply_viewport(&rt.host, vp).await;
    }
    if let Some(ref comp) = ip.component {
        let id = comp.strip_prefix("widget:").unwrap_or(comp.as_str());
        let _ = call_service_scoped(&rt.host, "ui", "invalidate", vec![json!(id)], false).await;
    } else if ip.viewport.is_none() {
        rt.host.kernel.emit_json("ui/resize", json!({})).await;
    }
    Ok(serde_json::to_value(proto::UiInvalidateResult { ok: true, session_id: rt.session_id.clone() })
        .unwrap_or(J::Null))
}

pub(super) async fn handle_keymap_snapshot(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let kp: proto::KeymapSnapshotParams = params(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, kp.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::KEYMAP_SNAPSHOT) {
        return Err(denied("not authorized to inspect keymap"));
    }
    keymap_rpc::snapshot(rt.host.lua(), &rt.host.ui, kp.context.as_deref()).map_err(|e| invalid(e.to_string()))
}

pub(super) async fn handle_keymap_set(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let sp: proto::KeymapSetParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, sp.session_id.as_deref(), None).await?;
    if !conn.is_owner() {
        return Err(denied("keymap.set requires primary owner"));
    }
    let (handle, norm_key) = keymap_rpc::set_binding(
        rt.host.lua(),
        &rt.host.ui,
        keymap_rpc::BindingSpec {
            context: &sp.context,
            key: &sp.key,
            action: &sp.action,
            when: sp.when.as_deref(),
            unique: sp.unique,
            desc: sp.desc.as_deref(),
        },
    )
    .map_err(|e| invalid(e.to_string()))?;
    conn.keymap_handles.borrow_mut().entry(rt.session_id.clone()).or_default().push((Arc::downgrade(&rt.host), handle));
    let action_name = sp.action.as_str().map(str::to_string);
    emit_keymap_changed(&rt.host, &rt.session_id, Some(&sp.context), Some(&norm_key), action_name.as_deref()).await;
    Ok(serde_json::to_value(proto::KeymapSetResult {
        ok: true,
        session_id: rt.session_id.clone(),
        context: sp.context,
        key: norm_key,
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_keymap_del(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let dp: proto::KeymapDelParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, dp.session_id.as_deref(), None).await?;
    if !conn.is_owner() {
        return Err(denied("keymap.del requires primary owner"));
    }
    let norm_key = keymap_rpc::del_binding(rt.host.lua(), &dp.context, &dp.key).map_err(|e| invalid(e.to_string()))?;
    emit_keymap_changed(&rt.host, &rt.session_id, Some(&dp.context), Some(&norm_key), None).await;
    Ok(serde_json::to_value(proto::KeymapDelResult {
        ok: true,
        session_id: rt.session_id.clone(),
        context: dp.context,
        key: norm_key,
    })
    .unwrap_or(J::Null))
}

async fn run_core_action(rt: &Rc<SessionRuntime>, action: &str) -> Result<(bool, Option<String>), proto::RpcError> {
    match action {
        "interrupt" => {
            let _ = rt.host.abort().await;
            Ok((true, None))
        }
        "editor.submit" => {
            let (text, next_state) = rt.host.shell.take_editor_submit(Some(&rt.session_id), None);
            if text.is_empty() {
                return Ok((false, Some("editor buffer is empty".into())));
            }
            let _ = next_state;
            let _ = rt.host.prompt(&text, json!({})).await;
            Ok((true, None))
        }
        _ if keymap_rpc::is_core_action(action) => Ok((false, Some("frontend_owned".into()))),
        _ => Err(invalid(format!("unknown keymap action `{action}`"))),
    }
}

pub(super) async fn handle_keymap_invoke(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let ip: proto::KeymapInvokeParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, ip.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::KEYMAP_INVOKE) {
        return Err(denied("not authorized to invoke keymap actions"));
    }
    let context = ip.context.as_deref().unwrap_or("editor");
    if let Some(action) = ip.action.as_deref() {
        if action.trim().is_empty() {
            return Err(invalid("action must not be empty".into()));
        }
        if let Some(handled) = keymap_rpc::invoke_lua_action(rt.host.lua(), action, ip.key.as_deref(), Some(context))
            .await
            .map_err(|e| invalid(e.to_string()))?
        {
            return Ok(serde_json::to_value(proto::KeymapInvokeResult {
                handled,
                declined: !handled,
                masked: false,
                session_id: rt.session_id.clone(),
                context: Some(context.to_string()),
                action: Some(action.to_string()),
                reason: None,
            })
            .unwrap_or(J::Null));
        }
        let (handled, reason) = run_core_action(&rt, action).await?;
        return Ok(serde_json::to_value(proto::KeymapInvokeResult {
            handled,
            declined: false,
            masked: false,
            session_id: rt.session_id.clone(),
            context: Some(context.to_string()),
            action: Some(action.to_string()),
            reason,
        })
        .unwrap_or(J::Null));
    }

    let Some(key) = ip.key.as_deref().filter(|k| !k.trim().is_empty()) else {
        return Err(invalid("keymap.invoke requires either `key` or `action`".into()));
    };
    let bits = keymap_rpc::state_bits(rt.host.shell.editor_is_empty(), rt.host.shell.is_working());
    let keymap_rpc::KeyResolution { key: norm_key, candidates, masked } =
        keymap_rpc::resolve_key_candidates(&rt.host.ui, context, key, bits).map_err(invalid)?;
    let mut declined = false;
    for (ctx_name, act) in candidates {
        match keymap_rpc::invoke_lua_action(rt.host.lua(), &act, Some(&norm_key), Some(&ctx_name))
            .await
            .map_err(|e| invalid(e.to_string()))?
        {
            Some(true) => {
                return Ok(serde_json::to_value(proto::KeymapInvokeResult {
                    handled: true,
                    declined: false,
                    masked: false,
                    session_id: rt.session_id.clone(),
                    context: Some(ctx_name),
                    action: Some(act),
                    reason: None,
                })
                .unwrap_or(J::Null));
            }
            Some(false) => {
                declined = true;
            }
            None => {
                let (handled, reason) = run_core_action(&rt, &act).await?;
                return Ok(serde_json::to_value(proto::KeymapInvokeResult {
                    handled,
                    declined: false,
                    masked: false,
                    session_id: rt.session_id.clone(),
                    context: Some(ctx_name),
                    action: Some(act),
                    reason,
                })
                .unwrap_or(J::Null));
            }
        }
    }
    Ok(serde_json::to_value(proto::KeymapInvokeResult {
        handled: false,
        declined,
        masked,
        session_id: rt.session_id.clone(),
        context: Some(context.to_string()),
        action: None,
        reason: masked.then(|| "masked".to_string()),
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_editor_input(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let ep: proto::UiEditorInputParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, ep.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::UI_EDITOR_INPUT) {
        return Err(denied("not authorized to update editor buffer"));
    }
    validate_editor_attachments(ep.image_markers.as_deref(), ep.attachments.as_deref())?;
    let next = rt.host.shell.update_editor_input(
        Some(&rt.session_id),
        ep.text,
        ep.cursor,
        ep.shell_mode,
        ep.image_markers,
        ep.attachments,
    );
    let payload = serde_json::to_value(&next).unwrap_or(J::Null);
    conn.rpc.broadcast_ui(&rt.host, methods::UI_EDITOR_STATE, payload.clone());
    conn.rpc.broadcast_takeover(&rt.session_id, &rt.host, "editor", payload);
    Ok(serde_json::to_value(proto::UiEditorInputResult {
        ok: true,
        session_id: rt.session_id.clone(),
        revision: next.revision,
        text: next.text,
        cursor: next.cursor,
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_editor_submit(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let sp: proto::UiEditorSubmitParams = params(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, sp.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::UI_EDITOR_SUBMIT) {
        return Err(denied("not authorized to submit editor"));
    }
    let mode = sp.mode.as_deref().unwrap_or("prompt");
    if !matches!(mode, "prompt" | "steer" | "follow_up") {
        return Err(invalid(format!("unknown editor submit mode `{mode}`")));
    }
    let (submitted, next) = rt.host.shell.take_editor_submit(Some(&rt.session_id), sp.text);
    if submitted.trim().is_empty() && sp.attachments.as_ref().is_none_or(Vec::is_empty) {
        return Err(invalid("submitted editor text must not be empty".into()));
    }
    let payload = serde_json::to_value(&next).unwrap_or(J::Null);
    conn.rpc.broadcast_ui(&rt.host, methods::UI_EDITOR_STATE, payload.clone());
    conn.rpc.broadcast_takeover(&rt.session_id, &rt.host, "editor", payload);

    let lua = rt.host.lua();
    let ev = lua.create_table().map_err(|e| failure(e.into()))?;
    ev.set("text", submitted.as_str()).map_err(|e| failure(e.into()))?;
    ev.set("mode", mode).map_err(|e| failure(e.into()))?;
    ev.set("handled", false).map_err(|e| failure(e.into()))?;
    let _ = rt.host.kernel.emit("input/submit", mlua::MultiValue::from_vec(vec![Value::Table(ev.clone())])).await;
    let handled = ev.get::<Option<bool>>("handled").ok().flatten().unwrap_or(false);
    let result = if handled {
        None
    } else {
        let opts = match sp.attachments {
            Some(atts) => json!({ "attachments": atts }),
            None => json!({}),
        };
        let res = match mode {
            "steer" => call_service_scoped(&rt.host, "agent", "steer", vec![json!(submitted), opts], true).await?,
            "follow_up" => {
                call_service_scoped(&rt.host, "agent", "follow_up", vec![json!(submitted), opts], true).await?
            }
            _ => call_service_scoped(&rt.host, "agent", "prompt", vec![json!(submitted), opts], true).await?,
        };
        Some(res)
    };
    Ok(serde_json::to_value(proto::UiEditorSubmitResult {
        ok: true,
        session_id: rt.session_id.clone(),
        revision: next.revision,
        handled,
        result,
    })
    .unwrap_or(J::Null))
}

pub(super) async fn handle_external_editor(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let ep: proto::UiExternalEditorParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, ep.session_id.as_deref(), None).await?;
    if !conn.allowed_on(&rt.host, methods::UI_EXTERNAL_EDITOR) {
        return Err(denied("not authorized for external editor control"));
    }
    let state =
        match ep.action.as_str() {
            "start" => rt.host.shell.start_external_editor(Some(&rt.session_id), conn.id).map_err(|_| {
                proto::RpcError::coded("busy", "external editor is already active on another connection")
            })?,
            "commit" => rt
                .host
                .shell
                .commit_external_editor(Some(&rt.session_id), conn.id, ep.text)
                .map_err(|m| invalid(m.into()))?,
            "cancel" => {
                rt.host.shell.cancel_external_editor(Some(&rt.session_id), conn.id).map_err(|m| invalid(m.into()))?
            }
            other => return Err(invalid(format!("unknown external editor action `{other}`"))),
        };
    let payload = serde_json::to_value(&state).unwrap_or(J::Null);
    conn.rpc.broadcast_ui(&rt.host, methods::UI_EDITOR_STATE, payload.clone());
    conn.rpc.broadcast_takeover(&rt.session_id, &rt.host, "editor", payload);
    let program = (ep.action == "start").then(|| crate::editor_cmd::program(&rt.host));
    Ok(serde_json::to_value(proto::UiExternalEditorResult {
        ok: true,
        session_id: rt.session_id.clone(),
        running: state.external_editor_running,
        text: state.text,
        revision: state.revision,
        program,
    })
    .unwrap_or(J::Null))
}
