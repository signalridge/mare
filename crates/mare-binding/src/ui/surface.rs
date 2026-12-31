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

    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "image_id", |_, ()| crate::ui_node::new_image_id())?;
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "layout_revision", |_, ()| Ok(mare_shared::style::theme_gen()))?;
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "markdown_blocks", |lua, text: String| {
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
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "validate_node", move |lua, value: Value| {
        let node = node_from(&s.theme.read().unwrap(), value)?;
        let info = lua.create_table()?;
        info.set("images", node.contains_images())?;
        Ok((!matches!(node, Node::Empty), info))
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "connected", move |_, ()| Ok(s.connected()))?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "can_respond", move |_, ()| Ok(s.can_respond()))?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "width", move |_, ()| Ok(s.width.load(Ordering::Relaxed)))?;
    // display_path(path, max_width?) -> "~/…" with middle elision (mare_shared::style::display_path)
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "display_path", |_, (path, max): (String, Option<usize>)| {
        let home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(mare_shared::style::display_path(&path, &home, max.unwrap_or(0)))
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "height", move |_, ()| Ok(s.height.load(Ordering::Relaxed)))?;

    // push(kind, {node=, markdown=, expanded=}) -> id
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "push", move |lua, (kind, t): (String, Option<Table>)| {
        let id = s.next_id.fetch_add(1, Ordering::Relaxed);
        let patch = match t {
            Some(t) => patch_from(lua, &s, &t)?,
            None => BlockPatch::default(),
        };
        s.send(UiCmd::BlockPush { id, kind, patch });
        Ok(id)
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "update", move |lua, (id, t): (u64, Table)| {
        let patch = patch_from(lua, &s, &t)?;
        s.send(UiCmd::BlockUpdate { id, patch });
        Ok(())
    })?;
    // append(id, text): streaming markdown append (fast path)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "append", move |_, (id, text): (u64, String)| {
        s.send(UiCmd::BlockUpdate { id, patch: BlockPatch { append: Some(text), ..Default::default() } });
        Ok(())
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "finish", move |_, id: u64| {
        s.send(UiCmd::BlockFinish { id });
        Ok(())
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "remove", move |_, id: u64| {
        s.send(UiCmd::BlockRemove { id });
        Ok(())
    })?;
    // set_expanded(id, value|nil): one block's own expanded state (fullscreen only)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "set_expanded", move |_, (id, value): (u64, Option<bool>)| {
        s.send(UiCmd::BlockDisclosure { id, value });
        Ok(())
    })?;
    // print(node): write directly into scrollback (above the active area)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "print", move |lua, v: Value| {
        let mirror_v = s.has_shell_viewers().then(|| v.clone());
        let theme = s.theme.read().unwrap().clone();
        let node = node_from(&theme, v)?;
        let sent = s.send(UiCmd::Print { node: node.clone() });
        if !sent {
            // headless: plain text to stderr
            let _ = &theme;
            let lines = s.render(&node, 100);
            for l in lines {
                eprintln!("{}", l.plain());
            }
        } else if let Some(mv) = mirror_v {
            let wire = crate::ui_wire::encode_node_or_string_json(lua, mv).ok().flatten();
            let text = s.render(&node, 80).into_iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n");
            s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Print { text, node: wire });
        }
        Ok(())
    })?;
    // set_widget(id, slot, node|nil, order)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "set_widget",
        move |lua, (id, slot, v, order): (String, Option<String>, Value, Option<i64>)| {
            let slot = match slot.as_deref() {
                Some(name) => mare_shared::layout::validate_widget_slot(name).map_err(mlua::Error::RuntimeError)?,
                None => "above-editor",
            };
            let mirror_v = s.has_shell_mirror().then(|| v.clone());
            let theme = s.theme.read().unwrap().clone();
            let node = match v {
                Value::Nil => None,
                v => Some(node_from(&theme, v)?),
            };
            let order_val = order.unwrap_or(0);
            s.send(UiCmd::Widget { id: id.clone(), slot: slot.into(), order: order_val, node });
            if let Some(mv) = mirror_v {
                let wire = crate::ui_wire::encode_node_or_string_json(lua, mv).ok().flatten();
                s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Widget {
                    id,
                    slot: slot.into(),
                    order: order_val,
                    node: wire,
                });
            }
            Ok(())
        },
    )?;
    // set_status(id, align, node|nil, order, keep) — `keep`: stays whole on a narrow terminal
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "set_status",
        move |lua, (id, align, v, order, keep): (String, Option<String>, Value, Option<i64>, Option<bool>)| {
            let align = match align.as_deref() {
                Some(name) => mare_shared::layout::validate_status_align(name).map_err(mlua::Error::RuntimeError)?,
                None => "left",
            };
            let mirror_v = s.has_shell_mirror().then(|| v.clone());
            let theme = s.theme.read().unwrap().clone();
            let node = match v {
                Value::Nil => None,
                v => Some(node_from(&theme, v)?),
            };
            let order_val = order.unwrap_or(0);
            let keep_val = keep.unwrap_or(false);
            s.send(UiCmd::Status { id: id.clone(), align: align.into(), order: order_val, node, keep: keep_val });
            if let Some(mv) = mirror_v {
                let wire = crate::ui_wire::encode_node_or_string_json(lua, mv).ok().flatten();
                s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Status {
                    id,
                    align: align.into(),
                    order: order_val,
                    keep: keep_val,
                    node: wire,
                });
            }
            Ok(())
        },
    )?;
    // set_layout(layout|nil, opts?) — validates, persists to `mare.o.ui` unless `opts.persist == false`, and applies
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "set_layout",
        move |lua, (spec, opts): (Value, Option<Table>)| {
            let persist = match opts {
                Some(ref t) => match t.get::<Value>("persist")? {
                    Value::Nil => true,
                    Value::Boolean(b) => b,
                    _ => return Err(mlua::Error::runtime("ui.set_layout: opts.persist must be a boolean")),
                },
                None => true,
            };
            let cfg = parse_layout_config(spec.clone(), None)?;
            if persist
                && let Ok(mare_tbl) = lua.globals().get::<Table>("mare")
                && let Ok(Value::Table(o)) = mare_tbl.get::<Value>("o")
            {
                let ui_tbl = lua.create_table()?;
                let layout_tbl = normalize_layout_for_option(lua, spec)?;
                ui_tbl.set("layout", layout_tbl)?;
                o.set("ui", ui_tbl)?;
            }
            *s.layout.write().unwrap() = cfg.clone();
            s.send(UiCmd::Layout(cfg));
            Ok(())
        },
    )?;
    // working(label|nil, detail, {background = true}) — `background`: a shell command the
    // background key can move aside
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "working",
        move |_, (label, detail, opts): (Option<String>, Option<String>, Option<Table>)| {
            let background = opts.and_then(|o| o.get::<Option<bool>>("background").ok().flatten()).unwrap_or(false);
            s.send(UiCmd::Working { label: label.clone(), detail: detail.clone(), background });
            if s.has_shell_mirror() {
                s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Working { label, detail, background });
            }
            Ok(())
        },
    )?;
    // notify_os(text, {only_unfocused = false, protocol = "auto"|"osc9"|"osc777"|"osc99"|"bel"|"native",
    //   bell = false}) -> sent? `only_unfocused` holds back only while the terminal is known to be
    // focused: a terminal that never reported focus counts as unknown, and the notice goes out
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "notify_os", move |_, (text, opts): (String, Option<Table>)| {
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
    })?;
    let s = sh!();
    // set_queued(n): how many messages wait in the agent queue (drives ↑ / Enter on empty input)
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "set_queued", move |_, n: usize| {
        if s.queued.swap(n, Ordering::Relaxed) != n {
            s.send(UiCmd::Redraw);
        }
        Ok(())
    })?;
    let s = sh!();
    // set_queue_mode(n): 0 nothing selected, 1 a queued message selected, 2 one being edited
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "set_queue_mode", move |_, n: u8| {
        if s.queue_mode.swap(n, Ordering::Relaxed) != n {
            s.send(UiCmd::Redraw);
        }
        Ok(())
    })?;
    let s = sh!();
    // focused() -> true / false, or nil while the terminal hasn't reported focus yet
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "focused", move |_, ()| {
        Ok(s.focus_known.load(Ordering::Relaxed).then(|| s.focused.load(Ordering::Relaxed)))
    })?;
    // caps() -> the terminal capability table (static table + startup probe + `ui/caps`
    // listeners): {sync, scroll_region, truecolor, grapheme, kitty_keyboard, position_known, …}
    let s2 = shared.clone();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "caps", move |lua, ()| {
        mare_shared::lua::json_to_lua(lua, &s2.caps.read().unwrap())
    })?;
    // slow_frames() -> { {at_ms, ms, what}, … } frames over 16ms, newest last (128 kept)
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "slow_frames", |lua, ()| {
        let v: Vec<serde_json::Value> = mare_shared::profile::slow_frames()
            .into_iter()
            .map(|(at, ms, what)| serde_json::json!({ "at_ms": at, "ms": ms, "what": what }))
            .collect();
        mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(v))
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "notification_history", move |lua, ()| {
        let out = lua.create_table()?;
        for (index, (text, level)) in s.notification_history().into_iter().enumerate() {
            let item = lua.create_table()?;
            item.set("text", text)?;
            item.set("level", level)?;
            out.set(index + 1, item)?;
        }
        Ok(out)
    })?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "notify",
        move |_, (text, level, opts): (String, Option<String>, Option<mlua::Value>)| {
            let level = level.unwrap_or_else(|| "info".into());
            let id = match opts {
                Some(mlua::Value::Table(table)) => match table.get::<mlua::Value>("id")? {
                    mlua::Value::String(s) => s.to_str().ok().as_deref().map(str::to_owned).filter(|s| !s.is_empty()),
                    _ => None,
                },
                _ => None,
            };
            if !s.send(UiCmd::Notify { text: text.clone(), level: level.clone(), id: id.clone() }) {
                eprintln!("[{level}] {text}");
            } else if s.has_shell_viewers() {
                s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Notify { text, level, id });
            }
            Ok(())
        },
    )?;
    // overlay(title, node, opts?): read-only or focused custom popup (Esc closes)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "overlay",
        move |lua, (title, v, opts): (String, Value, Option<Table>)| {
            let OverlayOpts { context, cursor } = parse_overlay_opts(&s.keymap.read().unwrap(), opts)?;
            let mirror_v = s.has_shell_mirror().then(|| v.clone());
            let theme = s.theme.read().unwrap().clone();
            s.send(UiCmd::Overlay {
                title: title.clone(),
                node: node_from(&theme, v)?,
                context: context.clone(),
                cursor,
            });
            if let Some(mv) = mirror_v {
                let wire = crate::ui_wire::encode_node_or_string_json(lua, mv).ok().flatten();
                s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Overlay { title, node: wire, context });
            }
            Ok(())
        },
    )?;
    // transcript(title, node, opts?): full-screen transcript view (Ctrl+T style) with this
    // content; calling again with the same id (or title when id is omitted) refreshes it in place
    // (live tailing). opts: { id?, subagent_id?, keys?, header?, footer?, composer? }
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "transcript",
        move |_, (title, v, opts): (String, Value, Option<Table>)| {
            let theme = s.theme.read().unwrap().clone();
            let mut keys = vec![];
            let mut id = None;
            let mut subagent_id = None;
            let mut header = None;
            let mut footer = None;
            let mut composer = None;
            if let Some(o) = opts {
                id = o.get::<Option<String>>("view_id")?.or(o.get::<Option<String>>("id")?);
                subagent_id = o.get::<Option<String>>("subagent_id")?;
                if let Some(list) = o.get::<Option<Table>>("keys")? {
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
                match o.get::<Value>("header")? {
                    Value::Nil => {}
                    hv => header = Some(node_from(&theme, hv)?),
                }
                match o.get::<Value>("footer")? {
                    Value::Nil => {}
                    fv => footer = Some(node_from(&theme, fv)?),
                }
                if let Some(comp) = o.get::<Option<Table>>("composer")? {
                    composer = Some(mare_shared::ui::TranscriptComposerSpec {
                        prompt: comp.get::<Option<String>>("prompt")?,
                        placeholder: comp.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                        submit_action: comp.get::<Option<String>>("submit_action")?,
                        readonly_reason: comp.get::<Option<String>>("readonly_reason")?,
                    });
                }
            }
            let resolved_id = id.clone().unwrap_or_else(|| title.clone());
            if s.send(UiCmd::TranscriptView {
                id,
                subagent_id,
                title,
                node: node_from(&theme, v)?,
                keys,
                header,
                footer,
                composer,
            }) {
                *s.transcript_view_id.write().unwrap() = Some(resolved_id);
            }
            Ok(())
        },
    )?;
    // transcript_title() -> title of the plugin transcript view while open, else nil
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "transcript_title", move |_, ()| {
        Ok(s.transcript_title.read().unwrap().clone())
    })?;
    // transcript_id() -> stable view id of the plugin transcript view while open, else nil
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "transcript_id", move |_, ()| {
        Ok(s.transcript_view_id.read().unwrap().clone())
    })?;
    // transcript_close(title_or_opts?): close the plugin transcript view (only while matching)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "transcript_close", move |_, target: Option<Value>| {
        let (id, title) = match target {
            None | Some(Value::Nil) => (None, None),
            Some(Value::String(st)) => (None, Some(st.to_str()?.to_string())),
            Some(Value::Table(t)) => (
                t.get::<Option<String>>("view_id")?.or(t.get::<Option<String>>("id")?),
                t.get::<Option<String>>("title")?,
            ),
            _ => return Err(mlua::Error::runtime("ui.transcript_close expects nil, string, or {id?, title?}")),
        };
        s.send(UiCmd::TranscriptClose { id, title });
        Ok(())
    })?;
    // transcript_clear_draft(view_id, revision?): clear an open view's composer draft when revision matches
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        ui,
        "ui",
        "transcript_clear_draft",
        move |_, (view_id, revision): (String, Option<u64>)| {
            s.send(UiCmd::TranscriptClearDraft { view_id, revision });
            Ok(())
        },
    )?;
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "clear", move |_, ()| {
        s.send(UiCmd::Clear);
        Ok(())
    })?;
    let s = sh!();
    // exit({force?}): leave; without force an exit guard (exit_guard) gets to ask first
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "exit", move |_, opts: Option<Table>| {
        let force = opts.and_then(|o| o.get::<Option<bool>>("force").ok().flatten()).unwrap_or(false);
        s.send(if force { UiCmd::ExitForce } else { UiCmd::Exit });
        Ok(())
    })?;
    // exit_guard(on): route user-initiated exits through the `app/exit-requested` event
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "exit_guard", move |_, on: bool| {
        s.send(UiCmd::ExitGuard { on });
        Ok(())
    })?;
    // detachable() -> the session's `mare bg attach` name in a detachable worker, else nil
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "detachable", move |_, ()| {
        Ok(s.detach_name.read().unwrap().clone())
    })?;
    // attach_command() -> the exact shell-quoted `mare bg attach …` command, else nil
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "attach_command", move |_, ()| Ok(s.detach_command()))?;
    // detach_terminal() -> true | false, reason: release the terminal of a detachable worker
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "detach_terminal", move |_, ()| {
        if s.detach_name.read().unwrap().is_none() {
            return Ok((false, Some("not detachable")));
        }
        if !s.detach_attached.load(std::sync::atomic::Ordering::Acquire) {
            return Ok((false, Some("not attached")));
        }
        if !s.send(UiCmd::DetachTerminal) {
            return Ok((false, Some("not attached")));
        }
        Ok((true, None))
    })?;
    // web(action?) -> { running, viewers, url?, message?, error? }: control the TUI web viewer
    let s = sh!();
    mare_shared::lua::reg::set_async_fn(lua, ui, "ui", "web", move |lua, action: Option<String>| {
        let s = s.clone();
        async move {
            let act = match action.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
                None | Some("status") => mare_shared::ui::WebControlAction::Status,
                Some("on") => mare_shared::ui::WebControlAction::On,
                Some("off") => mare_shared::ui::WebControlAction::Off,
                Some(other) => {
                    return Err(mlua::Error::runtime(format!(
                        "mare.ui.web: expected \"on\", \"off\", or \"status\", got \"{other}\""
                    )));
                }
            };
            let (reply, answer) = tokio::sync::oneshot::channel();
            let sent = s.send(UiCmd::WebControl { action: act, reply });
            let r = if sent {
                answer.await.unwrap_or_else(|_| mare_shared::ui::WebControlReply::no_tui())
            } else {
                mare_shared::ui::WebControlReply::no_tui()
            };
            let t = lua.create_table()?;
            t.set("running", r.running)?;
            t.set("viewers", r.viewers)?;
            if let Some(ui_installed) = r.ui_installed {
                t.set("ui_installed", ui_installed)?;
            }
            if let Some(url) = r.url {
                t.set("url", url)?;
            }
            if let Some(msg) = r.message {
                t.set("message", msg)?;
            }
            if let Some(err) = r.error {
                t.set("error", err)?;
            }
            Ok(t)
        }
    })?;
    // render(node, width) -> plain text lines (handy for headless/export)
    let s = sh!();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "render_text", move |_, (v, w): (Value, Option<usize>)| {
        let theme = s.theme.read().unwrap().clone();
        let node = node_from(&theme, v)?;
        let _ = &theme;
        let lines = s.render(&node, w.unwrap_or(80));
        Ok(lines.iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n"))
    })?;
    Ok(())
}

