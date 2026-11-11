-- tools.registry: the tool definition stacks, the `tools` service table and its lookup /
-- declaration methods (register, get, list, snippets, definitions, edit mode);
-- part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg

	-- name -> stack of definitions: a later registration shadows an earlier one and, when
	-- its owner is disposed, the previous definition comes back (Cordis-style).
	local stacks = {}
	local registry = setmetatable({}, {
		__index = function(_, name)
			local st = stacks[name]
			return st and st[#st] or nil
		end,
	})
	local order = {}

	local tools = {}
	local def_seq = 0
	-- bumped whenever a tool is added or removed: the agent re-reads the declarations between
	-- requests only when it changed (e.g. MCP tools loaded by tool_search, SPEC §5.5)
	local generation = 0
	--- side effects (SPEC §3.6): side_effect = "read" | "write" (local files only) |
	--- "external" (anything beyond this machine's files: shell, network, git push…), plus
	--- `idempotent`. Undeclared tools are treated as external and non-idempotent; a
	--- `readonly = true` tool is "read". `unconfined = true` marks tools executed outside this
	--- process (MCP servers, RPC hosts): the local sandbox can't confine them.
	local function normalize(def)
		if def.side_effect == nil then
			def.side_effect = def.readonly == true and "read" or "external"
		end
		if def.readonly == nil then
			def.readonly = def.side_effect == "read"
		end
		if def.idempotent == nil then
			def.idempotent = def.side_effect == "read"
		end
		def.unconfined = def.unconfined == true
		-- `param_order = {...}`: the order the model sees parameters in (JSON keys are
		-- otherwise sorted); carried as a schema hint that the JSON encoder applies and drops
		if def.param_order and type(def.parameters) == "table" then
			def.parameters["x-mare-order"] = def.param_order
		end
	end

	function tools.register(_, caller, name, def)
		def.name = name
		normalize(def)
		local st = stacks[name]
		if not st then
			st = {}
			stacks[name] = st
			table.insert(order, name)
		end
		table.insert(st, def)
		def_seq = def_seq + 1
		generation = generation + 1
		def._version = def_seq -- the snapshot binds approvals to this exact definition
		def._running = {} -- cancel tokens of calls in flight (cancelled when the owner goes away)
		-- remove this definition (hot reload / unload, or the owner withdrawing one tool, e.g.
		-- an MCP server's tools/list_changed): calls of it still running are cancelled
		local function remove()
			if def._removed then
				return
			end
			def._removed = true
			for tok in pairs(def._running or {}) do
				tok:cancel()
			end
			local cur = stacks[name]
			local i = cur and table.find(cur, def)
			if i then
				table.remove(cur, i)
			end
			if cur and #cur == 0 then
				stacks[name] = nil
				local j = table.find(order, name)
				if j then
					table.remove(order, j)
				end
			end
			generation = generation + 1
		end
		caller:on_dispose(remove)
		return remove
	end

	--- generation() -> number that changes whenever a tool is added or removed
	function tools.generation(_, _)
		return generation
	end

	function tools.get(_, _, name)
		return registry[name]
	end
	--- readonly(name) -> true when the tool declares it has no side effects (may run in parallel)
	function tools.readonly(_, _, name)
		local d = registry[name]
		return d ~= nil and d.readonly == true
	end
	--- concurrency_safe(call) -> bool: may this call overlap other safe calls (dsh
	--- isConcurrencySafe)? A tool may decide per call from its arguments with
	--- `concurrency_safe = function(args) -> bool` (or a boolean); the default is `readonly`.
	--- An error in the predicate counts as unsafe (the call runs alone).
	function tools.concurrency_safe(_, _, call)
		local d = registry[call.name]
		if not d then
			return false
		end
		local f = d.concurrency_safe
		if type(f) == "function" then
			local args = call.arguments
			if type(args) == "string" then
				args = mare.json.decode(args) or {}
			end
			local ok, v = pcall(f, args or {})
			return ok and v == true
		elseif type(f) == "boolean" then
			return f
		end
		return d.readonly == true
	end
	--- side_effect(name) -> side_effect, idempotent, unconfined
	function tools.side_effect(_, _, name)
		local d = registry[name]
		if not d then
			return "external", false, false
		end
		return d.side_effect, d.idempotent == true, d.unconfined == true
	end
	function tools.list(_, _)
		local out = {}
		for _, n in ipairs(order) do
			out[#out + 1] = registry[n]
		end
		return out
	end

	local function edit_mode(model)
		local mode = cfg.edit_mode
		if mode == "auto" then
			if model and model.edit_tool then
				return model.edit_tool
			end
			local id = model and string.lower(model.id or "") or ""
			if
				(model and model.provider == "openai")
				or string.find(id, "gpt", 1, true)
				or string.find(id, "codex", 1, true)
			then
				return "apply_patch"
			end
			return "replace"
		end
		return mode
	end
	function tools.edit_mode(_, _, model)
		return edit_mode(model)
	end

	--- one-line snippets for the system prompt (pi: "- read: Read file contents")
	function tools.snippets(_, _, model)
		local mode = edit_mode(model)
		local out = {}
		for _, n in ipairs(order) do
			local d = registry[n]
			if
				d.snippet
				and (not d.enabled or d.enabled(model, mode))
				and not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
			then
				out[#out + 1] = { name = n, snippet = d.snippet, guidelines = d.guidelines }
			end
		end
		return out
	end

	--- definitions(model, names?) -> request tool list
	function tools.definitions(_, _, model, names)
		local mode = edit_mode(model)
		local out = {}
		for _, n in ipairs(order) do
			local d = registry[n]
			local ok = not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
			if names and not table.find(names, n) then
				ok = false
			end
			local only = mare.config.tools_enabled -- `--tools a,b,c`
			if only and #only > 0 and not table.find(only, n) then
				ok = false
			end
			if ok and d.enabled then
				ok = d.enabled(model, mode)
			end
			if ok then
				local desc = d.description
				if type(desc) == "function" then
					desc = desc(model, mode)
				end
				local params = d.parameters
				if type(params) == "function" then
					params = params(model, mode)
				end
				out[#out + 1] = { name = n, description = desc, parameters = params }
			end
		end
		return out
	end

	return { tools = tools, registry = registry }
end
