//! `mare.ui`: the Lua-facing UI API. Plugins build component trees (plain tables built by
//! `ui.Line`, `ui.Span`, ... from the prelude), the core converts and caches them; the TUI
//! renders cached nodes every frame without calling back into Lua.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mlua::{Lua, LuaSerdeExt, Table, Value};
use tokio::sync::oneshot;

use mare_shared::bindings::{Entry, Layer, When};
use mare_shared::style::{Color, Span};
pub use mare_shared::ui::{BlockPatch, Node, SelectItem, SelectTab, UiCmd, UiHooks, UiShared};

pub(crate) use crate::ui_node::{line_value, spans_from};
pub use crate::ui_node::{node_from, style_from};

/// Render a Lua UI node (`ui.Line`, `ui.Markdown`, string, etc.) to plain text for RPC forwarding.
pub fn render_node_text(shared: &UiShared, v: Value, width: usize) -> mlua::Result<String> {
    let theme = shared.theme.read().unwrap().clone();
    let node = node_from(&theme, v)?;
    let lines = shared.render(&node, width);
    Ok(lines.iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n"))
}

/// Render a Lua UI line (`ui.Line`, spans, or string) to plain text for RPC forwarding.
pub fn render_line_text(shared: &UiShared, v: Value) -> mlua::Result<String> {
    let theme = shared.theme.read().unwrap().clone();
    Ok(line_value(&theme, v)?.plain())
}

fn patch_from(lua: &Lua, shared: &UiShared, t: &Table) -> mlua::Result<BlockPatch> {
    let _ = lua;
    let theme = shared.theme.read().unwrap().clone();
    let mut p = BlockPatch::default();
    if let Some(v) = t.get::<Option<Value>>("node")? {
        p.node = Some(node_from(&theme, v)?);
    }
    if let Some(v) = t.get::<Option<Value>>("expanded")? {
        p.expanded = Some(node_from(&theme, v)?);
    }
    p.title = t.get("title")?;
    p.markdown = t.get("markdown")?;
    p.append = t.get("append")?;
    p.kind = t.get("kind")?;
    Ok(p)
}

/// Install the UI functions into `ui` (the table built by the preset's ui_prelude.lua).
pub fn install(lua: &Lua, mare: &Table, ui: Table, shared: Arc<UiShared>) -> mlua::Result<()> {
    macro_rules! sh {
        () => {
            shared.clone()
        };
    }

    crate::ui_wire::install(lua, &ui)?;
    crate::ui_image_resource::install(lua, &ui)?;
    ui.set("image_id", lua.create_function(|_, ()| crate::ui_node::new_image_id())?)?;
    ui.set("layout_revision", lua.create_function(|_, ()| Ok(mare_shared::style::theme_gen()))?)?;
    ui.set(
        "markdown_blocks",
        lua.create_function(|lua, text: String| {
            let out = lua.create_table()?;
            for (index, block) in mare_shared::markdown::fences(&text).into_iter().enumerate() {
                let value = lua.create_table()?;
                value.set("start", block.start)?;
                value.set("end", block.end)?;
                value.set("source", block.source)?;
                value.set("language", block.language)?;
                value.set("info", block.info)?;
                value.set("closed", block.closed)?;
                out.set(index + 1, value)?;
            }
            Ok(out)
        })?,
    )?;
    let s = sh!();
    ui.set(
        "validate_node",
        lua.create_function(move |lua, value: Value| {
            let node = node_from(&s.theme.read().unwrap(), value)?;
            let info = lua.create_table()?;
            info.set("images", node.contains_images())?;
            Ok((!matches!(node, Node::Empty), info))
        })?,
    )?;
    let s = sh!();
    ui.set("connected", lua.create_function(move |_, ()| Ok(s.connected()))?)?;
    let s = sh!();
    ui.set("can_respond", lua.create_function(move |_, ()| Ok(s.can_respond()))?)?;
    let s = sh!();
    ui.set("width", lua.create_function(move |_, ()| Ok(s.width.load(Ordering::Relaxed)))?)?;
    // display_path(path, max_width?) -> "~/…" with middle elision (mare_shared::style::display_path)
    ui.set(
        "display_path",
        lua.create_function(|_, (path, max): (String, Option<usize>)| {
            let home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(mare_shared::style::display_path(&path, &home, max.unwrap_or(0)))
        })?,
    )?;
    let s = sh!();
    ui.set("height", lua.create_function(move |_, ()| Ok(s.height.load(Ordering::Relaxed)))?)?;

    // push(kind, {node=, markdown=, expanded=}) -> id
    let s = sh!();
    ui.set(
        "push",
        lua.create_function(move |lua, (kind, t): (String, Option<Table>)| {
            let id = s.next_id.fetch_add(1, Ordering::Relaxed);
            let patch = match t {
                Some(t) => patch_from(lua, &s, &t)?,
                None => BlockPatch::default(),
            };
            s.send(UiCmd::BlockPush { id, kind, patch });
            Ok(id)
        })?,
    )?;
    let s = sh!();
    ui.set(
        "update",
        lua.create_function(move |lua, (id, t): (u64, Table)| {
            let patch = patch_from(lua, &s, &t)?;
            s.send(UiCmd::BlockUpdate { id, patch });
            Ok(())
        })?,
    )?;
    // append(id, text): streaming markdown append (fast path)
    let s = sh!();
    ui.set(
        "append",
        lua.create_function(move |_, (id, text): (u64, String)| {
            s.send(UiCmd::BlockUpdate { id, patch: BlockPatch { append: Some(text), ..Default::default() } });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "finish",
        lua.create_function(move |_, id: u64| {
            s.send(UiCmd::BlockFinish { id });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "remove",
        lua.create_function(move |_, id: u64| {
            s.send(UiCmd::BlockRemove { id });
            Ok(())
        })?,
    )?;
    // print(node): write directly into scrollback (above the active area)
    let s = sh!();
    ui.set(
        "print",
        lua.create_function(move |_, v: Value| {
            let theme = s.theme.read().unwrap().clone();
            let node = node_from(&theme, v)?;
            if !s.send(UiCmd::Print { node: node.clone() }) {
                // headless: plain text to stderr
                let _ = &theme;
                let lines = s.render(&node, 100);
                for l in lines {
                    eprintln!("{}", l.plain());
                }
            }
            Ok(())
        })?,
    )?;
    // set_widget(id, slot, node|nil, order)
    let s = sh!();
    ui.set(
        "set_widget",
        lua.create_function(move |_, (id, slot, v, order): (String, Option<String>, Value, Option<i64>)| {
            let theme = s.theme.read().unwrap().clone();
            let node = match v {
                Value::Nil => None,
                v => Some(node_from(&theme, v)?),
            };
            s.send(UiCmd::Widget {
                id,
                slot: slot.unwrap_or_else(|| "above-editor".into()),
                order: order.unwrap_or(0),
                node,
            });
            Ok(())
        })?,
    )?;
    // set_status(id, align, node|nil, order, keep) — `keep`: stays whole on a narrow terminal
    let s = sh!();
    ui.set(
        "set_status",
        lua.create_function(
            move |_, (id, align, v, order, keep): (String, Option<String>, Value, Option<i64>, Option<bool>)| {
                let theme = s.theme.read().unwrap().clone();
                let node = match v {
                    Value::Nil => None,
                    v => Some(node_from(&theme, v)?),
                };
                s.send(UiCmd::Status {
                    id,
                    align: align.unwrap_or_else(|| "left".into()),
                    order: order.unwrap_or(0),
                    node,
                    keep: keep.unwrap_or(false),
                });
                Ok(())
            },
        )?,
    )?;
    // working(label|nil, detail, {background = true}) — `background`: a shell command the
    // background key can move aside
    let s = sh!();
    ui.set(
        "working",
        lua.create_function(move |_, (label, detail, opts): (Option<String>, Option<String>, Option<Table>)| {
            let background = opts.and_then(|o| o.get::<Option<bool>>("background").ok().flatten()).unwrap_or(false);
            s.send(UiCmd::Working { label, detail, background });
            Ok(())
        })?,
    )?;
    // notify_os(text, {only_unfocused = false, protocol = "auto"|"osc9"|"osc777"|"osc99"|"bel"|"native",
    //   bell = false}) -> sent? `only_unfocused` holds back only while the terminal is known to be
    // focused: a terminal that never reported focus counts as unknown, and the notice goes out
    let s = sh!();
    ui.set(
        "notify_os",
        lua.create_function(move |_, (text, opts): (String, Option<Table>)| {
            let get_b = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten());
            let only_unfocused = get_b("only_unfocused").unwrap_or(false);
            if only_unfocused && s.focus_known.load(Ordering::Relaxed) && s.focused.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let protocol = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("protocol").ok().flatten())
                .unwrap_or_else(|| "auto".into());
            let bell = get_b("bell").unwrap_or(false);
            Ok(s.send(UiCmd::NotifyOs { text, protocol, bell }))
        })?,
    )?;
    // set_border(name) / set_icons(name): interface-shell theme fields (SPEC §6.3.1)
    let s = sh!();
    ui.set(
        "set_border",
        lua.create_function(move |_, name: String| {
            s.theme.write().unwrap().border = name;
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    // set_spinner(frames?, still?): the core-drawn spinner's glyphs (`mare.o.spinner`); nil, an
    // empty list or a non-string element restores the built-in braille. Written once here; the
    // renderer only reads the theme.
    let s = sh!();
    ui.set(
        "set_spinner",
        lua.create_function(move |_, (frames, still): (Option<Vec<String>>, Option<String>)| {
            let frames = frames.filter(|f| !f.is_empty() && f.iter().all(|g| !g.is_empty()));
            {
                let mut t = s.theme.write().unwrap();
                t.spinner = frames
                    .unwrap_or_else(|| mare_shared::style::SPINNER_FRAMES.iter().map(|g| g.to_string()).collect());
                t.spinner_still =
                    still.filter(|g| !g.is_empty()).unwrap_or_else(|| mare_shared::style::SPINNER_STILL.to_string());
            }
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "set_icons",
        lua.create_function(move |_, name: String| {
            s.theme.write().unwrap().icons = name;
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set("icon_set", lua.create_function(move |_, ()| Ok(s.theme.read().unwrap().icons.clone()))?)?;
    // set_markdown{glyphs, code_line_numbers} (SPEC §6.5.3) / set_ambiwidth("single"|"double")
    let s = sh!();
    ui.set(
        "set_markdown",
        lua.create_function(move |_, opts: Option<Table>| {
            let mut glyphs = std::collections::HashMap::new();
            let mut numbers = false;
            if let Some(o) = opts {
                if let Ok(Some(g)) = o.get::<Option<Table>>("glyphs") {
                    for (k, v) in g.pairs::<String, String>().flatten() {
                        glyphs.insert(k, v);
                    }
                }
                numbers = o.get::<Option<bool>>("code_line_numbers").ok().flatten().unwrap_or(false);
            }
            {
                let mut t = s.theme.write().unwrap();
                t.md.glyphs = glyphs;
                t.md.code_line_numbers = numbers;
            }
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "set_ambiwidth",
        lua.create_function(move |_, name: String| {
            mare_shared::style::set_ambiwidth_double(name == "double");
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    // set_title(text): terminal window title (OSC 2); no-op without a TUI
    let s = sh!();
    ui.set("set_title", lua.create_function(move |_, text: String| Ok(s.send(UiCmd::Title { text })))?)?;
    let s = sh!();
    // set_queued(n): how many messages wait in the agent queue (drives ↑ / Enter on empty input)
    ui.set(
        "set_queued",
        lua.create_function(move |_, n: usize| {
            s.queued.store(n, Ordering::Relaxed);
            Ok(())
        })?,
    )?;
    let s = sh!();
    // set_queue_mode(n): 0 nothing selected, 1 a queued message selected, 2 one being edited
    ui.set(
        "set_queue_mode",
        lua.create_function(move |_, n: u8| {
            s.queue_mode.store(n, Ordering::Relaxed);
            Ok(())
        })?,
    )?;
    let s = sh!();
    // focused() -> true / false, or nil while the terminal hasn't reported focus yet
    ui.set(
        "focused",
        lua.create_function(move |_, ()| {
            Ok(s.focus_known.load(Ordering::Relaxed).then(|| s.focused.load(Ordering::Relaxed)))
        })?,
    )?;
    // caps() -> the terminal capability table (static table + startup probe + `ui/caps`
    // listeners): {sync, scroll_region, truecolor, grapheme, kitty_keyboard, position_known, …}
    let s2 = shared.clone();
    ui.set("caps", lua.create_function(move |lua, ()| mare_shared::lua::json_to_lua(lua, &s2.caps.read().unwrap()))?)?;
    // slow_frames() -> { {at_ms, ms, what}, … } frames over 16ms, newest last (128 kept)
    ui.set(
        "slow_frames",
        lua.create_function(|lua, ()| {
            let v: Vec<serde_json::Value> = mare_shared::profile::slow_frames()
                .into_iter()
                .map(|(at, ms, what)| serde_json::json!({ "at_ms": at, "ms": ms, "what": what }))
                .collect();
            mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(v))
        })?,
    )?;
    let s = sh!();
    ui.set(
        "notify",
        lua.create_function(move |_, (text, level): (String, Option<String>)| {
            let level = level.unwrap_or_else(|| "info".into());
            if !s.send(UiCmd::Notify { text: text.clone(), level: level.clone() }) {
                eprintln!("[{level}] {text}");
            }
            Ok(())
        })?,
    )?;
    // select{title, items={string|{label, detail}}, selected} -> index | nil
    let s = sh!();
    ui.set(
        "select",
        lua.create_async_function(move |lua, t: Table| {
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
                let items = parse_items(t.get("items")?)?;
                // tabs = { {name=, items=, selected=}, ... }, tab = 1-based initial tab
                let tabs = crate::ui_select::parse_tabs(&theme, t.get("tabs")?)?;
                let tab = t.get::<Option<usize>>("tab")?.unwrap_or(1).saturating_sub(1);
                let kind = t.get::<Option<String>>("kind")?.unwrap_or_else(|| "list".into());
                let filter: String = t.get::<Option<String>>("filter")?.unwrap_or_default();
                // keys = { {key="w", label="write to file"}, ... } (or plain "w")
                let mut keys = vec![];
                if let Some(list) = t.get::<Option<Table>>("keys")? {
                    for v in list.sequence_values::<Value>() {
                        let (k, label) = match v? {
                            Value::String(s) => (s.to_str()?.to_string(), String::new()),
                            Value::Table(it) => (
                                it.get::<Option<String>>("key")?.unwrap_or_default(),
                                it.get::<Option<String>>("label")?.unwrap_or_default(),
                            ),
                            _ => continue,
                        };
                        // "tab": Tab (works while searching too); "ctrl+d": kept as the control
                        // character (works while searching)
                        if k.eq_ignore_ascii_case("tab") {
                            keys.push(('\t', label));
                        } else if let Some(c) = k.strip_prefix("ctrl+").and_then(|r| {
                            let mut it = r.chars();
                            it.next().filter(|c| c.is_ascii_alphabetic() && it.next().is_none())
                        }) {
                            keys.push((((c.to_ascii_lowercase() as u8) & 0x1f) as char, label));
                        } else if let Some(c) = k.chars().next().filter(|_| k.chars().count() == 1) {
                            keys.push((c, label));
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
                // on_highlight(index, tab) -> node | nil: a preview pane computed only for the
                // item the user is on (1-based, like the reply)
                let on_highlight = t.get::<Option<mlua::Function>>("on_highlight")?;
                let (htx, hrx) = tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
                let highlight = on_highlight.is_some().then_some(htx);
                // on_open(sel): the handle whose :update(items) replaces the items in place
                let on_open = t.get::<Option<mlua::Function>>("on_open")?;
                let cancel = parse_cancel(&t)?;
                if cancel.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                    return Ok((None, Some(Value::String(lua.create_string("cancelled")?)), None, None));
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
                };
                if !s.send(cmd) {
                    open.store(false, Ordering::SeqCst);
                    return Ok((None, None, None, None));
                }
                let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: Some(open) };
                let mut early_reply: Option<Result<Option<mare_shared::ui::SelectReply>, ()>> = None;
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
                            return Ok((None, Some(Value::String(lua.create_string("cancelled")?)), None, None));
                        }
                        r = &mut rx => {
                            guard.armed = false;
                            early_reply = Some(Ok(r.ok().flatten()));
                        }
                        res = open_fut => {
                            res?;
                        }
                    }
                }
                let reply_res = match early_reply {
                    Some(r) => r,
                    None => {
                        wait_select_with_guard(&s, &mut guard, rx, on_highlight.as_ref(), Some(hrx), cancel.as_ref())
                            .await
                    }
                };
                drop(guard);
                // -> index (1-based), tab (1-based), key (when an extra key chose the item), and
                // the search text then (re-open a picker after an action without losing it)
                Ok(match reply_res {
                    Err(()) => (None, Some(Value::String(lua.create_string("cancelled")?)), None, None),
                    Ok(Some(r)) => {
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
                        (Some(r.index + 1), Some(Value::Integer((r.tab + 1) as i64)), key, Some(r.filter))
                    }
                    Ok(None) => (None, None, None, None),
                })
            }
        })?,
    )?;
    // Dedicated human-approval prompt (Codex `request_user_approval`): native code owns the
    // title, action summary, and choice/key mapping so no caller can disguise "Allow" as "Deny".
    let s = sh!();
    ui.set(
        "approve",
        lua.create_async_function(move |lua, t: Table| {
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
                let arguments = snapshot.arguments;
                let tool = snapshot.tool;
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
                let unconfined = snapshot.unconfined;
                let protected_arguments = snapshot.protected_arguments;
                let amendment_desc = snapshot.amendment_description;
                let reason = snapshot.reason;
                let who = if let Some(origin) = snapshot.origin {
                    let mut parts = vec![
                        origin
                            .get("label")
                            .and_then(|v| v.as_str())
                            .or_else(|| origin.get("agent_id").and_then(|v| v.as_str()))
                            .unwrap_or("sub-agent")
                            .to_string(),
                    ];
                    if let Some(run_id) = origin.get("run_id").and_then(|v| v.as_str()) {
                        parts.push(format!("run {run_id}"));
                    }
                    if let Some(phase) = origin.get("phase").and_then(|v| v.as_str()) {
                        parts.push(phase.to_string());
                    }
                    if let Some(task) = origin.get("task").and_then(|v| v.as_str()) {
                        parts.push(task.to_string());
                    }
                    format!("[{}] ", parts.join(" · "))
                } else {
                    String::new()
                };
                let arg_preview = arguments
                    .get("command")
                    .or_else(|| arguments.get("path"))
                    .and_then(|v| v.as_str())
                    .map(|raw| {
                        let mut s = format!(": {raw}");
                        if s.chars().count() > 120 {
                            s = format!("{}…", s.chars().take(119).collect::<String>());
                        }
                        s
                    })
                    .unwrap_or_default();
                let mut what = arg_preview;
                if unconfined {
                    what.push_str(" (runs outside the local sandbox)");
                }
                if protected_arguments {
                    what.push_str(" (hidden registered values restored at execution; approve once)");
                }
                let reason_suffix = reason.as_deref().map(|r| format!("  {r}")).unwrap_or_default();
                let title = format!("{who}Allow {tool}{what}?{reason_suffix}");
                let theme = s.theme.read().unwrap().clone();
                let preview = match t.get::<Value>("preview")? {
                    Value::Nil => None,
                    v => node_from(&theme, v).ok(),
                };
                let mut choices = Vec::new();
                let mut items = Vec::new();
                let mut keys: Vec<(char, String)> = Vec::new();
                let mut by_key: HashMap<char, String> = HashMap::new();
                for choice in raw_choices {
                    let (label, key_char, key_label) = match choice.as_str() {
                        "allow" => (
                            if scoped { "Allow requested access for this turn (y)" } else { "Allow once (y)" }
                                .to_string(),
                            'y',
                            if scoped { "this turn" } else { "allow once" }.to_string(),
                        ),
                        "allow_session" => (
                            if scoped {
                                "Allow requested access for this session (a)"
                            } else {
                                "Allow for this session (a)"
                            }
                            .to_string(),
                            'a',
                            "this session".to_string(),
                        ),
                        "allow_amend" => (
                            format!("Allow and remember (A): {}", amendment_desc.as_deref().unwrap_or("this rule")),
                            'A',
                            "remember".to_string(),
                        ),
                        "deny" => ("Deny, and tell the model why (n)".to_string(), 'n', "deny".to_string()),
                        "abort" => {
                            ("Deny and stop this turn (ctrl+c)".to_string(), '\x03', "deny and stop".to_string())
                        }
                        other => return Err(mlua::Error::runtime(format!("invalid approval choice: {other}"))),
                    };
                    choices.push(choice.clone());
                    items.push(SelectItem { label, preview: preview.clone(), ..Default::default() });
                    keys.push((key_char, key_label));
                    by_key.insert(key_char, choice);
                }
                let (tx, rx) = oneshot::channel();
                let cmd = UiCmd::Select {
                    title,
                    title_right: vec![],
                    split: Default::default(),
                    items,
                    selected: 0,
                    filter: String::new(),
                    tabs: vec![],
                    tab: 0,
                    kind: "list".into(),
                    keys,
                    body: vec![],
                    vim: false,
                    highlight: None,
                    reply: tx,
                    token: 0,
                    modal_id: 0,
                };
                if !s.send(cmd) {
                    return Ok((None::<String>, None::<String>));
                }
                let reply = rx.await.ok().flatten();
                let Some(reply) = reply else {
                    return Ok((None, None));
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
        })?,
    )?;
    // input{title, placeholder, default, secret, cancel} -> string | nil
    let s = sh!();
    ui.set(
        "input",
        lua.create_async_function(move |_, t: Table| {
            let s = s.clone();
            async move { run_input_modal(&s, t, false).await }
        })?,
    )?;
    // editor{title, prefill, cancel} -> string | nil
    let s = sh!();
    ui.set(
        "editor",
        lua.create_async_function(move |_, t: Table| {
            let s = s.clone();
            async move { run_input_modal(&s, t, true).await }
        })?,
    )?;
    // questions{title, questions, cancel} -> result | nil, err
    let s = sh!();
    ui.set(
        "questions",
        lua.create_async_function(move |lua, t: Table| {
            let s = s.clone();
            async move { crate::ui_questions::run_questions(&lua, &s, t).await }
        })?,
    )?;
    // overlay(title, node): read-only popup (Esc closes)
    let s = sh!();
    ui.set(
        "overlay",
        lua.create_function(move |_, (title, v): (String, Value)| {
            let theme = s.theme.read().unwrap().clone();
            s.send(UiCmd::Overlay { title, node: node_from(&theme, v)? });
            Ok(())
        })?,
    )?;
    // transcript(title, node, opts?): full-screen transcript view (Ctrl+T style) with this
    // content; calling again with the same title while it's open refreshes it in place (live
    // tailing). opts.keys = { { action = "a" | {"a", "b"}, label = "…" }, … }: the view's own keys,
    // shown in its header by their current bindings (transcript layer)
    let s = sh!();
    ui.set(
        "transcript",
        lua.create_function(move |_, (title, v, opts): (String, Value, Option<Table>)| {
            let theme = s.theme.read().unwrap().clone();
            let mut keys = vec![];
            if let Some(list) = opts.map(|o| o.get::<Option<Table>>("keys")).transpose()?.flatten() {
                for e in list.sequence_values::<Table>() {
                    let e = e?;
                    let actions = match e.get::<Value>("action")? {
                        Value::String(a) => vec![a.to_str()?.to_string()],
                        Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                        _ => {
                            return Err(mlua::Error::runtime(
                                "ui.transcript: keys[i].action must be a string or a list",
                            ));
                        }
                    };
                    keys.push(mare_shared::ui::ViewKey {
                        actions,
                        label: e.get::<Option<String>>("label")?.unwrap_or_default(),
                    });
                }
            }
            s.send(UiCmd::TranscriptView { title, node: node_from(&theme, v)?, keys });
            Ok(())
        })?,
    )?;
    // transcript_title() -> title of the plugin transcript view while open, else nil
    let s = sh!();
    ui.set("transcript_title", lua.create_function(move |_, ()| Ok(s.transcript_title.read().unwrap().clone()))?)?;
    // transcript_close(title?): close the plugin transcript view (only while it shows `title`)
    let s = sh!();
    ui.set(
        "transcript_close",
        lua.create_function(move |_, title: Option<String>| {
            s.send(UiCmd::TranscriptClose { title });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "set_editor",
        // set_editor(text, {keep_draft = true}): keep_draft leaves a non-empty input untouched;
        // {prepend = true} puts the text before it (separated by a blank line).
        // images carries the complete draft attachment payload in marker order; IDs are
        // remapped when needed to preserve attachments already in the editor.
        lua.create_function(move |lua, (text, opts): (String, Option<Table>)| {
            let flag = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(false);
            let (keep_draft, prepend) = (flag("keep_draft"), flag("prepend"));
            let images = opts
                .as_ref()
                .map(|o| o.get::<Option<Value>>("images"))
                .transpose()?
                .flatten()
                .map(|v| lua.from_value(v))
                .transpose()?
                .unwrap_or_default();
            let image_markers = opts
                .as_ref()
                .map(|o| o.get::<Option<Value>>("image_markers"))
                .transpose()?
                .flatten()
                .map(|v| lua.from_value(v))
                .transpose()?
                .unwrap_or_default();
            s.send(UiCmd::SetEditor { text, images, image_markers, keep_draft, prepend });
            Ok(())
        })?,
    )?;
    let s = sh!();
    // flag(name, value): frontend display switches (show_thinking, expand_all)
    ui.set(
        "flag",
        lua.create_function(move |_, (name, value): (String, bool)| {
            s.send(UiCmd::Flag { name, value });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "editor_hint",
        lua.create_function(move |_, text: String| {
            s.send(UiCmd::EditorHint { text });
            Ok(())
        })?,
    )?;
    // editor_config{prompt=, placeholder=, busy_placeholder=, border = "MareBorder",
    //   shell = {placeholder=, private_placeholder=, border=} | false}
    let s = sh!();
    ui.set(
        "editor_config",
        lua.create_function(move |_, t: Table| {
            s.send(UiCmd::EditorConfig {
                prompt: t.get("prompt")?,
                placeholder: t.get("placeholder")?,
                busy_placeholder: t.get("busy_placeholder")?,
                border: t.get("border")?,
                shell: match t.get::<Value>("shell")? {
                    Value::Nil => None,
                    Value::Table(st) => Some(Some(mare_shared::ui::ShellStyle {
                        placeholder: st.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                        private_placeholder: st.get::<Option<String>>("private_placeholder")?.unwrap_or_default(),
                        border: st.get("border")?,
                    })),
                    _ => Some(None),
                },
            });
            Ok(())
        })?,
    )?;
    // style(name, spec) — set one named style (Neovim nvim_set_hl); style(name) reads it
    let s = sh!();
    ui.set(
        "style",
        lua.create_function(move |lua, (name, spec): (String, Option<Value>)| match spec {
            Some(v) => {
                let mut th = s.theme.write().unwrap();
                let st = style_from(&th, &v);
                th.set_style(&name, st);
                drop(th);
                mare_shared::style::theme_changed();
                s.send(UiCmd::ThemeChanged);
                Ok(Value::Nil)
            }
            None => {
                let st = s.theme.read().unwrap().style(&name);
                let t = lua.create_table()?;
                let hex = |c: Color| match c {
                    Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
                    Color::Ansi(n) => n.to_string(),
                    Color::Reset => "reset".into(),
                };
                t.set("fg", st.fg.map(hex))?;
                t.set("bg", st.bg.map(hex))?;
                t.set("bold", st.bold)?;
                t.set("italic", st.italic)?;
                t.set("dim", st.dim)?;
                t.set("underline", st.underline)?;
                t.set("strike", st.strike)?;
                Ok(Value::Table(t))
            }
        })?,
    )?;
    let s = sh!();
    ui.set("styles", lua.create_function(move |_, ()| Ok(s.theme.read().unwrap().names()))?)?;
    let s = sh!();
    ui.set("normalize_key", lua.create_function(move |_, k: String| Ok(s.normalize_key(&k)))?)?;
    // _keymap_check(mode, key, when) -> all, none | nil, error — validates a binding before
    // mare.keymap.set stacks it: a known mode, known predicates, no sequence outside the editor
    ui.set(
        "_keymap_check",
        lua.create_function(|_, (mode, key, when): (String, String, Value)| {
            let check = || -> Result<When, String> {
                let layer = Layer::parse(&mode)?;
                if layer != Layer::Editor && key.contains(' ') {
                    return Err(format!("key sequences work in the \"editor\" mode only, not \"{mode}\""));
                }
                let names: Vec<String> = match &when {
                    Value::Nil => vec![],
                    Value::String(s) => vec![s.to_string_lossy()],
                    Value::Table(t) => {
                        t.sequence_values::<String>().collect::<mlua::Result<_>>().map_err(|e| e.to_string())?
                    }
                    _ => return Err("`when` is a predicate name or a list of them".into()),
                };
                When::parse(names.iter().map(String::as_str))
            };
            Ok(match check() {
                Ok(w) => (Some(w.all), Some(w.none), None),
                Err(e) => (None, None, Some(e)),
            })
        })?,
    )?;
    // _set_bindings(layer, key, entries) — preset/keymap.lua sends a key's whole stack in one
    // layer after every change (bottom first, `{action, seq, all, none}` each; empty unbinds it)
    let s = sh!();
    ui.set(
        "_set_bindings",
        lua.create_function(move |_, (layer, key, list): (String, String, Table)| {
            let layer = Layer::parse(&layer).map_err(mlua::Error::runtime)?;
            let mut entries = vec![];
            for e in list.sequence_values::<Table>() {
                let e = e?;
                let when = When {
                    all: e.get::<Option<u8>>("all")?.unwrap_or(0),
                    none: e.get::<Option<u8>>("none")?.unwrap_or(0),
                };
                entries.push(Entry {
                    action: e.get("action")?,
                    when,
                    declines: e.get::<Option<bool>>("lua")?.unwrap_or(false),
                    seq: e.get::<Option<u64>>("seq")?.unwrap_or(0),
                });
            }
            s.keymap.write().unwrap().set(layer, key.clone(), entries.clone());
            s.send(UiCmd::SetBindings { layer, key, entries });
            Ok(())
        })?,
    )?;
    // Use the same shadowing rules for Lua hints and the TUI.
    let s = sh!();
    ui.set(
        "_keys_for",
        lua.create_function(move |_, (action, layer): (String, String)| {
            let layer = Layer::parse(&layer).map_err(mlua::Error::runtime)?;
            let keymap = s.keymap.read().unwrap();
            Ok(keymap.keys_for(&action, layer).into_iter().map(str::to_owned).collect::<Vec<_>>())
        })?,
    )?;
    // keymap() -> { key = action } of the input (the topmost binding of each key)
    let s = sh!();
    ui.set(
        "keymap",
        lua.create_function(move |_, ()| {
            Ok(s.keymap.read().unwrap().bindings(Layer::Editor).into_iter().collect::<HashMap<_, _>>())
        })?,
    )?;
    // theme({slot = "#rrggbb", ...}) — merge colors into the theme
    let s = sh!();
    ui.set(
        "theme",
        lua.create_function(move |_, t: Option<Table>| {
            if let Some(t) = t {
                let mut th = s.theme.write().unwrap();
                for p in t.pairs::<String, String>() {
                    let (k, v) = p?;
                    if let Some(c) = Color::parse(&v) {
                        th.set(&k, c);
                    }
                }
                drop(th);
                mare_shared::style::theme_changed();
                s.send(UiCmd::ThemeChanged);
            }
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "clear",
        lua.create_function(move |_, ()| {
            s.send(UiCmd::Clear);
            Ok(())
        })?,
    )?;
    let s = sh!();
    // exit({force?}): leave; without force an exit guard (exit_guard) gets to ask first
    ui.set(
        "exit",
        lua.create_function(move |_, opts: Option<Table>| {
            let force = opts.and_then(|o| o.get::<Option<bool>>("force").ok().flatten()).unwrap_or(false);
            s.send(if force { UiCmd::ExitForce } else { UiCmd::Exit });
            Ok(())
        })?,
    )?;
    // exit_guard(on): route user-initiated exits through the `app/exit_requested` event
    let s = sh!();
    ui.set(
        "exit_guard",
        lua.create_function(move |_, on: bool| {
            s.send(UiCmd::ExitGuard { on });
            Ok(())
        })?,
    )?;
    // render(node, width) -> plain text lines (handy for headless/export)
    let s = sh!();
    ui.set(
        "render_text",
        lua.create_function(move |_, (v, w): (Value, Option<usize>)| {
            let theme = s.theme.read().unwrap().clone();
            let node = node_from(&theme, v)?;
            let _ = &theme;
            let lines = s.render(&node, w.unwrap_or(80));
            Ok(lines.iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n"))
        })?,
    )?;
    // Validate before publishing; malformed syntax documents leave the active theme intact.
    let s = sh!();
    ui.set(
        "syntax_theme",
        lua.create_function(move |_, (document, validate_only): (Option<String>, Option<bool>)| {
            if let Some(ref text) = document {
                if text.len() > 1024 * 1024 {
                    return Err(mlua::Error::runtime("syntax theme exceeds 1 MiB"));
                }
                syntect::highlighting::ThemeSet::load_from_reader(&mut std::io::Cursor::new(text.as_bytes()))
                    .map_err(mlua::Error::external)?;
            }
            if validate_only.unwrap_or(false) {
                return Ok(());
            }
            s.theme.write().unwrap().syntax = document;
            mare_shared::style::theme_changed();
            s.send(UiCmd::ThemeChanged);
            Ok(())
        })?,
    )?;
    mare.set("ui", ui)?;
    Ok(())
}

pub(crate) fn parse_cancel(t: &Table) -> mlua::Result<Option<tokio_util::sync::CancellationToken>> {
    let Some(ud) = t.get::<Option<mlua::AnyUserData>>("cancel")? else {
        return Ok(None);
    };
    Ok(Some(ud.borrow::<crate::task::Token>()?.0.clone()))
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

async fn cancel_or_pending(cancel: Option<&tokio_util::sync::CancellationToken>) {
    match cancel {
        Some(c) => c.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Wait for a `Select` reply, supporting `on_highlight` updates and `cancel` token.
/// Returns `Err(())` if cancelled by `cancel`, `Ok(reply)` otherwise.
pub(crate) async fn wait_select(
    s: &Arc<UiShared>,
    modal_id: u64,
    rx: oneshot::Receiver<Option<mare_shared::ui::SelectReply>>,
    on_highlight: Option<&mlua::Function>,
    hrx: Option<tokio::sync::mpsc::UnboundedReceiver<(usize, usize)>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<mare_shared::ui::SelectReply>, ()> {
    let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: None };
    wait_select_with_guard(s, &mut guard, rx, on_highlight, hrx, cancel).await
}

async fn wait_select_with_guard(
    s: &Arc<UiShared>,
    guard: &mut ModalCancelGuard,
    mut rx: oneshot::Receiver<Option<mare_shared::ui::SelectReply>>,
    on_highlight: Option<&mlua::Function>,
    mut hrx: Option<tokio::sync::mpsc::UnboundedReceiver<(usize, usize)>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<mare_shared::ui::SelectReply>, ()> {
    loop {
        tokio::select! {
            r = &mut rx => {
                guard.armed = false;
                break Ok(r.ok().flatten());
            }
            _ = cancel_or_pending(cancel) => {
                break Err(());
            }
            Some((tab, index)) = async {
                match hrx.as_mut() {
                    Some(ch) => ch.recv().await,
                    None => std::future::pending().await,
                }
            }, if on_highlight.is_some() => {
                let (mut tab, mut index) = (tab, index);
                if let Some(ch) = hrx.as_mut() {
                    while let Ok((t2, i2)) = ch.try_recv() {
                        (tab, index) = (t2, i2);
                    }
                }
                let f = on_highlight.expect("checked");
                let hl_fut = f.call_async::<Value>((index + 1, tab + 1));
                tokio::select! {
                    r = &mut rx => {
                        guard.armed = false;
                        break Ok(r.ok().flatten());
                    }
                    _ = cancel_or_pending(cancel) => {
                        break Err(());
                    }
                    hl_res = hl_fut => {
                        if let Ok(v) = hl_res
                            && !v.is_nil()
                            && let Ok(node) = node_from(&s.theme.read().unwrap().clone(), v)
                        {
                            s.send(UiCmd::SelectPreview { tab, index, node });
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
    mut rx: oneshot::Receiver<Option<String>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<String>, ()> {
    let mut guard = ModalCancelGuard { ui: s.clone(), modal_id, armed: true, open: None };
    let res = tokio::select! {
        r = &mut rx => {
            guard.armed = false;
            Ok(r.ok().flatten())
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
    let cancel = parse_cancel(&t)?;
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
    let ok = s.send(UiCmd::Input {
        title: t.get::<Option<String>>("title")?.unwrap_or_default(),
        placeholder,
        default,
        secret,
        reply: tx,
        modal_id,
    });
    if !ok {
        return Ok((None, None));
    }
    Ok(match wait_input(s, modal_id, rx, cancel.as_ref()).await {
        Ok(text) => (text, None),
        Err(()) => (None, Some("cancelled".to_string())),
    })
}