fn parse_layout_config(spec: Value, extra_regions: Option<Table>) -> mlua::Result<mare_shared::layout::LayoutConfig> {
    use mare_shared::layout::{LayoutConfig, RawRegionConfig};
    use std::collections::BTreeMap;

    let mut order: Option<Vec<String>> = None;
    let mut raw_regions: BTreeMap<String, RawRegionConfig> = BTreeMap::new();

    let parse_regions_table = |reg_tbl: &Table, out: &mut BTreeMap<String, RawRegionConfig>| -> mlua::Result<()> {
        for pair in reg_tbl.pairs::<Value, Value>() {
            let (k, v) = pair?;
            let name = match k {
                Value::String(s) => s.to_str()?.to_string(),
                other => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "ui.layout.regions key must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            if name.len() > mare_shared::layout::MAX_REGION_NAME_LEN {
                return Err(mlua::Error::RuntimeError(format!(
                    "unknown layout region (name too long: {} bytes, max {})",
                    name.len(),
                    mare_shared::layout::MAX_REGION_NAME_LEN
                )));
            }
            let entry_tbl = match v {
                Value::Table(t) => t,
                other => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "ui.layout.regions.{name} must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            let mut raw = RawRegionConfig::default();
            for ep in entry_tbl.pairs::<Value, Value>() {
                let (ek, ev) = ep?;
                let key = match ek {
                    Value::String(s) => s.to_str()?.to_string(),
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "ui.layout.regions.{name} key must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                match key.as_str() {
                    "max_height" => match ev {
                        Value::Integer(n) if n >= 0 => raw.max_height = Some(n as usize),
                        Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => raw.max_height = Some(n as usize),
                        _ => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "ui.layout.regions.{name}.max_height must be a positive integer"
                            )));
                        }
                    },
                    "hidden" => match ev {
                        Value::Boolean(b) => raw.hidden = Some(b),
                        _ => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "ui.layout.regions.{name}.hidden must be a boolean"
                            )));
                        }
                    },
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "unknown key `{other}` in ui.layout.regions.{name}"
                        )));
                    }
                }
            }
            out.insert(name, raw);
        }
        Ok(())
    };

    if let Some(ref reg_tbl) = extra_regions {
        parse_regions_table(reg_tbl, &mut raw_regions)?;
    }

    match spec {
        Value::Nil => {}
        Value::Table(t) => {
            let len = t.raw_len();
            let mut array_items = Vec::new();
            if len > 0 {
                for i in 1..=len {
                    match t.raw_get::<Value>(i)? {
                        Value::String(s) => array_items.push(s.to_str()?.to_string()),
                        other => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "ui.layout[{i}] must be a region name string, got {}",
                                other.type_name()
                            )));
                        }
                    }
                }
                order = Some(array_items);
            }
            for pair in t.pairs::<Value, Value>() {
                let (k, v) = pair?;
                match k {
                    Value::Integer(i) if i >= 1 && (i as usize) <= len => {}
                    Value::String(s) => {
                        let key = s.to_str()?.to_string();
                        match key.as_str() {
                            "order" => {
                                if order.is_some() {
                                    return Err(mlua::Error::RuntimeError(
                                        "ui.layout cannot specify both array items and `order`".into(),
                                    ));
                                }
                                let ot = match v {
                                    Value::Table(ot) => ot,
                                    other => {
                                        return Err(mlua::Error::RuntimeError(format!(
                                            "ui.layout.order must be a list of region names, got {}",
                                            other.type_name()
                                        )));
                                    }
                                };
                                let olen = ot.raw_len();
                                let mut items = Vec::with_capacity(olen);
                                for i in 1..=olen {
                                    match ot.raw_get::<Value>(i)? {
                                        Value::String(rs) => items.push(rs.to_str()?.to_string()),
                                        other => {
                                            return Err(mlua::Error::RuntimeError(format!(
                                                "ui.layout.order[{i}] must be a region name string, got {}",
                                                other.type_name()
                                            )));
                                        }
                                    }
                                }
                                order = Some(items);
                            }
                            "regions" => {
                                let rt = match v {
                                    Value::Table(rt) => rt,
                                    other => {
                                        return Err(mlua::Error::RuntimeError(format!(
                                            "ui.layout.regions must be a table, got {}",
                                            other.type_name()
                                        )));
                                    }
                                };
                                parse_regions_table(&rt, &mut raw_regions)?;
                            }
                            other => {
                                return Err(mlua::Error::RuntimeError(format!("unknown key `{other}` in ui.layout")));
                            }
                        }
                    }
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "unexpected key `{}` in ui.layout",
                            other.type_name()
                        )));
                    }
                }
            }
        }
        other => {
            return Err(mlua::Error::RuntimeError(format!(
                "ui.layout must be a table or nil, got {}",
                other.type_name()
            )));
        }
    }

    LayoutConfig::validate(order, raw_regions).map_err(mlua::Error::RuntimeError)
}

