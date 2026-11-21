---@meta _
-- LuaLS definitions: key bindings (entry: types/mare.lua)

---@alias mare.KeyAction "interrupt"|"transcript"|"quit-if-empty"|"quit"|"redraw"|"suspend"|"steer"|"history-search"|"external-editor"|"paste-image"|"follow-up"|"complete"|"newline"|"editor.submit"|"input.accept"|"input.cancel"|string|fun()|false
--- A keymap context: "global", "text", "editor", "editor.completion", "editor.queue",
--- "editor.history", "editor.selection", "input", "transcript", "transcript.search", "select",
--- "select.vim", "select.search", "confirm", "help", "info", or a plugin-declared subcontext
--- (`mare.keymap.context`).
---@alias mare.KeyContext "global"|"text"|"editor"|"editor.completion"|"editor.queue"|"editor.history"|"editor.selection"|"input"|"transcript"|"transcript.search"|"select"|"select.vim"|"select.search"|"confirm"|"help"|"info"|string
--- Predicates the core evaluates (no Lua per key); "!x" negates, a list means all of them.
---@alias mare.KeyWhen "editor_empty"|"completion_open"|"paste_burst"|"working"|string
---@class mare.keymap
mare.keymap = {}
--- Bind a key (Neovim `vim.keymap.set`). context: "editor" (or a list of contexts). key:
--- "<C-t>", "<M-CR>", "ctrl+t", ... `unique = true` raises when the key is already bound in that
--- context. `when`: the binding takes the key only while these hold, otherwise the key goes on to
--- the binding below it (then along the lookup chain). The handle undoes the binding (`handle:remove()`).
--- Config bindings rank above plugin bindings: project above user, then first bound within a rank.
--- `false` masks the caller's layer and all lower contexts along the chain; it accepts no `when` and ignores `unique`.
---@param context mare.KeyContext|mare.KeyContext[]
---@param key string
---@param action mare.KeyAction
---@param opts? {desc?: string, unique?: boolean, when?: mare.KeyWhen|mare.KeyWhen[]}
---@return {key: string, entry: table, entries: table[], remove: fun(self)}
function mare.keymap.set(context, key, action, opts) end
--- Remove the topmost binding of `key` in `context` in the caller's layer; the one below comes back.
---@param context mare.KeyContext
---@param key string
function mare.keymap.del(context, key) end
--- Declare a plugin subcontext (`name` must be `parent .. "." .. seg` with `seg` matching
--- `^[a-z][a-z0-9_-]*$`). `handle:remove()` deletes the context, its descendants, and their bindings.
---@param name string
---@param opts {parent: mare.KeyContext, swallow_printable?: boolean, active?: boolean}
---@return {name: string, remove: fun(self?), set_active: fun(self?, active: boolean): boolean, is_active: fun(self?): boolean}
function mare.keymap.context(name, opts) end
--- The topmost binding of each unmasked key in each context.
---@return {key: string, context: mare.KeyContext, desc: string, action: string, when?: mare.KeyWhen|mare.KeyWhen[]}[]
function mare.keymap.list() end
--- The keys that trigger `action` with focus at `context` (default "editor"), ordered by source
--- rank (project > user > runtime), then binding order.
---@param action string
---@param context? mare.KeyContext
---@return string[]
function mare.keymap.hint(action, context) end
--- Registered core and Lua actions (`core = true` for core actions).
---@return {name: string, desc?: string, contexts?: string[], core: boolean, essential?: boolean}[]
function mare.keymap.actions() end
--- Deprecated alias for `mare.keymap.hint(action, context or "editor")`.
---@param action string
---@param context? mare.KeyContext
---@return string[]
function mare.keymap.keys_for(action, context) end
--- A named Lua action, bound by name: `mare.keymap.set("editor", "<M-c>", "copy.last")`.
--- Built-in ones: "copy.last" (copy), "agents" (/agents; bound to ← with `when = "editor_empty"`),
--- "agents.back" / "agents.prev" / "agents.next" (Esc, Alt+←/→ in a sub-agent's view; they
--- decline in views the agents plugin didn't open).
--- `fn(ev)` runs as the key is handled, up to its first yield: returning exactly `false` declines
--- (the key goes on to the binding below, then the editor), anything else takes the key; decide
--- before waiting on anything. An error takes the key and shows a notice. The handle removes it
--- (`ctx.ui:action` does that when the plugin is disposed).
---@param name string
---@param fn fun(ev: {key?: string, context?: mare.KeyContext}): boolean?
---@param opts? {desc?: string, contexts?: mare.KeyContext[], keys?: table<mare.KeyContext, string|{key: string, when?: string|string[]}|(string|{key: string, when?: string|string[]}|{[1]: string, [2]?: string|string[]})[]>}
---@return {name: string, remove: fun()}
function mare.keymap.action(name, fn, opts) end

--- Remove a specific binding returned by `set`.
---@param handle {key: string, entry: table, entries?: table[]}
function mare.keymap.remove(handle) end
--- The Lua function bound under an action id (from `set`), or nil.
---@param id string
---@return function?
function mare.keymap.callback(id) end
