//! Modal prompts (`select`, `approve`, `input`, `editor`, `questions`) and cancellation helpers.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mlua::{Lua, LuaSerdeExt, Table, Value};
use tokio::sync::oneshot;

use mare_shared::cancel::cancel_or_pending;
use mare_shared::i18n::{Bound, CORE_NS};
use mare_shared::lua::reg;
use mare_shared::style::Span;
use mare_shared::ui::Dismissed;

use super::{SelectItem, UiCmd, UiShared, node_from, spans_from};

pub(super) fn install(lua: &Lua, ui: &Table, shared: &Arc<UiShared>) -> mlua::Result<()> {
    macro_rules! sh {
        () => {
            shared.clone()
        };
    }

    // select{...} -> index or checked-index array, plus tab/key/filter; nil on dismissal.
    let s = sh!();
    reg::set_async_fn(lua, ui, "ui", "select", move |lua, t: Table| {
        let s = s.clone();
        async move {
            let _ = &lua;
            let title: String = t.get::<Option<String>>("title")?.unwrap_or_default();
            let theme = s.theme.read().unwrap().clone();
            // title_right = "Sort: Updated" (muted) | a ui.Line the plugin styled itself
            let title_right = match t.get::<Value>("title_right")? {
                Value::Nil => vec![],
                Value::String(r) => vec![Span::styled(r.to_str()?.to_string(), theme.style("MareMuted"))],
                v => spans_from(&theme, v)?,
            };
            // split = { ratio = 0.5, min = 76 }: the list's share of a wide popup
            let mut split = mare_shared::ui::SelectSplit::default();
            if let Some(sp) = t.get::<Option<Table>>("split")? {
                if let Some(r) = sp.get::<Option<f32>>("ratio")? {
                    split.ratio = r.clamp(0.1, 0.9);
                }
                if let Some(m) = sp.get::<Option<usize>>("min")? {
                    split.min = m;
                }
            }
            let parse_items = |list: Option<Table>| crate::ui_select::parse_items(&theme, list);
            let selected = t.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1);
            let multi = t.get::<Option<bool>>("multi")?.unwrap_or(false);
            let accept_label = t.get::<Option<String>>("accept_label")?;
            let allow_search = t.get::<Option<bool>>("allow_search")?.unwrap_or(true);
            let items = parse_items(t.get("items")?)?;
            // tabs = { {name=, items=, selected=}, ... }, tab = 1-based initial tab
            let tabs = crate::ui_select::parse_tabs(&theme, t.get("tabs")?)?;
            let tab = t.get::<Option<usize>>("tab")?.unwrap_or(1).saturating_sub(1);
            let kind = t.get::<Option<String>>("kind")?.unwrap_or_else(|| "list".into());
            let filter: String = t.get::<Option<String>>("filter")?.unwrap_or_default();
            // keys = { {key="w", label="write to file", allow_empty=false}, ... } (or plain "w")
            let mut keys: Vec<mare_shared::ui::SelectKey> = vec![];
            if let Some(list) = t.get::<Option<Table>>("keys")? {
                for v in list.sequence_values::<Value>() {
                    let (k, label, allow_empty) = match v? {
                        Value::String(s) => (s.to_str()?.to_string(), String::new(), false),
                        Value::Table(it) => (
                            it.get::<Option<String>>("key")?.unwrap_or_default(),
                            it.get::<Option<String>>("label")?.unwrap_or_default(),
                            it.get::<Option<bool>>("allow_empty")?.unwrap_or(false),
                        ),
                        _ => continue,
                    };
                    let normalized = s.normalize_key(&k);
                    if mare_shared::bindings::is_reserved(&normalized) {
                        return Err(mlua::Error::runtime(format!(
                            "mare.ui.select: {normalized} is reserved by the core"
                        )));
                    }
                    // "tab": Tab (works while searching too); "ctrl+d": kept as the control
                    // character (works while searching)
                    if k.eq_ignore_ascii_case("tab") {
                        keys.push(mare_shared::ui::SelectKey { key: '\t', label, allow_empty });
                    } else if let Some(c) = k.strip_prefix("ctrl+").and_then(|r| {
                        let mut it = r.chars();
                        it.next().filter(|c| c.is_ascii_alphabetic() && it.next().is_none())
                    }) {
                        keys.push(mare_shared::ui::SelectKey {
                            key: ((c.to_ascii_lowercase() as u8) & 0x1f) as char,
                            label,
                            allow_empty,
                        });
                    } else if let Some(c) = k.chars().next().filter(|_| k.chars().count() == 1) {
                        keys.push(mare_shared::ui::SelectKey { key: c, label, allow_empty });
                    }
                }
            }
            // body = "text" | { "line", ... }: explanatory lines above the options
            let body: Vec<String> = match t.get::<Value>("body")? {
                Value::String(b) => b.to_str()?.lines().map(str::to_string).collect(),
                Value::Table(l) => l.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                _ => vec![],
            };
            let vim = t.get::<Option<bool>>("vim")?.unwrap_or(false);
            let background = t.get::<Option<bool>>("background")?.unwrap_or(false);
            let preserve_selection = t.get::<Option<bool>>("preserve_selection")?.unwrap_or(false);
            // on_highlight(index, tab) -> node | nil: a preview pane computed only for the
            // item the user is on (1-based, like the reply)
            let on_highlight = t.get::<Option<mlua::Function>>("on_highlight")?;
            let (htx, hrx) = tokio::sync::mpsc::unbounded_channel::<(usize, usize, u64)>();
            let highlight = on_highlight.is_some().then_some(htx);
            // on_open(sel): the handle whose :update(items) replaces the items in place
            let on_open = t.get::<Option<mlua::Function>>("on_open")?;
            let cancel = crate::task::checked_token(&t)?;
            if !s.can_respond() {
                return Ok((None, Some(Value::String(lua.create_string("unavailable")?)), None, None, None));
            }
            if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return Ok((None, Some(Value::String(lua.create_string("cancelled")?)), None, None, None));
            }
            let token = if on_open.is_some() { s.next_id.fetch_add(1, Ordering::Relaxed) } else { 0 };
            let modal_id = s.next_id.fetch_add(1, Ordering::Relaxed);
            let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (tx, mut rx) = oneshot::channel();
            let cmd = UiCmd::Select {
                title,
                title_right,
                split,
                items,
                selected,
                multi,
                accept_label,
                allow_search,
                filter,
                tabs,
                tab,
                kind,
                keys,
                body,
                vim,
                highlight,
                reply: tx,
                token,
                modal_id,
                approval: false,
                approval_subagent_id: None,
                background,
                preserve_selection,
            };
            if !s.send(cmd) {
                open.store(false, Ordering::SeqCst);
                return Ok((None, Some(Value::String(lua.create_string("unavailable")?)), None, None, None));
            }
            let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: Some(open) };
            let mut early_reply: Option<Result<Result<mare_shared::ui::SelectReply, Dismissed>, ()>> = None;
            if let Some(f) = &on_open {
                let handle = crate::ui_select::SelectHandle {
                    token,
                    ui: s.clone(),
                    open: guard.open.as_ref().expect("set").clone(),
                };
                let open_fut = f.call_async::<()>(handle);
                tokio::select! {
                    biased;
                    _ = cancel_or_pending(cancel.as_ref()) => {
                        return Ok((None, Some(Value::String(lua.create_string("cancelled")?)), None, None, None));
                    }
                    r = &mut rx => {
                        guard.armed = false;
                        early_reply = Some(Ok(r.unwrap_or(Err(Dismissed::Cancelled))));
                    }
                    res = open_fut => {
                        res?;
                    }
                }
            }
            let reply_res = match early_reply {
                Some(r) => r,
                None => {
                    wait_select_with_guard(&s, &mut guard, rx, on_highlight.as_ref(), Some(hrx), cancel.as_ref()).await
                }
            };
            drop(guard);
            // -> index (1-based), tab (1-based), key (when an extra key chose the item), and
            // the search text then (re-open a picker after an action without losing it)
            Ok(match reply_res {
                Err(()) => (None, Some(Value::String(lua.create_string("cancelled")?)), None, None, None),
                Ok(Ok(r)) => {
                    // a Ctrl key comes back as "ctrl+d", the way it was asked for
                    let key = r.key.map(|c| {
                        if c == '\t' {
                            "tab".to_string()
                        } else if (c as u32) < 0x20 {
                            format!("ctrl+{}", ((c as u8) | 0x60) as char)
                        } else {
                            c.to_string()
                        }
                    });
                    let selected = if multi {
                        let indices = lua.create_sequence_from(r.selected_indices.into_iter().map(|i| i + 1))?;
                        indices.set_metatable(Some(lua.array_metatable()))?;
                        Value::Table(indices)
                    } else if r.no_item {
                        Value::Nil
                    } else {
                        Value::Integer((r.index + 1) as i64)
                    };
                    (Some(selected), Some(Value::Integer((r.tab + 1) as i64)), key, Some(r.filter), r.item_id)
                }
                Ok(Err(reason)) => (None, Some(Value::String(lua.create_string(reason.as_str())?)), None, None, None),
            })
        }
    })?;
    // Dedicated human-approval prompt: native code owns the
    // title, action summary, and choice/key mapping so no caller can disguise "Allow" as "Deny".
    let s = sh!();
    reg::set_async_fn(lua, ui, "ui", "approve", move |lua, t: Table| {
        let s = s.clone();
        async move {
            let binding_tbl = t
                .get::<Option<Table>>("approval_binding")?
                .ok_or_else(|| mlua::Error::runtime("approval_binding is required"))?;
            let binding = crate::approval::Binding::from_lua(&lua, binding_tbl)?;
            let snapshot = crate::approval::get_snapshot(&lua, &binding)
                .ok_or_else(|| mlua::Error::runtime("unknown or expired approval binding"))?;
            if let Some(caller_args) = match t.get::<Value>("approval_arguments")? {
                Value::Nil => None,
                value => Some(mare_shared::lua::strict_lua_to_json(&lua, value)?),
            } && caller_args != snapshot.arguments
            {
                return Err(mlua::Error::runtime("approval_arguments do not match immutable approval snapshot"));
            }
            if let Some(caller_tool) = t.get::<Option<String>>("tool")?
                && caller_tool != snapshot.tool
            {
                return Err(mlua::Error::runtime("approval tool does not match immutable approval snapshot"));
            }
            if let Some(caller_unconfined) = t.get::<Option<bool>>("unconfined")?
                && caller_unconfined != snapshot.unconfined
            {
                return Err(mlua::Error::runtime(
                    "approval unconfined flag does not match immutable approval snapshot",
                ));
            }
            if let Some(caller_protected) = t.get::<Option<bool>>("protected_arguments")?
                && caller_protected != snapshot.protected_arguments
            {
                return Err(mlua::Error::runtime(
                    "approval protected_arguments flag does not match immutable approval snapshot",
                ));
            }
            let caller_origin = match t.get::<Value>("origin")? {
                Value::Nil => None,
                value => Some(mare_shared::lua::strict_lua_to_json(&lua, value)?),
            };
            if let Some(caller_origin) = caller_origin
                && snapshot.origin.as_ref() != Some(&caller_origin)
            {
                return Err(mlua::Error::runtime("approval origin does not match immutable approval snapshot"));
            }
            let raw_choices =
                t.get::<Table>("choices")?.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?;
            if raw_choices.is_empty() {
                return Err(mlua::Error::runtime("approval choices must not be empty"));
            }
            if snapshot.protected_arguments
                && raw_choices.iter().any(|c| matches!(c.as_str(), "allow_session" | "allow_amend"))
            {
                return Err(mlua::Error::runtime(
                    "protected_arguments cannot be approved for session or rule amendment",
                ));
            }
            let scoped = snapshot.scoped;
            let amendment_desc = snapshot.amendment_description.clone();
            let is_subagent = snapshot.origin.is_some();
            let has_wider_session_scope = has_wider_session_scope(&snapshot);
            let tx = s.i18n.bind(CORE_NS);
            let allow_session_label = allow_session_choice_label(&snapshot, tx);
            let theme = s.theme.read().unwrap().clone();
            let preview = match t.get::<Value>("preview")? {
                Value::Nil => None,
                v => node_from(&theme, v).ok(),
            };
            let (title, body) = build_approval_presentation(&snapshot, &raw_choices, preview.is_some(), tx);
            let arguments = snapshot.arguments;
            let mut choices = Vec::new();
            let mut items = Vec::new();
            let mut keys: Vec<mare_shared::ui::SelectKey> = Vec::new();
            let mut by_key: HashMap<char, String> = HashMap::new();
            for choice in raw_choices {
                let (label, detail, key_char, key_label) = match choice.as_str() {
                    "allow" if scoped => (
                        tx.tr("Allow requested access for this turn (y)"),
                        Some(tx.tr("reused by later commands until this turn ends")),
                        Some('y'),
                        tx.tr("this turn"),
                    ),
                    "allow" => (tx.tr("Allow once (y)"), None, Some('y'), tx.tr("allow once")),
                    "allow_session" => (
                        allow_session_label.clone(),
                        scoped.then(|| tx.tr("reused by later commands until session ends or permissions change")),
                        Some('a'),
                        tx.tr("this session"),
                    ),
                    "allow_amend" => {
                        let rule = snapshot
                            .amendment_rule
                            .as_ref()
                            .map(|r| {
                                mare_shared::ansi::display_label(&crate::approval::describe_rule_i18n(r, tx), true)
                            })
                            .or_else(|| amendment_desc.as_deref().map(|d| mare_shared::ansi::display_label(d, true)))
                            .unwrap_or_else(|| tx.tr("this rule").into_owned());
                        let label = tx.trf("Allow and remember (A): {rule}", &[("rule", &rule)]);
                        (label.into(), None, Some('A'), tx.tr("remember"))
                    }
                    "deny" if is_subagent => (
                        tx.tr("Deny, and tell the model why (n) — affects only this subagent"),
                        None,
                        Some('n'),
                        tx.tr("deny"),
                    ),
                    "deny" => (tx.tr("Deny, and tell the model why (n)"), None, Some('n'), tx.tr("deny")),
                    // no key: Ctrl+C is the core's
                    "abort" if is_subagent => {
                        (tx.tr("Deny and stop this turn (ctrl+c) — stops only this subagent"), None, None, "".into())
                    }
                    "abort" => (tx.tr("Deny and stop this turn (ctrl+c)"), None, None, "".into()),
                    other => return Err(mlua::Error::runtime(format!("invalid approval choice: {other}"))),
                };
                choices.push(choice.clone());
                items.push(SelectItem {
                    label: label.into_owned(),
                    detail: detail.map(Cow::into_owned),
                    preview: preview.clone(),
                    ..Default::default()
                });
                if let Some(key_char) = key_char {
                    keys.push(mare_shared::ui::SelectKey::new(key_char, key_label));
                    by_key.insert(key_char, choice);
                }
            }
            // Ctrl+C is reserved by the core and interrupts the modal before key dispatch.
            keys.push(mare_shared::ui::SelectKey::new('\u{3}', tx.tr("interrupt")));
            let cancel = crate::task::checked_token(&t)?;
            if !s.can_respond() || cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return Ok((None::<String>, None::<String>));
            }
            let modal_id = s.next_id.fetch_add(1, Ordering::Relaxed);
            let (reply_tx, rx) = oneshot::channel();
            let approval_subagent_id = snapshot
                .origin
                .as_ref()
                .and_then(|o| o.get("subagent_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let cmd = UiCmd::Select {
                title,
                title_right: vec![],
                split: if has_wider_session_scope {
                    mare_shared::ui::SelectSplit { ratio: 0.52, min: 57 }
                } else {
                    mare_shared::ui::SelectSplit { ratio: 0.46, min: 50 }
                },
                items,
                selected: 0,
                multi: false,
                accept_label: Some(tx.tr("confirm").into_owned()),
                allow_search: false,
                filter: String::new(),
                tabs: vec![],
                tab: 0,
                kind: "list".into(),
                keys,
                body,
                vim: false,
                highlight: None,
                reply: reply_tx,
                token: 0,
                modal_id,
                approval: true,
                approval_subagent_id,
                background: false,
                preserve_selection: false,
            };
            if !s.send(cmd) {
                return Ok((None::<String>, None::<String>));
            }
            let reply = match wait_select(&s, modal_id, rx, None, None, cancel.as_ref()).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(Dismissed::Interrupted)) => return Ok((Some("abort".to_string()), None)),
                Ok(Err(Dismissed::Cancelled)) | Err(()) => return Ok((None, None)),
            };
            let decision = if let Some(k) = reply.key {
                by_key.get(&k).cloned().unwrap_or_else(|| "deny".into())
            } else {
                choices.get(reply.index).cloned().unwrap_or_else(|| "deny".into())
            };
            let human_approval = if matches!(decision.as_str(), "allow" | "allow_session" | "allow_amend") {
                Some(crate::approval::issue(&lua, binding, arguments, &decision))
            } else {
                None
            };
            Ok((Some(decision), human_approval))
        }
    })?;
    // input{title, placeholder, default, secret, cancel} -> string | nil
    let s = sh!();
    reg::set_async_fn(lua, ui, "ui", "input", move |_, t: Table| {
        let s = s.clone();
        async move { run_input_modal(&s, t, false).await }
    })?;
    // editor{title, prefill, cancel} -> string | nil
    let s = sh!();
    reg::set_async_fn(lua, ui, "ui", "editor", move |_, t: Table| {
        let s = s.clone();
        async move { run_input_modal(&s, t, true).await }
    })?;
    // questions{title, questions, cancel} -> result | nil, err
    let s = sh!();
    reg::set_async_fn(lua, ui, "ui", "questions", move |lua, t: Table| {
        let s = s.clone();
        async move { crate::ui_questions::run_questions(&lua, &s, t).await }
    })?;
    Ok(())
}

