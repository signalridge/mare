//! RPC client-registered entry renderers (`entry.renderer`) and Markdown transforms
//! (`markdown.register_transform`), owned by the connection ctx so they dispose automatically
//! when the RPC client disconnects.

use super::tree_hooks::connection_call;
use super::*;

fn internal_err(e: mlua::Error) -> proto::RpcError {
    proto::RpcError::core(proto::ErrorCode::Internal, e.to_string())
}

async fn invoke_render_callback(
    lua: mlua::Lua,
    weak: std::rc::Weak<Conn>,
    reg_id: String,
    callback: &'static str,
    payload: J,
    label: String,
) -> mlua::Result<Value> {
    let Some(conn) = weak.upgrade() else {
        return Ok(Value::Nil);
    };
    if conn.closed.get() {
        return Ok(Value::Nil);
    }
    if !conn.caps.borrow().callbacks {
        return Err(mlua::Error::runtime(format!(
            "the RPC host does not handle callback.call ({callback}) callbacks (capabilities.callbacks)"
        )));
    }
    let session_id = super::services::open_session(&conn).await.map(|(sid, _)| sid);
    let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
    let cb_params = serde_json::to_value(proto::CallbackCallParams {
        registration_id: reg_id,
        callback: callback.into(),
        session_id,
        turn_id,
        call_id: None,
        caller_id: None,
        arguments: payload,
    })
    .unwrap_or(J::Null);
    let Some(v) = conn.call(methods::CALLBACK_CALL, cb_params).await else {
        return Err(mlua::Error::runtime(format!("host {callback} callback `{label}` did not respond")));
    };
    let r: proto::RenderCallbackResult = serde_json::from_value(v)
        .map_err(|e| mlua::Error::runtime(format!("RPC host {callback} `{label}` returned an invalid result: {e}")))?;
    match r.node {
        None | Some(J::Null) => Ok(Value::Nil),
        Some(node) => json_to_lua(&lua, &node),
    }
}

/// Register a display-only custom entry renderer through the `ui` service, owned by the connection's fiber (CK-3).
pub(super) async fn register_entry_renderer(
    conn: &Rc<Conn>,
    p: proto::EntryRendererParams,
) -> Result<String, proto::RpcError> {
    if p.kind.trim().is_empty() {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "entry kind must be a non-empty string"));
    }
    validate_registration_scope(conn, p.scope, p.session_id.as_deref()).await?;
    let host = &conn.host;
    let lua = host.lua();
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let reg_id = format!("entry-renderer-{n}");
    let kind = p.kind.clone();
    let weak = Rc::downgrade(conn);
    let cb_reg_id = reg_id.clone();
    let render_fn = lua
        .create_async_function(move |lua, (entry, opts): (Value, Option<Table>)| {
            let weak = weak.clone();
            let kind = kind.clone();
            let cb_reg_id = cb_reg_id.clone();
            async move {
                let expanded = opts.and_then(|t| t.get::<Option<bool>>("expanded").ok().flatten()).unwrap_or(false);
                let entry_json = lua_to_json(&lua, entry).unwrap_or(J::Null);
                let params = json!({ "kind": kind.clone(), "entry": entry_json, "expanded": expanded });
                invoke_render_callback(lua, weak, cb_reg_id, "entry.render", params, kind).await
            }
        })
        .map_err(internal_err)?;

    let dispose: Value =
        connection_call(conn, "ui", "entry_renderer", (p.kind, render_fn)).await.map_err(internal_err)?;
    conn.host
        .kernel
        .insert_connection_registration(conn.ctx_id, Some(reg_id.clone()), dispose, None)
        .map_err(super::services::error)?;
    Ok(reg_id)
}

/// Register a Markdown transformer through the `ui` service, owned by the connection's fiber (CK-3).
pub(super) async fn register_markdown_transform(
    conn: &Rc<Conn>,
    p: proto::MarkdownRegisterTransformParams,
) -> Result<String, proto::RpcError> {
    validate_registration_scope(conn, p.scope, p.session_id.as_deref()).await?;
    let host = &conn.host;
    let lua = host.lua();

    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("md-xform-{n}");

    let opts_val = match p.message_types {
        Some(types) => {
            let tbl = lua.create_table().map_err(internal_err)?;
            let arr = json_to_lua(lua, &serde_json::to_value(types).unwrap_or(J::Null)).map_err(internal_err)?;
            tbl.set("message_types", arr).map_err(internal_err)?;
            Value::Table(tbl)
        }
        None => Value::Nil,
    };

    let cb_id = id.clone();
    let weak = Rc::downgrade(conn);
    let xform_fn = lua
        .create_async_function(move |lua, (text, ctx): (String, Option<Table>)| {
            let weak = weak.clone();
            let cb_id = cb_id.clone();
            async move {
                let Some(conn) = weak.upgrade() else {
                    return Ok(Value::String(lua.create_string(&text)?));
                };
                if conn.closed.get() {
                    return Ok(Value::String(lua.create_string(&text)?));
                }
                if !conn.caps.borrow().callbacks {
                    return Err(mlua::Error::runtime(
                        "the RPC host does not handle markdown.transform callbacks (capabilities.callbacks)",
                    ));
                }
                let mut params = json!({
                    "id": cb_id,
                    "text": text,
                });
                if let Some(t) = ctx {
                    if let Ok(Some(mt)) = t.get::<Option<String>>("message_type") {
                        params["messageType"] = J::String(mt);
                    }
                    if let Ok(Some(streaming)) = t.get::<Option<bool>>("is_streaming") {
                        params["isStreaming"] = J::Bool(streaming);
                    }
                    if let Ok(Some(width)) = t.get::<Option<u32>>("available_width") {
                        params["availableWidth"] = json!(width);
                    }
                    if let Ok(Some(mid)) = t.get::<Option<String>>("message_id") {
                        params["messageId"] = J::String(mid);
                    }
                    if let Ok(Some(ts)) = t.get::<Option<u64>>("timestamp") {
                        params["timestamp"] = json!(ts);
                    }
                }
                let session_id = super::services::open_session(&conn).await.map(|(sid, _)| sid);
                let turn_id = conn.host.state().await.get("turn_id").and_then(J::as_str).map(str::to_string);
                let cb_params = serde_json::to_value(proto::CallbackCallParams {
                    registration_id: cb_id.clone(),
                    callback: "markdown.transform".into(),
                    session_id,
                    turn_id,
                    call_id: None,
                    caller_id: None,
                    arguments: params,
                })
                .unwrap_or(J::Null);
                let Some(v) = conn.call(methods::CALLBACK_CALL, cb_params).await else {
                    return Err(mlua::Error::runtime(format!("host markdown transform `{cb_id}` did not respond")));
                };
                let r: proto::MarkdownTransformResult = serde_json::from_value(v).map_err(|e| {
                    mlua::Error::runtime(format!("RPC host markdown.transform `{cb_id}` invalid result: {e}"))
                })?;
                Ok(Value::String(lua.create_string(&r.text)?))
            }
        })
        .map_err(internal_err)?;

    let dispose: Value =
        connection_call(conn, "ui", "markdown_transform", (xform_fn, opts_val)).await.map_err(internal_err)?;
    conn.host
        .kernel
        .insert_connection_registration(conn.ctx_id, Some(id.clone()), dispose, None)
        .map_err(super::services::error)?;
    Ok(id)
}
