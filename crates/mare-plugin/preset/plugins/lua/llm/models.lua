-- llm.models: provider registry, model lookup and aliases, current model and effort;
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx = D.ctx
	local providers, models, overrides, state, lib, llm = D.providers, D.models, D.overrides, D.state, D.lib, D.llm
	local EFFORT_INDEX = D.EFFORT_INDEX
	local params = D.params
	local apply_overrides, read_catalog, add_listed =
		D.catalog.apply_overrides, D.catalog.read_catalog, D.catalog.add_listed

	function llm.register_provider(_, caller, p)
		providers[p.name] = p
		for _, m in ipairs(p.models or {}) do
			m.provider = p.name
			m.ref = p.name .. "/" .. m.id
			models[m.ref] = apply_overrides(m)
		end
		-- user-defined models for this provider: [models."provider/id"]
		for ref, o in pairs(overrides) do
			local prov, id = string.match(ref, "^([^/]+)/(.+)$")
			if prov == p.name and not models[ref] then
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
		if p.list_models then
			local c = read_catalog(p.name)
			add_listed(p, c and c.models)
		end
		local function remove()
			if providers[p.name] ~= p then
				return false
			end
			providers[p.name] = nil
			for ref, m in pairs(models) do
				if m.provider == p.name then
					models[ref] = nil
				end
			end
			ctx:emit("llm/providers-changed")
			return true
		end
		caller:on_dispose(remove)
		ctx:emit("llm/providers-changed")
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
	function llm.providers(_, _)
		local out = {}
		for _, p in pairs(providers) do
			out[#out + 1] = p
		end
		table.sort(out, function(a, b)
			return a.name < b.name
		end)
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

	--- model aliases (SPEC §3.3.2): `mare.model{ alias = "fast", ... }` first, then the built-in
	--- family names, each pointing at the newest model of that family the catalogue knows
	--- (Claude Code `sonnet` / `opus` / `haiku`)
	local BUILTIN_ALIASES = {
		sonnet = { provider = "anthropic", family = "sonnet" },
		opus = { provider = "anthropic", family = "opus" },
		haiku = { provider = "anthropic", family = "haiku" },
	}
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
		local b = BUILTIN_ALIASES[name]
		if not b then
			return nil
		end
		local best
		for _, m in pairs(models) do
			if
				m.provider == b.provider
				and not m.hidden
				and m.id:find("%f[%w]" .. b.family .. "%f[%W]")
				and (not best or newer_version(m.id, best.id))
			then
				best = m
			end
		end
		return best and best.ref or nil
	end
	function llm.aliases(_, caller)
		local out = {}
		for a in pairs(BUILTIN_ALIASES) do
			out[a] = llm.alias_target(llm, caller, a)
		end
		for a, ref in pairs(mare.config.model_aliases or {}) do
			out[a] = ref
		end
		return out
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
			for _, p in ipairs(self:providers(caller)) do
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
	function llm._restore_snapshot()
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

	local function emit_model_changed(self, caller, m, opts, scoped_only)
		local checked = opts and opts.checked
		local local_emit = checked and ctx.emit_checked_local or ctx.emit_local
		local_emit(ctx, "llm/model-changed", {
			model = m,
			effort = self:effort(caller),
			global_effort = self:global_effort(caller, m),
			scope = state.active_scope,
			scoped_only = scoped_only or false,
		})
	end

	--- set_model(ref, opts?) — opts.save = false: this session only (restored on resume), the
	--- default in state.json stays as it is
	function llm.set_model(self, caller, ref, opts)
		local failure = mare.task.session_error()
		if failure then
			error(failure, 0)
		end
		local m = self:resolve(caller, ref)
		if not m then
			error("unknown model: " .. tostring(ref))
		end
		local commit
		local pinned = (mare.config.model_alias_params or {})[ref]
		ctx:emit_checked_local("llm/model-changing", {
			previous = self:current(caller),
			model = m,
			effort = self:clamp_effort(caller, m, pinned and pinned.effort),
			restoring = opts and opts.restoring,
			-- One owner may prepare a context replacement. All listeners must admit
			-- the switch before its single durable commit can publish the model.
			stage = function(fn)
				assert(type(fn) == "function", "staged commit must be a function")
				assert(not commit, "a model change already has a staged commit")
				commit = fn
			end,
		})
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
		if not (opts and opts.save == false) then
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
		local emit = checked_restore and ctx.emit_checked or ctx.emit
		emit_model_changed(self, caller, m, { checked = checked_restore }, false)
		-- Public consumers get only the JSON model identity. Local listeners needing the executable
		-- model data use the process-only `llm/model-changed` event above.
		emit(ctx, "model/changed", { ref = m.ref, provider = m.provider, id = m.id })
		return m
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
			or (p.is_configured and not p.is_configured())
			or (p.unavailable_for and p.unavailable_for(m))
		then
			state.model = nil
			m = nil
			for _, candidate in ipairs(self:providers(caller)) do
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
			or (p.is_configured and not p.is_configured())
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
		local emit = ctx.emit_checked
		emit_model_changed(self, caller, m, { checked = true }, false)
		-- Session restoration uses checked emission because this follows mutation in a committed
		-- switch. A failing listener keeps the host's poison barrier intact.
		emit(ctx, "model/changed", { ref = m.ref, provider = m.provider, id = m.id })
		return m
	end
	function llm.set_effort(self, caller, e, opts)
		local m = self:current(caller)
		if not m then
			error("no model selected")
		end
		local d = params.defs(m).effort
		if not d then
			error(m.ref .. " has no effort parameter")
		end
		local valid = EFFORT_INDEX[e] or params.known_option("effort", e) or d.index[e] ~= nil
		if not valid then
			error("unknown effort: " .. tostring(e))
		end
		local scope = opts and opts.scope
		if scope ~= nil then
			if type(scope) ~= "string" or scope == "" then
				error("effort scope must be a non-empty string")
			end
			state.scoped_params[scope] = state.scoped_params[scope] or {}
			state.scoped_params[scope][m.ref] = state.scoped_params[scope][m.ref] or {}
			state.scoped_params[scope][m.ref].effort = e
			if state.scoped_cleared and state.scoped_cleared[scope] then
				state.scoped_cleared[scope][m.ref] = nil
			end
			if not (opts and opts.save == false) then
				self:remember_scoped_param(caller, scope, m.ref, "effort", e)
			end
		end
		local updates_global = scope == nil or (opts and opts.also_global)
		if updates_global then
			state.params[m.ref] = state.params[m.ref] or {}
			state.params[m.ref].effort = e
			if not (opts and opts.save == false) then
				self:remember_param(caller, m.ref, "effort", e)
			end
		end
		emit_model_changed(self, caller, m, opts, not updates_global)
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
				self:remember_scoped_param(caller, scope, m.ref, "effort", nil)
			end
		end
		if state.active_scope == scope then
			state.active_scope = nil
			if m then
				emit_model_changed(self, caller, m, opts, true)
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
			emit_model_changed(self, caller, m, opts, true)
		end
	end

	function llm.active_scope(_, _)
		return state.active_scope
	end

	return { provider_failure = provider_failure }
end