struct ModalCancelGuard {
    ui: Arc<UiShared>,
    modal_id: u64,
    armed: bool,
    open: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Drop for ModalCancelGuard {
    fn drop(&mut self) {
        if let Some(open) = &self.open {
            open.store(false, Ordering::SeqCst);
        }
        if self.armed && self.modal_id != 0 {
            self.ui.send(UiCmd::CancelModal { modal_id: self.modal_id });
        }
    }
}

/// Wait for a `Select` reply, supporting `on_highlight` updates and `cancel` token.
/// Returns `Err(())` if cancelled by `cancel`, `Ok(reply)` otherwise.
pub(crate) async fn wait_select(
    s: &Arc<UiShared>,
    modal_id: u64,
    rx: oneshot::Receiver<Result<mare_shared::ui::SelectReply, Dismissed>>,
    on_highlight: Option<&mlua::Function>,
    hrx: Option<tokio::sync::mpsc::UnboundedReceiver<(usize, usize, u64)>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Result<mare_shared::ui::SelectReply, Dismissed>, ()> {
    let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: None };
    wait_select_with_guard(s, &mut guard, rx, on_highlight, hrx, cancel).await
}

async fn wait_select_with_guard(
    s: &Arc<UiShared>,
    guard: &mut ModalCancelGuard,
    mut rx: oneshot::Receiver<Result<mare_shared::ui::SelectReply, Dismissed>>,
    on_highlight: Option<&mlua::Function>,
    mut hrx: Option<tokio::sync::mpsc::UnboundedReceiver<(usize, usize, u64)>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Result<mare_shared::ui::SelectReply, Dismissed>, ()> {
    loop {
        tokio::select! {
            r = &mut rx => {
                guard.armed = false;
                break Ok(r.unwrap_or(Err(Dismissed::Cancelled)));
            }
            _ = cancel_or_pending(cancel) => {
                break Err(());
            }
            Some((tab, index, revision)) = async {
                match hrx.as_mut() {
                    Some(ch) => ch.recv().await,
                    None => std::future::pending().await,
                }
            }, if on_highlight.is_some() => {
                let (mut tab, mut index, mut revision) = (tab, index, revision);
                if let Some(ch) = hrx.as_mut() {
                    while let Ok((t2, i2, r2)) = ch.try_recv() {
                        (tab, index, revision) = (t2, i2, r2);
                    }
                }
                let f = on_highlight.expect("checked");
                let hl_fut = f.call_async::<Value>((index + 1, tab + 1));
                tokio::select! {
                    r = &mut rx => {
                        guard.armed = false;
                        break Ok(r.unwrap_or(Err(Dismissed::Cancelled)));
                    }
                    _ = cancel_or_pending(cancel) => {
                        break Err(());
                    }
                    hl_res = hl_fut => {
                        if let Ok(v) = hl_res
                            && !v.is_nil()
                            && let Ok(node) = node_from(&s.theme.read().unwrap().clone(), v)
                        {
                            s.send(UiCmd::SelectPreview { modal_id: guard.modal_id, revision, tab, index, node });
                        }
                    }
                }
            }
        }
    }
}

/// Wait for an `Input` reply with `cancel` token support.
/// Returns `Err(())` if cancelled by `cancel`, `Ok(text)` otherwise.
pub(crate) async fn wait_input(
    s: &Arc<UiShared>,
    modal_id: u64,
    mut rx: oneshot::Receiver<Result<String, Dismissed>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Result<String, Dismissed>, ()> {
    let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: None };
    let res = tokio::select! {
        r = &mut rx => {
            guard.armed = false;
            Ok(r.unwrap_or(Err(Dismissed::Cancelled)))
        }
        _ = cancel_or_pending(cancel) => Err(()),
    };
    drop(guard);
    res
}

async fn run_input_modal(
    s: &Arc<UiShared>,
    t: Table,
    is_editor: bool,
) -> mlua::Result<(Option<String>, Option<String>)> {
    let cancel = crate::task::checked_token(&t)?;
    if !s.can_respond() {
        return Ok((None, Some("unavailable".to_string())));
    }
    if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Ok((None, Some("cancelled".to_string())));
    }
    let modal_id = s.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    let default = if is_editor {
        t.get::<Option<String>>("prefill")?.unwrap_or_default()
    } else {
        t.get::<Option<String>>("default")?.unwrap_or_default()
    };
    let placeholder = t.get::<Option<String>>("placeholder")?.unwrap_or_default();
    let secret = if is_editor { false } else { t.get::<Option<bool>>("secret")?.unwrap_or(false) };
    let background = t.get::<Option<bool>>("background")?.unwrap_or(false);
    let approval_subagent_id = t.get::<Option<String>>("subagent_id")?;
    let ok = s.send(UiCmd::Input {
        title: t.get::<Option<String>>("title")?.unwrap_or_default(),
        placeholder,
        default,
        secret,
        reply: tx,
        modal_id,
        approval_subagent_id,
        background,
    });
    if !ok {
        return Ok((None, Some("unavailable".to_string())));
    }
    Ok(match wait_input(s, modal_id, rx, cancel.as_ref()).await {
        Ok(Ok(text)) => (Some(text), None),
        Ok(Err(reason)) => (None, Some(reason.as_str().to_string())),
        Err(()) => (None, Some("cancelled".to_string())),
    })
}

pub fn non_empty_str<'a>(obj: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// Format subagent origin into `(primary_name, requester_detail)` without repeating identical
/// label/phase/task segments (e.g. when a subagent has only a description).
fn format_origin(origin: &serde_json::Value, tx: Bound<'_>) -> (String, String) {
    let clean = |s: &str| mare_shared::ansi::display_label(s, true);
    let primary = non_empty_str(origin, "label")
        .or_else(|| non_empty_str(origin, "name"))
        .or_else(|| non_empty_str(origin, "agent_id"))
        .or_else(|| non_empty_str(origin, "subagent_id"))
        .map(clean)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| tx.tr("sub-agent").into_owned());
    let mut parts = vec![primary.clone()];
    let mut push_unique = |part: String| {
        if !part.is_empty() && !parts.iter().any(|existing| existing == &part) {
            parts.push(part);
        }
    };
    if let Some(run_id) = non_empty_str(origin, "run_id") {
        push_unique(tx.trf("run {id}", &[("id", &clean(run_id))]));
    }
    if let Some(phase) = non_empty_str(origin, "phase") {
        push_unique(clean(phase));
    }
    if let Some(task) = non_empty_str(origin, "task") {
        push_unique(clean(task));
    }
    let mut detail = parts.join(" · ");
    if let Some(agent_id) = non_empty_str(origin, "agent_id").map(clean).filter(|s| !s.is_empty())
        && !parts.iter().any(|p| p == &agent_id)
    {
        use std::fmt::Write as _;
        let _ = write!(detail, " (id: {agent_id})");
    }
    (primary, detail)
}

