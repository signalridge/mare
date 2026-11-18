---@meta _
-- LuaLS definitions: key bindings (entry: types/mare.lua)

---@alias mare.KeyAction "interrupt"|"transcript"|"clear-or-quit"|"quit-if-empty"|"quit"|"redraw"|"suspend"|"steer"|"history-search"|"external-editor"|"paste-image"|"follow-up"|"complete"|"newline"|string|fun()|false
--- A layer: "editor" (the input) or "transcript" (Ctrl+T and plugin views). Any other name is an
--- error; the dialog names ("select", "confirm", "input", "help", "info") are reserved.
---@alias mare.KeyMode "editor"|"transcript"
--- Predicates the core evaluates (no Lua per key); "!x" negates, a list means all of them.
---@alias mare.KeyWhen "editor_empty"|"completion_open"|"paste_burst"|"working"|string
---@class mare.keymap
mare.keymap = {}
--- Bind a key (Neovim `vim.keymap.set`). mode: "editor" (or a list of modes). key: "<C-t>",
--- "<M-CR>", "ctrl+t", ... `unique = true` raises when the key is already bound in that mode.
--- `when`: the binding takes the key only while these hold, otherwise the key goes on to the
--- binding below it (then the editor). The handle undoes the binding (`handle:remove()`).
--- Config bindings rank above plugin bindings: project above user, then newest within a layer.
--- `false` masks the caller's layer and below; it accepts no `when` and ignores `unique`.
---@param mode mare.KeyMode|mare.KeyMode[]
---@param key string
---@param action mare.KeyAction
---@param opts? {desc?: string, unique?: boolean, when?: mare.KeyWhen|mare.KeyWhen[]}
---@return {key: string, entry: table, entries: table[], remove: fun(self)}
function mare.keymap.set(mode, key, action, opts) end
--- Remove the topmost binding of `key` in `mode` in the caller's layer; the one below comes back.
---@param mode mare.KeyMode
---@param key string
function mare.keymap.del(mode, key) end
--- The topmost binding of each unmasked key in each mode.
---@return {key: string, mode: mare.KeyMode, desc: string, action: string, when?: mare.KeyWhen|mare.KeyWhen[]}[]
function mare.keymap.list() end
--- The keys that run `action` in `mode` (default "editor"), newest binding first (for hints).
---@param action string
---@param mode? mare.KeyMode
---@return string[]
function mare.keymap.keys_for(action, mode) end
--- A named Lua action, bound by name: `mare.keymap.set("editor", "<M-c>", "copy.last")`.
--- Built-in ones: "copy.last" (copy), "agents" (/agents; bound to ← with `when = "editor_empty"`),
--- "agents.back" / "agents.prev" / "agents.next" (Esc, Alt+←/→ in a sub-agent's view; they
--- decline in views the agents plugin didn't open).
--- `fn(ev)` runs as the key is handled, up to its first yield: returning exactly `false` declines
--- (the key goes on to the binding below, then the editor), anything else takes the key; decide
--- before waiting on anything. An error takes the key and shows a notice. The handle removes it
--- (`ctx.ui:action` does that when the plugin is disposed).
---@param name string
---@param fn fun(ev: {key?: string, mode?: mare.KeyMode}): boolean?
---@param opts? {desc?: string}
---@return {name: string, remove: fun()}
function mare.keymap.action(name, fn, opts) end

--- Remove a specific binding returned by `set`.
---@param handle {key: string, entry: table, entries?: table[]}
function mare.keymap.remove(handle) end
--- The Lua function bound under an action id (from `set`), or nil.
---@param id string
---@return function?
function mare.keymap.callback(id) end
