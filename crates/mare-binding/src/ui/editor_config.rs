//! `mare.ui.editor_config`: the look of the input editor.

use std::sync::Arc;

use mlua::{Lua, Table, Value};

use super::{UiCmd, UiShared};

pub(super) fn register(lua: &Lua, ui: &Table, s: Arc<UiShared>) -> mlua::Result<()> {
    // editor_config{prompt=, placeholder=, busy_placeholder=, border = "MareBorder",
    //   shell = {placeholder=, private_placeholder=, border=} | false, suggestion = string | false}
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "editor_config", move |_, t: Table| {
        let prompt: Option<String> = t.get("prompt")?;
        let placeholder: Option<String> = t.get("placeholder")?;
        let busy_placeholder: Option<String> = t.get("busy_placeholder")?;
        let border: Option<String> = t.get("border")?;
        let shell = match t.get::<Value>("shell")? {
            Value::Nil => None,
            Value::Table(st) => Some(Some(mare_shared::ui::ShellStyle {
                placeholder: st.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                private_placeholder: st.get::<Option<String>>("private_placeholder")?.unwrap_or_default(),
                border: st.get("border")?,
            })),
            _ => Some(None),
        };
        let suggestion = mare_shared::ui::suggestion_arg(&t)?;
        s.send(UiCmd::EditorConfig {
            prompt: prompt.clone(),
            placeholder: placeholder.clone(),
            busy_placeholder: busy_placeholder.clone(),
            border: border.clone(),
            shell,
            suggestion: suggestion.clone(),
        });
        if s.has_shell_mirror() {
            s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::EditorConfig {
                prompt,
                placeholder,
                busy_placeholder,
                border,
                suggestion,
            });
        }
        Ok(())
    })
}

pub(super) fn mirror_set_editor(
    s: &UiShared,
    text: &str,
    keep_draft: bool,
    prepend: bool,
    images: &[serde_json::Value],
    image_markers: &[serde_json::Value],
) {
    let markers = image_markers
        .iter()
        .filter_map(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| {
                    v.get("label").or_else(|| v.get("text")).and_then(serde_json::Value::as_str).map(str::to_owned)
                })
                .filter(|s| !s.is_empty())
        })
        .collect();
    let mimes = images
        .iter()
        .map(|v| {
            v.get("mime")
                .or_else(|| v.get("mime_type"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    if !s.has_shell_viewers() && s.has_editor_bridge() {
        return;
    }
    s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::SetEditor {
        text: text.to_owned(),
        keep_draft,
        prepend,
        image_markers: markers,
        image_mimes: mimes,
    });
}

pub(super) fn register_flag_and_hint(lua: &Lua, ui: &Table, shared: Arc<UiShared>) -> mlua::Result<()> {
    let s = shared.clone();
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "flag", move |_, (name, value): (String, bool)| {
        s.send(UiCmd::Flag { name: name.clone(), value });
        if s.has_shell_mirror() {
            s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::Flag { name, value });
        }
        Ok(())
    })?;
    let s = shared;
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "editor_hint", move |_, text: String| {
        s.send(UiCmd::EditorHint { text: text.clone() });
        if s.has_shell_mirror() {
            s.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::EditorHint { text });
        }
        Ok(())
    })
}
