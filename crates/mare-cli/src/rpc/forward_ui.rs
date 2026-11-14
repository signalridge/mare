//! `mare.ui.*` forwarded to the host while connected, restored on disconnect.

use super::*;

/// Forward mare.ui.select / input / confirm / notify to the host (restored on disconnect).
pub(super) fn forward_ui(conn: &Rc<Conn>) -> mlua::Result<()> {
    if !conn.saved_ui.borrow().is_empty() {
        return Ok(());
    }
    let lua = conn.host.lua();
    let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
    for k in ["select", "input", "confirm", "notify", "connected"] {
        conn.saved_ui.borrow_mut().push((k, ui.get::<Value>(k)?));
    }
    let w = Rc::downgrade(conn);
    ui.set(
        "connected",
        lua.create_function(move |_, ()| {
            Ok(w.upgrade().is_some_and(|conn| !conn.closed.get() && conn.caps.borrow().ui))
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "select",
        lua.create_async_function(move |_, t: Table| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(None) };
                let mut items = vec![];
                if let Some(list) = t.get::<Option<Table>>("items")? {
                    for v in list.sequence_values::<Value>() {
                        match v? {
                            Value::String(s) => items.push(proto::UiSelectItem {
                                label: s.to_str()?.to_string(),
                                detail: None,
                                disabled: None,
                            }),
                            Value::Table(it) => items.push(proto::UiSelectItem {
                                label: it.get::<Option<String>>("label")?.unwrap_or_default(),
                                detail: it.get("detail")?,
                                disabled: it.get("disabled")?,
                            }),
                            _ => {}
                        }
                    }
                }
                let body = match t.get::<Value>("body")? {
                    Value::String(b) => b.to_str()?.lines().map(str::to_string).collect(),
                    Value::Table(lines) => lines.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                    _ => vec![],
                };
                let params = proto::UiSelectParams {
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    body,
                    items,
                    selected: t.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1),
                };
                let r = conn.call(methods::UI_SELECT, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiSelectResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.index.map(|i| i + 1))
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "input",
        lua.create_async_function(move |_, t: Table| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(None) };
                let params = proto::UiInputParams {
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    placeholder: t.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                    secret: t.get::<Option<bool>>("secret")?.unwrap_or(false),
                };
                let r = conn.call(methods::UI_INPUT, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiInputResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.text)
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "confirm",
        lua.create_async_function(move |_, (prompt, default): (String, Option<bool>)| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(false) };
                let params = proto::UiConfirmParams { prompt, default };
                let r = conn.call(methods::UI_CONFIRM, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiConfirmResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.confirmed)
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "notify",
        lua.create_function(move |_, (text, level): (String, Option<String>)| {
            if let Some(conn) = w.upgrade() {
                conn.notify(
                    methods::UI_NOTIFY,
                    serde_json::to_value(proto::UiNotifyParams { text, level }).unwrap_or(J::Null),
                );
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

pub(super) fn restore_ui(conn: &Conn) {
    let saved = std::mem::take(&mut *conn.saved_ui.borrow_mut());
    if saved.is_empty() {
        return;
    }
    if let Ok(ui) = conn.host.lua().globals().get::<Table>("mare").and_then(|m| m.get::<Table>("ui")) {
        for (k, v) in saved {
            let _ = ui.set(k, v);
        }
    }
}
