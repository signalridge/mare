-- Key binding API (vim.keymap-style, SPEC §6.6): contexts, binding stacks and /reload snapshots.
-- Installed by the core before init.lua; default bindings belong to the keymap-default plugin.

local mare = ...
local ui = mare.ui

-- Config Lua can yield; only registrations made by its own coroutine belong to its reload.
local function in_config()
	return rawget(mare, "_in_config") and rawget(mare, "_config_coroutine") == coroutine.running()
end

---------------------------------------------------------------------------
-- keymaps (vim.keymap-style). Actions are core action names ("transcript", "interrupt",
-- "follow-up", "complete", "newline", "quit-if-empty", "quit", "redraw",
-- "suspend", "steer", "history-search", "external-editor", "paste-image", "select-mode",
-- "view.*") or Lua functions, or false to mask lower bindings. Contexts include "global",
-- "text", "editor", "transcript", their core subcontexts, and plugin subcontexts declared with
-- mare.keymap.context; a binding's `when` names predicates the core evaluates (no Lua per key).
---------------------------------------------------------------------------
mare.keymap = { _maps = {}, _fns = {}, _refs = {}, _n = 0, _seq = 0, _actions = {} }

local core_action_descs = nil
local function core_desc(name)
	if not core_action_descs then
		core_action_descs = {}
		for _, a in ipairs(ui._core_actions()) do
			core_action_descs[a.name] = a.desc
		end
	end
	return core_action_descs[name]
end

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
	for _, ctx in ipairs(ui._keymap_contexts()) do
		local list = {}
		for _, e in ipairs(st or {}) do
			if e.context == ctx then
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
		ui._set_bindings(ctx, key, list)
	end
end

--- set(context, key, action, opts) -> handle. context: "editor", "transcript", "text", "global", …
--- key: "<C-t>" or "ctrl+t". Bindings stack per key: removing one (keymap.del or its owner being
--- disposed) restores the previous binding.
--- Key sequences (which-key, SPEC §6.6): "<C-x>g", "<C-x> g" or "ctrl+x g" → "ctrl+x g".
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

-- the condition bits and validity of a binding in `context`
local function check(fn, context, key, when, action, level)
	local act = type(action) == "string" and action or nil
	local all, none, err = ui._keymap_check(tostring(context), key, when, act)
	if not all then
		error(("mare.keymap.%s: %s"):format(fn, err), level + 1)
	end
	return all, none
end

