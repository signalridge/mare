//! Settings of the input editor set from Lua through `mare.ui.editor_config`.

/// How the input looks in shell mode: set by the plugin that
/// owns shell mode through `mare.ui.editor_config{ shell = … }`.
#[derive(Debug, Clone, Default)]
pub struct ShellStyle {
    pub placeholder: String,
    pub private_placeholder: String,
    pub border: Option<String>,
}

/// `editor_config{ suggestion = string | false }`, a transient placeholder: `Some(Some(text))`
/// shows it, `Some(None)` removes it, `None` (absent) leaves it unchanged.
pub fn suggestion_arg(opts: &mlua::Table) -> mlua::Result<Option<Option<String>>> {
    Ok(match opts.get::<mlua::Value>("suggestion")? {
        mlua::Value::Nil => None,
        mlua::Value::String(s) => Some(Some(s.to_str()?.to_string())),
        _ => Some(None),
    })
}
