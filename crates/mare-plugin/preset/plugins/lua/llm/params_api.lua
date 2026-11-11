-- llm.params_api: the model-parameters engine's service methods (define, select, apply, set,
-- cycle, explain) and its persistence (state.json `model_params`); part of the `llm` plugin
-- (plugins/llm.lua). The engine itself is llm/params.
return function(D)
	local ctx, state, llm = D.ctx, D.state, D.llm
	local P = D.params

	--- define_params(rule, layer?) — a plugin's parameters and wire mappings (provider layer by
	--- default; "user" for a provider's own config), dropped when the plugin is disposed
	function llm.define_params(_, caller, rule, layer)
		return P.define(caller, rule, layer)
	end

	--- param_list(model?) -> the model's parameter definitions, in definition order:
	--- {id, name, type, list (offered values), options, default, cycleable, statusline, visible, tooltip}
	function llm.param_list(self, caller, model)
		model = model or self:current(caller)
		return model and P.list(model) or {}
	end

	--- resolve_params(model?, opts?) -> {params, sources, wanted, notes, error, route}: every
	--- parameter's value by layer (built-in < provider < model < user < project < agent <
	--- session < request) after the unsupported-option policy. opts: request = {param = value}
	function llm.resolve_params(self, caller, model, opts)
		model = model or self:current(caller)
		if not model then
			return { params = {}, sources = {}, wanted = {}, notes = {} }
		end
		return P.select(model, opts)
	end

	--- apply_params(req, wire, route, opts?) — writes the request's parameters into wire.body /
	--- wire.headers through the route's mappings (providers call it while building a request)
	function llm.apply_params(_, _, req, wire, route, opts)
		return P.apply(req, wire, route, opts)
	end

	--- remember(ref, name, value): state.json `model_params[ref][name]` (and the legacy
	--- `model_efforts[ref]` for effort, still read by older builds); never from a child
	local function remember(ref, name, value)
		if mare.mode == "child" then
			return
		end
		local ok, err = pcall(mare.state.update, function(st)
			st.model_params = type(st.model_params) == "table" and st.model_params or {}
			st.model_params[ref] = type(st.model_params[ref]) == "table" and st.model_params[ref] or {}
			st.model_params[ref][name] = value
			if name == "effort" then
				st.model_efforts = type(st.model_efforts) == "table" and st.model_efforts or {}
				st.model_efforts[ref] = value
			end
			return st
		end)
		if not ok then
			ctx:log("warn", "state.json: " .. tostring(err))
		end
		state.remembered = type(state.remembered) == "table" and state.remembered or {}
		state.remembered[ref] = state.remembered[ref] or {}
		state.remembered[ref][name] = value
	end
	--- remember_param(ref, name, value) — state.json `model_params` (the /effort command's memory)
	function llm.remember_param(_, _, ref, name, value)
		remember(ref, name, value)
	end

	local function names_of(list)
		local out = {}
		for _, d in ipairs(list) do
			out[#out + 1] = d.id
		end
		return table.concat(out, ", ")
	end

	local function coerce(d, v)
		if d.type == "bool" then
			if v == "on" or v == "true" or v == "yes" then
				return true
			elseif v == "off" or v == "false" or v == "no" then
				return false
			end
		end
		return v
	end

	--- set_param(name, value, opts?) -> the value in effect | nil, err. The current model's
	--- parameter for this session; remembered for the model unless opts.save == false. An
	--- option the model doesn't offer is adjusted to the nearest one (the result says so).
	--- `effort` goes through set_effort.
	function llm.set_param(self, caller, name, value, opts)
		opts = opts or {}
		local m = self:current(caller)
		if not m then
			return nil, "no model selected"
		end
		local defs = P.defs(m)
		local d = defs[name]
		if not d then
			local list = P.list(m)
			return nil,
				("%s has no %s parameter%s"):format(
					m.ref,
					name,
					#list > 0 and ("; its parameters: " .. names_of(list)) or ""
				)
		end
		value = coerce(d, value)
		local used = value
		if not P.offers(d, value) then
			used = P.clamp(d, value)
			if used == nil then
				return nil, ("%s: %s is not one of %s"):format(name, tostring(value), table.concat(d.list, " "))
			end
		end
		if name == "effort" then
			self:set_effort(caller, used, opts)
		else
			state.params[m.ref] = state.params[m.ref] or {}
			state.params[m.ref][name] = used
		end
		if opts.save ~= false then
			remember(m.ref, name, used)
		end
		ctx:emit("llm/params-changed", { model = m, param = name, value = used, requested = value })
		return used
	end

	--- cycle_param(name, dir) -> the new value | nil, err: the next offered option of a
	--- `cycleable` parameter (dir +1 / -1, wrapping)
	function llm.cycle_param(self, caller, name, dir)
		local m = self:current(caller)
		local d = m and P.defs(m)[name]
		if not d then
			return nil, ("%s has no %s parameter"):format(m and m.ref or "this model", name)
		end
		if not d.cycleable then
			return nil, name .. " is not cycleable"
		end
		local cur = P.select(m).params[name]
		local at = 1
		for i, v in ipairs(d.list) do
			if v == cur then
				at = i
			end
		end
		local nxt = d.list[((at - 1 + (dir or 1)) % #d.list) + 1]
		return self:set_param(caller, name, nxt)
	end

	-- ---- explain: the effective parameters, the exact wire fields and where each came from ----

	local function encode(v)
		local ok, s = pcall(mare.json.encode, v)
		return ok and s or tostring(v)
	end

	-- the leaf fields of `t` as "a.b=json", sorted
	local function flatten(t, prefix, out)
		for k, v in pairs(t) do
			local path = prefix and (prefix .. "." .. tostring(k)) or tostring(k)
			if type(v) == "table" and next(v) ~= nil and #v == 0 then
				flatten(v, path, out)
			else
				out[path] = encode(v)
			end
		end
		return out
	end

	--- what applying one parameter writes on a scratch request (a function mapping is run too)
	local function sends(model, route, name, value)
		local base = { max_tokens = model.max_output }
		local wire = { body = { max_tokens = model.max_output }, headers = {} }
		local req = { model = model, effort = name == "effort" and value or nil, params = { [name] = value } }
		local ok, applied = pcall(P.apply, req, wire, route, { only = { [name] = true } })
		if not ok then
			return { "(mapping failed: " .. tostring(applied) .. ")" }, nil
		end
		local before, after = flatten(base, nil, {}), flatten(wire.body, nil, {})
		local out = {}
		for k, v in pairs(after) do
			if before[k] ~= v then
				out[#out + 1] = k .. "=" .. v
			end
		end
		for k in pairs(before) do
			if after[k] == nil then
				out[#out + 1] = k .. " removed"
			end
		end
		table.sort(out)
		local a = applied and applied[1]
		return out, a and { where = a.where, fn = a.fn }
	end

	--- explain_params(ref?) -> {model, route, route_source?, rows, notes, problems}; route_source
	--- only for a provider with several routes; a row per parameter:
	--- {param, name, value, wanted, source = {layer, where}, sends = {"path=json"}, by = {where, fn},
	--- options = {values}, cost = {value = true}, default, cycleable, statusline}
	function llm.explain_params(self, caller, ref)
		local m = type(ref) == "table" and ref or (ref and self:resolve(caller, ref)) or self:current(caller)
		if not m then
			return nil, "no model"
		end
		local R = P.select(m)
		local rows = {}
		for _, d in ipairs(P.list(m, R.route)) do
			local v = R.params[d.id]
			local cost = {}
			for _, o in ipairs(d.options) do
				if o.cost then
					cost[o.value] = true
				end
			end
			local s, by = {}, nil
			if v ~= nil and R.route then
				s, by = sends(m, R.route, d.id, v)
			end
			rows[#rows + 1] = {
				param = d.id,
				name = d.name or d.id,
				type = d.type,
				value = v,
				wanted = R.wanted[d.id],
				source = R.sources[d.id],
				default = d.default,
				sends = s,
				by = by,
				options = d.list,
				cost = cost,
				cycleable = d.cycleable,
				statusline = d.statusline,
				visible = d.visible,
				tooltip = d.tooltip,
			}
		end
		-- a provider with several routes: which layer chose this model's (llm/routes)
		local p = D.providers[m.provider]
		local route_source = p and type(p.routes) == "table" and select(2, D.routes.route_of(m)) or nil
		return {
			model = m.ref,
			route = R.route,
			route_source = route_source,
			rows = rows,
			notes = R.notes,
			error = R.error,
			problems = P.problems(),
		}
	end

	--- explain_lines(ref?) -> plain text lines (/model preview, /doctor, `mare doctor`)
	function llm.explain_lines(self, caller, ref)
		local e = self:explain_params(caller, ref)
		if not e then
			return {}
		end
		local out = {}
		if e.route_source then
			out[#out + 1] = ("route %s ← %s"):format(tostring(e.route), e.route_source)
		end
		for _, r in ipairs(e.rows) do
			local val = tostring(r.value)
			if r.wanted ~= nil and r.wanted ~= r.value then
				val = tostring(r.wanted) .. "→" .. val
			end
			local src = r.source and (r.source.layer .. (r.source.where and (" " .. r.source.where) or "")) or "—"
			out[#out + 1] = ("%s %s ← %s"):format(r.param, val, src)
			if r.by and r.by.fn then
				out[#out + 1] = ("  sends (by a function, %s) %s"):format(
					r.by.where or "?",
					#r.sends > 0 and table.concat(r.sends, " ") or "nothing"
				)
			elseif #r.sends > 0 then
				out[#out + 1] = ("  sends %s%s"):format(
					table.concat(r.sends, " "),
					r.by and r.by.where and (" ← " .. r.by.where) or ""
				)
			end
			local opts = {}
			for _, o in ipairs(r.options or {}) do
				opts[#opts + 1] = tostring(o) .. (r.cost[o] and "*" or "")
			end
			out[#out + 1] = ("  options %s"):format(table.concat(opts, " "))
		end
		for _, p in ipairs(e.problems) do
			out[#out + 1] = "! " .. p
		end
		return out
	end

	--- note_param(model, {param, from, to, kind}) — records an adjustment (a clamp on a model
	--- switch …) for /profile and `llm/params-adjusted`; a repeat of the last one is dropped
	function llm.note_param(_, _, model, n)
		P.note(model, n)
	end

	--- params_log() -> the recent adjustments (clamped / dropped / passed as is), oldest first
	function llm.params_log(_, _)
		return P.log()
	end

	--- where the config's Lua functions in parameter rules are (`mare.params{}` mappings and
	--- `when`, `mare.model{ params = }` mappings). A sub-agent's config crosses to its VM as JSON
	--- (mare-host agent.rs `spawn`), which drops functions, so a sub-agent on the same model can
	--- send other fields than its parent until the child loads the rules itself.
	local function config_functions()
		local out = {}
		local function scan_define(define, where)
			for name, d in pairs(type(define) == "table" and define or {}) do
				if type(d) == "table" then
					local fn = false
					for _, m in pairs(type(d.wire) == "table" and d.wire or {}) do
						fn = fn or type(m) == "function"
					end
					for _, o in ipairs(type(d.options) == "table" and d.options or {}) do
						for _, m in pairs(type(o) == "table" and type(o.wire) == "table" and o.wire or {}) do
							fn = fn or type(m) == "function"
						end
					end
					if fn then
						out[#out + 1] = ("%s (%s)"):format(name, where)
					end
				end
			end
		end
		for i, r in ipairs(type(mare.config.param_rules) == "table" and mare.config.param_rules or {}) do
			if type(r) == "table" then
				local where = r._where or ("mare.params #" .. i)
				scan_define(r.define, where)
				if type(r.when) == "function" then
					out[#out + 1] = ("when (%s)"):format(where)
				end
			end
		end
		for ref, mdef in pairs(type(mare.config.models) == "table" and mare.config.models or {}) do
			if type(mdef) == "table" then
				scan_define(mdef.params, "mare.model " .. tostring(ref))
			end
		end
		table.sort(out)
		return out
	end

	-- `mare doctor` / `/doctor`: the current model's effective parameters and rule problems
	ctx:on("doctor", function(checks)
		local m = llm.current(llm, ctx)
		if not m then
			return
		end
		local e = llm.explain_params(llm, ctx, m)
		local parts = {}
		for _, r in ipairs(e and e.rows or {}) do
			local src = r.source and r.source.layer or "—"
			parts[#parts + 1] = ("%s %s (%s)%s"):format(
				r.param,
				tostring(r.value),
				src,
				#r.sends > 0 and (" → " .. table.concat(r.sends, " ")) or ""
			)
		end
		if e and e.route_source then
			table.insert(parts, 1, ("route %s (%s)"):format(tostring(e.route), e.route_source))
		end
		local probs = P.problems()
		local fns = config_functions()
		local warn = #fns > 0 and ("sub-agents don't inherit function mappings yet: %s"):format(table.concat(fns, ", "))
		checks[#checks + 1] = {
			name = "model params",
			ok = #probs == 0,
			warn = #probs > 0 or warn ~= false,
			detail = (#parts > 0 and table.concat(parts, "; ") or "none")
				.. (#probs > 0 and (" · " .. table.concat(probs, "; ")) or "")
				.. (warn and (" · " .. warn) or ""),
		}
	end)
end