fn normalize_layout_for_option(lua: &Lua, spec: Value) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    match spec {
        Value::Nil => {
            let order = lua.create_table()?;
            for (i, r) in mare_shared::layout::DEFAULT_STACK_ORDER.iter().enumerate() {
                order.set(i + 1, r.as_str())?;
            }
            out.set("order", order)?;
            out.set("regions", lua.create_table()?)?;
        }
        Value::Table(t) => {
            let len = t.raw_len();
            if len > 0 {
                let order = lua.create_table()?;
                for i in 1..=len {
                    order.set(i, t.raw_get::<Value>(i)?)?;
                }
                out.set("order", order)?;
            } else if let Ok(v) = t.get::<Value>("order")
                && !v.is_nil()
            {
                out.set("order", v)?;
            }
            if let Ok(v) = t.get::<Value>("regions")
                && !v.is_nil()
            {
                out.set("regions", v)?;
            } else {
                out.set("regions", lua.create_table()?)?;
            }
        }
        _ => {}
    }
    Ok(out)
}

fn parse_nonneg_int(tbl: &Table, key: &str) -> mlua::Result<usize> {
    match tbl.get::<Value>(key)? {
        Value::Integer(n) if n >= 0 => usize::try_from(n)
            .map_err(|_| mlua::Error::RuntimeError(format!("ui.overlay: cursor.{key} is out of range"))),
        _ => Err(mlua::Error::RuntimeError(format!("ui.overlay: cursor.{key} must be a non-negative integer"))),
    }
}

