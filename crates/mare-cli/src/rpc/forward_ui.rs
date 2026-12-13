//! `mare.ui.*` forwarded to the host while connected, restored on disconnect.

use mlua::LuaSerdeExt;
use std::cell::Cell;

use mare_binding::ui_wire::encode_node_or_string_json;
use mare_shared::cancel::cancel_or_pending;

use super::*;

#[derive(Default)]
struct SelectLiveState {
    items: Vec<proto::UiSelectItem>,
    tabs: Vec<proto::UiSelectTab>,
}

struct SelectTransfer {
    host: Arc<Host>,
    target: Rc<RefCell<(Weak<Conn>, Option<String>)>>,
    open: Rc<Cell<bool>>,
    on_highlight: Option<Function>,
    close_notify: Rc<tokio::sync::Notify>,
    live_state: Rc<RefCell<SelectLiveState>>,
}

impl SelectTransfer {
    fn register_on(&self, conn: &Rc<Conn>, has_open: bool) -> Option<String> {
        let needs_id = self.on_highlight.is_some() || has_open;
        let new_id = needs_id.then(|| {
            let n = conn.next_id.get();
            conn.next_id.set(n + 1);
            format!("sel-{n}")
        });
        {
            let mut prev = self.target.borrow_mut();
            if let (Some(prev_conn), Some(prev_id)) = (prev.0.upgrade(), prev.1.take()) {
                self.host.answerer.remove_active_select(prev_conn.id, &prev_id);
            }
            if let (Some(id), Some(cb)) = (new_id.as_ref(), self.on_highlight.as_ref()) {
                self.host.answerer.insert_active_select(conn.id, id.clone(), cb.clone());
            }
            *prev = (Rc::downgrade(conn), new_id.clone());
        }
        new_id
    }
}

struct SelectGuard {
    host: Arc<Host>,
    target: Rc<RefCell<(Weak<Conn>, Option<String>)>>,
    open: Rc<Cell<bool>>,
}

impl Drop for SelectGuard {
    fn drop(&mut self) {
        self.open.set(false);
        let mut prev = self.target.borrow_mut();
        if let (Some(conn), Some(id)) = (prev.0.upgrade(), prev.1.take()) {
            self.host.answerer.remove_active_select(conn.id, &id);
        }
    }
}

const UI_LUA_NAMESPACE: &str = "ui";

fn set_ui_sync_fn<F, A, R>(lua: &mlua::Lua, ui: &Table, name: &str, func: F) -> mlua::Result<()>
where
    F: Fn(&mlua::Lua, A) -> mlua::Result<R> + mlua::MaybeSend + 'static,
    A: mlua::FromLuaMulti,
    R: mlua::IntoLuaMulti,
{
    mare_shared::lua::reg::set_sync_fn(lua, ui, UI_LUA_NAMESPACE, name, func)
}

pub(super) fn ui_unavailable(conn: &Conn, host: &Host) -> bool {
    conn.closed.get()
        || (!conn.caps.borrow().ui && !host.shell.is_responder(conn.id))
        || !host.answerer.has_saved_ui(conn.id)
        || !access::authorize(conn, host, access::Op::Answerer).is_allowed()
}

fn map_call_result(res: Result<Option<J>, ()>) -> Result<J, &'static str> {
    match res {
        Err(()) => Err("cancelled"),
        Ok(None) => Err("unavailable"),
        Ok(Some(v)) => Ok(v),
    }
}

struct UiCallTarget<'a> {
    conn: &'a Rc<Conn>,
    host: &'a Arc<Host>,
    fallback_sid: &'a str,
}

async fn park_ui_answerer(
    conn: &Conn,
    host: &Arc<Host>,
    live_sid: &str,
    identity: &(Option<String>, String),
    cancel: Option<&tokio_util::sync::CancellationToken>,
    select_transfer: Option<&SelectTransfer>,
    open_fut: &mut Option<std::pin::Pin<Box<dyn std::future::Future<Output = mlua::Result<()>>>>>,
) -> Result<Option<(Rc<Conn>, u64)>, mlua::Error> {
    let select_close = select_transfer.map(|tr| (tr.open.as_ref(), tr.close_notify.as_ref()));
    let wait_fut = conn.rpc.wait_for_reattached_answerer_with_close(
        AnswererWaitKind::Ui,
        host,
        live_sid,
        identity,
        Some(conn.id),
        cancel,
        select_close,
    );
    tokio::pin!(wait_fut);
    loop {
        if let Some(fut) = open_fut.as_mut() {
            tokio::select! {
                biased;
                res = &mut wait_fut => return Ok(res),
                open_res = fut.as_mut() => {
                    *open_fut = None;
                    open_res?;
                    if select_transfer.is_some_and(|tr| !tr.open.get()) {
                        return Err(mlua::Error::external("cancelled"));
                    }
                }
            }
        } else {
            return Ok(wait_fut.await);
        }
    }
}

fn park_miss_error(
    cancel: Option<&tokio_util::sync::CancellationToken>,
    select_transfer: Option<&SelectTransfer>,
) -> mlua::Error {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        || select_transfer.is_some_and(|tr| !tr.open.get())
    {
        mlua::Error::external("cancelled")
    } else {
        mlua::Error::external("unavailable")
    }
}

fn can_park_ui(c: &Conn, rev: u64, host_key: usize) -> bool {
    !c.owns_process_lifecycle
        && !c.rpc.approval_reconnect_grace.get().is_zero()
        && !c.ui_revoked_on(host_key)
        && ((c.transport_dropped.get() && c.cap_revision.get() == rev) || c.replaced_on(host_key))
}

