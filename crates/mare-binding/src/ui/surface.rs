//! Transcript blocks, status/widgets, overlay/transcript views, notifications, and surface queries.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mlua::{Lua, Table, Value};

use super::{BlockPatch, Node, UiCmd, UiShared, node_from, patch_from};

pub(super) fn install(lua: &Lua, ui: &Table, shared: &Arc<UiShared>) -> mlua::Result<()> {
    macro_rules! sh {
        () => {
            shared.clone()
        };
    }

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
    Ok(())
}