#[derive(Default)]
struct OverlayOpts {
    context: Option<String>,
    cursor: Option<(usize, usize)>,
}

fn parse_overlay_opts(keymap: &mare_shared::bindings::Keymap, opts: Option<Table>) -> mlua::Result<OverlayOpts> {
    let Some(opts) = opts else {
        return Ok(OverlayOpts::default());
    };
    let context = opts.get::<Option<String>>("context")?;
    if let Some(ref ctx) = context {
        let chain = keymap.chain_for(ctx).map_err(|e| mlua::Error::RuntimeError(format!("ui.overlay: {e}")))?;
        if !chain.contains(&"info") {
            return Err(mlua::Error::RuntimeError(format!(
                "ui.overlay: context \"{ctx}\" must be \"info\" or a registered \"info.*\" subcontext"
            )));
        }
        keymap.check_bindable(ctx).map_err(|e| mlua::Error::RuntimeError(format!("ui.overlay: {e}")))?;
    }
    let cursor = match opts.get::<Value>("cursor")? {
        Value::Nil => None,
        Value::Table(cur) => Some((parse_nonneg_int(&cur, "row")?, parse_nonneg_int(&cur, "col")?)),
        _ => {
            return Err(mlua::Error::RuntimeError("ui.overlay: opts.cursor must be a { row, col } table".into()));
        }
    };
    Ok(OverlayOpts { context, cursor })
}
