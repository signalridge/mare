---@meta _
-- LuaLS definitions: reloads, the request gate, deprecation and the bytecode cache (entry: types/mare.lua)

--- Full reload (`/reload`): re-run init.lua, install newly declared packages, start their
--- plugins, dispose plugins of removed packages, reload everything else (a plugin whose new
--- definition fails keeps its old one), and re-run packages' `config()`. Also emitted as
--- `reload/completed`. Raises a structured `mare.Error` (`{ code, message }`) with
--- `code = "busy"` when a reload or model request is already active, or `code = "unavailable"`
--- when a required host or service reload dependency is unavailable.
---@async
---@return {added: string[], removed: string[], replaced: string[], reloaded: string[], notices: string[]}
function mare.reload() end
--- The host's reload state as an opaque string: it changes with every config or plugin reload
--- (and while one is running or incomplete). Compare it with an earlier value to tell whether a
--- cached decision (e.g. a tool approval) predates a reload. `"closed"` once the host is gone.
---@return string
function mare.reload_version() end
--- Whether the host has begun shutting down (true as soon as shutdown starts, before
--- subagent tree draining and `app/shutdown`).
---@return boolean
function mare.is_shutting_down() end
--- Bytecode cache (Neovim `vim.loader`, ~/.cache/mare/luac).
---@class mare.loader
mare.loader = {}
--- Drop the whole cache, or one source file's entry. Returns how many entries were removed.
---@param path? string
---@return integer
function mare.loader.reset(path) end
--- Drop entries for another mare version or a changed / missing source (also done at most
--- daily on startup).
---@return integer
function mare.loader.prune() end