async fn call_ui_resilient(
    target: UiCallTarget<'_>,
    method: &str,
    mut params: J,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    select_transfer: Option<&SelectTransfer>,
    mut open_fut: Option<std::pin::Pin<Box<dyn std::future::Future<Output = mlua::Result<()>>>>>,
) -> Result<J, mlua::Error> {
    let UiCallTarget { conn, host, fallback_sid } = target;
    let identity = host.kernel.event_log().session_identity();
    let host_key = Arc::as_ptr(host) as usize;
    let has_open = open_fut.is_some();
    let mut cur_conn = Rc::clone(conn);
    let mut cur_cap_rev = cur_conn.cap_revision.get();

    loop {
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(mlua::Error::external("cancelled"));
        }
        if let Some(tr) = select_transfer
            && !tr.open.get()
        {
            return Err(mlua::Error::external("cancelled"));
        }
        if host.kernel.event_log().session_identity() != identity {
            return Err(mlua::Error::external("unavailable"));
        }
        let live_sid = current_session_id(host, fallback_sid);
        if ui_unavailable(&cur_conn, host) {
            if can_park_ui(&cur_conn, cur_cap_rev, host_key)
                && let Some((next_conn, next_rev)) =
                    park_ui_answerer(&cur_conn, host, &live_sid, &identity, cancel, select_transfer, &mut open_fut)
                        .await?
            {
                cur_conn = next_conn;
                cur_cap_rev = next_rev;
                continue;
            }
            return Err(park_miss_error(cancel, select_transfer));
        }

        if let Some(obj) = params.as_object_mut() {
            obj.insert("session_id".into(), J::String(live_sid.clone()));
            if let Some(tr) = select_transfer {
                {
                    let state = tr.live_state.borrow();
                    obj.insert("items".into(), serde_json::to_value(&state.items).unwrap_or(J::Null));
                    if state.tabs.is_empty() {
                        obj.remove("tabs");
                    } else {
                        obj.insert("tabs".into(), serde_json::to_value(&state.tabs).unwrap_or(J::Null));
                    }
                }
                match tr.register_on(&cur_conn, has_open) {
                    Some(sel_id) => {
                        obj.insert("select_id".into(), J::String(sel_id));
                    }
                    None => {
                        obj.remove("select_id");
                    }
                }
            }
        }

        let call_res = if let Some(tr) = select_transfer {
            let call_fut = cur_conn.call_with_timeout_for_session(method, &live_sid, params.clone(), None);
            tokio::pin!(call_fut);
            enum PollOut {
                Cancelled,
                Call(Option<J>),
            }
            let out = loop {
                if let Some(fut) = open_fut.as_mut() {
                    tokio::select! {
                        biased;
                        _ = cancel_or_pending(cancel) => break PollOut::Cancelled,
                        _ = tr.close_notify.notified() => break PollOut::Cancelled,
                        res = &mut call_fut => break PollOut::Call(res),
                        open_res = fut.as_mut() => {
                            open_fut = None;
                            open_res?;
                            if !tr.open.get() {
                                break PollOut::Cancelled;
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel_or_pending(cancel) => break PollOut::Cancelled,
                        _ = tr.close_notify.notified() => break PollOut::Cancelled,
                        res = &mut call_fut => break PollOut::Call(res),
                    }
                }
            };
            match out {
                PollOut::Cancelled => Err(()),
                PollOut::Call(v) => Ok(v),
            }
        } else {
            call_with_cancel(&cur_conn, &live_sid, method, params.clone(), cancel).await
        };

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(mlua::Error::external("cancelled"));
        }
        if let Some(tr) = select_transfer
            && !tr.open.get()
        {
            return Err(mlua::Error::external("cancelled"));
        }
        if host.kernel.event_log().session_identity() != identity {
            return Err(mlua::Error::external("unavailable"));
        }

        match map_call_result(call_res) {
            Ok(v) => {
                if cur_conn.cap_revision.get() != cur_cap_rev
                    || cur_conn.replaced_on(host_key)
                    || cur_conn.ui_revoked_on(host_key)
                    || ui_unavailable(&cur_conn, host)
                {
                    if can_park_ui(&cur_conn, cur_cap_rev, host_key)
                        && let Some((next_conn, next_rev)) = park_ui_answerer(
                            &cur_conn,
                            host,
                            &live_sid,
                            &identity,
                            cancel,
                            select_transfer,
                            &mut open_fut,
                        )
                        .await?
                    {
                        cur_conn = next_conn;
                        cur_cap_rev = next_rev;
                        continue;
                    }
                    return Err(park_miss_error(cancel, select_transfer));
                }
                return Ok(v);
            }
            Err("cancelled") => return Err(mlua::Error::external("cancelled")),
            Err(_) => {
                if can_park_ui(&cur_conn, cur_cap_rev, host_key)
                    && let Some((next_conn, next_rev)) =
                        park_ui_answerer(&cur_conn, host, &live_sid, &identity, cancel, select_transfer, &mut open_fut)
                            .await?
                {
                    cur_conn = next_conn;
                    cur_cap_rev = next_rev;
                    continue;
                }
                return Err(park_miss_error(cancel, select_transfer));
            }
        }
    }
}

fn dismiss_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("interrupted") => "interrupted",
        _ => "cancelled",
    }
}

fn ui_error_reason(e: &mlua::Error) -> String {
    if e.to_string().contains("cancelled") { "cancelled".to_string() } else { "unavailable".to_string() }
}

