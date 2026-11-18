//! Theme, keymap, editor bar, and window-chrome bindings for `mare.ui`.

use std::collections::HashMap;
use std::sync::Arc;

use mlua::{Lua, LuaSerdeExt, Table, Value};

use mare_shared::bindings::{CORE_ACTIONS, Entry, When};
use mare_shared::style::Color;

use super::{UiCmd, UiShared, style_from};

pub(super) fn install(lua: &Lua, ui: &Table, shared: &Arc<UiShared>) -> mlua::Result<()> {
    macro_rules! sh {
        () => {
            shared.clone()
        };
    }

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
    // _keymap_check(context, key, when, action?) -> all, none | nil, error — validates a binding
    // before mare.keymap.set stacks it: bindable context, allowed sequences, core action support,
    // known predicates.
    let s = sh!();
    ui.set(
        "_keymap_check",
        lua.create_function(move |_, (context, key, when, action): (String, String, Value, Option<String>)| {
            let check = || -> Result<When, String> {
                for token in key.split_whitespace() {
                    let normalized = s.normalize_key(token);
                    if mare_shared::bindings::is_reserved(&normalized) {
                        return Err(format!(
                            "{} is reserved by the core and cannot be bound or unbound",
                            mare_shared::bindings::key_label(&normalized)
                        ));
                    }
                }
                s.keymap.read().unwrap().check_binding_target(&context, &key, action.as_deref())?;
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
    // _keymap_context(name, parent?) — registers a plugin subcontext (`parent` string) or removes
    // it and its descendants (`parent` nil, returning the removed context names).
    let s = sh!();
    ui.set(
        "_keymap_context",
        lua.create_function(move |lua, (name, parent): (String, Option<String>)| match parent {
            Some(p) => {
                s.keymap.write().unwrap().register_context(name.clone(), p.clone()).map_err(mlua::Error::runtime)?;
                s.send(UiCmd::SetContext { name, parent: Some(p) });
                Ok(Value::Nil)
            }
            None => {
                let removed = s.keymap.write().unwrap().remove_context(&name);
                if !removed.is_empty() {
                    s.send(UiCmd::SetContext { name, parent: None });
                }
                lua.to_value(&removed)
            }
        })?,
    )?;
    // _keymap_contexts() -> { name, ... } of every currently bindable context.
    let s = sh!();
    ui.set(
        "_keymap_contexts",
        lua.create_function(move |_, ()| {
            Ok(s.keymap.read().unwrap().bindable_contexts().into_iter().map(str::to_owned).collect::<Vec<_>>())
        })?,
    )?;
    // _core_actions() -> { { name, desc, contexts }, ... } from the core action registry.
    ui.set(
        "_core_actions",
        lua.create_function(move |lua, ()| {
            let out = lua.create_table()?;
            for (i, a) in CORE_ACTIONS.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", a.name)?;
                row.set("desc", a.desc)?;
                row.set("contexts", a.contexts.to_vec())?;
                row.set("essential", a.essential)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        })?,
    )?;
    // _set_bindings(context, key, entries) — preset/keymap.lua sends a key's whole stack in one
    // context after every change (bottom first, `{action, rank, seq, all, none}` each; empty unbinds)
    let s = sh!();
    ui.set(
        "_set_bindings",
        lua.create_function(move |_, (context, key, list): (String, String, Table)| {
            s.keymap.read().unwrap().check_bindable(&context).map_err(mlua::Error::runtime)?;
            let mut entries = vec![];
            for e in list.sequence_values::<Table>() {
                let e = e?;
                let when = When {
                    all: e.get::<Option<u8>>("all")?.unwrap_or(0),
                    none: e.get::<Option<u8>>("none")?.unwrap_or(0),
                };
                entries.push(Entry {
                    action: e.get("action")?,
                    unbound: e.get::<Option<bool>>("unbound")?.unwrap_or(false),
                    when,
                    declines: e.get::<Option<bool>>("lua")?.unwrap_or(false),
                    rank: e.get::<Option<u8>>("rank")?.unwrap_or(1),
                    seq: e.get::<Option<u64>>("seq")?.unwrap_or(0),
                });
            }
            if s.keymap.write().unwrap().set(&context, key.clone(), entries.clone()) {
                s.send(UiCmd::SetBindings { context, key, entries });
            }
            Ok(())
        })?,
    )?;
    // Use the same lookup-chain and rank rules for Lua hints and the TUI.
    let s = sh!();
    ui.set(
        "_hint",
        lua.create_function(move |_, (action, context): (String, String)| {
            let keymap = s.keymap.read().unwrap();
            let chain = keymap.chain_for(&context).map_err(mlua::Error::runtime)?;
            Ok(keymap.hint(&action, &chain).into_iter().map(str::to_owned).collect::<Vec<_>>())
        })?,
    )?;
    // _is_printable_key(key) — shares `mare_shared::bindings::is_printable_key_name` with TUI dispatch.
    ui.set(
        "_is_printable_key",
        lua.create_function(move |_, key: String| Ok(mare_shared::bindings::is_printable_key_name(&key)))?,
    )?;
    // keymap() -> { key = action } of the input (the effective binding of each key in editor)
    let s = sh!();
    ui.set(
        "keymap",
        lua.create_function(move |_, ()| {
            let keymap = s.keymap.read().unwrap();
            let chain = keymap.chain_for("editor").map_err(mlua::Error::runtime)?;
            Ok(keymap.bindings_in_chain(&chain).into_iter().collect::<HashMap<_, _>>())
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
    Ok(())
}
