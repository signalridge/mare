//! `mare.ui.editor_config`: the look of the input editor.

use std::sync::Arc;

use mlua::{Lua, Table, Value};

use super::{UiCmd, UiShared};

pub(super) fn register(lua: &Lua, ui: &Table, s: Arc<UiShared>) -> mlua::Result<()> {
    // editor_config{prompt=, placeholder=, busy_placeholder=, border = "MareBorder",
    //   shell = {placeholder=, private_placeholder=, border=} | false, suggestion = string | false}
    mare_shared::lua::reg::set_sync_fn(lua, ui, "ui", "editor_config", move |_, t: Table| {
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
            suggestion: mare_shared::ui::suggestion_arg(&t)?,
        });
        Ok(())
    })
}