fn format_approval_duration(snapshot: &crate::approval::Snapshot, raw_choices: &[String], tx: Bound<'_>) -> String {
    let has = |name: &str| raw_choices.iter().any(|c| c == name);
    let mut scopes = Vec::new();
    if has("allow") {
        scopes.push(if snapshot.scoped {
            tx.tr("this turn (y, expires on turn end)")
        } else {
            tx.tr("once (y, this call)")
        });
    }
    if has("allow_session") {
        scopes.push(if snapshot.origin.is_some() {
            tx.tr("this subagent session (a, until subagent ends or until the permission preset changes)")
        } else {
            tx.tr("this session (a, until session ends or until the permission preset changes)")
        });
    }
    if has("allow_amend") {
        scopes.push(tx.tr("remember rule (A)"));
    }
    if scopes.is_empty() {
        return tx.tr("none").into_owned();
    }
    let scopes = scopes.join(" · ");
    if snapshot.protected_arguments {
        return tx.trf("{scope} (protected arguments: once only)", &[("scope", &scopes)]);
    }
    scopes
}

/// A non-`all` `sandbox_permissions` escalation on a shell tool is merged into
/// `P.approved.session` on `allow_session` and reused by subsequent commands, unlike exact-call
/// session caching (see `permissions/approvals.lua`).
fn reusable_sandbox_scope(arguments: &serde_json::Value) -> Option<&str> {
    non_empty_str(arguments, "sandbox_permissions").filter(|s| !matches!(*s, "all" | "danger-full-access"))
}

