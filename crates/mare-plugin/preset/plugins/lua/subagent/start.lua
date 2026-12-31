-- Starting a subagent: argument checks, type defaults, the read-only sandbox, and the
-- child's tool ceiling computed from the parent's tools.
---@param ctx mare.Ctx
---@param svc subagent.Services
return function(ctx, lib, svc, state, types, discovery, cli_type, READ_ONLY_SANDBOX_NOTE)
	local function fail_start(err)
		if type(err) == "table" and type(err.code) == "string" then
			local code, msg = err.code, tostring(err.message or err)
			if
				code == "subagent.duplicate_name"
				or code == "subagent.limit_reached"
				or code == "subagent.tree_closed"
				or code == "subagent.unknown_subagent"
				or code == "subagent.resume_rejected"
				or code == "invalid_arguments"
				or code == "stale_session"
				or code == "cancelled"
				or code == "unavailable"
			then
				lib.fail(code, msg)
			end
		end
		error(err, 0)
	end

	-- A built-in type's role (types.role) as agent-layer sections appended to `sections`: the
	-- child keeps its default prompt (cwd, environment, AGENTS.md, rules, skills, sandbox) and
	-- gets the role on top. A read-only role also blanks the default `approach` and
	-- `deliverables` sections, whose "make the change" guidance contradicts it (an empty
	-- agent-layer section shadows the global one). Names the caller already set are kept.
	-- -> the sections, or nil when the type has no built-in role
	local function role_sections(type_name, sections)
		local role = types.role(type_name)
		if not role then
			return nil
		end
		local out, taken = {}, {}
		for _, s in ipairs(type(sections) == "table" and sections or {}) do
			out[#out + 1] = s
			if type(s) == "table" and type(s.name) == "string" then
				taken[s.name] = true
			end
		end
		local read_only = types.is_read_only(type_name)
		local function add(name, order, text)
			if not taken[name] then
				out[#out + 1] = { name = name, order = order, interpolate = false, text = text }
			end
		end
		add("subagent_role", 10, read_only and (role .. " " .. READ_ONLY_SANDBOX_NOTE) or role)
		if read_only then
			add("approach", nil, "")
			add("deliverables", nil, "")
		end
		return out
	end

	local function fail_steer(err)
		mare.log("debug", ("subagent steer error: %s"):format(tostring(err)))
		local msg = lib.clean_error(err)
		if msg:find("steer queue is full", 1, true) then
			lib.fail("subagent.steer_rejected", msg)
		elseif msg:find("unknown subagent:", 1, true) then
			lib.fail("subagent.unknown_subagent", msg)
		end
		error(msg ~= "" and msg or err, 0)
	end

	---@param opts { prompt: string, type?: string, fork?: mare.SubagentFork, name?: string, run_id?: string, seq?: integer, label?: string, phase?: string, task?: string, description?: string, model?: string, effort?: string, params?: table<string, any>, system?: string, persona?: string, sections?: table[], cwd?: string, tools?: string[], skills?: string[], messages?: table[], config?: table, output_schema?: table, permission?: string, permission_ceiling?: string, approval_policy?: string, approval_policy_ceilings?: string[], approval_review_required?: boolean, required_services?: string[], no_session?: boolean, agent_label?: string, tool_discovery_sources?: string[], tool_discovery_names?: string[], tool_ceiling_denied?: string[] }
	---@param tool_context? mare.ToolContext
	local function start_impl(opts, tool_context)
		if opts.prompt:match("^%s*$") then
			lib.fail("invalid_arguments", "subagent prompt must not be empty")
		end
		if opts.name ~= nil and opts.name:match("^%s*$") then
			lib.fail("invalid_arguments", "subagent name must not be empty")
		end
		local fork = opts.fork or "none"
		if math.type(fork) == "integer" and fork < 1 then
			lib.fail("invalid_arguments", "fork must be none, all, or a positive integer")
		end
		if fork ~= "none" and opts.messages ~= nil then
			lib.fail("invalid_arguments", "messages and a non-none fork cannot be combined")
		end
		local env_svc = ctx:get("environments")
		local child_env = env_svc and env_svc.child_binding and env_svc:child_binding() or nil
		local resolved_cwd = nil
		if opts.cwd ~= nil then
			local candidate = opts.cwd --[[@as string]]
			if child_env then
				local target, rerr, rcode = env_svc:resolve()
				if not target then
					lib.fail(rcode or "unavailable", tostring(rerr or ("Could not reach " .. child_env.env_id)))
				end
				local base = (
					tool_context
					and type(tool_context.cwd) == "string"
					and tool_context.cwd ~= ""
					and tool_context.cwd
				) or child_env.cwd
				resolved_cwd = target.fs.resolve(candidate, base)
				local st, serr, skind = target.fs.stat(resolved_cwd)
				if type(skind) == "string" and skind:sub(1, 4) == "ENV_" then
					lib.fail(skind, tostring(serr or ("Could not reach " .. child_env.env_id)))
				end
				if not st or st.kind ~= "dir" then
					lib.fail(
						"invalid_arguments",
						("invalid subagent cwd on %s: directory does not exist: %s"):format(
							child_env.env_id,
							tostring(opts.cwd)
						)
					)
				end
			else
				local is_abs = candidate:sub(1, 1) == "/"
					or candidate:match("^%a:[/\\]") ~= nil
					or candidate:sub(1, 2) == "\\\\"
				if not is_abs then
					local base = (
						tool_context
						and type(tool_context.cwd) == "string"
						and tool_context.cwd ~= ""
						and tool_context.cwd
					) or mare.cwd
					if type(base) == "string" and base ~= "" then
						candidate = base:gsub("[/\\]+$", "") .. "/" .. candidate
					end
				end
				resolved_cwd = mare.fs.resolve(candidate)
				local st = resolved_cwd and mare.fs.stat(resolved_cwd) or nil
				if not st or st.kind ~= "dir" then
					lib.fail(
						"invalid_arguments",
						"invalid subagent cwd: directory does not exist: " .. tostring(opts.cwd)
					)
				end
			end
		end
		local type_name = opts.type or "general"
		discovery.ensure_discovered()
		local def = types.get(type_name)
		if not def then
			lib.fail("subagent.unknown_type", "unknown subagent type: " .. tostring(opts.type))
		end
		---@type mare.SubagentStartOptions
		local resolved = {
			prompt = opts.prompt,
			agent_type = type_name,
			name = opts.name,
			run_id = opts.run_id,
			seq = opts.seq,
			label = opts.label,
			phase = opts.phase,
			task = opts.task,
			description = opts.description,
			model = opts.model,
			effort = opts.effort,
			params = opts.params ~= nil and lib.copy_deep(opts.params) or nil,
			system = opts.system,
			persona = opts.persona,
			sections = opts.sections ~= nil and lib.copy_deep(opts.sections) or nil,
			cwd = resolved_cwd,
			tools = opts.tools ~= nil and lib.copy_deep(opts.tools) or nil,
			-- the caller's selection replaces the type's
			skills = opts.skills ~= nil and types.skill_names("subagent skills", opts.skills) or def.skills,
			messages = opts.messages ~= nil and lib.copy_deep(opts.messages) or nil,
			fork = fork,
			config = opts.config ~= nil and lib.copy_deep(opts.config) or nil,
			output_schema = opts.output_schema ~= nil and lib.copy_deep(opts.output_schema) or nil,
			permission = opts.permission,
			permission_ceiling = opts.permission_ceiling,
			approval_policy = opts.approval_policy,
			approval_policy_ceilings = opts.approval_policy_ceilings ~= nil and lib.copy_deep(
				opts.approval_policy_ceilings
			) or nil,
			approval_review_required = opts.approval_review_required,
			required_services = opts.required_services ~= nil and lib.copy_deep(opts.required_services) or nil,
			no_session = opts.no_session,
			agent_label = opts.agent_label,
			tool_discovery_sources = opts.tool_discovery_sources ~= nil and lib.copy_deep(opts.tool_discovery_sources)
				or nil,
			tool_discovery_names = opts.tool_discovery_names ~= nil and lib.copy_deep(opts.tool_discovery_names) or nil,
			tool_ceiling_denied = opts.tool_ceiling_denied ~= nil and lib.copy_deep(opts.tool_ceiling_denied) or nil,
		}
		if resolved.system == nil then
			local layered = role_sections(type_name, resolved.sections)
			if layered then
				resolved.sections = layered
			else
				resolved.system = def.system
			end
		end
		if resolved.model == nil then
			resolved.model = def.model
		end
		if resolved.effort == nil then
			resolved.effort = def.effort
		end
		if child_env then
			resolved.config = type(resolved.config) == "table" and resolved.config or {}
			resolved.config.plugins = type(resolved.config.plugins) == "table" and resolved.config.plugins or {}
			resolved.config.plugins.environments = type(resolved.config.plugins.environments) == "table"
					and resolved.config.plugins.environments
				or {}
			resolved.config.plugins.environments.bound = {
				id = child_env.env_id,
				cwd = resolved_cwd or child_env.cwd,
				generation = child_env.fingerprint,
			}
			-- Keep the child VM's local launch cwd anchored to the parent's; the remote cwd lives
			-- exclusively in `bound.cwd`.
			resolved.cwd = nil
		end
		if types.is_read_only(type_name) then
			if type(resolved.system) == "string" and resolved.system ~= "" then
				resolved.system = resolved.system .. " " .. READ_ONLY_SANDBOX_NOTE
			end
			resolved.permission = "read-only"
			resolved.permission_ceiling = "read-only"
			resolved.approval_policy = "never"
			resolved.approval_policy_ceilings = type(resolved.approval_policy_ceilings) == "table"
					and resolved.approval_policy_ceilings
				or {}
			if not table.find(resolved.approval_policy_ceilings, "never") then
				resolved.approval_policy_ceilings[#resolved.approval_policy_ceilings + 1] = "never"
			end
			resolved.config = type(resolved.config) == "table" and resolved.config or {}
			resolved.config.plugins = type(resolved.config.plugins) == "table" and resolved.config.plugins or {}
			resolved.config.plugins.permissions = type(resolved.config.plugins.permissions) == "table"
					and resolved.config.plugins.permissions
				or {}
			local perm_cfg = resolved.config.plugins.permissions
			perm_cfg.enabled = true
			perm_cfg.preset = "read-only"
		end
		local wanted, parent_names = resolved.tools, tool_context and tool_context.declared_tools
		local llm = svc.llm and ctx:get("llm") or nil
		if resolved.model ~= nil then
			if type(resolved.model) ~= "string" or resolved.model:match("^%s*$") then
				lib.fail("invalid_arguments", "subagent model must be a non-empty string")
			end
			-- `llm:resolve` knows these two for side tasks; a child needs a conversation model
			if resolved.model == "primary" or resolved.model == "auxiliary" then
				lib.fail("invalid_arguments", "`primary` and `auxiliary` name side-task models; use a model ref here")
			end
			-- the child loads its own plugins with custom `config.plugins`, and maybe another
			-- project's for a different `cwd`: leave those to `mare.subagent.start`, which
			-- compares the project roots and still rejects an unknown model in this project
			local parent_cwd = (
				tool_context
				and type(tool_context.cwd) == "string"
				and tool_context.cwd ~= ""
				and tool_context.cwd
			) or mare.cwd
			local own_plugins = (opts.config and opts.config.plugins)
				or (child_env ~= nil)
				or (resolved_cwd ~= nil and resolved_cwd ~= mare.fs.resolve(parent_cwd))
			if llm and llm.resolve and not own_plugins and not llm:resolve(resolved.model) then
				lib.fail("invalid_arguments", "unknown subagent model: " .. tostring(resolved.model))
			end
		end
		local tc_model = tool_context and (tool_context --[[@as table]]).model
		local parent_model = (
			type(tc_model) == "table"
			and type(tc_model.ref) == "string"
			and llm
			and llm:resolve(tc_model.ref)
		)
			or (llm and llm:current())
			or nil
		if parent_names == nil then
			if not llm then
				lib.fail("unavailable", "llm service is required to resolve the parent tool ceiling")
			end
			---@type mare.Model|nil
			local model = parent_model or llm:current()
			if not model then
				lib.fail("unavailable", "no active model available to resolve the parent tool ceiling")
			end
			local request = llm:constrain_request({
				model = model,
				messages = {},
				tools = ctx.tools:definitions(model),
				purpose = "agent",
				session_id = svc.session and svc.session:info().session_id or nil,
			})
			parent_names = {}
			for _, tool in ipairs(request.tools or {}) do
				parent_names[#parent_names + 1] = tool.name
			end
		end
		-- On non-native models, deferred tools are invoked via `call_tool` instead of
		-- appearing in `request.tools`. When the parent retains `call_tool`, include its
		-- available deferred tools in the candidate pool so `def.tools` / `wanted` /
		-- `disallowed_tools` can grant or deny specific deferred tools to the child.
		if table.find(parent_names, "call_tool") then
			local expanded, seen = {}, {}
			for _, n in ipairs(parent_names) do
				expanded[#expanded + 1] = n
				seen[n] = true
			end
			for _, td in ipairs(ctx.tools:list()) do
				local td_name = td.name
				if
					td.exposure == "deferred"
					and type(td_name) == "string"
					and not seen[td_name]
					and not ctx.tools:is_disabled(td_name)
				then
					seen[td_name] = true
					expanded[#expanded + 1] = td_name
				end
			end
			parent_names = expanded
		end
		local parent_type, cli_reason = cli_type()
		if cli_reason then
			lib.fail(state.cli_error and "invalid_arguments" or "subagent.unknown_type", cli_reason)
		end
		local denied = {}
		---@type string[]
		local denied_list = mare.json.array()
		---@type string[]
		local allow = mare.json.array()
		local cli_tools = type(mare.config.tools_enabled) == "table" and mare.config.tools_enabled or nil
		for _, name in ipairs(def.disallowed_tools or {}) do
			if not denied[name] then
				denied[name] = true
				denied_list[#denied_list + 1] = name
			end
		end
		for _, name in ipairs((parent_type and parent_type.disallowed_tools) or {}) do
			if not denied[name] then
				denied[name] = true
				denied_list[#denied_list + 1] = name
			end
		end
		for _, name in ipairs(parent_names) do
			if
				not denied[name]
				and (not parent_type or parent_type.tools == nil or table.find(parent_type.tools, name))
				and (def.tools == nil or table.find(def.tools, name))
				and (wanted == nil or table.find(wanted, name))
				and (cli_tools == nil or table.find(cli_tools, name))
			then
				allow[#allow + 1] = name
			end
		end
		local allow_set = {}
		for _, name in ipairs(allow) do
			allow_set[name] = true
		end
		local candidates = wanted or def.tools or (parent_type and parent_type.tools) or cli_tools
		local parent_is_native = parent_model ~= nil and parent_model.tool_update == "addition_only"
		local needs_call_proxy = false
		-- `tool_search` can discover cold MCP names that are not in the registry yet. An
		-- explicit child allowlist may grant those exact names, but it must not turn the
		-- source scope into permission for every tool from that source.
		if table.find(allow, "tool_search") and ctx.tools.discovery_sources then
			local sources = ctx.tools:discovery_sources()
			if type(sources) == "table" and #sources > 0 then
				resolved.tool_discovery_sources = sources
				if candidates then
					---@type string[]
					local discovery_names = mare.json.array()
					local discovery_seen = {}
					for _, name in ipairs(candidates) do
						local registered = type(name) == "string" and ctx.tools:get(name) or nil
						if
							type(name) == "string"
							and name:match("^mcp__")
							and not discovery_seen[name]
							and not denied[name]
							and not ctx.tools:is_disabled(name)
							and (wanted == nil or table.find(wanted, name))
							and (cli_tools == nil or table.find(cli_tools, name))
							and (def.tools == nil or table.find(def.tools, name))
							and (not parent_type or parent_type.tools == nil or table.find(parent_type.tools, name))
							and (not registered or (registered.exposure == "deferred" and allow_set[name] == true))
						then
							discovery_seen[name] = true
							discovery_names[#discovery_names + 1] = name
							if not registered then
								needs_call_proxy = true
								if not allow_set[name] then
									allow[#allow + 1] = name
									allow_set[name] = true
								end
							end
						end
					end
					resolved.tool_discovery_names = discovery_names
				else
					-- Default source-scoped discovery (such as `general` without an explicit whitelist)
					-- also needs the proxy adapter when a native parent delegates to a non-native child.
					needs_call_proxy = true
				end
				for _, td in ipairs(ctx.tools:list()) do
					local td_name = td.name
					if
						td.exposure == "deferred"
						and type(td_name) == "string"
						and not allow_set[td_name]
						and not denied[td_name]
					then
						denied[td_name] = true
						denied_list[#denied_list + 1] = td_name
					end
				end
			end
		end
		-- `call_tool` is only the non-native child's invocation adapter (`call_tool.enabled(model)`
		-- suppresses it on native child requests). A native parent cannot see `call_tool` in its
		-- own declarations, so grant the adapter separately when discovery authority requires it.
		local tool_allowed = mare.subagent.tool_allowed
		if
			parent_is_native
			and needs_call_proxy
			and not denied.call_tool
			and not ctx.tools:is_disabled("call_tool")
			and (cli_tools == nil or table.find(cli_tools, "call_tool"))
			and (not tool_allowed or tool_allowed("call_tool"))
			and ctx.tools:get("call_tool") ~= nil
			and not allow_set.call_tool
		then
			allow[#allow + 1] = "call_tool"
			allow_set.call_tool = true
		end
		local has_explicit_selection = candidates ~= nil
		---@type string[]
		local explicit_declarations = mare.json.array()
		if has_explicit_selection then
			for _, name in ipairs(allow) do
				local td = ctx.tools:get(name)
				if td and td.exposure == "deferred" then
					explicit_declarations[#explicit_declarations + 1] = name
				end
			end
		end
		resolved.tools = allow
		resolved.tool_explicit_declarations = explicit_declarations
		if #denied_list > 0 then
			resolved.tool_ceiling_denied = denied_list
		end
		local execution = mare.exec.current()
		local cancel = tool_context and tool_context.cancel or (execution and execution.cancel)
		local run_cancel = tool_context and (tool_context --[[@as table]]).run_cancel
		if (cancel and cancel:is_cancelled()) or (run_cancel and run_cancel:is_cancelled()) then
			lib.fail("cancelled", "subagent preparation was cancelled")
		end
		local ok, handle_or_err = pcall(mare.subagent.start, resolved)
		if not ok then
			fail_start(handle_or_err)
		end
		return handle_or_err
	end

	return {
		fail_start = fail_start,
		fail_steer = fail_steer,
		role_sections = role_sections,
		start_impl = start_impl,
	}
end
