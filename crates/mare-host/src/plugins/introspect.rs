//! What Lua can ask the host about plugins: which ones failed (`mare._plugin_failures()`) and
//! which ones the user turned off (`mare._plugin_disabled(name)`).

use std::sync::Arc;

use mlua::Table;

use crate::Host;
use crate::plugins::{plugin_disabled, plugin_failures};

/// Install the plugin introspection functions on `mare`.
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> mlua::Result<()> {
    let lua = host.lua();
    plugin_disabled::install(host, mare)?;
    // `mare._plugin_failures()` -> {{plugin, error, blocks}}: startup's failed plugins until a
    // full /reload completes (the llm plugin's provider check, /status, the status line)
    let weak = Arc::downgrade(host);
    mare.set(
        "_plugin_failures",
        lua.create_function(move |lua, ()| match weak.upgrade() {
            Some(host) => plugin_failures::to_lua(lua, &host.failures()),
            None => lua.create_table(),
        })?,
    )?;
    Ok(())
}
