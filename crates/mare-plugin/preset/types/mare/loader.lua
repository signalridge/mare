---@meta _
-- LuaLS definitions: reloads, the request gate, deprecation and the bytecode cache (entry: types/mare.lua)

--- plugins started, plugins of removed packages disposed, everything else reloaded (a plugin
--- whose new definition fails keeps the old one), packages' config() again. Also emitted as
--- `reload/done`.
---@async
---@return {added: string[], removed: string[], replaced: string[], reloaded: string[], notices: string[]}
function mare.reload() end

---@class mare.RequestLease
local RequestLease = {}
--- Give the lease back now (also done when its `<close>` variable goes out of scope, or on GC).
function RequestLease:release() end
--- The request gate (SPEC §3.6 part five): a model request holds this lease from assembly through
--- streaming, so no `/reload` or `/reload config` replaces plugins under it. Refused while a
--- reload is running or incomplete, while startup blocks requests, or while another request
--- holds it — returns nil and the reason. Hold it in a `<close>` variable:
--- `local lease <close> = assert(mare.request_lease())`. Tools run after it is released.
---@return mare.RequestLease? lease
---@return string? reason
function mare.request_lease() end
--- The host's reload state as an opaque string: it changes with every config or plugin reload
--- (and while one is running or incomplete). Compare it with an earlier value to tell whether a
--- cached decision (e.g. a tool approval) predates a reload. `"closed"` once the host is gone.
---@return string
function mare.reload_version() end
--- Deprecated alias of `mare.request_lease` (removed in mare 0.2).
---@deprecated
---@return mare.RequestLease? lease
---@return string? reason
function mare._request_lease() end
--- Deprecated alias of `mare.reload_version` (removed in mare 0.2).
---@deprecated
---@return string
function mare._reload_version() end
--- Mark an API deprecated (Neovim `vim.deprecate`): call it from the old function; warns once
--- per call site, naming the caller. Returns the message, or nil when already shown.
---@param old string
---@param new? string
---@param version? string the mare version that removes it
---@return string?
function mare.deprecate(old, new, version) end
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
