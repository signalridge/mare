-- llm.models: provider registry, model lookup and aliases, current model and effort;
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx = D.ctx
	local providers, models, overrides, state, lib, llm = D.providers, D.models, D.overrides, D.state, D.lib, D.llm
	local EFFORT_INDEX = D.EFFORT_INDEX
	local params = D.params
	local apply_overrides, read_catalog, add_listed =
		D.catalog.apply_overrides, D.catalog.read_catalog, D.catalog.add_listed
	local validate = require("llm.validate")

	function llm.provider_from_config(_, _, id, pc, opts)
		return validate.provider_from_config(id, pc, opts)
	end

	local function sanitize_wire_request(self_llm, caller, req)
		local out = {
			messages = {},
		}
		if type(req.model) == "table" then
			local desc = self_llm:capabilities(caller, req.model)
			if type(desc) == "table" then
				out.model = desc
			end
		end
		for _, k in ipairs({
			"system",
			"messages",
			"tools",
			"tool_choice",
			"max_tokens",
			"effort",
			"output_schema",
			"params",
			"cache",
			"cache_retention",
			"session_id",
			"request_id",
			"no_fallback",
			"purpose",
			"subagent",
			"attempt",
			"header_timeout_ms",
			"idle_timeout_ms",
			"sse_max_event_bytes",
			"sse_max_line_bytes",
			"fresh_connection",
			"web_search",
			"web_search_config",
		}) do
			local v = req[k]
			if v ~= nil and type(v) ~= "function" and type(v) ~= "userdata" and type(v) ~= "thread" then
				out[k] = v
			end
		end
		return out
	end

	local provider_stacks = {}

	local function clear_provider_models(pname)
		D.catalog.clear_provider(pname)
		for ref, m in pairs(models) do
			if m.provider == pname then
				models[ref] = nil
			end
		end
	end

	local function populate_provider(pname, entry)
		providers[pname] = entry
		for _, m in ipairs(entry.models or {}) do
			m.provider = pname
			m.ref = pname .. "/" .. m.id
			D.catalog.register_static(m.ref, m)
			models[m.ref] = apply_overrides(m)
		end
		-- user-defined models for this provider: [models."provider/id"]
		for ref, o in pairs(overrides) do
			local prov, id = string.match(ref, "^([^/]+)/(.+)$")
			if prov == pname and not models[ref] then
				local m = {
					id = id,
					name = o.name or id,
					provider = prov,
					ref = ref,
					context_window = 128000,
					max_output = 16384,
					max_output_default = true,
				}
				models[ref] = apply_overrides(m)
			end
		end
		if entry.catalog or entry.list_models then
			local c = read_catalog(pname, D.catalog.catalog_scope(entry))
			add_listed(entry, c and c.models)
		end
	end

	function llm.register_provider(self, caller, p)
		local is_rpc = lib.rpc_caller_id(caller) ~= nil
		local caller_plugin = not is_rpc and validate.plugin_caller(caller, ctx, lib.caller_name(caller)) or nil
		local ok, err_key, reason, unknown = validate.provider(p, providers)
		if not ok then
			if is_rpc then
				lib.fail("invalid_arguments", reason)
			end
			validate.report_problem(caller_plugin, err_key, reason)
			mare.log("warn", reason)
			return nil, reason
		end
		local pname = p.provider
		if caller_plugin then
			validate.clear_problem(caller_plugin, "provider:" .. pname)
			for _, field in ipairs(unknown or {}) do
				validate.report_problem(
					caller_plugin,
					"provider-field:" .. pname .. ":" .. field,
					("provider %q: unknown field `%s`"):format(pname, field)
				)
			end
			if not validate.is_declared_provider(caller_plugin, pname) then
				validate.report_problem(
					caller_plugin,
					"undeclared-provider:" .. pname,
					("provider %q registered by plugin `%s` is not declared in `providers = { ... }`"):format(
						pname,
						caller_plugin
					)
				)
			else
				validate.clear_problem(caller_plugin, "undeclared-provider:" .. pname)
			end
		end
		local entry = table.copy(p)
		entry.name = pname
		if type(p.models) == "table" then
			local normalized_models = {}
			for i, src_m in ipairs(p.models) do
				local nm = table.copy(src_m)
				nm.id = nm.model_id
				normalized_models[i] = nm
			end
			entry.models = normalized_models
		end
		if is_rpc then
			entry.is_configured = function()
				return true
			end
			if type(entry.stream) == "function" then
				---@type fun(req: table, sink: fun(ev: mare.StreamEvent), cancel?: mare.Token): table
				local remote_stream = entry.stream
				entry.stream = function(req, sink)
					local wire_req = sanitize_wire_request(self, caller, req)
					local msg = remote_stream(wire_req, sink, req.cancel)
					if type(msg) ~= "table" then
						error("remote provider stream did not return an assistant message", 0)
					end
					msg = table.copy(msg)
					msg.role = msg.role or "assistant"
					msg.content = type(msg.content) == "table" and msg.content or {}
					msg.provider = msg.provider or pname
					msg.model = msg.model or (req.model and req.model.id) or nil
					return msg
				end
			end
		end
		local stack = provider_stacks[pname]
		if not stack then
			stack = {}
			provider_stacks[pname] = stack
		end
		if #stack == 0 and providers[pname] ~= nil then
			stack[1] = providers[pname]
		end
		table.insert(stack, entry)
		if providers[pname] ~= nil then
			clear_provider_models(pname)
		end
		populate_provider(pname, entry)
		local removed = false
		local function remove()
			if removed then
				return false
			end
			removed = true
			local st = provider_stacks[pname]
			if not st then
				if providers[pname] ~= entry then
					return false
				end
				providers[pname] = nil
				clear_provider_models(pname)
				ctx.bus:emit("llm/providers-changed")
				return true
			end
			local idx
			for i = #st, 1, -1 do
				if st[i] == entry then
					idx = i
					break
				end
			end
			if not idx then
				return false
			end
			local was_top = (idx == #st)
			table.remove(st, idx)
			if not was_top then
				return true
			end
			clear_provider_models(pname)
			local prev = st[#st]
			if prev then
				populate_provider(pname, prev)
			else
				provider_stacks[pname] = nil
				providers[pname] = nil
			end
			ctx.bus:emit("llm/providers-changed")
			return true
		end
		if caller and caller.effect then
			caller:effect(function()
				return remove
			end, "llm provider " .. pname)
		end
		ctx.bus:emit("llm/providers-changed")
		return remove
	end

	--- why provider `name` is missing when its plugin failed or is disabled (SPEC §3.3), else nil
	local function provider_failure(name)
		if providers[name] then
			return nil
		end
		local pf = require("llm.provider_failure")
		local failed = mare.plugins and #mare.plugins.failures() > 0 and pf(name)
		return failed or pf.disabled(name)
	end

	function llm.provider(_, _, name)
		return providers[name]
	end
	-- the registered providers themselves (their functions included), for this plugin's own code
	local function all_providers()
		local out = {}
		for _, p in pairs(providers) do
			out[#out + 1] = p
		end
		table.sort(out, function(a, b)
			return a.name < b.name
		end)
		return out
	end
	D.all_providers = all_providers

	--- providers() -> a data projection of each provider (name, label, whether it can log in,
	--- whether it is configured), never the provider's functions: callers acting for a peer may
	--- read this, and a provider's stream/login functions must not leave the llm service
	function llm.providers(_, _)
		local out = {}
		for _, p in ipairs(all_providers()) do
			local configured = true
			if p.is_configured then
				local ok, result = pcall(p.is_configured)
				configured = ok and result == true
			end
			out[#out + 1] = {
				name = p.name,
				label = p.label,
				login = p.login ~= nil,
				login_label = p.login_label,
				default_model = p.default_model,
				no_key = p.no_key == true,
				configured = configured,
			}
		end
		return out
	end

	function llm.models(_, _)
		local out = {}
		for _, m in pairs(models) do
			if not m.hidden then
				out[#out + 1] = m
			end
		end
		table.sort(out, function(a, b)
			return a.ref < b.ref
		end)
		return out
	end

	--- model aliases (SPEC §3.3.2): `mare.model{ alias = "fast", ... }` first, then each
	--- registered provider's declared `aliases` table (`string` target or `{ family = "..." }`)
	local function version_key(id)
		local out = {}
		for n in id:gmatch("%d+") do
			-- a date suffix (20250514) is not a version number
			if #n < 8 then
				out[#out + 1] = tonumber(n)
			end
		end
		return out
	end
	local function newer_version(a, b)
		local x, y = version_key(a), version_key(b)
		for i = 1, math.max(#x, #y) do
			if (x[i] or -1) ~= (y[i] or -1) then
				return (x[i] or -1) > (y[i] or -1)
			end
		end
		return a < b
	end
	function llm.alias_target(_, _, name)
		local user = (mare.config.model_aliases or {})[name]
		if type(user) == "string" then
			return user
		end
		for _, p in ipairs(all_providers()) do
			local spec = type(p.aliases) == "table" and p.aliases[name]
			if type(spec) == "string" then
				local prefixed = p.name .. "/" .. spec
				if models[prefixed] then
					return prefixed
				end
				if models[spec] then
					return spec
				end
			elseif type(spec) == "table" and type(spec.family) == "string" and spec.family ~= "" then
				local fam = spec.family:gsub("[%^%$%(%)%%%.%[%]%+%-]", "%%%0")
				local best
				for _, m in pairs(models) do
					if
						m.provider == p.name
						and not m.hidden
						and m.id:find("%f[%w]" .. fam .. "%f[%W]")
						and (not best or newer_version(m.id, best.id))
					then
						best = m
					end
				end
				if best then
					return best.ref
				end
			end
		end
		return nil
	end
	--- Default field declared for `model` via its provider's `model_defaults` globs (longest
	--- pattern wins), or nil when none matches or the field is absent.
	function llm.model_default(_, _, model, field)
		if type(model) ~= "table" or type(field) ~= "string" then
			return nil
		end
		local p = model.provider and providers[model.provider]
		if not p or type(p.model_defaults) ~= "table" then
			return nil
		end
		local matches = D.matching_model_globs(p.model_defaults, model, true)
		for i = #matches, 1, -1 do
			local v = type(matches[i].value) == "table" and matches[i].value[field]
			if v ~= nil then
				return v
			end
		end
		return nil
	end
	function llm.resolve(_, caller, ref)
		if not ref or ref == "" then
			return nil
		end
		if models[ref] then
			return models[ref]
		end
		local target = llm.alias_target(llm, caller, ref)
		if target and target ~= ref then
			return llm.resolve(llm, caller, target)
		end
		local prov, id = string.match(ref, "^([^/]+)/(.+)$")
		-- a model whose provider plugin failed at startup or is disabled stays selectable
		-- (config, /model, a resumed session) instead of silently falling back to another
		-- provider; requests with it are refused by the request/ready vote below (SPEC §3.3) —
		-- also before a bare id of another provider matches (openrouter lists
		-- `anthropic/claude-…`)
		local why = prov and provider_failure(prov)
		if why then
			return apply_overrides({
				id = id,
				name = id,
				provider = prov,
				ref = ref,
				context_window = 128000,
				max_output = 16384,
				unavailable = why,
			})
		end
		-- bare id: first match across providers
		for _, m in pairs(models) do
			if m.id == ref then
				return m
			end
		end
		if prov and providers[prov] then
			local p = providers[prov]
			local m = {
				id = id,
				name = id,
				provider = prov,
				ref = ref,
				context_window = p.default_context or 128000,
				max_output = p.default_max_output or 16384,
				max_output_default = true,
				reasoning = p.default_reasoning,
			}
			return apply_overrides(m)
		end
		return nil
	end

	function llm.current(self, caller)
		local m = self:resolve(caller, state.model)
		if not m then
			-- fall back to the first provider that reports being configured
			for _, p in ipairs(all_providers()) do
				if p.default_model and (not p.is_configured or p.is_configured()) then
					m = self:resolve(caller, p.name .. "/" .. p.default_model)
					if m and not m.unavailable and (not p.unavailable_for or not p.unavailable_for(m)) then
						break
					end
					m = nil
				end
			end
		end
		return m
	end
	local function clone_state(value)
		if type(value) ~= "table" then
			return value
		end
		local out = {}
		for k, v in pairs(value) do
			out[clone_state(k)] = clone_state(v)
		end
		return out
	end
	-- Session restoration compares this exact mutable projection before and after a setter. If a
	-- setter emits a failing listener after changing state, the caller must poison the committed
	-- session; a pre-mutation error can safely fall back to the default.
	function llm.restore_snapshot()
		return {
			model = state.model,
			default_model = state.default_model,
			recent = clone_state(state.recent),
			params = clone_state(state.params),
		}
	end
	local function apply_pinned(ref, model)
		local pinned = (mare.config.model_alias_params or {})[ref]
		if type(pinned) == "table" then
			for k, v in pairs(pinned) do
				state.params[model.ref] = state.params[model.ref] or {}
				state.params[model.ref][k] = v
			end
		end
	end

	local function resolve_target_model(self, caller, model)
		if model == nil then
			return self:current(caller)
		end
		if type(model) == "string" then
			return self:resolve(caller, model)
		end
		if type(model) == "table" and type(model.ref) == "string" then
			return model
		end
		return nil
	end

	--- params_only: the model stays and only its effort / effort scope changed — listeners
	--- record it, but it is not a model switch (no pruning, re-measuring or switch notes)
	local function emit_model_changed(self, caller, m, opts, scoped_only, params_only)
		local emit = opts and opts.checked and ctx.bus.emit_checked or ctx.bus.emit
		emit(ctx.bus, "llm/model-changed", {
			model = m,
			effort = self:effort(caller),
			global_effort = self:global_effort(caller, m),
			scope = state.active_scope,
			scoped_only = scoped_only or false,
			params_only = params_only or nil,
		})
	end

	local function resolve_save(opts, field, label)
		if opts and opts[field] ~= nil then
			local v = opts[field]
			if v ~= "session" and v ~= "global" then
				lib.fail("invalid_arguments", label .. " must be 'session' or 'global'")
			end
			local save = v == "global"
			if opts.save ~= nil and opts.save ~= save then
				lib.fail("invalid_arguments", "conflicting " .. label .. " and save options")
			end
			return save
		end
		return not (opts and opts.save == false)
	end

	--- select_model(ref, opts?) -> model: provider plumbing (spi) behind set_model; also takes
	--- `restoring` / `checked` for history restoration. opts.save = false (or target = "session"):
	--- this session only (restored on resume), the default in state.json stays as it is
	function llm.select_model(self, caller, ref, opts)
		local save = resolve_save(opts, "target", "model target")
		local failure = mare.task.session_error()
		if failure then
			error(failure, 0)
		end
		local m = self:resolve(caller, ref)
		if not m then
			lib.fail("llm.unknown_model", "unknown model: " .. tostring(ref))
		end
		local commit
		local pinned = (mare.config.model_alias_params or {})[ref]
		-- a listener refuses the switch with ev.refuse(message) (compaction's budget check): the
		-- caller gets llm.model_unavailable with that message. Any other listener error is
		-- unexpected and reaches outside callers as `internal`.
		local refusal
		local admitted, failure = pcall(ctx.bus.emit_checked, ctx.bus, "llm/model-changing", {
			previous = self:current(caller),
			model = m,
			effort = self:clamp_effort(caller, m, pinned and pinned.effort),
			restoring = opts and opts.restoring,
			source_unknown = opts and opts.source_unknown and true or nil,
			-- One owner may prepare a context replacement. All listeners must admit
			-- the switch before its single durable commit can publish the model.
			stage = function(fn)
				assert(type(fn) == "function", "staged commit must be a function")
				assert(not commit, "a model change already has a staged commit")
				commit = fn
			end,
			refuse = function(message)
				refusal = tostring(message)
				error(refusal, 0)
			end,
		})
		if not admitted then
			if refusal then
				lib.fail("llm.model_unavailable", refusal)
			end
			error(failure, 0)
		end
		if commit then
			commit(function()
				state.model = m.ref
			end)
		else
			state.model = m.ref
		end
		-- an alias with pinned parameters (`mare.model{ alias =, params = { effort = "deep" } }`)
		-- sets them for this session
		apply_pinned(ref, m)
		if save then
			state.default_model = m.ref
			lib.save_state(ctx, "model", m.ref, true)
			-- most recent first, at most 8 (the model-cycle key's list without favorites)
			local recent = { m.ref }
			for _, r in ipairs(state.recent) do
				if r ~= m.ref and #recent < 8 then
					recent[#recent + 1] = r
				end
			end
			state.recent = recent
			lib.save_state(ctx, "recent_models", recent, true)
		end
		local checked_restore = opts and opts.restoring and opts.checked
		emit_model_changed(self, caller, m, { checked = checked_restore }, false)
		-- Public consumers get only the JSON model identity. Local listeners needing the executable
		-- model data use the process-only `llm/model-changed` event above. A checked emission goes
		-- through the host's one entry (ctx.bus, ck2-interface §14.12).
		local identity = { ref = m.ref, provider = m.provider, id = m.id }
		if checked_restore then
			ctx.bus:emit_checked("model/changed", identity)
		else
			ctx.bus:emit("model/changed", identity)
		end
		return m
	end

	--- set_model(ref, opts?) -> the detached descriptor of the selected model. The descriptor is
	--- built before anything changes, so a failure leaves the selection as it was.
	function llm.set_model(self, caller, ref, opts)
		local m = self:resolve(caller, ref)
		if not m then
			lib.fail("llm.unknown_model", "unknown model: " .. tostring(ref))
		end
		local descriptor, err = self:capabilities(caller, m)
		if not descriptor then
			lib.fail("llm.model_unavailable", tostring(err))
		end
		-- the result is encoded and checked against the contract before anything changes
		mare.contracts.validate("llm", "set_model", descriptor)
		self:select_model(caller, ref, opts and { target = opts.target, save = opts.save })
		return descriptor
	end

	--- recent() -> refs of recently chosen models, most recent first
	function llm.recent(_, _)
		return { table.unpack(state.recent) }
	end

	--- clamp_effort(model, effort?) -> the effort `model` runs at (nil: it has no effort
	--- parameter). The model-parameters engine (llm/params): a model's explicit mapping
	--- (effort_map: DeepSeek V4 reads xhigh as max) wins over the nearest-level rule, lower on a
	--- tie; without `effort`, the value chosen by layer (session, config, the model's default)
	function llm.clamp_effort(_, _, model, effort)
		if not model then
			return nil
		end
		local d = params.defs(model).effort
		if not d then
			return nil
		end
		if effort == nil then
			return params.select(model, { only = { effort = true } }).params.effort
		end
		return params.clamp(d, effort)
	end

	--- effort_options(model?) -> every effort value defined for the model (the built-in levels
	--- plus options a rule adds), lowest first; nil when it has no effort parameter
	function llm.effort_options(self, caller, model)
		model = model or self:current(caller)
		local d = model and params.defs(model).effort
		if not d then
			return nil
		end
		local out = {}
		for _, o in ipairs(d.options) do
			out[#out + 1] = o.value
		end
		return out
	end

	function llm.effort(self, caller)
		return self:clamp_effort(caller, self:current(caller))
	end
	--- The unscoped/global effort for `model` (default: current), ignoring `active_scope`.
	function llm.global_effort(self, caller, model)
		local m = resolve_target_model(self, caller, model)
		if not m then
			return nil
		end
		return params.select(m, { only = { effort = true }, ignore_scope = true }).params.effort
	end
	--- The selected model's effort before clamping; nil when it has no effort parameter.
	function llm.raw_effort(self, caller)
		local m = self:current(caller)
		return m and params.select(m, { only = { effort = true } }).wanted.effort or nil
	end
	-- Drop only the transient choice; remembered/configured defaults stay intact.
	function llm.reset_session_effort(self, caller)
		local m = self:current(caller)
		if m and state.params[m.ref] then
			state.params[m.ref].effort = nil
		end
		state.scoped_params = {}
		state.scoped_cleared = {}
	end
	--- the provider can't serve without credentials it lacks — the readiness rule
	--- (llm/readiness.lua missing_credentials): a provider that needs none (faux without a
	--- script, a local server) counts as configured for the model the user configured
	local function lacks_credentials(p, name)
		local pcfg = (mare.config.providers or {})[name] or {}
		return require("llm.readiness").missing_credentials(p, pcfg, function()
			return ""
		end) ~= nil
	end

	function llm.reset_session_model(self, caller)
		local previous = self:current(caller)
		if previous and state.params[previous.ref] then
			state.params[previous.ref].effort = nil
		end
		state.scoped_params = {}
		state.scoped_cleared = {}
		state.model = state.default_model
		local m = self:current(caller)
		local p = m and providers[m.provider]
		if
			not m
			or m.unavailable
			or not p
			or lacks_credentials(p, m.provider)
			or (p.unavailable_for and p.unavailable_for(m))
		then
			state.model = nil
			m = nil
			for _, candidate in ipairs(all_providers()) do
				if candidate.default_model and (not candidate.is_configured or candidate.is_configured()) then
					local model = self:resolve(caller, candidate.name .. "/" .. candidate.default_model)
					if
						model
						and not model.unavailable
						and (not candidate.unavailable_for or not candidate.unavailable_for(model))
					then
						m, p, state.model = model, candidate, model.ref
						break
					end
				end
			end
		end
		if
			not m
			or m.unavailable
			or not p
			or lacks_credentials(p, m.provider)
			or (p.unavailable_for and p.unavailable_for(m))
		then
			return nil
		end
		local ref = state.default_model and self:resolve(caller, state.default_model) == m and state.default_model
			or m.ref
		state.model = m.ref
		if state.params[m.ref] then
			state.params[m.ref].effort = nil
		end
		apply_pinned(ref, m)
		emit_model_changed(self, caller, m, { checked = true }, false)
		-- Session restoration uses checked emission because this follows mutation in a committed
		-- switch. A failing listener keeps the host's poison barrier intact.
		ctx.bus:emit_checked("model/changed", { ref = m.ref, provider = m.provider, id = m.id })
		return m
	end
	--- select_effort(effort, opts?): provider plumbing (spi) behind set_effort; also takes
	--- `checked` for history restoration
	function llm.select_effort(self, caller, e, opts)
		local save = resolve_save(opts, "target", "effort target")
		local m = self:current(caller)
		if not m then
			lib.fail("llm.no_effort", "no model selected")
		end
		local d = params.defs(m).effort
		if not d then
			lib.fail("llm.no_effort", m.ref .. " has no effort parameter")
		end
		local valid = EFFORT_INDEX[e] or params.known_option("effort", e) or d.index[e] ~= nil
		if not valid then
			lib.fail("llm.unknown_effort", "unknown effort: " .. tostring(e))
		end
		local scope = opts and opts.scope_name
		if scope ~= nil then
			if type(scope) ~= "string" or scope == "" then
				lib.fail("invalid_arguments", "effort scope must be a non-empty string")
			end
			state.scoped_params[scope] = state.scoped_params[scope] or {}
			state.scoped_params[scope][m.ref] = state.scoped_params[scope][m.ref] or {}
			state.scoped_params[scope][m.ref].effort = e
			if state.scoped_cleared and state.scoped_cleared[scope] then
				state.scoped_cleared[scope][m.ref] = nil
			end
			if save then
				D.remember_scoped_param(scope, m.ref, "effort", e)
			end
		end
		local updates_global = scope == nil or (opts and opts.also_global)
		if updates_global then
			state.params[m.ref] = state.params[m.ref] or {}
			state.params[m.ref].effort = e
			if save then
				self:remember_param(caller, m.ref, "effort", e)
			end
		end
		emit_model_changed(self, caller, m, opts, not updates_global, true)
	end

	--- set_effort(effort, opts?): the public setter (RPC `llm.set_effort`)
	function llm.set_effort(self, caller, e, opts)
		self:select_effort(caller, e, opts and {
			target = opts.target,
			scope_name = opts.scope_name,
			also_global = opts.also_global,
			save = opts.save,
		})
	end

	function llm.scoped_effort(self, caller, scope, model)
		if type(scope) ~= "string" or scope == "" then
			return nil
		end
		local m = resolve_target_model(self, caller, model)
		if not m then
			return nil
		end
		if state.scoped_cleared and state.scoped_cleared[scope] and state.scoped_cleared[scope][m.ref] then
			return nil
		end
		local sess = state.scoped_params[scope] and state.scoped_params[scope][m.ref]
		local mem = state.scoped_remembered and state.scoped_remembered[scope] and state.scoped_remembered[scope][m.ref]
		local raw = (sess and sess.effort) or (mem and mem.effort)
		if raw == nil then
			return nil
		end
		return self:clamp_effort(caller, m, raw)
	end

	function llm.clear_scope(self, caller, scope, model, opts)
		if type(scope) ~= "string" or scope == "" then
			return
		end
		local m = resolve_target_model(self, caller, model)
		if m then
			if state.scoped_params[scope] and state.scoped_params[scope][m.ref] then
				state.scoped_params[scope][m.ref].effort = nil
			end
			if opts and opts.save == false then
				state.scoped_cleared = state.scoped_cleared or {}
				state.scoped_cleared[scope] = state.scoped_cleared[scope] or {}
				state.scoped_cleared[scope][m.ref] = true
			else
				if state.scoped_cleared and state.scoped_cleared[scope] then
					state.scoped_cleared[scope][m.ref] = nil
				end
				D.remember_scoped_param(scope, m.ref, "effort", nil)
			end
		end
		if state.active_scope == scope then
			state.active_scope = nil
			if m then
				emit_model_changed(self, caller, m, opts, true, true)
			end
		end
	end

	function llm.set_active_scope(self, caller, scope, opts)
		if scope ~= nil and (type(scope) ~= "string" or scope == "") then
			error("active scope must be nil or a non-empty string")
		end
		state.active_scope = scope
		local m = self:current(caller)
		if m then
			emit_model_changed(self, caller, m, opts, true, true)
		end
	end

	function llm.active_scope(_, _)
		return state.active_scope
	end

	local function copy_cost(cost)
		if type(cost) ~= "table" then
			return nil
		end
		local out = {}
		for _, k in ipairs({ "input", "output", "cache_read", "cache_write" }) do
			-- finite numbers only: a JSON result cannot carry inf or NaN
			local v = cost[k]
			if type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge then
				out[k] = v
			end
		end
		return next(out) and out or nil
	end

	local function detach_param_options(options)
		local out = {}
		for _, o in ipairs(options or {}) do
			local item = { value = o.value }
			if type(o.name) == "string" then
				item.name = o.name
			end
			if type(o.tooltip) == "string" then
				item.tooltip = o.tooltip
			end
			if type(o.cost) == "number" then
				item.cost = o.cost
			elseif type(o.cost) == "table" then
				item.cost = copy_cost(o.cost)
			end
			out[#out + 1] = item
		end
		return mare.json.array(out)
	end

	local function text(v)
		return type(v) == "string" and v or nil
	end
	local function flag(v)
		if type(v) == "boolean" then
			return v -- false is a value too (cycleable = false), not "unset"
		end
		return nil
	end
	local function whole(v)
		return math.type(v) == "integer" and v or nil
	end
	local function strings(list)
		local out = {}
		for _, v in ipairs(list) do
			if type(v) == "string" then
				out[#out + 1] = v
			end
		end
		return out
	end

	--- capabilities(ref?) -> detached JSON-safe model and parameter capability descriptor
	function llm.capabilities(self, caller, ref)
		local m
		if ref == nil then
			m = self:current(caller)
			if not m then
				return nil, "no model selected"
			end
		elseif type(ref) == "string" then
			m = self:resolve(caller, ref)
			if not m then
				return nil, "unknown model: " .. ref
			end
		elseif type(ref) == "table" and type(ref.ref) == "string" then
			m = self:resolve(caller, ref.ref) or ref
		else
			return nil, "model reference must be a string"
		end

		local route, _, wire_route, route_err = self:route_of(caller, m)
		local p = providers[m.provider]
		local unavailable_reason
		if type(m.unavailable) == "string" then
			unavailable_reason = m.unavailable
		elseif m.unavailable then
			unavailable_reason = "model is unavailable"
		elseif not p then
			unavailable_reason = provider_failure(m.provider)
				or ("provider " .. tostring(m.provider) .. " is not available")
		elseif p.unavailable_for then
			unavailable_reason = p.unavailable_for(m)
		end
		if not unavailable_reason and route_err then
			unavailable_reason = route_err
		end

		local ready, ready_reason = self:ready(caller, m)
		local effort_def = params.defs(m).effort
		local efforts = (effort_def and effort_def.list) or self:effort_options(caller, m) or {}
		local default_effort = effort_def and self:clamp_effort(caller, m, effort_def.default) or nil
		local parameters = {}
		for _, d in ipairs(self:param_list(caller, m)) do
			local values = {}
			for _, v in ipairs(d.list or {}) do
				values[#values + 1] = v
			end
			parameters[#parameters + 1] = {
				parameter_id = tostring(d.id),
				name = text(d.name),
				type = text(d.type),
				default = d.default,
				tooltip = text(d.tooltip),
				cycleable = flag(d.cycleable),
				statusline = d.statusline,
				visible = d.visible,
				values = mare.json.array(values),
				options = detach_param_options(d.options),
			}
		end

		-- The public descriptor (contract `llm` model): provider data enters only with the
		-- declared type, so a result built here always matches the contract.
		return {
			ref = tostring(m.ref),
			model_id = tostring(m.id),
			provider = tostring(m.provider),
			name = text(m.name),
			context_window = whole(m.context_window),
			max_output = whole(m.max_output),
			reasoning = m.reasoning == true,
			defer_loading = m.defer_loading == true,
			images = lib.model_images(m) ~= false,
			edit_tool = (m.edit_tool == "apply_patch" or m.edit_tool == "replace") and m.edit_tool or nil,
			cost = copy_cost(m.cost),
			route = text(route),
			wire_route = text(wire_route),
			route_error = text(route_err),
			available = unavailable_reason == nil,
			unavailable_reason = text(unavailable_reason),
			ready = ready == true,
			ready_reason = text(ready_reason),
			efforts = mare.json.array(strings(efforts)),
			default_effort = text(default_effort),
			parameters = mare.json.array(parameters),
		}
	end

	--- list_models() -> {data = descriptors}: every visible model, sorted by ref
	function llm.list_models(self, caller)
		local data = {}
		for _, m in ipairs(self:models(caller)) do
			data[#data + 1] = self:capabilities(caller, m)
		end
		return { data = mare.json.array(data) }
	end

	--- get_model(ref?) -> the descriptor of the session's current model, or of the model `ref`
	--- resolves to (hidden and unlisted ones included); the selection never changes
	function llm.get_model(self, caller, ref)
		local descriptor, err = self:capabilities(caller, ref)
		if not descriptor then
			if type(err) == "string" and err:match("^unknown model:") then
				lib.fail("llm.unknown_model", err)
			end
			error(err, 0)
		end
		return descriptor
	end

	return { provider_failure = provider_failure }
end
