//! RPC client-registered custom message types (`message.register_type`), entry renderers
//! (`entry.renderer`), and Markdown transforms (`markdown.register_transform`), all owned by
//! the connection ctx so they dispose automatically when the RPC client disconnects.

use mlua::MultiValue;

use super::*;

fn internal_err(e: mlua::Error) -> (i64, String) {
    (codes::INTERNAL_ERROR, e.to_string())
}

fn validate_err(lua: &mlua::Lua, reason: impl Into<String>) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Boolean(false), Value::String(lua.create_string(reason.into())?)]))
}

async fn invoke_render_callback(
    lua: mlua::Lua,
    weak: std::rc::Weak<Conn>,
    method: &'static str,
    cap_messages: bool,
    payload: J,
    label: String,
) -> mlua::Result<Value> {
    let Some(conn) = weak.upgrade() else {
        return Ok(Value::Nil);
    };
    if conn.closed.get() {
        return Ok(Value::Nil);
    }
    let allowed = if cap_messages { conn.caps.borrow().messages } else { conn.caps.borrow().renderers };
    if !allowed {
        let cap_name = if cap_messages { "capabilities.messages" } else { "capabilities.renderers" };
        return Err(mlua::Error::runtime(format!("the RPC host does not handle {method} callbacks ({cap_name})")));
    }
    let Some(v) = conn.call(method, payload).await else {
        return Err(mlua::Error::runtime(format!("host {method} callback `{label}` did not respond")));
    };
    let r: proto::RenderCallbackResult = serde_json::from_value(v)
        .map_err(|e| mlua::Error::runtime(format!("RPC host {method} `{label}` returned an invalid result: {e}")))?;
    match r.node {
        None | Some(J::Null) => Ok(Value::Nil),
        Some(node) => json_to_lua(&lua, &node),
    }
}

