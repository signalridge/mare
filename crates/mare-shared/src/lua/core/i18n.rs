//! Accessor for the core Lua translation engine's namespace (`core.i18n`): the store functions
//! and owner hooks `mare-plugin` installs for `preset/i18n.lua`.

use mlua::{Lua, Table};

/// Return the `core.i18n` namespace table on the VM's core handle.
pub fn handle(lua: &Lua) -> mlua::Result<Table> {
    super::namespace(lua, "i18n")
}
