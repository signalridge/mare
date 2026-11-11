---@meta _
-- LuaLS definitions: key bindings (entry: types/mare.lua)

---@alias mare.KeyAction "interrupt"|"transcript"|"clear-or-quit"|"quit-if-empty"|"quit"|"redraw"|"suspend"|"steer"|"history-search"|"external-editor"|"paste-image"|"follow-up"|"complete"|"newline"|string|fun()
mare.keymap = {}
--- Bind a key (Neovim `vim.keymap.set`). mode: "editor" (or a list of modes). key: "<C-t>",
--- "<M-CR>", "ctrl+t", ... `unique = true` raises when the key is already bound in that mode.
--- The handle undoes the binding (`handle:remove()`).
---@param mode string|string[]
---@param key string
---@param action mare.KeyAction
---@param opts? {desc?: string, unique?: boolean}
---@return {key: string, entry: table, entries: table[], remove: fun(self)}
function mare.keymap.set(mode, key, action, opts) end
---@param mode string
---@param key string
function mare.keymap.del(mode, key) end
---@return {key: string, mode: string, desc: string}[]
function mare.keymap.list() end
--- Tool execution context (SPEC §3.6). The tools service runs every tool call through
--- `run`; inside it every mare.fs / proc / http / net / store call (also from tasks and

--- Remove a specific binding returned by `set`.
---@param handle {key: string, entry: table, entries?: table[]}
function mare.keymap.remove(handle) end
--- The Lua function bound under an action id (from `set`), or nil.
---@param id string
---@return function?
function mare.keymap.callback(id) end