fn has_additional_permissions(snapshot: &crate::approval::Snapshot) -> bool {
    snapshot.requested_permissions.is_some()
        || snapshot.arguments.get("additional_permissions").is_some_and(serde_json::Value::is_object)
}

fn snapshot_command(snapshot: &crate::approval::Snapshot) -> Option<Cow<'_, str>> {
    if let Some(argv) = snapshot.command_argv.as_deref()
        && let Some(joined) = crate::approval::format_argv(argv)
    {
        return Some(Cow::Owned(joined));
    }
    snapshot
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| non_empty_str(&snapshot.arguments, "command"))
        .map(Cow::Borrowed)
}

fn snapshot_requested_access(snapshot: &crate::approval::Snapshot) -> Option<&str> {
    snapshot
        .approval_scope
        .as_ref()
        .and_then(|s| non_empty_str(s, "requested_access"))
        .or_else(|| reusable_sandbox_scope(&snapshot.arguments))
}

fn has_wider_session_scope(snapshot: &crate::approval::Snapshot) -> bool {
    if let Some(kind) = snapshot.approval_scope.as_ref().and_then(|s| s.get("kind")).and_then(serde_json::Value::as_str)
    {
        return matches!(kind, "additional_permissions" | "sandbox_permissions");
    }
    has_additional_permissions(snapshot) || reusable_sandbox_scope(&snapshot.arguments).is_some()
}

