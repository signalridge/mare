//! `mare.g` (state that survives `/reload`) and `mare.loader`.

use mlua::{Table, Value};

use crate::Kernel;
use crate::bytecode::{loader_prune, loader_reset};

impl Kernel {
    /// `mare.g` (SPEC §3.6 part five, hot reload item 6; WezTerm `wezterm.GLOBAL`, Neovim
    /// `vim.g`): one table owned by the kernel for state that must survive `/reload` (plugins are
    /// re-applied in the same Lua state, so the table lives on) and is gone when mare exits. Only
    /// strings, numbers, booleans and tables (WezTerm's restriction); values are copied in and
    /// reads return copies, so a plugin can't keep a live reference into another's state. No
    /// read-modify-write lock: the last writer wins — key by plugin name.
    pub(crate) fn install_globals(&self) -> mlua::Result<()> {
        let lua = self.lua();
        let Ok(mare) = lua.globals().get::<Table>("mare") else { return Ok(()) };
        if mare.raw_get::<Value>("g")? != Value::Nil {
            return Ok(());
        }
        let g: Table = lua
            .load(
                r#"
local store = {}
local function copy(v, seen, depth)
  local t = type(v)
  if t == "string" or t == "number" or t == "boolean" or t == "nil" then return v end
  if t ~= "table" then error("mare.g only stores strings, numbers, booleans and tables (got " .. t .. ")", 3) end
  if depth > 64 then error("mare.g: table nested too deeply", 3) end
  if seen[v] then error("mare.g: tables with cycles can't be stored", 3) end
  seen[v] = true
  local out = {}
  for k, x in pairs(v) do
    local kt = type(k)
    if kt ~= "string" and kt ~= "number" then error("mare.g: table keys must be strings or numbers", 3) end
    out[k] = copy(x, seen, depth + 1)
  end
  seen[v] = nil
  return out
end
return setmetatable({}, {
  __index = function(_, k) return copy(store[k], {}, 0) end,
  __newindex = function(_, k, v) store[k] = copy(v, {}, 0) end,
  __pairs = function()
    local snap = copy(store, {}, 0)
    return next, snap, nil
  end,
  __metatable = false,
})
"#,
            )
            .set_name("@kernel/mare.g")
            .eval()?;
        mare.raw_set("g", g)?;
        // mare.loader.reset([path]) / mare.loader.prune() (Neovim vim.loader, SPEC §3.3)
        let loader = lua.create_table()?;
        loader.set(
            "reset",
            lua.create_function(|lua, path: Option<String>| {
                mare_binding::exec_ctx::refuse_deny_read(lua, "loader.reset")?;
                Ok(loader_reset(path.as_deref().map(std::path::Path::new)))
            })?,
        )?;
        loader.set(
            "prune",
            lua.create_function(|lua, ()| {
                mare_binding::exec_ctx::refuse_deny_read(lua, "loader.prune")?;
                Ok(loader_prune())
            })?,
        )?;
        mare.raw_set("loader", loader)
    }
}
