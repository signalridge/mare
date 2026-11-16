//! The `mare.Error` value in Lua (SPEC 5.8.1): a table `{code, message, data?}` that prints as
//! `code: message`. A Lua table raised as an error keeps no structure once it crosses a Rust
//! boundary (mlua turns it into its text), so printing it also records the table under that
//! text: a bridge that gets the text back (mare.exec.run's thread) can recall the value itself.
use mlua::{Lua, Table, Value};

const META: &str = "mare.error.meta";
const RECENT: &str = "mare.error.recent";

fn recent(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(table) = lua.named_registry_value::<Table>(RECENT) {
        return Ok(table);
    }
    // weak values: a recalled error lives only while something still holds it
    let table = lua.create_table()?;
    let mode = lua.create_table()?;
    mode.set("__mode", "v")?;
    table.set_metatable(Some(mode))?;
    lua.set_named_registry_value(RECENT, &table)?;
    Ok(table)
}

/// The one `mare.Error` metatable.
pub fn error_metatable(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(meta) = lua.named_registry_value::<Table>(META) {
        return Ok(meta);
    }
    let meta = lua.create_table()?;
    meta.set(
        "__tostring",
        lua.create_function(|lua, error: Table| {
            let text = format!("{}: {}", error.get::<String>("code")?, error.get::<String>("message")?);
            recent(lua)?.set(text.as_str(), error)?;
            Ok(text)
        })?,
    )?;
    meta.set("__name", "mare.Error")?;
    lua.set_named_registry_value(META, &meta)?;
    Ok(meta)
}

/// A new `mare.Error` value.
pub fn error_value(lua: &Lua, code: &str, message: &str, data: Value) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("code", code)?;
    table.set("message", message)?;
    if !data.is_nil() {
        table.set("data", data)?;
    }
    table.set_metatable(Some(error_metatable(lua)?))?;
    Ok(table)
}

/// The `mare.Error` value whose text an error crossing a Rust boundary carried (`text` as mlua
/// reports it, with or without its `runtime error: ` prefix), if it is still alive.
pub fn recall_error(lua: &Lua, text: &str) -> Option<Table> {
    let mut text = text;
    while let Some(rest) = text.strip_prefix("runtime error: ") {
        text = rest;
    }
    let recent = recent(lua).ok()?;
    let first = text.lines().next().unwrap_or_default();
    [text, first].into_iter().find_map(|key| recent.get::<Option<Table>>(key).ok().flatten())
}
