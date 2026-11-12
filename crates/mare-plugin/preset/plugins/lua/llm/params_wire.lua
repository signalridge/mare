-- llm.params_wire: the model-parameters engine's field writing — how a parameter's value
-- becomes request fields on a route (field tables: dot paths, "$value", false, {at_least},
-- {value}; or function(req, ctx)). Adds P.mapping and P.apply to the engine (llm/params);
-- part of the `llm` plugin (plugins/llm.lua).
return function(P, D)
	local ctx = D.ctx

	-- ---- wire ---------------------------------------------------------------------------------

	local function copy(v)
		if type(v) ~= "table" then
			return v
		end
		local t = {}
		for k, x in pairs(v) do
			t[k] = copy(x)
		end
		return t
	end

	local function split(path)
		local parts = {}
		for seg in tostring(path):gmatch("[^%.]+") do
			parts[#parts + 1] = seg
		end
		return parts
	end

	local function get_path(t, path)
		for _, seg in ipairs(split(path)) do
			if type(t) ~= "table" then
				return nil
			end
			t = t[seg]
		end
		return t
	end

	local function set_path(t, path, v)
		local parts = split(path)
		for i = 1, #parts - 1 do
			if type(t[parts[i]]) ~= "table" then
				if v == nil then
					return
				end
				t[parts[i]] = {}
			end
			t = t[parts[i]]
		end
		t[parts[#parts]] = v
	end

	--- runs a field table on `body`: "$value" → the value, false → removed, {at_least = n} →
	--- raised to n; returns the writes ({path, value}) for explain
	local function run_fields(map, body, value)
		local keys = {}
		for k in pairs(map) do
			keys[#keys + 1] = k
		end
		table.sort(keys, function(a, b)
			return tostring(a) < tostring(b)
		end)
		local writes = {}
		for _, k in ipairs(keys) do
			local v = map[k]
			if v == "$value" then
				set_path(body, k, value)
				writes[#writes + 1] = { path = k, value = value }
			elseif v == false then
				set_path(body, k, nil)
				writes[#writes + 1] = { path = k, removed = true }
			elseif type(v) == "table" and v.value ~= nil and next(v, next(v)) == nil then
				-- { value = x }: x as it is (false included, which alone would remove the field)
				set_path(body, k, copy(v.value))
				writes[#writes + 1] = { path = k, value = v.value }
			elseif type(v) == "table" and v.at_least ~= nil and next(v, next(v)) == nil then
				local cur = get_path(body, k)
				if type(cur) ~= "number" or cur < v.at_least then
					set_path(body, k, v.at_least)
				end
				writes[#writes + 1] = { path = k, at_least = v.at_least }
			else
				set_path(body, k, copy(v))
				writes[#writes + 1] = { path = k, value = v }
			end
		end
		return writes
	end

	--- the mapping of value `v` of `d` on `route`: the option's own, else the parameter's (a bool
	--- parameter's is keyed by the value); and the rule it came from
	function P.mapping(d, v, route)
		local o = d.index[v]
		if o and o.wire[route] ~= nil then
			return o.wire[route], o.wire_src and o.wire_src[route]
		end
		local m = d.wire[route]
		if d.type == "bool" and type(m) == "table" then
			local b = m[v]
			if b == nil then
				b = m[tostring(v)]
			end
			return b, d.wire_src[route]
		end
		return m, d.wire_src[route]
	end

	local GUARDED = { authorization = true, ["x-api-key"] = true, ["x-goog-api-key"] = true }

	--- apply(req, wire, route, opts) → the applied mappings. Writes the request's parameters into
	--- wire.body / wire.headers. The effort is req.effort as it is (already chosen and clamped
	--- by llm.stream, or an explicit per-request value); the other parameters come from select.
	--- opts: only = {param = true}, ctx = extra fields for mapping functions
	function P.apply(req, wire, route, opts)
		opts = opts or {}
		local model = req.model
		local defs = P.defs(model, route)
		local values = {}
		local others
		for name in pairs(defs) do
			if not opts.only or opts.only[name] then
				if name == "effort" then
					values.effort = req.effort
				elseif req.params and req.params[name] ~= nil then
					values[name] = req.params[name]
				else
					others = others or P.select(model, { route = route })
					values[name] = others.params[name]
				end
			end
		end
		local names = {}
		for name in pairs(values) do
			names[#names + 1] = name
		end
		table.sort(names)
		local applied = {}
		for _, name in ipairs(names) do
			local d, v = defs[name], values[name]
			local m, rule = P.mapping(d, v, route)
			if type(m) == "table" then
				applied[#applied + 1] =
					{ param = name, value = v, writes = run_fields(m, wire.body, v), where = rule and rule.where }
			elseif type(m) == "function" then
				wire.headers = wire.headers or {}
				local original_headers = wire.headers
				local before = {}
				if rule and rule.layer == "project" then
					for k, hv in pairs(wire.headers) do
						if GUARDED[string.lower(k)] then
							before[k] = hv
						end
					end
				end
				local fctx = { model = model, route = route, params = values, param = name, value = v }
				for k, x in pairs(opts.ctx or {}) do
					fctx[k] = x
				end
				local ok, err = pcall(m, wire, fctx)
				if not ok then
					error(
						("params: %s mapping (%s) failed: %s"):format(name, rule and rule.where or "?", tostring(err)),
						0
					)
				end
				if rule and rule.layer == "project" then
					if wire.headers ~= original_headers then
						error("params: project mapping replaced the headers table", 0)
					end
					local changed = {}
					for k, value in pairs(before) do
						if wire.headers[k] ~= value then
							changed[k] = true
						end
					end
					for k in pairs(wire.headers) do
						if GUARDED[string.lower(k)] then
							if wire.headers[k] ~= before[k] then
								changed[k] = true
							end
							wire.headers[k] = nil
						end
					end
					for k, value in pairs(before) do
						wire.headers[k] = value
					end
					for k in pairs(changed) do
						ctx:log(
							"warn",
							("params: %s refused writing header %s from project scope"):format(rule.where or "?", k)
						)
					end
				end
				applied[#applied + 1] = { param = name, value = v, fn = true, where = rule and rule.where }
			end
		end
		return applied
	end
end
