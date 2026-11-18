-- Key binding API (vim.keymap-style, SPEC §6.3.1): binding stacks and /reload snapshots.
-- Installed by the core before init.lua; default bindings belong to the keymap-default plugin.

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
-- or Lua functions, or false to mask lower bindings. Modes are "editor" (the input) and "transcript" (Ctrl+T
-- and plugin views); a binding's `when` names predicates the core evaluates (no Lua per key).
---------------------------------------------------------------------------
mare.keymap = { _maps = {}, _fns = {}, _refs = {}, _n = 0, _seq = 0, _actions = {} }

-- the core keeps a copy of each mode's stack (`_maps[key]` keeps entries for every mode):
-- after a change the key's whole stack goes to the core, mode by mode
local LAYERS = { "editor", "transcript" }

local function source_rank()
	local layer = mare.config_origin().layer
	return layer == "project" and 3 or layer == "user" and 2 or 1
end

-- Restore old entries at their original (rank, seq) position as well as inserting new ones.
local function insert_entry(stack, entry)
	local i = #stack + 1
	while i > 1 do
		local previous = stack[i - 1]
		if previous.rank < entry.rank or (previous.rank == entry.rank and previous.seq < entry.seq) then
			break
		end
		i = i - 1
	end
	table.insert(stack, i, entry)
end

local function retain(id)
	if mare.keymap._fns[id] then
		mare.keymap._refs[id] = (mare.keymap._refs[id] or 0) + 1
	end
end

local function release(id)
	local count = mare.keymap._refs[id]
	if count then
		count = count - 1
		mare.keymap._refs[id] = count > 0 and count or nil
		if count == 0 then
			mare.keymap._fns[id] = nil
		end
	end
end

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
				local unbound = e.action == false
				local lua = not unbound and (mare.keymap._fns[e.action] ~= nil or mare.keymap._actions[e.action] ~= nil)
				list[#list + 1] = {
					action = unbound and "" or e.action,
					unbound = unbound,
					rank = e.rank,
					seq = e.seq,
					all = e._all,
					none = e._none,
					lua = lua,
				}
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
local function set(mode, key, action, opts, rank)
	opts = opts or {}
	rank = rank or source_rank()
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
		local item = { key = key, modes = modes, handle = handle, rank = rank }
		local function validate()
			if action == false or not opts.unique or handle._cancelled then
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
			handle._actual = set(modes, key, action, actual_opts, item.rank)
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
	if action ~= false and opts.unique then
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
			rank = rank,
			seq = mare.keymap._seq,
			_all = all,
			_none = none,
		}
		insert_entry(st, entry)
		retain(id)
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

function mare.keymap.set(mode, key, action, opts)
	if action == false and opts and opts.when ~= nil then
		error("mare.keymap.set: an unbinding (false) takes no `when`", 2)
	end
	return set(mode, key, action, opts)
end

--- del(mode, key): remove the topmost binding of key in mode in the caller's source layer.
function mare.keymap.del(mode, key)
	mode = mode or "editor"
	key = normalize_seq(key)
	check("del", mode, key, nil, 2)
	local rank = source_rank()
	local st = mare.keymap._maps[key] or {}
	for i = #st, 1, -1 do
		if st[i].mode == mode and st[i].rank == rank then
			local e = table.remove(st, i)
			release(e.action)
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
			release(entry.action)
		end
	end
	rebind(handle.key)
end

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
		for _, entry in ipairs(stack) do
			if owned[entry] then
				saved[#saved + 1] = { key = key, entry = entry, callback = mare.keymap._fns[entry.action] }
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
			if item.callback then
				mare.keymap._fns[item.entry.action] = item.callback
			end
			insert_entry(stack, item.entry)
			retain(item.entry.action)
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

--- list() -> { {key, mode, desc, action, when} }: the topmost binding of each unmasked key in each mode
function mare.keymap.list()
	local out = {}
	for k, st in pairs(mare.keymap._maps) do
		local seen = {}
		for i = #st, 1, -1 do
			local m = st[i]
			if not seen[m.mode] then
				seen[m.mode] = true
				if m.action ~= false then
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
	end
	table.sort(out, function(a, b)
		return a.key < b.key or (a.key == b.key and a.mode < b.mode)
	end)
	return out
end

--- keys_for(action, mode?) -> { "ctrl+b", … }: the keys that run `action` in mode (default
--- "editor"), newest binding first, so a hint follows a rebind. A binding under an unconditional
--- non-declinable one in its stack never fires and isn't listed; conditional or declinable ones do not hide it.
function mare.keymap.keys_for(action, mode)
	return ui._keys_for(action, mode or "editor")
end
