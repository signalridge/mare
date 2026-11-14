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
	local declarations = setmetatable({}, { __mode = "k" })
	local bindings = setmetatable({}, { __mode = "k" })
	-- bumped whenever a tool is added or removed: the agent re-reads the declarations between
	-- requests only when it changed (e.g. MCP tools loaded by tool_search, SPEC §5.5)
	local generation = 0
	--- side effects (SPEC §3.6): side_effect = "read" | "write" (local files only) |
	--- "external" (anything beyond this machine's files: shell, network, git push…), plus
	--- `idempotent`. Undeclared tools are treated as external and non-idempotent; a
	--- `readonly = true` tool is "read". `unconfined = true` marks tools executed outside this
	--- process (MCP servers, RPC hosts): the local sandbox can't confine them.
	local function normalize(def)
		assert(def.timeout_policy == nil or def.timeout_policy == "managed", "invalid tool timeout_policy")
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
	end

	local function compile_schema(name, params, param_order)
		-- Validate the original value before adding the ordering hint. Copying or overwriting
		-- first could hide an unsupported metatable or an invalid x-mare-order annotation.
		local ok, schema = pcall(mare.schema.compile, params)
		if not ok then
			error(("tool %s schema: %s"):format(tostring(name), tostring(schema)))
		end
		if param_order ~= nil then
			local value = schema:value()
			value["x-mare-order"] = param_order
			ok, schema = pcall(mare.schema.compile, value)
			if not ok then
				error(("tool %s schema: %s"):format(tostring(name), tostring(schema)))
			end
		end
		return schema
	end

	function tools.register(_, caller, name, def, parent)
		-- Compile before changing the stack or generation; isolate the caller's table.
		def = table.copy(def)
		def.name = name
		if def.param_order ~= nil then
			-- Validate and detach the original hint even for dynamic parameter functions.
			local hint = compile_schema(name, { type = "object" }, def.param_order):value()
			def.param_order = hint["x-mare-order"]
		end
		if type(def.freeform) == "table" then
			def.freeform = table.copy(def.freeform)
		end
		def._removed, def._schema, def._parent, def._remove = nil, nil, parent, nil
		if type(def.parameters) ~= "function" then
			local schema = compile_schema(name, def.parameters, def.param_order)
			def._schema = schema
			def.parameters = schema:value()
		end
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
			-- A derived definition cannot outlive the definition it wraps. This also
			-- revokes descendants created by other plugins, before exposing a fallback.
			local descendants = {}
			for _, candidate in ipairs(stacks[name] or {}) do
				if candidate._parent == def then
					descendants[#descendants + 1] = candidate
				end
			end
			for _, child in ipairs(descendants) do
				child._remove()
			end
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
		def._remove = remove
		caller:on_dispose(remove)
		return remove, function()
			return not def._removed
		end
	end

	-- Wrap only the current exact version; its removal revokes this shadow too.
	function tools.shadow(self, caller, name, def)
		local parent = registry[name]
		if not parent or def._version ~= parent._version then
			error("cannot shadow changed or missing tool " .. tostring(name))
		end
		return self.register(self, caller, name, def, parent)
	end

	--- generation() -> number that changes whenever a tool is added or removed
	function tools.generation(_, _)
		return generation
	end

	local function public_definition(def)
		if not def then
			return nil
		end
		local copy = table.copy(def)
		copy._running, copy._schema, copy._removed, copy._parent, copy._remove = nil, nil, nil, nil, nil
		if def._schema then
			copy.parameters = def._schema:value()
		end
		if type(def.param_order) == "table" then
			copy.param_order = table.copy(def.param_order)
		end
		if type(def.freeform) == "table" then
			copy.freeform = table.copy(def.freeform)
		end
		return copy
	end
	function tools.get(_, _, name)
		return public_definition(registry[name])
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
			if type(args) ~= "table" then
				return false
			end
			local ok, v = pcall(f, args)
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
			out[#out + 1] = public_definition(registry[n])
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
				local schema = d._schema
				if not schema then
					local ok, params = pcall(d.parameters, model, mode)
					if not ok then
						error(("tool %s schema: %s"):format(n, tostring(params)))
					end
					schema = compile_schema(n, params, d.param_order)
				end
				local declaration = { name = n, description = desc, parameters = schema:value() }
				declarations[declaration] = { schema = schema, definition = d, version = d._version }
				out[#out + 1] = declaration
			end
		end
		return out
	end

	-- Bind the exact request declarations after request/build hooks. A hook may select or
	-- reorder declarations, but cannot replace or mutate a schema behind the validator.
	function tools.bind_declarations(_, _, list)
		local bound, wire = {}, {}
		for _, declaration in ipairs(list or {}) do
			local record = declarations[declaration]
			if
				not record
				or registry[declaration.name] ~= record.definition
				or record.definition._version ~= record.version
				or bound[declaration.name]
			then
				error("unregistered, changed or duplicate tool declaration: " .. tostring(declaration.name))
			end
			local ok, schema = pcall(mare.schema.compile, declaration.parameters)
			if not ok or schema:fingerprint() ~= record.schema:fingerprint() then
				error("changed or invalid tool schema: " .. tostring(declaration.name))
			end
			local token = {}
			bindings[token] = record
			bound[declaration.name] = token
			wire[#wire + 1] =
				{ name = declaration.name, description = declaration.description, parameters = record.schema:value() }
		end
		return bound, wire
	end

	return {
		tools = tools,
		registry = registry,
		resolve_binding = function(token)
			return bindings[token]
		end,
	}
end