fn allow_session_choice_label(snapshot: &crate::approval::Snapshot, tx: Bound<'_>) -> Cow<'static, str> {
    if let Some(kind) = snapshot.approval_scope.as_ref().and_then(|s| s.get("kind")).and_then(serde_json::Value::as_str)
    {
        return match kind {
            "scoped_subagent" => tx.tr("Allow requested access for this subagent session (a)"),
            "scoped" => tx.tr("Allow requested access for this session (a)"),
            "additional_permissions" => tx.tr("Allow call & requested access for this session (a)"),
            "sandbox_permissions" => tx.tr("Allow command & requested access for this session (a)"),
            "exact_command" => tx.tr("Allow this exact command for this session (a)"),
            _ => tx.tr("Allow this exact call for this session (a)"),
        };
    }
    let is_subagent = snapshot.origin.is_some();
    let has_command = snapshot_command(snapshot).is_some();
    if snapshot.scoped {
        if is_subagent {
            tx.tr("Allow requested access for this subagent session (a)")
        } else {
            tx.tr("Allow requested access for this session (a)")
        }
    } else if has_additional_permissions(snapshot) {
        tx.tr("Allow call & requested access for this session (a)")
    } else if reusable_sandbox_scope(&snapshot.arguments).is_some() {
        tx.tr("Allow command & requested access for this session (a)")
    } else if has_command {
        tx.tr("Allow this exact command for this session (a)")
    } else {
        tx.tr("Allow this exact call for this session (a)")
    }
}

pub fn title_first_line(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        first.to_string()
    } else {
        let mut s: String = first.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn format_generic_arguments(arguments: &serde_json::Value, exclude_keys: &[&str]) -> Option<String> {
    let filtered = match arguments {
        serde_json::Value::Null => return None,
        serde_json::Value::Object(m) => {
            let kept: serde_json::Map<String, serde_json::Value> = m
                .iter()
                .filter(|(k, _)| !exclude_keys.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if kept.is_empty() {
                return None;
            }
            serde_json::Value::Object(kept)
        }
        serde_json::Value::Array(a) if a.is_empty() => return None,
        serde_json::Value::String(s) if s.trim().is_empty() => return None,
        other => other.clone(),
    };
    let raw = serde_json::to_string(&filtered).ok()?;
    const MAX_ARG_CHARS: usize = 2048;
    if raw.chars().count() <= MAX_ARG_CHARS {
        Some(raw)
    } else {
        let mut s: String = raw.chars().take(MAX_ARG_CHARS).collect();
        use std::fmt::Write as _;
        let _ = write!(s, "… ({} bytes total)", raw.len());
        Some(s)
    }
}

/// Build the native approval dialog border title and structured, non-truncated detail body from
/// the immutable approval snapshot (compact title + full wrapped detail lines).
fn build_approval_presentation(
    snapshot: &crate::approval::Snapshot,
    raw_choices: &[String],
    has_preview: bool,
    tx: Bound<'_>,
) -> (String, Vec<String>) {
    let clean_one = |s: &str| mare_shared::ansi::display_label(s, true);
    let clean_multi = |s: &str| mare_shared::ansi::display_label(s, false);
    let mut body = Vec::new();
    let tool_name = clean_one(&snapshot.tool);
    let shown_cmd = snapshot_command(snapshot);
    let clean_cmd = shown_cmd.as_deref().map(clean_multi);
    let title_subject = match clean_cmd.as_deref() {
        Some(c) => format!("{tool_name}: {}", title_first_line(c, 60)),
        None => tool_name.clone(),
    };
    let title = if let Some(origin) = snapshot.origin.as_ref() {
        let (primary, requester_detail) = format_origin(origin, tx);
        body.push(tx.trf("Requester: Subagent {requester}", &[("requester", &requester_detail)]));
        tx.trf("Subagent · {name} — Allow {subject}?", &[("name", &primary), ("subject", &title_subject)])
    } else {
        body.push(tx.tr("Requester: Main session").into_owned());
        tx.trf("Allow {subject}?", &[("subject", &title_subject)])
    };
    if let Some(environment) = snapshot.environment.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "local")
    {
        body.push(tx.trf("Environment: {environment}", &[("environment", &clean_one(environment))]));
    }

    let clean_call_id = snapshot.call_id.as_deref().map(clean_one).filter(|s| !s.is_empty());
    let tool_line = match (snapshot.via_call_tool, clean_call_id.as_deref()) {
        (true, Some(id)) => tx.trf("Tool: {tool} (via call_tool, call {id})", &[("tool", &tool_name), ("id", id)]),
        (true, None) => tx.trf("Tool: {tool} (via call_tool)", &[("tool", &tool_name)]),
        (false, Some(id)) => tx.trf("Tool: {tool} (call {id})", &[("tool", &tool_name), ("id", id)]),
        (false, None) => tx.trf("Tool: {tool}", &[("tool", &tool_name)]),
    };
    body.push(tool_line);

    let mut showed_specific_args = false;
    let shown_path =
        non_empty_str(&snapshot.arguments, "path").or_else(|| non_empty_str(&snapshot.arguments, "file_path"));
    if let Some(path) = shown_path {
        showed_specific_args = true;
        body.push(tx.trf("Path: {path}", &[("path", &clean_one(path))]));
    }
    let shown_cwd = snapshot.cwd.as_deref().filter(|s| !s.is_empty());
    let hide_cwd_for_preview = has_preview && snapshot.preview_shows_cwd;
    if let Some(cwd) = shown_cwd
        && !hide_cwd_for_preview
    {
        body.push(tx.trf("Directory: {path}", &[("path", &clean_one(cwd))]));
    }
    if let Some(cmd) = clean_cmd.as_deref() {
        showed_specific_args = true;
        if !has_preview {
            let mut lines = cmd.lines();
            if let Some(first) = lines.next() {
                body.push(tx.trf("Command: {command}", &[("command", first)]));
                for cont in lines {
                    body.push(format!("  {cont}"));
                }
            }
        }
    }
    if let Some(scope) = snapshot_requested_access(snapshot) {
        body.push(tx.trf("Requested access: {access}", &[("access", &clean_one(scope))]));
    }
    let shown_url = non_empty_str(&snapshot.arguments, "url");
    if let Some(url) = shown_url {
        body.push(tx.trf("URL: {url}", &[("url", &clean_one(url))]));
    }
    let perms = snapshot
        .requested_permissions
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .or_else(|| snapshot.arguments.get("additional_permissions").and_then(serde_json::Value::as_object));
    if let Some(additional) = perms {
        for (field, heading) in [("read", tx.tr("Read paths:")), ("write", tx.tr("Write paths:"))] {
            if let Some(paths) = additional.get(field).and_then(serde_json::Value::as_array)
                && !paths.is_empty()
            {
                body.push(heading.into_owned());
                for item in paths {
                    if let Some(p) = item.as_str().filter(|s| !s.is_empty()) {
                        body.push(format!("  - {}", clean_one(p)));
                    }
                }
            }
        }
        match additional.get("network") {
            Some(serde_json::Value::Bool(true)) => {
                body.push(tx.tr("Network: all hosts").into_owned());
            }
            Some(serde_json::Value::Array(hosts)) if !hosts.is_empty() => {
                let list: Vec<String> = hosts.iter().filter_map(serde_json::Value::as_str).map(clean_one).collect();
                if !list.is_empty() {
                    body.push(tx.trf("Network: {hosts}", &[("hosts", &list.join(", "))]));
                }
            }
            _ => {}
        }
    }
    if !showed_specific_args {
        let mut exclude = vec!["additional_permissions", "justification", "sandbox_permissions"];
        if shown_url.is_some() {
            exclude.push("url");
        }
        if snapshot.scoped {
            exclude.push("scope");
        }
        if let Some(arg_summary) = format_generic_arguments(&snapshot.arguments, &exclude) {
            body.push(tx.trf("Arguments: {arguments}", &[("arguments", &clean_one(&arg_summary))]));
        }
    }

    let justification = non_empty_str(&snapshot.arguments, "justification");
    if let Some(j) = justification {
        body.push(tx.trf("Purpose: {purpose}", &[("purpose", &clean_one(j))]));
    }
    let reason_parts: Vec<String> = match snapshot.reason_details.as_deref() {
        Some(details) => {
            details.iter().map(String::as_str).map(str::trim).filter(|s| !s.is_empty()).map(clean_one).collect()
        }
        None => {
            snapshot.reason.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(clean_one).into_iter().collect()
        }
    };
    if !reason_parts.is_empty() {
        body.push(tx.trf("Reason: {reason}", &[("reason", &reason_parts.join(" · "))]));
    }
    if snapshot.unconfined {
        body.push(tx.tr("Sandbox: runs outside the local sandbox").into_owned());
    }
    if snapshot.protected_arguments {
        body.push(tx.tr("Protected: hidden registered values restored at execution (approve once)").into_owned());
    }
    body.push(tx.trf("Scope: {scope}", &[("scope", &format_approval_duration(snapshot, raw_choices, tx))]));

    (title, body)
}

#[cfg(test)]
#[path = "modals_tests.rs"]
mod tests;
