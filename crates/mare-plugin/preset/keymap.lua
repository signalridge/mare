-- Key bindings (vim.keymap-style, SPEC §6.3.1): the binding stacks, their /reload snapshots and
-- the default bindings. Installed by the core right after ui_components.lua / ui_shell.lua, before init.lua runs;
-- the defaults go through the same API, so users can change or delete them.

local mare = ...
local ui = mare.ui

-- Config Lua can yield; only registrations made by its own coroutine belong to its reload.
local function in_config()
	return rawget(mare, "_in_config") and rawget(mare, "_config_coroutine") == coroutine.running()
end

---------------------------------------------------------------------------
-- keymaps (vim.keymap-style). Actions are core action names ("transcript", "interrupt",
-- "follow-up", "complete", "newline", "clear-or-quit", "quit-if-empty", "quit", "redraw",
-- "suspend", "steer", "history-search", "external-editor", "paste-image", "select-mode")
-- or Lua functions. Modes are the core's layers: "editor" (the input) and "transcript" (Ctrl+T
-- and plugin views); a binding's `when` names predicates the core evaluates (no Lua per key).
---------------------------------------------------------------------------
mare.keymap = { _maps = {}, _fns = {}, _n = 0, _seq = 0, _actions = {} }

-- the core keeps a copy of each layer's stack (preset entries live here, in `_maps[key]`, with
-- their mode): after a change the key's whole stack goes to the core, layer by layer
local LAYERS = { "editor", "transcript" }