async fn rpc_text_prompt(
    conn: Option<Rc<Conn>>,
    host: Option<Arc<Host>>,
    session_id: &str,
    method: &str,
    params: J,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> (Option<String>, Option<String>) {
    let (Some(conn), Some(host)) = (conn.as_ref(), host.as_ref()) else {
        return (None, Some("unavailable".to_string()));
    };
    match call_ui_resilient(
        UiCallTarget { conn, host, fallback_sid: session_id },
        method,
        params,
        cancel.as_ref(),
        None,
        None,
    )
    .await
    {
        Err(reason) => (None, Some(ui_error_reason(&reason))),
        Ok(v) => {
            let proto::UiTextPromptResult { text, reason } = serde_json::from_value(v).unwrap_or_default();
            match text {
                Some(text) => (Some(text), None),
                None => (None, Some(dismiss_reason(reason.as_deref()).to_string())),
            }
        }
    }
}

async fn call_with_cancel(
    conn: &Conn,
    session_id: &str,
    method: &str,
    params: J,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<J>, ()> {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(());
    }
    let fut = conn.call_with_timeout_for_session(method, session_id, params, None);
    tokio::select! {
        r = fut => Ok(r),
        _ = cancel_or_pending(cancel) => Err(()),
    }
}

fn parse_select_item(lua: &mlua::Lua, v: Value) -> mlua::Result<Option<proto::UiSelectItem>> {
    match v {
        Value::String(s) => Ok(Some(proto::UiSelectItem { label: s.to_str()?.to_string(), ..Default::default() })),
        Value::Table(it) => {
            let item_id = match it.get::<Value>("item_id")? {
                Value::String(s) => Some(s.to_str()?.to_string()),
                Value::Integer(n) => Some(n.to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            let preview = encode_node_or_string_json(lua, it.get::<Value>("preview")?)?;
            let mut lines = vec![];
            if let Some(ls) = it.get::<Option<Table>>("lines")? {
                for lv in ls.sequence_values::<Value>() {
                    if let Some(w) = encode_node_or_string_json(lua, lv?)? {
                        lines.push(w);
                    }
                }
            }
            Ok(Some(proto::UiSelectItem {
                item_id,
                label: it.get::<Option<String>>("label")?.unwrap_or_default(),
                detail: it.get("detail")?,
                preview,
                header: it.get("header")?,
                disabled: it.get("disabled")?,
                checked: it.get::<Option<bool>>("checked")?.unwrap_or(false),
                lines,
            }))
        }
        _ => Ok(None),
    }
}

fn parse_select_items(lua: &mlua::Lua, list: Option<Table>) -> mlua::Result<Vec<proto::UiSelectItem>> {
    let mut items = vec![];
    if let Some(list) = list {
        for v in list.sequence_values::<Value>() {
            if let Some(item) = parse_select_item(lua, v?)? {
                items.push(item);
            }
        }
    }
    Ok(items)
}

fn parse_select_tabs(lua: &mlua::Lua, list: Option<Table>) -> mlua::Result<Vec<proto::UiSelectTab>> {
    let mut tabs = vec![];
    if let Some(list) = list {
        for v in list.sequence_values::<Value>() {
            if let Value::Table(tt) = v? {
                tabs.push(proto::UiSelectTab {
                    name: tt.get::<Option<String>>("name")?.unwrap_or_default(),
                    items: parse_select_items(lua, tt.get::<Option<Table>>("items")?)?,
                    selected: tt.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1),
                });
            }
        }
    }
    Ok(tabs)
}

fn make_select_handle(
    lua: &mlua::Lua,
    target: Rc<RefCell<(Weak<Conn>, Option<String>)>>,
    open: Rc<Cell<bool>>,
    close_notify: Rc<tokio::sync::Notify>,
    live_state: Rc<RefCell<SelectLiveState>>,
) -> mlua::Result<Table> {
    let handle = lua.create_table()?;
    let open_chk = open.clone();
    handle.set(
        "is_open",
        mare_shared::lua::reg::sync_fn(lua, "mare.SelectHandle:is_open", move |_, _: Value| Ok(open_chk.get()))?,
    )?;

    let target_upd = target.clone();
    let open_upd = open.clone();
    handle.set(
        "update",
        mare_shared::lua::reg::sync_fn(lua, "mare.SelectHandle:update", move |lua, (_self, t): (Value, Table)| {
            if !open_upd.get() {
                return Ok(false);
            }
            let tabs = parse_select_tabs(lua, t.get::<Option<Table>>("tabs")?)?;
            let items = if tabs.is_empty() {
                let items_tbl = match t.get::<Option<Table>>("items")? {
                    Some(tbl) => Some(tbl),
                    None => Some(t),
                };
                parse_select_items(lua, items_tbl)?
            } else {
                vec![]
            };
            {
                let mut state = live_state.borrow_mut();
                state.items = items.clone();
                state.tabs = tabs.clone();
            }
            let (conn, sid) = {
                let borrow = target_upd.borrow();
                (borrow.0.upgrade(), borrow.1.clone())
            };
            if let (Some(conn), Some(sid)) = (conn, sid)
                && !conn.closed.get()
            {
                let params = proto::UiSelectUpdateParams { select_id: sid, items, tabs };
                conn.notify(methods::UI_SELECT_UPDATE, serde_json::to_value(params).unwrap_or(J::Null));
            }
            Ok(true)
        })?,
    )?;

    handle.set(
        "close",
        mare_shared::lua::reg::sync_fn(lua, "mare.SelectHandle:close", move |_, _: Value| {
            if !open.get() {
                return Ok(false);
            }
            open.set(false);
            let (conn, sid) = {
                let borrow = target.borrow();
                (borrow.0.upgrade(), borrow.1.clone())
            };
            if let (Some(conn), Some(sid)) = (conn, sid)
                && !conn.closed.get()
            {
                let params = proto::UiSelectCloseParams { select_id: sid };
                conn.notify(methods::UI_SELECT_CLOSE, serde_json::to_value(params).unwrap_or(J::Null));
            }
            close_notify.notify_waiters();
            Ok(true)
        })?,
    )?;
    Ok(handle)
}

const FORWARDED_UI_KEYS: &[&str] = &["select", "input", "confirm", "connected", "can_respond", "editor", "questions"];

fn current_session_id(host: &Host, fallback: &str) -> String {
    host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty()).unwrap_or_else(|| fallback.to_owned())
}

/// Install RPC shell state mirroring and contract shell helpers once per `Host`.
pub(super) fn install_shell_mirror_on(rpc: &Rc<RpcRuntime>, session_id: &str, host: &Arc<Host>) -> mlua::Result<()> {
    if !host.shell.try_mark_mirror_installed() {
        return Ok(());
    }
    let lua = host.lua();
    let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
    let sid_owned = session_id.to_string();

    let wh = Arc::downgrade(host);
    set_ui_sync_fn(lua, &ui, "print", move |lua, v: Value| {
        // Validate & encode wire Node and emit projected `ui/print` without stderr fallback in `--rpc`.
        if let Some(host) = wh.upgrade() {
            let wire = encode_node_or_string_json(lua, v.clone())?;
            let text = mare_binding::ui::render_node_text(&host.ui, v, 80)?;
            host.spawn_ui_print_node(&text, wire);
        }
        Ok(())
    })?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let n_sid = sid_owned.clone();
    set_ui_sync_fn(lua, &ui, "notify", move |_, (text, level, opts): (String, Option<String>, Option<Value>)| {
        let id = match opts {
            Some(Value::Table(table)) => match table.get::<Value>("id")? {
                Value::String(s) => s.to_str().ok().as_deref().map(str::to_owned).filter(|s| !s.is_empty()),
                _ => None,
            },
            _ => None,
        };
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &n_sid);
            rpc.broadcast_ui(
                &host,
                methods::UI_NOTIFY,
                serde_json::to_value(proto::UiNotifyParams { session_id: Some(sid), text, level, id })
                    .unwrap_or(J::Null),
            );
        }
        Ok(())
    })?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let se_sid = sid_owned.clone();
    set_ui_sync_fn(lua, &ui, "set_editor", move |_, (text, opts): (String, Option<Table>)| {
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &se_sid);
            let (keep_draft, prepend) = match &opts {
                Some(o) => (
                    o.get::<Option<bool>>("keep_draft")?.unwrap_or(false),
                    o.get::<Option<bool>>("prepend")?.unwrap_or(false),
                ),
                None => (false, false),
            };
            let mut markers: Vec<String> = Vec::new();
            if let Some(tbl) = opts.as_ref().and_then(|o| o.get::<Option<Table>>("image_markers").ok().flatten()) {
                for v in tbl.sequence_values::<Value>() {
                    match v? {
                        Value::String(s) => markers.push(s.to_str()?.to_string()),
                        Value::Table(t) => {
                            if let Some(label) = t
                                .get::<Option<String>>("label")?
                                .or(t.get::<Option<String>>("text")?)
                                .filter(|s| !s.is_empty())
                            {
                                markers.push(label);
                            }
                        }
                        _ => {}
                    }
                }
            }
            let mut attachments: Vec<proto::UiEditorAttachment> = Vec::new();
            if let Some(tbl) = opts.as_ref().and_then(|o| o.get::<Option<Table>>("attachments").ok().flatten()) {
                for v in tbl.sequence_values::<Value>() {
                    if let Value::Table(t) = v?
                        && let Some(attachment_id) = t.get::<Option<String>>("attachment_id")?
                    {
                        attachments.push(proto::UiEditorAttachment {
                            attachment_id,
                            label: t.get("label")?,
                            mime_type: t.get("mime_type")?,
                            width: t.get("width")?,
                            height: t.get("height")?,
                        });
                    }
                }
            }
            let mut image_mimes: Vec<Option<String>> = Vec::new();
            if let Some(tbl) = opts.as_ref().and_then(|o| o.get::<Option<Table>>("images").ok().flatten()) {
                for v in tbl.sequence_values::<Value>() {
                    if let Value::Table(t) = v? {
                        let mime = t
                            .get::<Option<String>>("mime")?
                            .or(t.get::<Option<String>>("mime_type")?)
                            .filter(|s| !s.is_empty());
                        image_mimes.push(mime);
                    }
                }
            }
            if attachments.is_empty() && !image_mimes.is_empty() {
                let submission_id = uuid::Uuid::new_v4().simple();
                for (idx, mime_type) in image_mimes.into_iter().enumerate() {
                    let label = markers.get(idx).cloned().unwrap_or_else(|| format!("[Image #{}]", idx + 1));
                    attachments.push(proto::UiEditorAttachment {
                        attachment_id: format!("restored-image-{submission_id}-{}", idx + 1),
                        label: Some(label),
                        mime_type,
                        width: None,
                        height: None,
                    });
                }
            }
            if markers.is_empty() && !attachments.is_empty() {
                markers = attachments
                    .iter()
                    .enumerate()
                    .map(|(i, a)| a.label.clone().unwrap_or_else(|| format!("[Image #{}]", i + 1)))
                    .collect();
            }
            super::ui_bridge::validate_editor_attachments(Some(&markers), Some(&attachments))
                .map_err(|e| mlua::Error::runtime(e.message()))?;
            let (_changed, state) =
                host.shell.apply_set_editor(Some(&sid), &text, keep_draft, prepend, markers, attachments);
            rpc.broadcast_ui(
                &host,
                methods::UI_SET_EDITOR,
                serde_json::to_value(proto::UiSetEditorParams {
                    session_id: Some(sid.clone()),
                    text,
                    keep_draft,
                    prepend,
                })
                .unwrap_or(J::Null),
            );
            rpc.broadcast_editor_state(&sid, &host, &state);
        }
        Ok(())
    })?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let eh_sid = sid_owned.clone();
    set_ui_sync_fn(lua, &ui, "editor_hint", move |_, text: String| {
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &eh_sid);
            host.shell.set_editor_hint(&text);
            rpc.broadcast_ui(
                &host,
                methods::UI_EDITOR_HINT,
                serde_json::to_value(proto::UiEditorHintParams { session_id: Some(sid), text }).unwrap_or(J::Null),
            );
        }
        Ok(())
    })?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let ec_sid = sid_owned.clone();
    set_ui_sync_fn(lua, &ui, "editor_config", move |_, t: Table| {
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &ec_sid);
            let params = proto::UiEditorConfigParams {
                session_id: Some(sid),
                prompt: t.get("prompt")?,
                placeholder: t.get("placeholder")?,
                busy_placeholder: t.get("busy_placeholder")?,
                border: t.get("border")?,
            };
            host.shell.set_editor_config(&params);
            rpc.broadcast_ui(&host, methods::UI_EDITOR_CONFIG, serde_json::to_value(params).unwrap_or(J::Null));
        }
        Ok(())
    })?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let wid_sid = sid_owned.clone();
    set_ui_sync_fn(
        lua,
        &ui,
        "set_widget",
        move |lua, (id, slot, v, order): (String, Option<String>, Value, Option<i64>)| {
            let slot = match slot.as_deref() {
                Some(name) => mare_shared::layout::validate_widget_slot(name).map_err(mlua::Error::RuntimeError)?,
                None => "above-editor",
            };
            if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
                let sid = current_session_id(&host, &wid_sid);
                let node = encode_node_or_string_json(lua, v)?;
                let params = proto::UiWidgetParams {
                    session_id: Some(sid.clone()),
                    widget_id: id.clone(),
                    slot: slot.into(),
                    order: order.unwrap_or(0),
                    node,
                };
                host.shell.set_widget(&params);
                let payload = serde_json::to_value(&params).unwrap_or(J::Null);
                rpc.broadcast_component(&sid, &host, Some(methods::UI_WIDGET), &format!("widget:{id}"), payload);
            }
            Ok(())
        },
    )?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let st_sid = sid_owned.clone();
    set_ui_sync_fn(
        lua,
        &ui,
        "set_status",
        move |lua, (id, align, v, order, keep): (String, Option<String>, Value, Option<i64>, Option<bool>)| {
            let align = match align.as_deref() {
                Some(name) => mare_shared::layout::validate_status_align(name).map_err(mlua::Error::RuntimeError)?,
                None => "left",
            };
            if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
                let sid = current_session_id(&host, &st_sid);
                let node = encode_node_or_string_json(lua, v)?;
                let params = proto::UiStatusParams {
                    session_id: Some(sid.clone()),
                    status_id: id,
                    align: align.into(),
                    order: order.unwrap_or(0),
                    keep: keep.unwrap_or(false),
                    node,
                };
                host.shell.set_status(&params);
                let payload = serde_json::to_value(&params).unwrap_or(J::Null);
                rpc.broadcast_component(&sid, &host, Some(methods::UI_STATUS), "status", payload);
            }
            Ok(())
        },
    )?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let wk_sid = sid_owned.clone();
    set_ui_sync_fn(
        lua,
        &ui,
        "working",
        move |_, (label, detail, opts): (Option<String>, Option<String>, Option<Table>)| {
            let background = opts.and_then(|o| o.get::<Option<bool>>("background").ok().flatten()).unwrap_or(false);
            if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
                let sid = current_session_id(&host, &wk_sid);
                let snap = host.shell.set_working(label, detail, background);
                let payload = snap
                    .map(|s| serde_json::to_value(s).unwrap_or(J::Null))
                    .unwrap_or_else(|| json!({ "label": J::Null, "detail": J::Null, "background": false }));
                rpc.broadcast_takeover(&sid, &host, "working", payload);
            }
            Ok(())
        },
    )?;

    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let ov_sid = sid_owned.clone();
    set_ui_sync_fn(lua, &ui, "overlay", move |lua, (title, v, opts): (String, Value, Option<Table>)| {
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &ov_sid);
            let node = encode_node_or_string_json(lua, v)?;
            let open = node.is_some();
            let context = opts.and_then(|o| o.get::<Option<String>>("context").ok().flatten());
            let params =
                proto::UiOverlayParams { session_id: Some(sid.clone()), title, node, open, context, opening_id: None };
            let params = host.shell.set_overlay(&params);
            let payload = serde_json::to_value(&params).unwrap_or(J::Null);
            rpc.broadcast_component(&sid, &host, Some(methods::UI_OVERLAY), "overlay", payload);
        }
        Ok(())
    })?;

    let wh = Arc::downgrade(host);
    set_ui_sync_fn(lua, &ui, "flag", move |_, (name, value): (String, bool)| {
        if let Some(host) = wh.upgrade() {
            host.shell.set_flag(&name, value);
        }
        Ok(())
    })?;

    // Contract bridge helpers (`ui.frontend`) for `ui.update_editor`, `send_editor`, `set_external_editor`, `call_keymap`.
    let rpc_shell = lua.create_table()?;
    let wh = Arc::downgrade(host);
    rpc_shell.set(
        "editor_is_empty",
        mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
            Ok(wh.upgrade().is_none_or(|h| h.shell.editor_is_empty()))
        })?,
    )?;
    let wh = Arc::downgrade(host);
    rpc_shell.set(
        "is_working",
        mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
            Ok(wh.upgrade().is_some_and(|h| h.shell.is_working()))
        })?,
    )?;
    let wh = Arc::downgrade(host);
    rpc_shell.set(
        "interrupt",
        mare_shared::lua::reg::internal_async_fn(lua, move |lua, ed_empty: Option<bool>| {
            let wh = wh.clone();
            async move {
                let Some(host) = wh.upgrade() else {
                    return Ok(false);
                };
                let ev = lua.create_table()?;
                ev.set("editor_empty", ed_empty.unwrap_or_else(|| host.shell.editor_is_empty()))?;
                ev.set("handled", false)?;
                host.kernel.emit("key/interrupt", mlua::MultiValue::from_vec(vec![Value::Table(ev.clone())])).await;
                Ok(ev.get::<bool>("handled").unwrap_or(false))
            }
        })?,
    )?;
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let ue_sid = sid_owned.clone();
    rpc_shell.set(
        "update_editor",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (text, opts): (String, Value)| {
            let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) else {
                return Ok(Value::Nil);
            };
            let live_sid = current_session_id(&host, &ue_sid);
            let opts_json = mare_shared::lua::strict_lua_to_json(lua, opts)?;
            let res = super::ui_bridge::rpc_update_editor(&rpc, &host, &live_sid, text, opts_json);
            json_to_lua(lua, &res)
        })?,
    )?;
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let se_sid = sid_owned.clone();
    rpc_shell.set(
        "send_editor",
        mare_shared::lua::reg::internal_async_fn(
            lua,
            move |lua, (text, mode, atts, allow_empty): (Option<String>, Option<String>, Value, Option<bool>)| {
                let wr = wr.clone();
                let wh = wh.clone();
                let se_sid = se_sid.clone();
                async move {
                    let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) else {
                        return Ok(Value::Nil);
                    };
                    let live_sid = current_session_id(&host, &se_sid);
                    let raw_atts = if matches!(atts, Value::Nil) {
                        None
                    } else {
                        Some(mare_shared::lua::strict_lua_to_json(&lua, atts)?)
                    };
                    let res = super::ui_bridge::rpc_send_editor(
                        &rpc,
                        &host,
                        &live_sid,
                        text,
                        mode,
                        raw_atts,
                        allow_empty.unwrap_or(false),
                    )
                    .await;
                    json_to_lua(&lua, &res)
                }
            },
        )?,
    )?;
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let ee_sid = sid_owned.clone();
    rpc_shell.set(
        "set_external_editor",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (action, text): (String, Option<String>)| {
            let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) else {
                return Ok(Value::Nil);
            };
            let live_sid = current_session_id(&host, &ee_sid);
            let res = super::ui_bridge::rpc_set_external_editor(&rpc, &host, &live_sid, &action, text);
            json_to_lua(lua, &res)
        })?,
    )?;
    let wh = Arc::downgrade(host);
    let cd_sid = sid_owned.clone();
    rpc_shell.set(
        "claim_draft",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, draft_id: String| {
            let Some(host) = wh.upgrade() else {
                return Ok(Value::Nil);
            };
            let live_sid = current_session_id(&host, &cd_sid);
            let res = super::ui_bridge::rpc_claim_draft(&host, &live_sid, &draft_id);
            json_to_lua(lua, &res)
        })?,
    )?;
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let sd_sid = sid_owned;
    rpc_shell.set(
        "settle_draft",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (draft_id, action): (String, String)| {
            let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) else {
                return Ok(Value::Nil);
            };
            let live_sid = current_session_id(&host, &sd_sid);
            let res = super::ui_bridge::rpc_settle_draft(&rpc, &host, &live_sid, &draft_id, &action);
            json_to_lua(lua, &res)
        })?,
    )?;
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    rpc_shell.set(
        "get_select_preview",
        mare_shared::lua::reg::internal_async_fn(
            lua,
            move |lua, (caller_id, select_id, index, tab): (Option<u64>, String, usize, usize)| {
                let wr = wr.clone();
                let wh = wh.clone();
                async move {
                    let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) else {
                        return Ok(Value::Nil);
                    };
                    let Some(cb) = caller_id
                        .and_then(|cid| rpc.conn_id_for_ctx(&host, cid))
                        .and_then(|conn_id| host.answerer.get_active_select(conn_id, &select_id))
                    else {
                        return Ok(Value::Nil);
                    };
                    let v: Value = cb.call_async((index + 1, tab + 1)).await?;
                    let preview = mare_binding::ui_wire::encode_node_or_string_json(&lua, v)?;
                    let out = lua.create_table()?;
                    out.set("found", true)?;
                    if let Some(p) = preview {
                        out.set("preview", json_to_lua(&lua, &p)?)?;
                    }
                    Ok(Value::Table(out))
                }
            },
        )?,
    )?;
    ui.set("frontend", rpc_shell)?;

    Ok(())
}