/// Register a custom message type through the `message` service, owned by `conn.ctx`.
pub(super) async fn register_message_type(
    conn: &Rc<Conn>,
    p: proto::MessageRegisterTypeParams,
) -> Result<(), (i64, String)> {
    if p.r#type.trim().is_empty() {
        return Err((codes::INVALID_PARAMS, "custom message type must be a non-empty string".into()));
    }
    let host = &conn.host;
    let lua = host.lua();
    let msg_svc =
        host.service_table("message").ok_or_else(|| (codes::INTERNAL_ERROR, "message service not available".into()))?;
    let spec = lua.create_table().map_err(internal_err)?;

    if p.has_validate {
        let custom_type = p.r#type.clone();
        let weak = Rc::downgrade(conn);
        let validate_fn = lua
            .create_async_function(move |lua, msg: Value| {
                let weak = weak.clone();
                let custom_type = custom_type.clone();
                async move {
                    let Some(conn) = weak.upgrade() else {
                        return validate_err(&lua, "the RPC host disconnected");
                    };
                    if conn.closed.get() {
                        return validate_err(&lua, "the RPC host disconnected");
                    }
                    if !conn.caps.borrow().messages {
                        return validate_err(
                            &lua,
                            "the RPC host does not handle message callbacks (capabilities.messages)",
                        );
                    }
                    let msg_json = lua_to_json(&lua, msg).unwrap_or(J::Null);
                    let params = serde_json::to_value(proto::MessageValidateParams {
                        r#type: custom_type.clone(),
                        message: msg_json,
                    })
                    .unwrap_or(J::Null);
                    let Some(v) = conn.call(methods::MESSAGE_VALIDATE, params).await else {
                        return validate_err(&lua, format!("host message validator `{custom_type}` did not respond"));
                    };
                    let r: proto::MessageValidateResult = match serde_json::from_value(v) {
                        Ok(r) => r,
                        Err(e) => {
                            return validate_err(
                                &lua,
                                format!("RPC host message.validate `{custom_type}` returned an invalid result: {e}"),
                            );
                        }
                    };
                    let reason = match r.reason {
                        Some(s) => Value::String(lua.create_string(&s)?),
                        None => Value::Nil,
                    };
                    Ok(MultiValue::from_vec(vec![Value::Boolean(r.valid), reason]))
                }
            })
            .map_err(internal_err)?;
        spec.set("validate", validate_fn).map_err(internal_err)?;
    }

    if p.has_render {
        let custom_type = p.r#type.clone();
        let weak = Rc::downgrade(conn);
        let render_fn = lua
            .create_async_function(move |lua, (msg, opts): (Value, Option<Table>)| {
                let weak = weak.clone();
                let custom_type = custom_type.clone();
                async move {
                    let expanded = opts.and_then(|t| t.get::<Option<bool>>("expanded").ok().flatten()).unwrap_or(false);
                    let msg_json = lua_to_json(&lua, msg).unwrap_or(J::Null);
                    let params = serde_json::to_value(proto::MessageRenderParams {
                        r#type: custom_type.clone(),
                        message: msg_json,
                        expanded,
                    })
                    .unwrap_or(J::Null);
                    invoke_render_callback(lua, weak, methods::MESSAGE_RENDER, true, params, custom_type).await
                }
            })
            .map_err(internal_err)?;
        spec.set("render", render_fn).map_err(internal_err)?;
    }

    let register: Function = msg_svc.get("register_type").map_err(internal_err)?;
    register.call_async::<Value>((msg_svc, conn.ctx.clone(), p.r#type, spec)).await.map_err(internal_err)?;
    Ok(())
}

/// Register a display-only custom entry renderer through the `ui` service, owned by `conn.ctx`.
pub(super) async fn register_entry_renderer(
    conn: &Rc<Conn>,
    p: proto::EntryRendererParams,
) -> Result<(), (i64, String)> {
    if p.kind.trim().is_empty() {
        return Err((codes::INVALID_PARAMS, "entry kind must be a non-empty string".into()));
    }
    let host = &conn.host;
    let lua = host.lua();
    let ui_svc = host.service_table("ui").ok_or_else(|| (codes::INTERNAL_ERROR, "ui service not available".into()))?;
    let kind = p.kind.clone();
    let weak = Rc::downgrade(conn);
    let render_fn = lua
        .create_async_function(move |lua, (entry, opts): (Value, Option<Table>)| {
            let weak = weak.clone();
            let kind = kind.clone();
            async move {
                let expanded = opts.and_then(|t| t.get::<Option<bool>>("expanded").ok().flatten()).unwrap_or(false);
                let entry_json = lua_to_json(&lua, entry).unwrap_or(J::Null);
                let params =
                    serde_json::to_value(proto::EntryRenderParams { kind: kind.clone(), entry: entry_json, expanded })
                        .unwrap_or(J::Null);
                invoke_render_callback(lua, weak, methods::ENTRY_RENDER, false, params, kind).await
            }
        })
        .map_err(internal_err)?;

    let register: Function = ui_svc.get("entry_renderer").map_err(internal_err)?;
    register.call_async::<Value>((ui_svc, conn.ctx.clone(), p.kind, render_fn)).await.map_err(internal_err)?;
    Ok(())
}

/// Register a Markdown transformer through the `ui` service, owned by `conn.ctx`.
pub(super) async fn register_markdown_transform(
    conn: &Rc<Conn>,
    p: proto::MarkdownRegisterTransformParams,
) -> Result<String, (i64, String)> {
    let host = &conn.host;
    let lua = host.lua();
    let ui_svc = host.service_table("ui").ok_or_else(|| (codes::INTERNAL_ERROR, "ui service not available".into()))?;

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
                if !conn.caps.borrow().renderers {
                    return Err(mlua::Error::runtime(
                        "the RPC host does not handle markdown.transform_call callbacks (capabilities.renderers)",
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
                let Some(v) = conn.call(methods::MARKDOWN_TRANSFORM_CALL, params).await else {
                    return Err(mlua::Error::runtime(format!("host markdown transform `{cb_id}` did not respond")));
                };
                let r: proto::MarkdownTransformResult = serde_json::from_value(v).map_err(|e| {
                    mlua::Error::runtime(format!("RPC host markdown.transform_call `{cb_id}` invalid result: {e}"))
                })?;
                Ok(Value::String(lua.create_string(&r.text)?))
            }
        })
        .map_err(internal_err)?;

    let register: Function = ui_svc.get("markdown_transform").map_err(internal_err)?;
    register.call_async::<Value>((ui_svc, conn.ctx.clone(), xform_fn, opts_val)).await.map_err(internal_err)?;
    Ok(id)
}