local function rebind(key)
	local st = mare.keymap._maps[key]
	if st and #st == 0 then
		mare.keymap._maps[key] = nil
	end
	for _, layer in ipairs(LAYERS) do
		local list = {}
		for _, e in ipairs(st or {}) do
			if e.mode == layer then
				-- a Lua action or function can decline, so it doesn't hide the bindings below it
				local lua = mare.keymap._fns[e.action] ~= nil or mare.keymap._actions[e.action] ~= nil
				list[#list + 1] = { action = e.action, seq = e.seq, all = e._all, none = e._none, lua = lua }
			end
		end
		ui._set_bindings(layer, key, list)
	end
end

--- set(mode, key, action, opts) -> handle. mode: "editor". key: "<C-t>" or "ctrl+t".
--- Bindings stack per key: removing one (keymap.del or its owner being disposed) restores the
--- previous binding.
--- Key sequences (which-key, SPEC §6.3.1): "<C-x>g", "<C-x> g" or "ctrl+x g" → "ctrl+x g".
--- The core shows the continuations after the first key.
local function normalize_seq(key)
	local tokens = {}
	if string.find(key, " ", 1, true) then
		for part in string.gmatch(key, "%S+") do
			tokens[#tokens + 1] = part
		end
	elseif string.find(key, "^<[^>]+>.") then
		local rest = key
		while rest ~= "" do
			local t = string.match(rest, "^<[^>]+>") or string.sub(rest, 1, 1)
			tokens[#tokens + 1] = t
			rest = string.sub(rest, #t + 1)
		end
	end
	if #tokens < 2 then
		return ui.normalize_key(key)
	end
	for i, t in ipairs(tokens) do
		tokens[i] = ui.normalize_key(t)
	end
	return table.concat(tokens, " ")
end

-- the condition bits of a binding in `mode`; an unknown mode or predicate is an error at the
-- caller (Neovim refuses unknown modes too)
local function check(fn, mode, key, when, level)
	local all, none, err = ui._keymap_check(tostring(mode), key, when)
	if not all then
		error(("mare.keymap.%s: %s"):format(fn, err), level + 1)
	end
	return all, none
end

--- opts (Neovim `vim.keymap.set`): `desc`; `unique = true` refuses a key already bound in one
--- of the modes (an error, like Neovim); `when` = a predicate or a list of them, all of which must
--- hold for the binding to take the key ("editor_empty", "completion_open", "paste_burst",
--- "working"; "!x" negates). `mode` may be a list of modes. The returned handle undoes the
--- binding: `handle:remove()` or `mare.keymap.remove(handle)`.
function mare.keymap.set(mode, key, action, opts)
	opts = opts or {}
	key = normalize_seq(key)
	local modes = type(mode) == "table" and mode or { mode or "editor" }
	if #modes == 0 then
		modes = { "editor" }
	end
	local conds = {}
	for i, m in ipairs(modes) do
		conds[i] = { check("set", m, key, opts.when, 2) }
	end
	local stage = in_config() and rawget(mare, "_config_stage")
	if stage then
		local requested_modes, requested_opts = {}, {}
		for i, m in ipairs(modes) do
			requested_modes[i] = m
		end
		for k, v in pairs(opts) do
			requested_opts[k] = v
		end
		modes, opts = requested_modes, requested_opts
		local handle = { key = key, _pending = true, _cancelled = false }
		local item = { key = key, modes = modes, handle = handle }
		local function validate()
			if not opts.unique or handle._cancelled then
				return
			end
			local previous = {}
			for _, h in ipairs(mare._config_previous_keymaps or {}) do
				for _, entry in ipairs(h.entries or { h.entry }) do
					previous[entry] = true
				end
			end
			local function check(entry)
				for _, m in ipairs(modes) do
					if entry.mode == m then
						error(("mare.keymap.set: %s is already bound in mode %s (unique = true)"):format(key, m), 2)
					end
				end
			end
			for _, entry in ipairs(mare.keymap._maps[key] or {}) do
				if not previous[entry] then
					check(entry)
				end
			end
			for _, other in ipairs(stage) do
				if other == item then
					break
				end
				if other.key == key and other.handle and not other.handle._cancelled then
					for _, m in ipairs(other.modes) do
						check({ mode = m })
					end
				end
			end
		end
		item.validate = validate
		item.commit = function()
			if handle._cancelled then
				return
			end
			local actual_opts = {}
			for k, v in pairs(opts) do
				actual_opts[k] = v
			end
			actual_opts.unique = false -- checked against the complete staged and runtime state
			handle._actual = mare.keymap.set(modes, key, action, actual_opts)
			handle.entry, handle.entries = handle._actual.entry, handle._actual.entries
		end
		function handle.remove(h)
			mare.keymap.remove(h or handle)
		end
		validate()
		table.insert(stage, item)
		table.insert(mare._config_keymaps, handle)
		return handle
	end
	if opts.unique then
		for _, e in ipairs(mare.keymap._maps[key] or {}) do
			for _, m in ipairs(modes) do
				if e.mode == m then
					error(("mare.keymap.set: %s is already bound in mode %s (unique = true)"):format(key, m), 2)
				end
			end
		end
	end
	local id = action
	if type(action) == "function" then
		mare.keymap._n = mare.keymap._n + 1
		id = "fn:" .. mare.keymap._n
		mare.keymap._fns[id] = action
	end
	local st = mare.keymap._maps[key] or {}
	mare.keymap._maps[key] = st
	local entries = {}
	for i, m in ipairs(modes) do
		mare.keymap._seq = mare.keymap._seq + 1
		local all, none = conds[i][1], conds[i][2]
		local entry = {
			mode = m,
			action = id,
			desc = opts.desc,
			when = opts.when,
			seq = mare.keymap._seq,
			_all = all,
			_none = none,
		}
		table.insert(st, entry)
		entries[#entries + 1] = entry
	end
	rebind(key)
	local handle = { key = key, entry = entries[1], entries = entries }
	function handle.remove(h)
		mare.keymap.remove(h or handle)
	end
	-- bindings from init.lua are tracked so /reload config can drop them before re-running it
	if in_config() and rawget(mare, "_config_keymaps") then
		table.insert(mare._config_keymaps, handle)
	end
	return handle
end

--- del(mode, key): remove the current (topmost) binding of key in mode; the previous one comes back.
function mare.keymap.del(mode, key)
	mode = mode or "editor"
	key = normalize_seq(key)
	check("del", mode, key, nil, 2)
	local st = mare.keymap._maps[key] or {}
	for i = #st, 1, -1 do
		if st[i].mode == mode then
			local e = table.remove(st, i)
			mare.keymap._fns[e.action] = nil
			break
		end
	end
	rebind(key)
end

--- remove(handle): remove a specific binding returned by set (plugin-scoped keys)
function mare.keymap.remove(handle)
	if handle._pending then
		handle._cancelled = true
		if handle._actual then
			mare.keymap.remove(handle._actual)
		end
		return
	end
	local st = mare.keymap._maps[handle.key]
	if not st then
		return
	end
	for _, entry in ipairs(handle.entries or { handle.entry }) do
		local i = table.find(st, entry)
		if i then
			table.remove(st, i)
			mare.keymap._fns[entry.action] = nil
		end
	end
	rebind(handle.key)
end

mare.keymap._remove = mare.keymap.remove

-- Capture only entries owned by the previous config evaluation. They can be restored
-- at their original stack positions if evaluating the replacement config fails.
function mare.keymap._config_snapshot(handles)
	local owned, saved = {}, {}
	for _, handle in ipairs(handles or {}) do
		for _, entry in ipairs(handle.entries or { handle.entry }) do
			owned[entry] = true
		end
	end
	for key, stack in pairs(mare.keymap._maps) do
		for index, entry in ipairs(stack) do
			if owned[entry] then
				saved[#saved + 1] =
					{ key = key, index = index, entry = entry, callback = mare.keymap._fns[entry.action] }
			end
		end
	end
	return saved
end

function mare.keymap._config_restore(saved, current)
	for _, handle in ipairs(current or {}) do
		mare.keymap.remove(handle)
	end
	local keys = {}
	for _, item in ipairs(saved or {}) do
		local stack = mare.keymap._maps[item.key] or {}
		mare.keymap._maps[item.key] = stack
		if not table.find(stack, item.entry) then
			table.insert(stack, math.min(item.index, #stack + 1), item.entry)
		end
		if item.callback then
			mare.keymap._fns[item.entry.action] = item.callback
		end
		keys[item.key] = true
	end
	for key in pairs(keys) do
		rebind(key)
	end
end

--- callback(action_id) -> the Lua function bound under that action id (from set), or nil
function mare.keymap.callback(id)
	return mare.keymap._fns[id]
end

-- the core's copy says whether a binding's action is a Lua one: send the stacks that use `name`
-- again when it is registered or removed
local function rebind_users(name)
	for key, st in pairs(mare.keymap._maps) do
		for _, e in ipairs(st) do
			if e.action == name then
				rebind(key)
				break
			end
		end
	end
end

-- the newest registration of a named action
local function named(name)
	local st = mare.keymap._actions[name]
	return st and st[#st]
end

--- action(name, fn, opts) -> handle: a named Lua action (what a key does; which key is the
--- binding's business: `mare.keymap.set(mode, key, name)`), so users rebind it by name,
--- `keys_for(name)` finds its keys and lists show `opts.desc`. `fn(ev)` gets `{key, mode}`;
--- returning exactly `false` declines: the key goes on to the binding below it, then the editor.
--- It runs at once, up to its first yield: decide before waiting on anything (a dialog, a
--- sleep), as the rest runs on its own. An error swallows the key and shows a notice.
--- Registering a name again shadows the previous action until the handle removes it.
function mare.keymap.action(name, fn, opts)
	if type(name) ~= "string" or type(fn) ~= "function" then
		error("mare.keymap.action: expected (name, function, opts?)", 2)
	end
	local st = mare.keymap._actions[name] or {}
	mare.keymap._actions[name] = st
	local a = { fn = fn, desc = opts and opts.desc }
	st[#st + 1] = a
	rebind_users(name)
	local handle = { name = name }
	function handle.remove()
		local i = table.find(st, a)
		if i then
			table.remove(st, i)
		end
		if #st == 0 and mare.keymap._actions[name] == st then
			mare.keymap._actions[name] = nil
		end
		rebind_users(name)
	end
	return handle
end

-- Called by the core for a binding whose action isn't a core one: true = took the key,
-- false = declined, nil = no such Lua action (the core then emits `key/<name>`).
function mare.keymap._invoke(id, ev)
	local fn = mare.keymap._fns[id]
	if not fn then
		local a = named(id)
		fn = a and a.fn
	end
	if not fn then
		return nil
	end
	local ok, r = pcall(fn, ev)
	if not ok then
		ui.notify("keymap: " .. tostring(r), "error")
		return true
	end
	return r ~= false
end

--- list() -> { {key, mode, desc, action, when} }: the topmost binding of each key in each mode
function mare.keymap.list()
	local out = {}
	for k, st in pairs(mare.keymap._maps) do
		local seen = {}
		for i = #st, 1, -1 do
			local m = st[i]
			if not seen[m.mode] then
				seen[m.mode] = true
				out[#out + 1] = {
					key = k,
					mode = m.mode,
					desc = m.desc or (named(m.action) or {}).desc or m.action,
					action = m.action,
					when = m.when,
				}
			end
		end
	end
	table.sort(out, function(a, b)
		return a.key < b.key or (a.key == b.key and a.mode < b.mode)
	end)
	return out
end

--- keys_for(action, mode?) -> { "ctrl+b", … }: the keys that run `action` in mode (default
--- "editor"), newest binding first, so a hint follows a rebind. A binding under an unconditional
--- one in its stack never fires and isn't listed; one with a `when` is.
function mare.keymap.keys_for(action, mode)
	mode = mode or "editor"
	local found = {}
	for k, st in pairs(mare.keymap._maps) do
		for i = #st, 1, -1 do
			local e = st[i]
			if e.mode == mode then
				if e.action == action then
					found[#found + 1] = { key = k, seq = e.seq }
					break
				end
				if e._all == 0 and e._none == 0 then
					break
				end
			end
		end
	end
	table.sort(found, function(a, b)
		return a.seq > b.seq
	end)
	local keys = {}
	for i, f in ipairs(found) do
		keys[i] = f.key
	end
	return keys
end

-- default bindings go through the same API, so they can be changed or deleted
local defaults = {
	{ "<Esc>", "interrupt", "interrupt the agent · twice when idle: rewind picker (/undo)" },
	{ "<C-c>", "clear-or-quit", "interrupt / clear input · twice to exit" },
	{ "<C-d>", "quit-if-empty", "exit when the input is empty" },
	{ "<C-o>", "toggle-expand", "toggle compact / expanded tool output and thinking" },
	{ "<C-t>", "transcript", "expanded transcript" },
	{ "<C-s>", "steer", "send the input into the running turn" },
	{ "<M-CR>", "follow-up", "queue the input as a follow-up" },
	{ "<C-r>", "history-search", "search input history (the review plugin takes Ctrl+R; ↑ then Ctrl+R searches)" },
	{ "<C-g>", "external-editor", "edit the input in $EDITOR" },
	{ "<C-v>", "paste-image", "paste an image from the clipboard" },
	{ "<Tab>", "complete", "complete @file or /command" },
	{ "<C-l>", "redraw", "redraw the screen" },
	{ "<C-z>", "suspend", "suspend mare (resume with fg)" },
	-- Kimi Code / Claude Code: the running bash command becomes a background job (the agent goes
	-- on); with nothing running, Ctrl+B stays the editor's cursor-left
	{ "<C-b>", "background", "move the running command to the background" },
	-- SPEC §6.5: the mouse is the terminal's until asked; then a drag selects live-area text and
	-- releasing copies it (OSC 52 over SSH)
	{ "<M-s>", "select-mode", "select text in the live area with the mouse, release copies" },
	-- Claude Code "? for shortcuts": only on an empty input, so `?` still types into a draft, a
	-- completion query and a fast unbracketed paste (Codex chat_composer.rs:3635-3637)
	{
		"?",
		"keymap-help",
		"all key bindings (on an empty input)",
		when = { "editor_empty", "!completion_open", "!paste_burst" },
	},
}
-- Windows (SPEC §2.2): the terminal owns Ctrl+V (text paste), so images paste with Alt+V
-- (like Kimi Code); Ctrl+Z can't suspend there and only explains why
if mare.os == "windows" then
	-- Windows Terminal binds Alt+Enter to fullscreen unless forwarded (mare doctor explains)
	table.insert(defaults, { "<C-q>", "follow-up", "queue the input as a follow-up" })
	for _, d in ipairs(defaults) do
		if d[2] == "paste-image" then
			d[1] = "<M-v>"
		elseif d[2] == "suspend" then
			d[3] = "suspend is not supported on Windows"
		end
	end
end
for _, d in ipairs(defaults) do
	mare.keymap.set("editor", d[1], d[2], { desc = d[3], when = d.when })
end

-- the transcript overlay (Ctrl+T, a plugin's view): less / vim keys. A key bound to nothing
-- there does nothing; while a search is being typed (`/`) the search input takes the keys.
local view_defaults = {
	{ { "q", "<C-t>" }, "view.close", "close the transcript" },
	{ { "<Esc>", "<C-c>" }, "view.back", "clear the search, else close the transcript" },
	{ { "k", "<Up>" }, "view.up", "scroll up a line" },
	{ { "j", "<Down>" }, "view.down", "scroll down a line" },
	{ { "b", "<PageUp>" }, "view.page_up", "scroll up a page" },
	{ { "<Space>", "f", "<PageDown>" }, "view.page_down", "scroll down a page" },
	{ { "g", "<Home>" }, "view.top", "go to the top" },
	{ { "<S-g>", "<End>" }, "view.bottom", "go to the bottom" },
	{ { "/" }, "view.search", "search" },
	{ { "y" }, "view.copy", "copy the message at the reading position" },
	{ { "n" }, "view.next_match", "next search match" },
	{ { "<S-n>" }, "view.prev_match", "previous search match" },
}
for _, d in ipairs(view_defaults) do
	for _, key in ipairs(d[1]) do
		mare.keymap.set("transcript", key, d[2], { desc = d[3] })
	end
end