/// Forward interactive `mare.ui.*` responder callbacks to `conn` while connected.
pub(super) fn forward_ui_on(conn: &Rc<Conn>, session_id: &str, host: &Arc<Host>, _ctx_id: u64) -> mlua::Result<()> {
    install_shell_mirror_on(&conn.rpc, session_id, host)?;
    if host.answerer.has_saved_ui(conn.id) {
        return Ok(());
    }
    let lua = host.lua();
    let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
    let mut saved = Vec::with_capacity(FORWARDED_UI_KEYS.len());
    for &k in FORWARDED_UI_KEYS {
        saved.push((k, ui.get::<Value>(k)?));
    }
    host.answerer.set_saved_ui(conn.id, ui.clone(), saved);

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    set_ui_sync_fn(lua, &ui, "connected", move |_, ()| {
        Ok(matches!((w.upgrade(), wh.upgrade()), (Some(c), Some(h)) if !ui_unavailable(&c, &h)))
    })?;

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    set_ui_sync_fn(lua, &ui, "can_respond", move |_, ()| {
        Ok(matches!((w.upgrade(), wh.upgrade()), (Some(c), Some(h)) if !ui_unavailable(&c, &h)))
    })?;

    let session_id = session_id.to_owned();
    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    let sid_cap = session_id.clone();
    ui.set(
        "select",
        mare_shared::lua::reg::async_fn(lua, "ui.select", move |lua, t: Table| {
            let w = w.clone();
            let wh = wh.clone();
            let sid_cap = sid_cap.clone();
            async move {
                let (Some(conn), Some(host)) = (w.upgrade(), wh.upgrade()) else {
                    return Ok((None, Some(Value::String(lua.create_string("unavailable")?)), None, None, None));
                };
                if ui_unavailable(&conn, &host)
                    && !can_park_ui(&conn, conn.cap_revision.get(), Arc::as_ptr(&host) as usize)
                {
                    return Ok((None, Some(Value::String(lua.create_string("unavailable")?)), None, None, None));
                }
                let items = parse_select_items(&lua, t.get::<Option<Table>>("items")?)?;
                let tabs = parse_select_tabs(&lua, t.get::<Option<Table>>("tabs")?)?;
                let body = match t.get::<Value>("body")? {
                    Value::String(b) => b.to_str()?.lines().map(|l| J::String(l.to_string())).collect(),
                    Value::Table(lines) => {
                        let mut out = vec![];
                        for lv in lines.sequence_values::<Value>() {
                            if let Some(w) = encode_node_or_string_json(&lua, lv?)? {
                                out.push(w);
                            }
                        }
                        out
                    }
                    _ => vec![],
                };
                let title_right = encode_node_or_string_json(&lua, t.get::<Value>("title_right")?)?;
                let mut keys = vec![];
                if let Some(ks) = t.get::<Option<Table>>("keys")? {
                    for kv in ks.sequence_values::<Value>() {
                        match kv? {
                            Value::String(s) => {
                                keys.push(proto::UiSelectKey { key: s.to_str()?.to_string(), label: None })
                            }
                            Value::Table(kt) => keys.push(proto::UiSelectKey {
                                key: kt.get::<Option<String>>("key")?.unwrap_or_default(),
                                label: kt.get("label")?,
                            }),
                            _ => {}
                        }
                    }
                }
                let on_highlight = t.get::<Option<Function>>("on_highlight")?;
                let on_open = t.get::<Option<Function>>("on_open")?;
                let open = Rc::new(Cell::new(true));
                let target = Rc::new(RefCell::new((Weak::new(), None)));
                let close_notify = Rc::new(tokio::sync::Notify::new());
                let live_state = Rc::new(RefCell::new(SelectLiveState { items, tabs }));
                let transfer = SelectTransfer {
                    host: host.clone(),
                    target: target.clone(),
                    open: open.clone(),
                    on_highlight: on_highlight.clone(),
                    close_notify: close_notify.clone(),
                    live_state: live_state.clone(),
                };
                let _guard = SelectGuard { host: host.clone(), target: target.clone(), open: open.clone() };
                let has_open = on_open.is_some();
                let select_id = transfer.register_on(&conn, has_open);

                let live_sid = current_session_id(&host, &sid_cap);
                let params = proto::UiSelectParams {
                    session_id: Some(live_sid.clone()),
                    select_id: select_id.clone(),
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    title_right,
                    body,
                    items: Vec::new(),
                    selected: t.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1),
                    multi: t.get::<Option<bool>>("multi")?.unwrap_or(false),
                    accept_label: t.get("accept_label")?,
                    allow_search: Some(t.get::<Option<bool>>("allow_search")?.unwrap_or(true)),
                    filter: t.get("filter")?,
                    tabs: Vec::new(),
                    tab: t.get::<Option<usize>>("tab")?.unwrap_or(1).saturating_sub(1),
                    kind: t.get("kind")?,
                    keys,
                    vim: t.get("vim")?,
                    has_highlight: on_highlight.as_ref().map(|_| true),
                };
                let cancel = mare_binding::task::checked_token(&t)?;
                if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                    return Ok((None, Some(Value::String(lua.create_string("cancelled")?)), None, None, None));
                }
                let payload = serde_json::to_value(params).unwrap_or(J::Null);
                let open_fut = if let (Some(f), Some(_)) = (on_open, select_id.as_ref()) {
                    let handle = make_select_handle(&lua, target, open, close_notify, live_state)?;
                    Some(Box::pin(async move { f.call_async::<()>(handle).await })
                        as std::pin::Pin<Box<dyn std::future::Future<Output = mlua::Result<()>>>>)
                } else {
                    None
                };
                let v = match call_ui_resilient(
                    UiCallTarget { conn: &conn, host: &host, fallback_sid: &sid_cap },
                    methods::UI_SELECT,
                    payload,
                    cancel.as_ref(),
                    Some(&transfer),
                    open_fut,
                )
                .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        let reason = if e.to_string().contains("cancelled") { "cancelled" } else { "unavailable" };
                        return Ok((None, Some(Value::String(lua.create_string(reason)?)), None, None, None));
                    }
                };
                let r: proto::UiSelectResult = serde_json::from_value(v).unwrap_or_default();
                let multi = t.get::<Option<bool>>("multi")?.unwrap_or(false);
                if (multi && r.selected_indices.is_none()) || (!multi && r.index.is_none() && r.key.is_none()) {
                    let reason = dismiss_reason(r.reason.as_deref());
                    return Ok((None, Some(Value::String(lua.create_string(reason)?)), None, None, None));
                }
                let selected = if multi {
                    let indices =
                        lua.create_sequence_from(r.selected_indices.unwrap_or_default().into_iter().map(|i| i + 1))?;
                    indices.set_metatable(Some(lua.array_metatable()))?;
                    Some(Value::Table(indices))
                } else {
                    r.index.map(|i| Value::Integer((i + 1) as i64))
                };
                Ok((selected, r.tab.map(|t| Value::Integer((t + 1) as i64)), r.key, r.filter, r.item_id))
            }
        })?,
    )?;

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    let sid_cap = session_id.clone();
    ui.set(
        "input",
        mare_shared::lua::reg::async_fn(lua, "ui.input", move |_, t: Table| {
            let w = w.clone();
            let wh = wh.clone();
            let sid_cap = sid_cap.clone();
            async move {
                let cancel = mare_binding::task::checked_token(&t)?;
                let live_sid =
                    wh.upgrade().map(|h| current_session_id(&h, &sid_cap)).unwrap_or_else(|| sid_cap.clone());
                let params = proto::UiInputParams {
                    session_id: Some(live_sid.clone()),
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    placeholder: t.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                    default: t.get("default")?,
                    secret: t.get::<Option<bool>>("secret")?.unwrap_or(false),
                };
                Ok(rpc_text_prompt(
                    w.upgrade(),
                    wh.upgrade(),
                    &live_sid,
                    methods::UI_INPUT,
                    serde_json::to_value(params).unwrap_or(J::Null),
                    cancel,
                )
                .await)
            }
        })?,
    )?;

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    let sid_cap = session_id.clone();
    ui.set(
        "editor",
        mare_shared::lua::reg::async_fn(lua, "ui.editor", move |_, t: Table| {
            let w = w.clone();
            let wh = wh.clone();
            let sid_cap = sid_cap.clone();
            async move {
                let cancel = mare_binding::task::checked_token(&t)?;
                if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                    return Ok((None, Some("cancelled".to_string())));
                }
                let live_sid =
                    wh.upgrade().map(|h| current_session_id(&h, &sid_cap)).unwrap_or_else(|| sid_cap.clone());
                let params = proto::UiEditorParams {
                    session_id: Some(live_sid.clone()),
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    prefill: t.get::<Option<String>>("prefill")?.unwrap_or_default(),
                };
                struct CallbackEditorGuard {
                    wh: std::sync::Weak<Host>,
                    rpc: std::rc::Weak<RpcRuntime>,
                    sid_cap: String,
                    active: bool,
                }
                impl Drop for CallbackEditorGuard {
                    fn drop(&mut self) {
                        if !self.active {
                            return;
                        }
                        if let Some(h) = self.wh.upgrade() {
                            let cur_sid = current_session_id(&h, &self.sid_cap);
                            if let Ok(st) = h.shell.set_callback_editor_active(Some(&cur_sid), false)
                                && let Some(rpc) = self.rpc.upgrade()
                            {
                                rpc.broadcast_editor_state(&cur_sid, &h, &st);
                            }
                        }
                    }
                }
                let mut guard = CallbackEditorGuard {
                    wh: wh.clone(),
                    rpc: w.upgrade().map(|c| Rc::downgrade(&c.rpc)).unwrap_or_default(),
                    sid_cap: sid_cap.clone(),
                    active: false,
                };
                if let (Some(c), Some(h)) = (w.upgrade(), wh.upgrade()) {
                    if ui_unavailable(&c, &h) && !can_park_ui(&c, c.cap_revision.get(), Arc::as_ptr(&h) as usize) {
                        return Ok((None, Some("unavailable".to_string())));
                    }
                    match h.shell.set_callback_editor_active(Some(&live_sid), true) {
                        Ok(st) => {
                            guard.active = true;
                            c.rpc.broadcast_editor_state(&live_sid, &h, &st);
                        }
                        Err(msg) => return Ok((None, Some(msg.to_string()))),
                    }
                }
                let res = rpc_text_prompt(
                    w.upgrade(),
                    wh.upgrade(),
                    &live_sid,
                    methods::UI_EDITOR,
                    serde_json::to_value(params).unwrap_or(J::Null),
                    cancel,
                )
                .await;
                drop(guard);
                Ok(res)
            }
        })?,
    )?;

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    let sid_cap = session_id.clone();
    ui.set(
        "questions",
        mare_shared::lua::reg::async_fn(lua, "ui.questions", move |lua, t: Table| {
            let w = w.clone();
            let wh = wh.clone();
            let sid_cap = sid_cap.clone();
            async move {
                let (Some(conn), Some(host)) = (w.upgrade(), wh.upgrade()) else {
                    return Ok((Value::Nil, Some("unavailable".to_string())));
                };
                if ui_unavailable(&conn, &host)
                    && !can_park_ui(&conn, conn.cap_revision.get(), Arc::as_ptr(&host) as usize)
                {
                    return Ok((Value::Nil, Some("unavailable".to_string())));
                }
                let mut questions = vec![];
                if let Some(list) = t.get::<Option<Table>>("questions")? {
                    for qv in list.sequence_values::<Value>() {
                        let Value::Table(qt) = qv? else { continue };
                        let mut options = vec![];
                        if let Some(opts) = qt.get::<Option<Table>>("options")? {
                            for ov in opts.sequence_values::<Value>() {
                                let Value::Table(ot) = ov? else { continue };
                                options.push(proto::UiQuestionOption {
                                    label: ot.get::<Option<String>>("label")?.unwrap_or_default(),
                                    description: ot.get("description")?,
                                    recommended: ot.get("recommended")?,
                                });
                            }
                        }
                        let preview = encode_node_or_string_json(&lua, qt.get::<Value>("preview")?)?;
                        let question_id = qt.get::<Option<String>>("question_id")?.unwrap_or_default();
                        questions.push(proto::UiQuestionItem {
                            question_id,
                            header: qt.get("header")?,
                            question: qt.get::<Option<String>>("question")?.unwrap_or_default(),
                            options,
                            multi_select: qt.get("multi_select")?,
                            allow_custom: qt.get("allow_custom")?,
                            allow_skip: qt.get("allow_skip")?,
                            preview,
                        });
                    }
                }
                let cancel = mare_binding::task::checked_token(&t)?;
                if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                    return Ok((Value::Nil, Some("cancelled".to_string())));
                }
                let live_sid = current_session_id(&host, &sid_cap);
                let params =
                    proto::UiQuestionsParams { session_id: Some(live_sid.clone()), title: t.get("title")?, questions };
                let r = match call_ui_resilient(
                    UiCallTarget { conn: &conn, host: &host, fallback_sid: &sid_cap },
                    methods::UI_QUESTIONS,
                    serde_json::to_value(params).unwrap_or(J::Null),
                    cancel.as_ref(),
                    None,
                    None,
                )
                .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        let reason = if e.to_string().contains("cancelled") { "cancelled" } else { "unavailable" };
                        return Ok((Value::Nil, Some(reason.to_string())));
                    }
                };
                let Ok(mut res) = serde_json::from_value::<proto::UiQuestionsResult>(r) else {
                    return Ok((Value::Nil, Some("ui.questions: invalid RPC response".to_string())));
                };
                if res.dismissed == Some(true) {
                    res.reason = Some(dismiss_reason(res.reason.as_deref()).to_string());
                }
                let v = json_to_lua(&lua, &serde_json::to_value(res).unwrap_or(J::Null))?;
                Ok((v, None))
            }
        })?,
    )?;

    let w = Rc::downgrade(conn);
    let wh = Arc::downgrade(host);
    let sid_cap = session_id;
    ui.set(
        "confirm",
        mare_shared::lua::reg::async_fn(
            lua,
            "ui.confirm",
            move |_, (prompt_or_tbl, default, opts): (Value, Option<bool>, Option<Table>)| {
                let w = w.clone();
                let wh = wh.clone();
                let sid_cap = sid_cap.clone();
                async move {
                    let (Some(conn), Some(host)) = (w.upgrade(), wh.upgrade()) else {
                        return Ok((Value::Nil, Some("unavailable".to_string())));
                    };
                    if ui_unavailable(&conn, &host)
                        && !can_park_ui(&conn, conn.cap_revision.get(), Arc::as_ptr(&host) as usize)
                    {
                        return Ok((Value::Nil, Some("unavailable".to_string())));
                    }
                    let (prompt, default, cancel) = match prompt_or_tbl {
                        Value::Table(t) => {
                            let p = t
                                .get::<Option<String>>("prompt")?
                                .or(t.get::<Option<String>>("title")?)
                                .unwrap_or_default();
                            let d = t.get::<Option<bool>>("default")?;
                            let c = mare_binding::task::checked_token(&t)?;
                            (p, d, c)
                        }
                        Value::String(s) => {
                            let c = opts.as_ref().map(mare_binding::task::checked_token).transpose()?.flatten();
                            (s.to_str()?.to_string(), default, c)
                        }
                        _ => return Ok((Value::Boolean(false), None)),
                    };
                    let live_sid = current_session_id(&host, &sid_cap);
                    let params = proto::UiConfirmParams { session_id: Some(live_sid), prompt, default };
                    let v = match call_ui_resilient(
                        UiCallTarget { conn: &conn, host: &host, fallback_sid: &sid_cap },
                        methods::UI_CONFIRM,
                        serde_json::to_value(params).unwrap_or(J::Null),
                        cancel.as_ref(),
                        None,
                        None,
                    )
                    .await
                    {
                        Ok(v) => v,
                        Err(reason) => return Ok((Value::Nil, Some(ui_error_reason(&reason)))),
                    };
                    let r: proto::UiConfirmResult = serde_json::from_value(v).unwrap_or_default();
                    match r.confirmed {
                        Some(b) if r.reason.as_deref() != Some("interrupted") => Ok((Value::Boolean(b), None)),
                        _ => Ok((Value::Nil, Some(dismiss_reason(r.reason.as_deref()).to_string()))),
                    }
                }
            },
        )?,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mare_shared::ui::UiCmd;

    /// Classification of every core `UiCmd` for RPC / external frontend boundaries.
    /// Exhaustive match intentionally has no wildcard so adding a `UiCmd` forces an explicit decision.
    #[derive(Debug, PartialEq, Eq)]
    enum RpcUiBoundary {
        SessionProjection(&'static str),
        RpcRequest(&'static str),
        RpcNotification(&'static str),
        LocalTuiOnly,
    }

    fn classify_ui_cmd(cmd: &UiCmd) -> RpcUiBoundary {
        match cmd {
            UiCmd::BlockPush { .. }
            | UiCmd::BlockUpdate { .. }
            | UiCmd::BlockFinish { .. }
            | UiCmd::BlockRemove { .. } => RpcUiBoundary::SessionProjection("item/*"),
            UiCmd::Widget { .. } => RpcUiBoundary::RpcNotification(methods::UI_WIDGET),
            UiCmd::Status { .. } => RpcUiBoundary::RpcNotification(methods::UI_STATUS),
            UiCmd::Working { .. } => RpcUiBoundary::SessionProjection("status/changed"),
            UiCmd::Notify { .. } => RpcUiBoundary::RpcNotification(methods::UI_NOTIFY),
            UiCmd::Select { .. } => RpcUiBoundary::RpcRequest(methods::UI_SELECT),
            UiCmd::SelectUpdate { .. } => RpcUiBoundary::RpcNotification(methods::UI_SELECT_UPDATE),
            UiCmd::SelectPreview { .. } => RpcUiBoundary::RpcRequest("ui.get_select_preview"),
            UiCmd::Input { .. } => RpcUiBoundary::RpcRequest(methods::UI_INPUT),
            UiCmd::CancelModal { .. } => RpcUiBoundary::RpcNotification(methods::UI_SELECT_CLOSE),
            UiCmd::SetEditor { .. } => RpcUiBoundary::RpcNotification(methods::UI_SET_EDITOR),
            UiCmd::EditorConfig { .. } => RpcUiBoundary::RpcNotification(methods::UI_EDITOR_CONFIG),
            UiCmd::EditorHint { .. } => RpcUiBoundary::RpcNotification(methods::UI_EDITOR_HINT),
            UiCmd::Print { .. } => RpcUiBoundary::SessionProjection("ui/print"),
            UiCmd::Overlay { .. } => RpcUiBoundary::RpcNotification(methods::UI_OVERLAY),
            UiCmd::TranscriptView { .. }
            | UiCmd::TranscriptClose { .. }
            | UiCmd::TranscriptClearDraft { .. }
            | UiCmd::Flag { .. }
            | UiCmd::SetBindings { .. }
            | UiCmd::SetBindingsBatch { .. }
            | UiCmd::SetContext { .. }
            | UiCmd::SetContextActive { .. }
            | UiCmd::EditorOp(_)
            | UiCmd::SyncEditorChanged
            | UiCmd::CompletionSourceRemoved { .. }
            | UiCmd::ThemeChanged
            | UiCmd::Redraw
            | UiCmd::ColorMode(_)
            | UiCmd::NotifyOs { .. }
            | UiCmd::Title { .. }
            | UiCmd::Clear
            | UiCmd::Exit
            | UiCmd::ExitForce
            | UiCmd::ExitGuard { .. }
            | UiCmd::Layout(_) => RpcUiBoundary::LocalTuiOnly,
        }
    }

    #[test]
    fn rpc_ui_cmd_exhaustive_guard_and_forwarded_keys() {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            classify_ui_cmd(&UiCmd::Input {
                title: "t".into(),
                placeholder: String::new(),
                default: String::new(),
                secret: false,
                reply: tx,
                modal_id: 1,
                approval_subagent_id: None,
                background: false,
            }),
            RpcUiBoundary::RpcRequest(methods::UI_INPUT)
        );
        assert_eq!(
            classify_ui_cmd(&UiCmd::Print { node: mare_shared::ui::Node::Empty }),
            RpcUiBoundary::SessionProjection("ui/print")
        );
        assert_eq!(classify_ui_cmd(&UiCmd::ThemeChanged), RpcUiBoundary::LocalTuiOnly);
        assert!(FORWARDED_UI_KEYS.contains(&"confirm"));
        assert!(FORWARDED_UI_KEYS.contains(&"questions"));
        assert!(FORWARDED_UI_KEYS.contains(&"select"));
        assert!(FORWARDED_UI_KEYS.contains(&"input"));
        assert!(FORWARDED_UI_KEYS.contains(&"editor"));
        assert_eq!(dismiss_reason(Some("interrupted")), "interrupted");
        assert_eq!(dismiss_reason(Some("cancelled")), "cancelled");
        assert_eq!(dismiss_reason(None), "cancelled");
    }
}
