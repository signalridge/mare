-- tools.registry: the tool definition stacks, the `tools` service table and its lookup /
-- declaration methods (register, get, list, snippets, definitions, edit mode);
-- part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local tool_allowed = mare.subagent and mare.subagent.tool_allowed
	local function ceiling_allows(name, def)
		if not tool_allowed then
			return true
		end
		local src = def and def.exposure == "deferred" and type(def.source) == "string" and def.source or nil
		return tool_allowed(name, src)
	end

	-- name -> stack of definitions: a later registration shadows an earlier one and, when
	-- its owner is disposed, the previous definition comes back (Cordis-style).
	local stacks = {}
	--- the model can add deferred tools mid-conversation (Anthropic / OpenAI Responses / Kimi)
	local function native_tool_update(model)
		return model ~= nil and model.tool_update == "addition_only"
	end
	local registry = setmetatable({}, {
		__index = function(_, name)
			local st = stacks[name]
			return st and st[#st] or nil
		end,
	})
	-- tool names in the order they are listed (prompt, request declarations): by the
	-- registering plugin's row, then by registration within it, so the list (and the
	-- provider's cached prompt prefix) does not depend on when each plugin's fiber activated
	local def_seq = 0
	local order = {}
	local placed = {} -- name -> { row, seq }
	local function row_of(caller)
		-- an old-style ctx's name or a cordis ctx's fiber name (a mare.Service method's caller is the
		-- traced cordis ctx, which has no `name`)
		local name = require("mare_lib").caller_name(caller)
		-- kernel:plugin_row, not kernel:plugins: allowed while registering for a peer
		local row = name and ctx.kernel:plugin_row(name) or 0
		return row > 0 and row or math.huge -- not a row (a test or host ctx): after the rows, in arrival order
	end
	local function place(caller, name, sort_key)
		local has_key = type(sort_key) == "string" and sort_key ~= ""
		local key = { row_of(caller), has_key and 1 or 0, has_key and sort_key or def_seq }
		placed[name] = key
		local at = #order + 1
		for i, other in ipairs(order) do
			local k = placed[other]
			if k[1] > key[1] or (k[1] == key[1] and (k[2] > key[2] or (k[2] == key[2] and k[3] > key[3]))) then
				at = i
				break
			end
		end
		table.insert(order, at, name)
	end

	local tools = {}
	local declarations = setmetatable({}, { __mode = "k" })
	local bindings = setmetatable({}, { __mode = "k" })
	-- bumped whenever a tool is added or removed: the agent re-reads the declarations between
	-- requests only when it changed
	local generation = 0
	--- side effects: side_effect = "read" | "write" (local files only) |
	--- "external" (anything beyond this machine's files: shell, network, git push…), plus
	--- `idempotent`. Undeclared tools are treated as external and non-idempotent; a
	--- `readonly = true` tool is "read". `unconfined = true` marks tools executed outside this
	--- process (MCP servers, RPC hosts): the local sandbox can't confine them.
	local command_evaluating = setmetatable({}, { __mode = "k" })

	local function normalize_command(spec, opts)
		local dynamic = opts and opts.dynamic == true or false
		assert(type(spec) == "table", "command declaration must be a table")
		if spec.shell ~= nil or spec.arg ~= nil then
			assert(spec.argv == nil and spec.defaults == nil, "command declaration cannot mix {shell, arg} and {argv}")
			assert(
				type(spec.shell) == "string" and spec.shell ~= "" and type(spec.arg) == "string" and spec.arg ~= "",
				"command shell declaration requires non-empty shell and arg strings"
			)
			return dynamic and { shell = spec.shell, arg = spec.arg, dynamic = true }
				or { shell = spec.shell, arg = spec.arg }
		elseif spec.argv ~= nil then
			if dynamic then
				assert(spec.defaults == nil, "dynamic command resolver cannot declare defaults")
			end
			assert(
				type(spec.argv) == "table" and #spec.argv > 0,
				"command argv declaration must be a non-empty string list"
			)
			local argv, count = {}, 0
			for index, item in pairs(spec.argv) do
				assert(
					type(index) == "number" and index % 1 == 0 and index > 0 and type(item) == "string",
					"command.argv must be a dense string list"
				)
				argv[index], count = item, count + 1
			end
			assert(count == #argv, "command.argv must be a dense string list")
			if dynamic then
				assert(argv[1] ~= "", "command argv executable must be a non-empty string")
			else
				assert(
					argv[1] ~= "" and not argv[1]:find("{", 1, true),
					"command template executable must be a literal string"
				)
			end
			local defaults
			if spec.defaults ~= nil then
				assert(type(spec.defaults) == "table", "command.defaults must be a table")
				defaults = {}
				for k, v in pairs(spec.defaults) do
					assert(type(k) == "string", "command.defaults keys must be strings")
					local vt = type(v)
					assert(
						vt == "string" or vt == "number" or vt == "boolean",
						"command.defaults values must be primitive"
					)
					defaults[k] = v
				end
				if next(defaults) == nil then
					defaults = nil
				end
			end
			if dynamic then
				return { argv = argv, dynamic = true }
			end
			return { argv = argv, defaults = defaults }
		else
			error("command declaration requires either {shell, arg} or {argv}")
		end
	end

	local function evaluate_command(def, args, cwd)
		local spec = def and def.command or nil
		if spec == nil then
			return nil
		end
		local mare_lib = require("mare_lib")
		if type(spec) == "table" then
			return mare_lib.copy_deep(spec)
		end
		assert(type(spec) == "function", "command declaration must be a table or function")
		if command_evaluating[def] then
			error("command resolver is re-entrant")
		end
		command_evaluating[def] = true
		local ok, result = pcall(function()
			local call_args = mare_lib.copy_deep(type(args) == "table" and args or {})
			local co = coroutine.create(function()
				return spec(call_args, { cwd = cwd })
			end)
			local rok, rval = coroutine.resume(co)
			if coroutine.status(co) ~= "dead" then
				error("command resolver yielded")
			end
			if not rok then
				error(tostring(rval), 0)
			end
			if rval == nil then
				return nil
			end
			return normalize_command(rval, { dynamic = true })
		end)
		command_evaluating[def] = nil
		if not ok then
			error(result, 0)
		end
		return result
	end

	local command_eval = {
		normalize = normalize_command,
		evaluate = evaluate_command,
	}

	local function normalize(def)
		assert(def.timeout_policy == nil or def.timeout_policy == "managed", "invalid tool timeout_policy")
		assert(def.access == nil or type(def.access) == "function", "tool access must be a function")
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
		if def.sensitive_inputs ~= nil then
			assert(type(def.sensitive_inputs) == "table", "sensitive_inputs must be a string list")
			local fields, seen, count = {}, {}, 0
			for index, field in pairs(def.sensitive_inputs) do
				assert(
					type(index) == "number"
						and index % 1 == 0
						and index > 0
						and type(field) == "string"
						and field ~= ""
						and not seen[field],
					"sensitive_inputs must be a unique dense string list"
				)
				fields[index], seen[field], count = field, true, count + 1
			end
			assert(count == #fields, "sensitive_inputs must be a dense string list")
			def.sensitive_inputs = fields
		end
		if def.command ~= nil then
			if type(def.command) ~= "function" then
				def.command = normalize_command(def.command)
			end
		end
	end

	local function compile_schema(name, params, param_order, external_schema)
		-- Validate the original value before adding the ordering hint. Copying or overwriting
		-- first could hide an unsupported metatable or an invalid x-mare-order annotation.
		local compile = external_schema == true and mare.schema.compile_external or mare.schema.compile
		local ok, schema = pcall(compile, params)
		if not ok then
			error(("tool %s schema: %s"):format(tostring(name), tostring(schema)))
		end
		if param_order ~= nil then
			local value = schema:value()
			value["x-mare-order"] = param_order
			ok, schema = pcall(compile, value)
			if not ok then
				error(("tool %s schema: %s"):format(tostring(name), tostring(schema)))
			end
		end
		return schema
	end

	local owned = require("mare_lib").owned

	function tools.register(_, caller, name, def, parent)
		local is_rpc = require("mare_lib").rpc_caller_id(caller) ~= nil
		-- Compile before changing the stack or generation; isolate the caller's table.
		def = table.copy(def)
		def.name = name
		local fail = require("mare_lib").fail
		-- The contract's name rule holds for every caller: providers reject other names on the wire.
		if type(name) ~= "string" or not name:match("^[A-Za-z0-9_%-]+$") or #name > 64 then
			fail("invalid_arguments", "tool name must be 1..64 characters matching ^[A-Za-z0-9_-]+$")
		end
		if is_rpc then
			if def.replace ~= true and stacks[name] and #stacks[name] > 0 then
				fail("invalid_arguments", ("tool `%s` already exists (pass replace = true to replace it)"):format(name))
			end
			if type(def.description) ~= "string" or def.description == "" then
				fail("invalid_arguments", "tool description must be a non-empty string")
			end
			if type(def.parameters) ~= "table" then
				fail("invalid_arguments", "tool parameters must be a schema object")
			end
			if type(def.execute) ~= "function" then
				fail("invalid_arguments", "tool execute callback is required")
			end
			if def.access ~= nil then
				if type(def.access) ~= "table" then
					fail("invalid_arguments", "tool access must be an array of declarations")
				end
				local access_specs = def.access --[[@as table[] ]]
				local decls = {}
				local props = type(def.parameters.properties) == "table" and def.parameters.properties or nil
				local req_set = {}
				if type(def.parameters.required) == "table" then
					for _, req_name in ipairs(def.parameters.required) do
						if type(req_name) == "string" then
							req_set[req_name] = true
						end
					end
				end
				for i, item in ipairs(access_specs) do
					if
						type(item) ~= "table"
						or item.kind ~= "file"
						or (item.op ~= "read" and item.op ~= "write" and item.op ~= "create" and item.op ~= "delete")
						or item.recursive ~= false
						or type(item.path_arg) ~= "string"
						or item.path_arg == ""
						or not req_set[item.path_arg]
						or type(props) ~= "table"
						or type(props[item.path_arg]) ~= "table"
						or props[item.path_arg].type ~= "string"
					then
						fail("invalid_arguments", "tool access requires a non-recursive required string path_arg")
					end
					decls[i] = { kind = item.kind, op = item.op, path_arg = item.path_arg, recursive = false }
				end
				def.access = function(args, _ctx)
					local result = {}
					for i, item in ipairs(decls) do
						local path = args and args[item.path_arg]
						assert(type(path) == "string", "missing declared access path argument: " .. item.path_arg)
						result[i] = { kind = item.kind, op = item.op, path = path, recursive = false }
					end
					return result
				end
			end
			def.unconfined = true
			---@type fun(args: table, ctx?: table, update?: function, cancel?: any): any
			local raw_execute = def.execute
			def.execute = function(args, tctx)
				local cb_ctx = {
					tool_call_id = tctx and tctx.tool_call_id or nil,
					idempotency_key = tctx and tctx.idempotency_key or nil,
					cwd = tctx and tctx.cwd or nil,
				}
				return raw_execute(args, cb_ctx, tctx and tctx.update or nil, tctx and tctx.cancel or nil)
			end
		end
		if def.admit ~= nil then
			assert(type(def.admit) == "function", "tool admit must be a function")
		end
		if def.param_order ~= nil then
			-- Validate and detach the original hint even for dynamic parameter functions.
			local hint = compile_schema(name, { type = "object" }, def.param_order):value()
			def.param_order = hint["x-mare-order"]
		end
		if type(def.freeform) == "table" then
			def.freeform = table.copy(def.freeform)
		end
		def._removed, def._schema, def._parent, def._remove = nil, nil, parent, nil
		local external_schema = not is_rpc and type(def.parameters) == "table" and def.external_schema == true
		def.external_schema = nil
		def._external_schema = external_schema
		if is_rpc or type(def.source) ~= "string" or def.source == "" then
			def.source = nil
		end
		if type(def.parameters) ~= "function" then
			local ok, schema_or_err = pcall(compile_schema, name, def.parameters, def.param_order, external_schema)
			if not ok then
				if is_rpc then
					require("mare_lib").fail("invalid_arguments", tostring(schema_or_err))
				end
				error(schema_or_err, 0)
			end
			def._schema = schema_or_err
			def.parameters = schema_or_err:value()
		end
		if def.output_schema ~= nil then
			def._output_validator = mare.schema.compile_value(def.output_schema)
			def.output_schema = def._output_validator:value()
		end
		local sort_key = not is_rpc and def.sort_key or nil
		def.sort_key = nil
		normalize(def)
		local st = stacks[name]
		if not st then
			st = {}
			stacks[name] = st
			place(caller, name, sort_key)
		end
		table.insert(st, def)
		def_seq = def_seq + 1
		generation = generation + 1
		def._version = def_seq -- the snapshot binds approvals to this exact definition
		def._running = {} -- cancel tokens of calls in flight (cancelled when the owner goes away)
		if not parent and ctx.bus then
			ctx.bus:emit("tools/changed", { name = name })
		end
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
				placed[name] = nil
			end
			generation = generation + 1
			if not parent and ctx.bus then
				ctx.bus:emit("tools/changed", { name = name })
			end
		end
		remove = owned(caller, remove, "tool " .. name)
		def._remove = remove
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

	--- revision() -> number that changes whenever a tool is added or removed
	function tools.invalidate(_, _)
		generation = generation + 1
	end
	function tools.revision(_, _)
		return generation
	end
	function tools.has_dynamic_admission(_, _)
		for _, n in ipairs(order) do
			local d = registry[n]
			if d and d.admit ~= nil then
				return true
			end
		end
		return false
	end

	local function public_definition(def)
		if not def then
			return nil
		end
		local copy = table.copy(def)
		copy._running, copy._schema, copy._removed, copy._parent, copy._remove, copy._external_schema =
			nil, nil, nil, nil, nil, nil
		copy._output_validator = nil
		if def._external_schema then
			copy.external_schema = true
		end
		if def._schema then
			copy.parameters = def._schema:value()
		end
		if type(def.param_order) == "table" then
			copy.param_order = table.copy(def.param_order)
		end
		if def.sensitive_inputs then
			copy.sensitive_inputs = table.copy(def.sensitive_inputs)
		end
		if type(def.freeform) == "table" then
			copy.freeform = table.copy(def.freeform)
		end
		if type(def.command) == "table" then
			copy.command = require("mare_lib").copy_deep(def.command)
		end
		if type(def.transcript) == "table" then
			copy.transcript = table.copy(def.transcript)
		end
		return copy
	end
	function tools.get(_, _, name)
		local def = registry[name]
		if not ceiling_allows(name, def) then
			return nil
		end
		return public_definition(def)
	end
	--- readonly(name) -> true when the tool declares it has no side effects (may run in parallel)
	function tools.readonly(_, _, name)
		local d = registry[name]
		return d ~= nil and d.readonly == true
	end
	--- concurrency_safe(call) -> bool: may this call overlap other safe calls? A tool may decide per call from its arguments with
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
			local def = registry[n]
			if ceiling_allows(n, def) then
				out[#out + 1] = public_definition(def)
			end
		end
		return out
	end

	local function edit_mode(model)
		local mode = cfg.edit_mode
		if mode == "auto" then
			if model and model.edit_tool then
				return model.edit_tool
			end
			local llm = D.svc.llm
			if model and llm then
				local resolved = (model.ref and llm:resolve(model.ref))
					or (model.provider and model.id and llm:resolve(model.provider .. "/" .. model.id))
				if resolved and resolved.edit_tool then
					return resolved.edit_tool
				end
				local def_edit = llm:model_default(model, "edit_tool")
				if def_edit then
					return def_edit
				end
			end
			return "replace"
		end
		return mode
	end
	function tools.edit_mode(_, _, model)
		return edit_mode(model)
	end

	local function admission_context(model, mode, opts)
		local session_svc = D.svc.session
		---@type {session_id: string, session_epoch: string}|nil
		local session_info = session_svc and session_svc:info() or nil
		return {
			model = model,
			edit_mode = mode,
			step_id = opts and opts.step_id or nil,
			session = session_info,
		}
	end

	local function is_admitted(def, model, mode, opts, admit_ctx)
		if not def then
			return false
		end
		local context = admit_ctx or admission_context(model, mode, opts)
		if opts and opts.session_id ~= nil then
			if not context.session or context.session.session_id ~= opts.session_id then
				return false
			end
		end
		if opts and opts.session_generation ~= nil then
			if not context.session or context.session.session_epoch ~= opts.session_generation then
				return false
			end
		end
		if def.admit == nil then
			return true
		end
		local ok, admitted = pcall(def.admit, context)
		return ok and admitted == true
	end

	--- the user turned the tool off (`mare.tools.disable`, `tools_disabled`, `--exclude-tools`) or `--tools a,b,c` leaves it out
	local function excluded(n)
		if tools.is_disabled and tools.is_disabled(tools, ctx, n) then
			return true
		end
		local only = mare.config.tools_enabled
		return type(only) == "table" and not table.find(only, n)
	end

	--- one-line snippets for the system prompt
	function tools.snippets(_, _, model, opts)
		local mode = edit_mode(model)
		local admit_ctx = admission_context(model, mode, opts)
		local out = {}
		for _, n in ipairs(order) do
			local d = registry[n]
			if
				d.snippet
				and d.exposure ~= "deferred"
				and d.exposure ~= "nested"
				and not excluded(n)
				and ceiling_allows(n, d)
				and (not d.enabled or d.enabled(model, mode))
				and is_admitted(d, model, mode, opts, admit_ctx)
			then
				local guidelines = d.guidelines
				if type(guidelines) == "function" then
					guidelines = guidelines(model, mode)
				end
				out[#out + 1] = { name = n, snippet = d.snippet, guidelines = guidelines }
			end
		end
		return out
	end

	--- Sorted names of deferred tools advertised in `<tools>` for `tool_search`.
	--- Always keeps the full sorted list across loads so the system prompt prefix never mutates
	--- when tools are discovered.
	local function deferred_names(model, opts)
		local mode = edit_mode(model)
		local admit_ctx = admission_context(model, mode, opts)
		local out = {}
		for _, n in ipairs(order) do
			local d = registry[n]
			if
				d.exposure == "deferred"
				and not excluded(n)
				and ceiling_allows(n, d)
				and (not d.enabled or d.enabled(model, mode))
				and is_admitted(d, model, mode, opts, admit_ctx)
			then
				out[#out + 1] = n
			end
		end
		table.sort(out)
		return out
	end

	local function loader_tools(list)
		local search, call = false, false
		for _, declaration in ipairs(list or {}) do
			if type(declaration) == "table" and declaration.type ~= "hosted" then
				search = search or declaration.name == "tool_search"
				call = call or declaration.name == "call_tool"
			end
		end
		return search, call
	end

	local function declaration_mode(record, model, search, call)
		if record.definition.exposure ~= "deferred" then
			return "eager"
		end
		if native_tool_update(model) then
			return record.explicit_allow and not search and "eager" or "defer"
		end
		if record.named or (record.explicit_allow and not (search and call)) then
			return "eager"
		end
		return "omit"
	end

	--- definitions(model, names?, opts?) -> request tool list
	function tools.definitions(_, _, model, names, opts)
		local mode = edit_mode(model)
		local admit_ctx = admission_context(model, mode, opts)
		local enabled_tools = mare.config.tools_enabled
		local has_explicit_declarations = type(opts) == "table" and type(opts.explicit_declarations) == "table"
		local explicit_set
		if has_explicit_declarations then
			explicit_set = {}
			for _, name in ipairs(opts.explicit_declarations) do
				if type(name) == "string" then
					explicit_set[name] = true
				end
			end
		end
		local out = {}
		for _, n in ipairs(order) do
			local d = registry[n]
			local explicitly_allowed
			if has_explicit_declarations then
				explicitly_allowed = explicit_set[n] == true
			else
				explicitly_allowed = (names ~= nil and table.find(names, n) ~= nil)
					or (type(enabled_tools) == "table" and table.find(enabled_tools, n) ~= nil)
			end
			local ok = not excluded(n) and ceiling_allows(n, d)
			if d.exposure == "nested" and not names then
				ok = false
			elseif not explicitly_allowed and d.exposure == "deferred" and not native_tool_update(model) then
				ok = false
			end
			if names and not table.find(names, n) then
				ok = false
			end
			if ok and d.enabled then
				ok = d.enabled(model, mode)
			end
			if ok then
				ok = is_admitted(d, model, mode, opts, admit_ctx)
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
				local declaration = {
					name = n,
					description = desc,
					parameters = schema:value(),
				}
				declarations[declaration] = {
					schema = schema,
					definition = d,
					version = d._version,
					explicit_allow = explicitly_allowed,
					named = (not has_explicit_declarations) and names ~= nil,
					model = model,
					edit_mode = mode,
					step_id = opts and opts.step_id or nil,
					session_id = admit_ctx.session and admit_ctx.session.session_id or nil,
					session_generation = admit_ctx.session and admit_ctx.session.session_epoch or nil,
				}
				out[#out + 1] = declaration
			end
		end
		local search, call = loader_tools(out)
		local result = {}
		for _, declaration in ipairs(out) do
			local mode = declaration_mode(declarations[declaration], model, search, call)
			if mode ~= "omit" or (opts and opts.include_deferred_candidates) then
				declaration.defer_loading = (mode == "defer" or mode == "omit") and true or nil
				result[#result + 1] = declaration
			end
		end
		return result
	end

	-- Bind the exact request declarations after request/build hooks. A hook may select or
	-- reorder declarations, but cannot replace or mutate a schema behind the validator.
	function tools.bind_declarations(_, _, list, opts)
		local llm_svc = D.svc.llm
		local default_model = (opts and opts.model) or (llm_svc and llm_svc:current()) or nil
		local search, call = loader_tools(list)
		local bound, wire = {}, {}
		for _, declaration in ipairs(list or {}) do
			if type(declaration) == "table" and declaration.type == "hosted" then
				if type(declaration.name) ~= "string" or declaration.name == "" then
					error("hosted tool declaration requires a non-empty name")
				end
				wire[#wire + 1] = {
					type = "hosted",
					name = declaration.name,
					options = declaration.options,
				}
				goto continue_bind
			end
			local record = declarations[declaration]
			local bound_model = (opts and opts.model) or (record and record.model) or default_model
			local bound_mode = edit_mode(bound_model)
			local bound_step_id = (opts and opts.step_id ~= nil) and opts.step_id or (record and record.step_id) or nil
			local bind_opts = {
				step_id = bound_step_id,
				session_id = record and record.session_id or nil,
				session_generation = record and record.session_generation or nil,
			}
			local admit_ctx = admission_context(bound_model, bound_mode, bind_opts)
			if
				not record
				or registry[declaration.name] ~= record.definition
				or record.definition._version ~= record.version
				or not is_admitted(record.definition, bound_model, bound_mode, bind_opts, admit_ctx)
				or bound[declaration.name]
			then
				error("unregistered, changed or duplicate tool declaration: " .. tostring(declaration.name))
			end
			local ok, schema =
				pcall(compile_schema, declaration.name, declaration.parameters, nil, record.definition._external_schema)
			if not ok or schema:fingerprint() ~= record.schema:fingerprint() then
				error("changed or invalid tool schema: " .. tostring(declaration.name))
			end
			local mode = declaration_mode(record, bound_model, search, call)
			if mode == "omit" then
				goto continue_bind
			end
			local token = {}
			bindings[token] = {
				schema = record.schema,
				definition = record.definition,
				version = record.version,
				model = bound_model,
				edit_mode = bound_mode,
				step_id = bound_step_id,
				session_id = admit_ctx.session and admit_ctx.session.session_id or record.session_id,
				session_generation = admit_ctx.session and admit_ctx.session.session_epoch or record.session_generation,
			}
			bound[declaration.name] = token
			wire[#wire + 1] = {
				name = declaration.name,
				description = declaration.description,
				parameters = record.schema:value(),
				defer_loading = mode == "defer" and true or nil,
			}
			::continue_bind::
		end
		return bound, wire
	end

	function tools.touch(_, _)
		generation = generation + 1
	end

	function tools.capabilities(_, _)
		return { result_pipeline = 1 }
	end

	function tools.result_codes(_, _)
		return require("tools.result_codes").table()
	end

	local function validate_configured_tools()
		local warnings = {}
		local mcp_servers = {}
		local mcp_svc = ctx.kernel and ctx.kernel.service and ctx.kernel:service("mcp") or nil
		if mcp_svc and mcp_svc.list then
			local ok_list, listed = pcall(mcp_svc.list, mcp_svc)
			if ok_list and type(listed) == "table" and type(listed.data) == "table" then
				for _, srv in ipairs(listed.data) do
					if type(srv) == "table" and type(srv.name) == "string" and srv.name ~= "" then
						mcp_servers[srv.name] = true
					end
				end
			end
		end
		local function is_known_exact(name)
			if registry[name] ~= nil then
				return true
			end
			local srv = name:match("^mcp__([^/]+)__.+$")
			if srv and mcp_servers[srv] then
				return true
			end
			-- check two-segment wildcard server names too in case tool name contains `__`
			if name:sub(1, 5) == "mcp__" then
				for sname in pairs(mcp_servers) do
					local prefix = "mcp__" .. sname .. "__"
					if name:sub(1, #prefix) == prefix and #name > #prefix then
						return true
					end
				end
			end
			return false
		end
		local function glob_to_pat(glob)
			return "^" .. glob:gsub("[%^%$%(%)%%%.%[%]%+%-%?]", "%%%0"):gsub("%*", ".*") .. "$"
		end
		local function pattern_matches_known(pat)
			if pat == "*" then
				return true
			end
			local lua_pat = glob_to_pat(pat)
			for _, known_name in ipairs(order) do
				if known_name:match(lua_pat) then
					return true
				end
			end
			for sname in pairs(mcp_servers) do
				local probe = "mcp__" .. sname .. "__tool"
				if probe:match(lua_pat) then
					return true
				end
			end
			return false
		end
		local function closest_tool(name)
			local low = name:lower()
			for _, known_name in ipairs(order) do
				if known_name:lower() == low then
					return known_name
				end
			end
			return nil
		end
		local function check_list(entries, flag_name, allow_globs)
			if type(entries) ~= "table" then
				return
			end
			for _, raw in ipairs(entries) do
				if type(raw) == "string" and raw ~= "" then
					local has_glob = raw:find("*", 1, true) ~= nil
					local ok = (allow_globs and has_glob and pattern_matches_known(raw))
						or (not has_glob and is_known_exact(raw))
					if not ok then
						local near = not has_glob and closest_tool(raw) or nil
						local hint = near and (" — did you mean `" .. near .. "`?") or ""
						local msg = ("unknown tool `%s` in `%s`%s (cli)"):format(raw, flag_name, hint)
						warnings[#warnings + 1] = msg
						mare.log("warn", "config: " .. msg)
					end
				end
			end
		end
		check_list(mare.config.tools_enabled, "--tools", false)
		check_list(mare.config.tools_excluded, "--exclude-tools", true)
		if mare.config_set_warnings then
			mare.config_set_warnings("tools", #warnings > 0 and warnings or nil)
		end
		return warnings
	end

	return {
		tools = tools,
		registry = registry,
		command = command_eval,
		validate_configured_tools = validate_configured_tools,
		native_tool_update = native_tool_update,
		deferred_names = deferred_names,
		excluded = excluded,
		ceiling_allows = ceiling_allows,
		is_admitted = is_admitted,
		resolve_binding = function(token)
			return bindings[token]
		end,
	}
end