--- opts (Neovim `vim.keymap.set`): `desc`; `unique = true` refuses a key already bound in one
--- of the contexts (an error, like Neovim); `when` = a predicate or a list of them, all of which
--- must hold for the binding to take the key ("editor_empty", "completion_open", "paste_burst",
--- "working"; "!x" negates). `context` may be a list of contexts. The returned handle undoes the
--- binding: `handle:remove()` or `mare.keymap.remove(handle)`.
local function set(context, key, action, opts, rank)
	opts = opts or {}
	rank = rank or source_rank()
	key = normalize_seq(key)
	local contexts = type(context) == "table" and context or { context or "editor" }
	if #contexts == 0 then
		contexts = { "editor" }
	end
	local conds = {}
	for i, c in ipairs(contexts) do
		conds[i] = { check("set", c, key, opts.when, action, 2) }
	end
	local stage = in_config() and rawget(mare, "_config_stage")
	if stage then
		local requested_contexts, requested_opts = {}, {}
		for i, c in ipairs(contexts) do
			requested_contexts[i] = c
		end
		for k, v in pairs(opts) do
			requested_opts[k] = v
		end
		contexts, opts = requested_contexts, requested_opts
		local handle = { key = key, _pending = true, _cancelled = false }
		local item = { key = key, contexts = contexts, handle = handle, rank = rank }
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
			local function check_dup(entry)
				for _, c in ipairs(contexts) do
					if entry.context == c then
						error(("mare.keymap.set: %s is already bound in context %s (unique = true)"):format(key, c), 2)
					end
				end
			end
			for _, entry in ipairs(mare.keymap._maps[key] or {}) do
				if not previous[entry] then
					check_dup(entry)
				end
			end
			for _, other in ipairs(stage) do
				if other == item then
					break
				end
				if other.key == key and other.handle and not other.handle._cancelled then
					for _, c in ipairs(other.contexts) do
						check_dup({ context = c })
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
			handle._actual = set(contexts, key, action, actual_opts, item.rank)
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
			for _, c in ipairs(contexts) do
				if e.context == c then
					error(("mare.keymap.set: %s is already bound in context %s (unique = true)"):format(key, c), 2)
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
	for i, c in ipairs(contexts) do
		mare.keymap._seq = mare.keymap._seq + 1
		local all, none = conds[i][1], conds[i][2]
		local entry = {
			context = c,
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

function mare.keymap.set(context, key, action, opts)
	if action == false and opts and opts.when ~= nil then
		error("mare.keymap.set: an unbinding (false) takes no `when`", 2)
	end
	return set(context, key, action, opts)
end

--- del(context, key): remove the topmost binding of key in context in the caller's source layer.
function mare.keymap.del(context, key)
	context = context or "editor"
	key = normalize_seq(key)
	check("del", context, key, nil, nil, 2)
	local rank = source_rank()
	local st = mare.keymap._maps[key] or {}
	for i = #st, 1, -1 do
		if st[i].context == context and st[i].rank == rank then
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

--- context(name, { parent }) -> handle: declare a plugin subcontext (`name` = `parent .. "." .. seg`).
local raw_keymap_context = ui._keymap_context
--- Removing the handle deletes the context, its descendants, and all bindings in them.
function mare.keymap.context(name, opts)
	if type(name) ~= "string" or type(opts) ~= "table" or type(opts.parent) ~= "string" then
		error("mare.keymap.context: expected (name, { parent = string })", 2)
	end
	local ctx_opts = {
		swallow_printable = opts.swallow_printable == true,
		active = opts.active == true,
	}
	local stage = in_config() and rawget(mare, "_config_stage")
	local prev_list = stage and rawget(mare, "_config_previous_contexts") or nil
	local reused = false
	if stage then
		for _, c in ipairs(rawget(mare, "_config_contexts") or {}) do
			if c.name == name then
				error(('mare.keymap.context: context "%s" already exists'):format(name), 2)
			end
		end
		if prev_list then
			for _, c in ipairs(prev_list) do
				if c.name == name then
					reused = true
					break
				end
			end
		end
	end
	if reused then
		local ok, _, _, err = pcall(ui._keymap_check, opts.parent, "<F2>", nil, nil)
		if not ok or err then
			error(("mare.keymap.context: %s"):format(tostring(err or "invalid parent")), 2)
		end
		local seg = name:sub(#opts.parent + 2)
		if name:sub(1, #opts.parent + 1) ~= opts.parent .. "." or not seg:match("^[a-z][a-z0-9_-]*$") then
			error(('mare.keymap.context: invalid context "%s" under "%s"'):format(name, opts.parent), 2)
		end
		raw_keymap_context(name, { active = ctx_opts.active })
	else
		local ok, err = pcall(raw_keymap_context, name, opts.parent, ctx_opts)
		if not ok then
			error(("mare.keymap.context: %s"):format(tostring(err)), 2)
		end
	end
	local handle = { name = name, _removed = false }
	function handle.set_active(first, second)
		if handle._removed then
			return false
		end
		local on
		if first == handle then
			on = second
		else
			on = first
		end
		return raw_keymap_context(name, { active = on == true })
	end
	function handle.is_active()
		if handle._removed then
			return false
		end
		return raw_keymap_context(name, {})
	end
	function handle.remove()
		if handle._removed then
			return
		end
		handle._removed = true
		local removed = ui._keymap_context(name, nil)
		if not removed or #removed == 0 then
			return
		end
		local gone = {}
		for _, c in ipairs(removed) do
			gone[c] = true
		end
		local dirty = {}
		for key, st in pairs(mare.keymap._maps) do
			for i = #st, 1, -1 do
				if gone[st[i].context] then
					local e = table.remove(st, i)
					release(e.action)
					dirty[key] = true
				end
			end
		end
		for key in pairs(dirty) do
			rebind(key)
		end
	end
	if in_config() and rawget(mare, "_config_contexts") then
		table.insert(mare._config_contexts, {
			name = name,
			parent = opts.parent,
			swallow_printable = ctx_opts.swallow_printable,
			active = ctx_opts.active,
			_added = not reused,
			handle = handle,
		})
	end
	return handle
end

function mare.keymap._config_rollback_contexts(current)
	for i = #(current or {}), 1, -1 do
		local c = current[i]
		if c._added and c.handle then
			c.handle.remove()
		end
	end
end

function mare.keymap._config_commit_contexts(previous, current)
	local cur_by_name = {}
	for _, c in ipairs(current or {}) do
		cur_by_name[c.name] = c
	end
	local deleted = {}
	for i = #(previous or {}), 1, -1 do
		local p = previous[i]
		local c = cur_by_name[p.name]
		if not c or c.parent ~= p.parent or c.swallow_printable ~= p.swallow_printable then
			if p.handle then
				p.handle.remove()
			end
			deleted[p.name] = true
		end
	end
	for _, c in ipairs(current or {}) do
		if deleted[c.name] then
			ui._keymap_context(c.name, c.parent, { swallow_printable = c.swallow_printable, active = c.active })
		end
	end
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
local function rebind_users(name, skip)
	for key, st in pairs(mare.keymap._maps) do
		if not skip[key] then
			for _, e in ipairs(st) do
				if e.action == name then
					rebind(key)
					break
				end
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
--- binding's business: `mare.keymap.set(context, key, name)`), so users rebind it by name,
--- `hint(name, context)` finds its keys and lists show `opts.desc`. `fn(ev)` gets `{key, context}`;
--- returning exactly `false` declines: the key goes on to the binding below it, then the editor.
--- It runs at once, up to its first yield: decide before waiting on anything (a dialog, a
--- sleep), as the rest runs on its own. An error swallows the key and shows a notice.
--- Registering a name again shadows the previous action until the handle removes it.
--- `opts.keys` maps contexts to a key string, a `{ key = ..., when = ... }` record, or a list of keys/records;
--- removing the handle removes those default bindings too (leaving user bindings untouched).
function mare.keymap.action(name, fn, opts)
	if type(name) ~= "string" or type(fn) ~= "function" then
		error("mare.keymap.action: expected (name, function, opts?)", 2)
	end
	if opts ~= nil and type(opts) ~= "table" then
		error("mare.keymap.action: opts must be a table", 2)
	end
	local keys_opt = opts and opts.keys or nil
	if keys_opt ~= nil and type(keys_opt) ~= "table" then
		error("mare.keymap.action: opts.keys must be a table", 2)
	end
	local bind_specs = {}
	if keys_opt then
		local ctx_names = {}
		for ctx in pairs(keys_opt) do
			if type(ctx) ~= "string" then
				error("mare.keymap.action: opts.keys context must be a string", 2)
			end
			ctx_names[#ctx_names + 1] = ctx
		end
		table.sort(ctx_names)
		for _, ctx in ipairs(ctx_names) do
			local spec = keys_opt[ctx]
			if type(spec) == "string" then
				bind_specs[#bind_specs + 1] = { context = ctx, key = spec }
			elseif type(spec) == "table" then
				if spec.key ~= nil or spec.when ~= nil or (next(spec) ~= nil and spec[1] == nil) then
					if type(spec.key) ~= "string" then
						error("mare.keymap.action: opts.keys entry requires a key string", 2)
					end
					bind_specs[#bind_specs + 1] = { context = ctx, key = spec.key, when = spec.when }
				else
					for _, entry in ipairs(spec) do
						if type(entry) == "string" then
							bind_specs[#bind_specs + 1] = { context = ctx, key = entry }
						elseif type(entry) == "table" then
							local k = entry.key or entry[1]
							if type(k) ~= "string" then
								error("mare.keymap.action: opts.keys entry requires a key string", 2)
							end
							local w = entry.when
							if w == nil then
								w = entry[2]
							end
							bind_specs[#bind_specs + 1] = { context = ctx, key = k, when = w }
						else
							error("mare.keymap.action: opts.keys entries must be strings or tables", 2)
						end
					end
				end
			else
				error("mare.keymap.action: opts.keys values must be key strings or lists", 2)
			end
		end
	end
	local rank = source_rank()
	local st = mare.keymap._actions[name] or {}
	mare.keymap._actions[name] = st
	local a = { fn = fn, desc = opts and opts.desc, contexts = opts and opts.contexts }
	st[#st + 1] = a
	local key_handles = {}
	local function rollback_action()
		local i = table.find(st, a)
		if i then
			table.remove(st, i)
		end
		if #st == 0 and mare.keymap._actions[name] == st then
			mare.keymap._actions[name] = nil
		end
		local updated = {}
		for j = #key_handles, 1, -1 do
			local h = key_handles[j]
			mare.keymap.remove(h)
			if not h._pending or h._actual then
				updated[h.key] = true
			end
		end
		rebind_users(name, updated)
	end
	local updated = {}
	if #bind_specs > 0 then
		for _, b in ipairs(bind_specs) do
			local b_opts = b.when ~= nil and { when = b.when } or nil
			local ok, h_or_err = pcall(set, b.context, b.key, name, b_opts, rank)
			if not ok then
				rollback_action()
				error(h_or_err, 2)
			end
			key_handles[#key_handles + 1] = h_or_err
			if not h_or_err._pending then
				updated[h_or_err.key] = true
			end
		end
	end
	rebind_users(name, updated)
	local handle = { name = name, _removed = false }
	function handle.remove()
		if handle._removed then
			return
		end
		handle._removed = true
		rollback_action()
	end
	return handle
end

-- Called by the core for a binding whose action isn't a core one: true = took the key,
-- false = declined, nil = no such Lua action.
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

--- actions() -> { {name, desc, contexts?, core, essential?} }: core actions from the registry followed by
--- registered Lua actions (`core = false`).
function mare.keymap.actions()
	local out = {}
	for _, a in ipairs(ui._core_actions()) do
		out[#out + 1] = {
			name = a.name,
			desc = a.desc,
			contexts = a.contexts,
			core = true,
			essential = a.essential == true,
		}
	end
	local names = {}
	for name in pairs(mare.keymap._actions) do
		names[#names + 1] = name
	end
	table.sort(names)
	for _, name in ipairs(names) do
		local a = named(name)
		if a then
			out[#out + 1] = { name = name, desc = a.desc, contexts = a.contexts, core = false, essential = false }
		end
	end
	return out
end

--- list() -> { {key, context, desc, action, when} }: the topmost binding of each unmasked key in each context
function mare.keymap.list()
	local out = {}
	for k, st in pairs(mare.keymap._maps) do
		local seen = {}
		for i = #st, 1, -1 do
			local m = st[i]
			if not seen[m.context] then
				seen[m.context] = true
				if m.action ~= false then
					out[#out + 1] = {
						key = k,
						context = m.context,
						desc = m.desc or (named(m.action) or {}).desc or core_desc(m.action) or m.action,
						action = m.action,
						when = m.when,
					}
				end
			end
		end
	end
	table.sort(out, function(a, b)
		return a.key < b.key or (a.key == b.key and a.context < b.context)
	end)
	return out
end

--- hint(action, context?) -> { "ctrl+t", … }: the keys that run `action` with focus at `context`
--- (default "editor"), ordered by source rank (project > user > runtime), then binding order.
function mare.keymap.hint(action, context)
	return ui._hint(action, context or "editor")
end

--- Alias for hint(action, context), retained for external plugins.
function mare.keymap.keys_for(action, mode)
	return mare.keymap.hint(action, mode or "editor")
end
