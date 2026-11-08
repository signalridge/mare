//! `mare.ui`: the Lua-facing UI API. Plugins build component trees (plain tables built by
//! `ui.Line`, `ui.Span`, ... from the prelude), the core converts and caches them; the TUI
//! renders cached nodes every frame without calling back into Lua.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use mlua::{Lua, Table, Value};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::tui::style::{Color, Line, Span, Style, Theme};

/// Renderable node, already converted from Lua.
#[derive(Clone, Debug)]
pub enum Node {
    Empty,
    Line(Line),
    /// A line that is word-wrapped; continuation lines are prefixed with `indent`.
    Paragraph {
        line: Line,
        indent: Vec<Span>,
    },
    Lines(Vec<Node>),
    Markdown(String),
    Code {
        code: String,
        lang: String,
    },
    Diff {
        old: String,
        new: String,
        path: Option<String>,
    },
    Unified(String),
    /// Prefix the first rendered line with `first`, the rest with `rest`.
    Indent {
        first: Vec<Span>,
        rest: Vec<Span>,
        child: Box<Node>,
    },
    Gap(usize),
    /// Animated spinner glyph followed by a label (animated by the core).
    Spinner(Line),
    /// Truncate to at most `max` lines with a "… N more lines" hint.
    Clip {
        max: usize,
        tail: bool,
        child: Box<Node>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct BlockPatch {
    pub node: Option<Node>,
    pub markdown: Option<String>,
    pub append: Option<String>,
    pub expanded: Option<Node>,
    pub kind: Option<String>,
}

pub struct SelectItem {
    pub label: String,
    pub detail: Option<String>,
}

pub enum UiCmd {
    BlockPush {
        id: u64,
        kind: String,
        patch: BlockPatch,
    },
    BlockUpdate {
        id: u64,
        patch: BlockPatch,
    },
    BlockFinish {
        id: u64,
    },
    BlockRemove {
        id: u64,
    },
    Widget {
        id: String,
        slot: String,
        order: i64,
        node: Option<Node>,
    },
    Status {
        id: String,
        align: String,
        order: i64,
        node: Option<Node>,
    },
    Working {
        label: Option<String>,
        detail: Option<String>,
    },
    Notify {
        text: String,
        level: String,
    },
    Select {
        title: String,
        items: Vec<SelectItem>,
        selected: usize,
        reply: oneshot::Sender<Option<usize>>,
    },
    Input {
        title: String,
        placeholder: String,
        secret: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    Overlay {
        title: String,
        node: Node,
    },
    SetEditor {
        text: String,
    },
    EditorConfig {
        prompt: Option<String>,
        placeholder: Option<String>,
        busy_placeholder: Option<String>,
        border: Option<String>,
    },
    EditorHint {
        text: String,
    },
    Bind {
        key: String,
        action: String,
    },
    Unbind {
        key: String,
    },
    ThemeChanged,
    Print {
        node: Node,
    },
    /// desktop notification via OSC 9 (falls back to BEL)
    NotifyOs {
        text: String,
    },
    Clear,
    Exit,
}

pub struct UiShared {
    pub theme: RwLock<Theme>,
    pub width: AtomicU16,
    pub height: AtomicU16,
    pub tx: RwLock<Option<UnboundedSender<UiCmd>>>,
    pub next_id: AtomicU64,
    pub keymap: RwLock<HashMap<String, String>>,
    /// terminal focus (tracked via focus-change reporting)
    pub focused: AtomicBool,
}

impl UiShared {
    pub fn new() -> Arc<UiShared> {
        Arc::new(UiShared {
            theme: RwLock::new(Theme::default()),
            width: AtomicU16::new(100),
            height: AtomicU16::new(40),
            tx: RwLock::new(None),
            next_id: AtomicU64::new(1),
            keymap: RwLock::new(HashMap::new()),
            focused: AtomicBool::new(true),
        })
    }
    pub fn send(&self, cmd: UiCmd) -> bool {
        match self.tx.read().unwrap().as_ref() {
            Some(tx) => tx.send(cmd).is_ok(),
            None => false,
        }
    }
    pub fn connected(&self) -> bool {
        self.tx.read().unwrap().is_some()
    }
}

// ----------------------------------------------------------------------
// Lua → Node conversion
// ----------------------------------------------------------------------

fn color(theme: &Theme, v: Value) -> Option<Color> {
    match v {
        Value::String(s) => Some(theme.get(&s.to_str().ok()?)),
        Value::Integer(n) => Some(Color::Ansi(n as u8)),
        _ => None,
    }
}

pub fn style_from(theme: &Theme, v: &Value) -> Style {
    let mut st = Style::default();
    let Value::Table(t) = v else {
        if let Value::String(s) = v
            && let Ok(s) = s.to_str()
        {
            // a named style ("MareToolName", or a short alias like "accent")
            return theme.style(&s);
        }
        return st;
    };
    // {hl = "MareX", bold = true, ...}: start from a named style, then patch
    if let Ok(Some(name)) = t.get::<Option<String>>("hl") {
        st = theme.style(&name);
    }
    if let Some(c) = t.get::<Value>("fg").ok().and_then(|v| color(theme, v)) {
        st.fg = Some(c);
    }
    if let Some(c) = t.get::<Value>("bg").ok().and_then(|v| color(theme, v)) {
        st.bg = Some(c);
    }
    let b = |k: &str, d: bool| t.get::<Option<bool>>(k).ok().flatten().unwrap_or(d);
    st.bold = b("bold", st.bold);
    st.dim = b("dim", st.dim);
    st.italic = b("italic", st.italic);
    st.underline = b("underline", st.underline);
    st.strike = b("strike", st.strike);
    st.reverse = b("reverse", st.reverse);
    st
}

fn span_from(theme: &Theme, v: Value) -> mlua::Result<Option<Span>> {
    Ok(match v {
        Value::String(s) => Some(Span::raw(crate::tui::style::expand_tabs(&s.to_str()?))),
        Value::Integer(n) => Some(Span::raw(n.to_string())),
        Value::Number(n) => Some(Span::raw(n.to_string())),
        Value::Table(t) => {
            let text: String = t.get::<Option<String>>("text")?.unwrap_or_default();
            let style = style_from(theme, &t.get::<Value>("style")?);
            Some(Span::styled(crate::tui::style::expand_tabs(&text), style))
        }
        _ => None,
    })
}

fn spans_from(theme: &Theme, v: Value) -> mlua::Result<Vec<Span>> {
    match v {
        Value::Table(t) if t.get::<Option<String>>("type")?.is_none() => {
            let mut out = vec![];
            for v in t.sequence_values::<Value>() {
                if let Some(s) = span_from(theme, v?)? {
                    out.push(s);
                }
            }
            Ok(out)
        }
        Value::Table(t) if t.get::<Option<String>>("type")?.as_deref() == Some("line") => {
            spans_from(theme, t.get("spans")?)
        }
        v => Ok(span_from(theme, v)?.into_iter().collect()),
    }
}

fn line_from(theme: &Theme, t: &Table) -> mlua::Result<Line> {
    let mut line = Line::new(spans_from(theme, t.get("spans")?)?);
    let base = style_from(theme, &t.get::<Value>("style")?);
    if base != Style::default() {
        line = line.base_style(base);
    }
    if let Some(bg) = t.get::<Value>("fill").ok().and_then(|v| color(theme, v)) {
        line.fill_bg = Some(bg);
    }
    Ok(line)
}

pub fn node_from(theme: &Theme, v: Value) -> mlua::Result<Node> {
    let t = match v {
        Value::Nil => return Ok(Node::Empty),
        Value::String(s) => return Ok(Node::Paragraph { line: Line::raw(s.to_str()?.to_string()), indent: vec![] }),
        Value::Table(t) => t,
        _ => return Ok(Node::Empty),
    };
    let ty: Option<String> = t.get("type")?;
    let Some(ty) = ty else {
        // plain array of nodes
        let mut out = vec![];
        for v in t.sequence_values::<Value>() {
            out.push(node_from(theme, v?)?);
        }
        return Ok(Node::Lines(out));
    };
    Ok(match ty.as_str() {
        "span" => Node::Line(Line::new(span_from(theme, Value::Table(t))?.into_iter().collect())),
        "line" => {
            let line = line_from(theme, &t)?;
            if t.get::<Option<bool>>("wrap")?.unwrap_or(false) {
                let indent = spans_from(theme, t.get("indent")?)?;
                Node::Paragraph { line, indent }
            } else {
                Node::Line(line)
            }
        }
        "paragraph" => {
            let line = line_from(theme, &t)?;
            Node::Paragraph { line, indent: spans_from(theme, t.get("indent")?)? }
        }
        "lines" => {
            let mut out = vec![];
            if let Some(items) = t.get::<Option<Table>>("items")? {
                for v in items.sequence_values::<Value>() {
                    out.push(node_from(theme, v?)?);
                }
            }
            Node::Lines(out)
        }
        "markdown" => Node::Markdown(t.get::<Option<String>>("text")?.unwrap_or_default()),
        "code" => Node::Code {
            code: t.get::<Option<String>>("code")?.unwrap_or_default(),
            lang: t.get::<Option<String>>("lang")?.unwrap_or_default(),
        },
        "diff" => match t.get::<Option<String>>("unified")? {
            Some(u) => Node::Unified(u),
            None => Node::Diff {
                old: t.get::<Option<String>>("old")?.unwrap_or_default(),
                new: t.get::<Option<String>>("new")?.unwrap_or_default(),
                path: t.get("path")?,
            },
        },
        "indent" => {
            let first = spans_from(theme, t.get("first")?)?;
            let rest = match t.get::<Value>("rest")? {
                Value::Nil => {
                    let w: usize = first.iter().map(|s| s.width()).sum();
                    vec![Span::raw(" ".repeat(w))]
                }
                v => spans_from(theme, v)?,
            };
            Node::Indent { first, rest, child: Box::new(node_from(theme, t.get("child")?)?) }
        }
        "gap" => Node::Gap(t.get::<Option<usize>>("n")?.unwrap_or(1)),
        "spinner" => Node::Spinner(Line::new(spans_from(theme, t.get("label")?)?)),
        "clip" => Node::Clip {
            max: t.get::<Option<usize>>("max")?.unwrap_or(5),
            tail: t.get::<Option<bool>>("tail")?.unwrap_or(false),
            child: Box::new(node_from(theme, t.get("child")?)?),
        },
        _ => Node::Empty,
    })
}

const PRELUDE: &str = include_str!("ui_prelude.lua");

/// "<C-t>" / "C-t" / "Ctrl+T" → canonical "ctrl+t".
pub fn normalize_key(k: &str) -> String {
    let inner = k.trim().trim_start_matches('<').trim_end_matches('>');
    match crate::tui::keys::parse_key(inner) {
        Some((code, mods)) => {
            let ev = crossterm::event::KeyEvent::new(code, mods);
            crate::tui::keys::key_to_string(&ev)
        }
        None => inner.to_lowercase(),
    }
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
    p.markdown = t.get("markdown")?;
    p.append = t.get("append")?;
    p.kind = t.get("kind")?;
    Ok(p)
}

pub fn install(lua: &Lua, mare: &Table, shared: Arc<UiShared>) -> mlua::Result<()> {
    let ui: Table = lua.load(PRELUDE).set_name("@core/ui_prelude.lua").eval()?;

    macro_rules! sh {
        () => {
            shared.clone()
        };
    }

    let s = sh!();
    ui.set("connected", lua.create_function(move |_, ()| Ok(s.connected()))?)?;
    let s = sh!();
    ui.set("width", lua.create_function(move |_, ()| Ok(s.width.load(Ordering::Relaxed)))?)?;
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
                let lines = crate::tui::render::render_node(&node, 100, &theme, 0);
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
    // set_status(id, align, node|nil, order)
    let s = sh!();
    ui.set(
        "set_status",
        lua.create_function(move |_, (id, align, v, order): (String, Option<String>, Value, Option<i64>)| {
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
            });
            Ok(())
        })?,
    )?;
    // working(label|nil, detail)
    let s = sh!();
    ui.set(
        "working",
        lua.create_function(move |_, (label, detail): (Option<String>, Option<String>)| {
            s.send(UiCmd::Working { label, detail });
            Ok(())
        })?,
    )?;
    // notify_os(text, {only_unfocused = false}) -> sent?
    let s = sh!();
    ui.set(
        "notify_os",
        lua.create_function(move |_, (text, opts): (String, Option<Table>)| {
            let only_unfocused =
                opts.and_then(|o| o.get::<Option<bool>>("only_unfocused").ok().flatten()).unwrap_or(false);
            if only_unfocused && s.focused.load(Ordering::Relaxed) {
                return Ok(false);
            }
            Ok(s.send(UiCmd::NotifyOs { text }))
        })?,
    )?;
    let s = sh!();
    ui.set("focused", lua.create_function(move |_, ()| Ok(s.focused.load(Ordering::Relaxed)))?)?;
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
        lua.create_async_function(move |_, t: Table| {
            let s = s.clone();
            async move {
                let title: String = t.get::<Option<String>>("title")?.unwrap_or_default();
                let selected = t.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1);
                let mut items = vec![];
                if let Some(list) = t.get::<Option<Table>>("items")? {
                    for v in list.sequence_values::<Value>() {
                        match v? {
                            Value::String(s) => items.push(SelectItem { label: s.to_str()?.to_string(), detail: None }),
                            Value::Table(it) => items.push(SelectItem {
                                label: it.get::<Option<String>>("label")?.unwrap_or_default(),
                                detail: it.get("detail")?,
                            }),
                            _ => {}
                        }
                    }
                }
                let (tx, rx) = oneshot::channel();
                if !s.send(UiCmd::Select { title, items, selected, reply: tx }) {
                    return Ok(None);
                }
                Ok(rx.await.ok().flatten().map(|i| i + 1))
            }
        })?,
    )?;
    // input{title, placeholder, secret} -> string | nil
    let s = sh!();
    ui.set(
        "input",
        lua.create_async_function(move |_, t: Table| {
            let s = s.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                let ok = s.send(UiCmd::Input {
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    placeholder: t.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                    secret: t.get::<Option<bool>>("secret")?.unwrap_or(false),
                    reply: tx,
                });
                if !ok {
                    return Ok(None);
                }
                Ok(rx.await.ok().flatten())
            }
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
    let s = sh!();
    ui.set(
        "set_editor",
        lua.create_function(move |_, text: String| {
            s.send(UiCmd::SetEditor { text });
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
    // editor_config{prompt=, placeholder=, busy_placeholder=, border = "MareBorder"}
    let s = sh!();
    ui.set(
        "editor_config",
        lua.create_function(move |_, t: Table| {
            s.send(UiCmd::EditorConfig {
                prompt: t.get("prompt")?,
                placeholder: t.get("placeholder")?,
                busy_placeholder: t.get("busy_placeholder")?,
                border: t.get("border")?,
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
    ui.set("normalize_key", lua.create_function(|_, k: String| Ok(normalize_key(&k)))?)?;
    // bind(key, action) — key press emits event `key/<action>`. Keys: "ctrl+t" or "<C-t>".
    let s = sh!();
    ui.set(
        "bind",
        lua.create_function(move |_, (key, action): (String, String)| {
            let key = normalize_key(&key);
            s.keymap.write().unwrap().insert(key.clone(), action.clone());
            s.send(UiCmd::Bind { key, action });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set(
        "unbind",
        lua.create_function(move |_, key: String| {
            let key = normalize_key(&key);
            s.keymap.write().unwrap().remove(&key);
            s.send(UiCmd::Unbind { key });
            Ok(())
        })?,
    )?;
    let s = sh!();
    ui.set("keymap", lua.create_function(move |_, ()| Ok(s.keymap.read().unwrap().clone()))?)?;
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
    ui.set(
        "exit",
        lua.create_function(move |_, ()| {
            s.send(UiCmd::Exit);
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
            let lines = crate::tui::render::render_node(&node, w.unwrap_or(80), &theme, 0);
            Ok(lines.iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n"))
        })?,
    )?;
    mare.set("ui", ui)?;
    lua.load(include_str!("ui_components.lua")).set_name("@core/ui_components.lua").call::<()>(mare.clone())?;
    Ok(())
}
