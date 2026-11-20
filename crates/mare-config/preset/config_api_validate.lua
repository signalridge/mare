return function(mare, deps)
	local STRUCT = deps.STRUCT
	local luatype = deps.luatype
	local where = deps.where
	local in_config_scope = deps.in_config_scope
	local merge = deps.merge
	local deepcopy = deps.deepcopy
	local validate_ui_config = deps.validate_ui_config
	local validate_working = deps.validate_working
	local clear_sources = deps.clear_sources
	local closest = deps.closest
	local set_preset_state = deps.set_preset_state
	local check_options
	local function run_custom_validate(entry, v, path, say)
		if type(entry.validate) == "function" then
			return entry.validate(v, path, say)
		end
		if (path == "ui.working" or path == "working_indicator") and type(validate_working) == "function" then
			return validate_working(v, path, say)
		end
		return true
	end

	local validation_layer
	-- while set, problems are collected here instead of becoming warnings (mare._validate_options)
	local collecting
	local function warn(msg)
		if collecting then
			table.insert(collecting, msg)
			return
		end
		local at = validation_layer or where()
		if at then
			msg = msg .. " (" .. at .. ")"
		end
		table.insert(mare._warnings, msg)
		if mare.log then
			pcall(mare.log, "warn", "config: " .. msg)
		end
	end
	--- a notice that never refuses a write (a deprecated option, an invocation-only one)
	local function notice(msg)
		local previous = collecting
		collecting = nil
		warn(msg)
		collecting = previous
	end
	mare._warn = warn

	-- declared below (one validator for plugin and core options); check_option uses it
	local check_entry

	local function check_option(name, value)
		local o = mare.options[name] or (STRUCT[name] and { type = "table" })
		if not o then
			local near = mare._closest(name, mare.options)
			warn(("unknown option `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
			return false
		end
		if name == "ui" then
			validate_ui_config(value)
			if type(value) == "table" and value.working ~= nil and o.fields and o.fields.working then
				if not check_entry(nil, o.fields.working, value.working, "ui.working") then
					value.working = nil
				end
			end
		-- the same check as a plugin option's (SPEC 5.8.2 第 2 条): an invalid value is dropped
		elseif value ~= nil and o.type and not check_entry(nil, o, value, name) then
			return false
		end
		if o.deprecated then
			-- once per evaluation, however often it is set (the warning list is per evaluation)
			local msg = ("option `%s` is unused and will be removed"):format(name)
			local seen = false
			for _, w in ipairs(mare._warnings) do
				if w:sub(1, #msg) == msg then
					seen = true
					break
				end
			end
			if not seen then
				notice(msg)
			end
		end
		if o.invocation_only and value ~= nil and not validation_layer then
			local note = o.invocation_note and (" (" .. o.invocation_note .. ")") or ""
			notice(name .. " only takes effect via --set or MARE_" .. name:upper() .. note)
		end
		return true
	end

	-- `plugins.preset`: a reserved field of the plugins table (SPEC §5.8.2 第 3 条), not a plugin
	local PLUGIN_PRESET_ENTRY = {
		type = "enum",
		choices = { "minimal" },
		on_invalid = "error",
		desc = "Plugin-set preset (e.g. minimal).",
		format_unknown = function(v, labels)
			return ("unknown plugins.preset `%s` (presets: %s); no preset applies"):format(
				tostring(v),
				table.concat(labels, ", ")
			)
		end,
	}
	if type(package) == "table" and type(package.loaded) == "table" then
		package.loaded["mare.plugin_preset_entry"] = PLUGIN_PRESET_ENTRY
	end
	local function check_plugin_preset(v)
		return check_entry(nil, PLUGIN_PRESET_ENTRY, v, "plugins.preset")
	end

	-- One check for every entry point (init.lua, --set, MARE_*, runtime writes): a value against its
	-- declaration `{ type, choices?, min?, max?, fields?, items?, values?, variants?, on_invalid? }`. Returns false
	-- when the value as a whole is invalid (the caller drops it, so the declared default stays); an
	-- object or map keeps its valid keys and drops the rest. `on_invalid = "error"` reports an error.
	local function article(t)
		return (t:match("^[aeiou]") and "an " or "a ") .. t
	end
	local function check_object(plugin, fields, v, path, entry)
		local atomic = entry and (entry.atomic or entry.on_invalid == "error" or entry.on_invalid == "fail")
		local ok = true
		for k, x in pairs(v) do
			local sub = type(k) == "string" and fields[k] or nil
			if not sub then
				local near = type(k) == "string" and mare._closest(k, fields) or nil
				local msg = plugin
						and ("plugin `%s` has no option `%s.%s`%s"):format(
							plugin,
							path,
							tostring(k),
							near and (" — did you mean `" .. path .. "." .. near .. "`?") or ""
						)
					or ("core has no option `%s.%s`%s"):format(
						path,
						tostring(k),
						near and (" — did you mean `" .. path .. "." .. near .. "`?") or ""
					)
				warn((atomic and "error: " or "") .. msg)
				if atomic then
					if plugin and not collecting then
						if entry.on_invalid == "fail" and not mare._config_stage then
							mare._plugin_failed[plugin] = mare._plugin_failed[plugin] or msg
						else
							mare._plugin_error[plugin] = mare._plugin_error[plugin] or msg
						end
					end
					ok = false
				else
					v[k] = nil
				end
			elseif not check_entry(plugin, sub, x, path .. "." .. k) then
				if atomic then
					ok = false
				else
					v[k] = nil
				end
			end
		end
		return ok
	end
	check_entry = function(plugin, entry, v, path)
		local function say(msg)
			local fail = entry.on_invalid == "fail"
			local err = entry.on_invalid == "error"
			warn(((err or fail) and "error: " or "") .. msg)
			if plugin and not collecting then
				if fail and not mare._config_stage then
					mare._plugin_failed[plugin] = mare._plugin_failed[plugin] or msg
				elseif err or (fail and mare._config_stage) then
					mare._plugin_error[plugin] = mare._plugin_error[plugin] or msg
				end
			end
			return false
		end
		-- one validator for plugin options and core options (`plugin == nil`)
		local label = plugin and ("plugin `%s` option `%s`"):format(plugin, path) or ("option `%s`"):format(path)
		local want = entry.type
		if want == "union" then
			-- `{ type = "union", variants = { entry, … } }`: the value matches one form exactly (an
			-- unknown field or a wrong leaf fails that form rather than being dropped from it)
			local reasons = {}
			for _, variant in ipairs(entry.variants or {}) do
				local previous = collecting
				collecting = {}
				check_entry(plugin, variant, type(v) == "table" and mare._deepcopy(v) or v, path)
				local problems = collecting
				collecting = previous
				if #problems == 0 then
					return true
				end
				reasons[#reasons + 1] = problems[1]
			end
			return say(("%s matches none of its forms: %s"):format(label, table.concat(reasons, "; or ")))
		end
		if type(want) == "table" then
			-- plain alternatives (`{ "string", "table" }`): the value is one of these Lua types
			local actual = luatype(v)
			for _, t in ipairs(want) do
				if t == actual or (t == "integer" and math.type(v) == "integer") then
					return run_custom_validate(entry, v, path, say)
				end
			end
			return say(("%s expects %s, got %s"):format(label, article(table.concat(want, " or ")), actual))
		end
		local actual = luatype(v)
		local expected = ({
			integer = "number",
			list = "table",
			object = "table",
			map = "table",
			union = "table",
		})[want]
		if expected == nil and want ~= "enum" then
			expected = want
		end
		if want == "enum" and (not entry.choices or #entry.choices == 0) then
			expected = "string"
		end
		if expected and actual ~= expected then
			return say(("%s expects %s, got %s"):format(label, article(want == "enum" and "string" or want), actual))
		end
		if want == "integer" and math.type(v) ~= "integer" and v ~= math.floor(v) then
			return say(("%s expects an integer, got %s"):format(label, tostring(v)))
		end
		if want == "number" or want == "integer" then
			if entry.min and v < entry.min then
				return say(("%s: %s is below the minimum %s"):format(label, tostring(v), tostring(entry.min)))
			end
			if entry.max and v > entry.max then
				return say(("%s: %s is above the maximum %s"):format(label, tostring(v), tostring(entry.max)))
			end
		end
		if entry.choices and (want == "enum" or want == "string") then
			local ok = false
			local labels, set = {}, {}
			for _, c in ipairs(entry.choices) do
				ok = ok or c == v
				labels[#labels + 1] = tostring(c)
				set[tostring(c)] = true
			end
			if not ok then
				if entry.format_unknown then
					return say(entry.format_unknown(v, labels))
				end
				local near = type(v) == "string" and closest(v, set) or nil
				return say(
					("%s: `%s` is not one of %s%s"):format(
						label,
						tostring(v),
						table.concat(labels, ", "),
						near and (" — did you mean `" .. near .. "`?") or ""
					)
				)
			end
		end
		if want == "list" then
			local count = 0
			for k in pairs(v) do
				if type(k) ~= "number" or math.type(k) ~= "integer" or k < 1 then
					return say(("%s expects a list, got non-list key `%s`"):format(label, tostring(k)))
				end
				count = count + 1
			end
			for i = 1, count do
				if v[i] == nil then
					return say(("%s expects a contiguous list"):format(label))
				end
			end
			if entry.items then
				for i = 1, count do
					if not check_entry(plugin, entry.items, v[i], ("%s[%d]"):format(path, i)) then
						return false -- a list is one value: invalid as a whole
					end
				end
			end
		elseif (want == "object" or want == "table") and type(entry.fields) == "table" then
			if not check_object(plugin, entry.fields, v, path, entry) then
				return false
			end
		elseif want == "map" and entry.values then
			for k, x in pairs(v) do
				if not check_entry(plugin, entry.values, x, path .. "." .. tostring(k)) then
					v[k] = nil
				end
			end
		end
		return run_custom_validate(entry, v, path, say)
	end

	-- `plugins.<name>.enabled`: the slot switch (SPEC 3.5.1), not a plugin option, for every known
	-- plugin whether or not it declares a config_schema. Not a boolean: warned, and false is returned
	-- so the caller drops this layer's value (an earlier layer's stays).
	local function check_enabled(name, v)
		return check_entry(name, { type = "boolean", default = true }, v, "enabled")
	end

	local deferred_plugins = {}
	local plugins_declared = false
	local rechecking_deferred = false

	local function check_plugin(name, t)
		if name == "preset" then
			return check_plugin_preset(t)
		end
		local schema = mare._plugin_schemas[name]
		if schema then
			if t ~= nil and type(t) ~= "table" then
				warn(("plugin `%s` expects a table, got %s"):format(name, luatype(t)))
				return true
			end
			for k, v in pairs(t or {}) do
				if k == "enabled" then
					if not check_enabled(name, v) then
						t[k] = nil
					end
				elseif type(k) == "string" and schema[k] then
					if not check_entry(name, schema[k], v, k) then
						t[k] = nil
					end
				else
					local near = type(k) == "string" and mare._closest(k, schema) or nil
					warn(
						("plugin `%s` has no option `%s`%s"):format(
							name,
							tostring(k),
							near and (" — did you mean `" .. near .. "`?") or ""
						)
					)
					t[k] = nil
				end
			end
			return true
		end
		if t ~= nil and type(t) ~= "table" then
			warn(("plugin `%s` expects a table, got %s"):format(name, luatype(t)))
			return false
		end
		local defaults = mare._plugin_defaults[name]
		if next(mare._plugin_defaults) ~= nil and defaults == nil then
			if
				(in_config_scope() or (validation_layer ~= nil and not plugins_declared))
				and not collecting
				and not rechecking_deferred
			then
				-- Package plugins are declared only after config files/CLI layers finish (merge_package_opts),
				-- so defer unknown names during config evaluation instead of falsely warning mid-eval.
				-- Non-config calls warn immediately.
				deferred_plugins[#deferred_plugins + 1] = {
					name = name,
					opts = type(t) == "table" and deepcopy(t) or t,
					at = validation_layer or where(),
				}
				return false
			end
			local near = mare._closest(name, mare._plugin_defaults)
			warn(("unknown plugin `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
			return false
		elseif defaults then
			-- a plugin that declares no options (no `config_schema`): only the slot switch
			for k, v in pairs(t or {}) do
				if k == "enabled" then
					if not check_enabled(name, v) then
						t[k] = nil
					end
				else
					warn(("plugin `%s` has no option `%s` (it declares no config_schema)"):format(name, tostring(k)))
					t[k] = nil
				end
			end
			return true
		elseif type(t) == "table" and t.enabled ~= nil then
			if not check_enabled(name, t.enabled) then
				t.enabled = nil
			end
			return true
		end
		return false
	end

	-- Shared soft contract for file APIs, invocation layers, and runtime option writes.
	check_options = function(t)
		if type(t) ~= "table" then
			return
		end
		for name, value in pairs(t) do
			-- an unknown name only warns (it may be read by code that registers it later); a known
			-- option's invalid value is taken out, so its default stays
			if not check_option(name, value) and mare.options[name] then
				t[name] = nil
			end
			if name == "plugins" and type(value) == "table" then
				for plugin, opts in pairs(value) do
					local ok = check_plugin(plugin, opts)
					if plugin == "preset" then
						if ok == false then
							value.preset = nil
							if not collecting then
								-- `on_invalid = "error"`: invalid preset clears candidate state only
								set_preset_state(false)
							end
						elseif ok == true and not collecting then
							set_preset_state(true)
						end
					end
				end
			end
		end
	end
	--- The problems `t` (option → value, `plugins` included) has, without warning or writing
	--- anything: what a runtime write must not commit (SPEC 5.8.2 第 6 条).
	function mare._validate_options(t)
		local previous = collecting
		collecting = {}
		local ok, err = pcall(check_options, t)
		local problems = collecting
		collecting = previous
		if not ok then
			problems[#problems + 1] = tostring(err)
		end
		return problems
	end

	--- Re-check deferred plugin entries once package plugins have been declared in merge_package_opts.
	--- Uses each entry's saved location `at` and prunes invalid keys from `plugins`.
	local function check_deferred_plugins(plugins)
		plugins_declared = true
		local entries = deferred_plugins
		deferred_plugins = {}
		if #entries == 0 then
			return nil
		end
		local prev_layer = validation_layer
		local prev_recheck = rechecking_deferred
		rechecking_deferred = true
		local rebuilt = {}
		local ok, err = pcall(function()
			for _, d in ipairs(entries) do
				validation_layer = d.at
				local opts = d.opts
				if check_plugin(d.name, opts) and type(opts) == "table" then
					rebuilt[d.name] = rebuilt[d.name] or {}
					merge(rebuilt[d.name], opts)
				end
			end
		end)
		validation_layer = prev_layer
		rechecking_deferred = prev_recheck
		if not ok then
			error(err, 0)
		end
		if type(plugins) ~= "table" or next(rebuilt) == nil then
			return nil
		end
		for name, clean in pairs(rebuilt) do
			if type(plugins[name]) == "table" then
				for k in pairs(plugins[name]) do
					if clean[k] == nil then
						plugins[name][k] = nil
						clear_sources("plugins." .. name .. "." .. tostring(k))
					else
						plugins[name][k] = clean[k]
					end
				end
			end
		end
		return plugins
	end

	--- Check an invocation layer (command line, environment) like any other entry point and return
	--- it with the invalid values of declared plugin options taken out (their defaults stay).
	--- When `flush_deferred` is true, re-check deferred plugin options against newly declared package
	--- plugins and return the pruned `plugins` table (or nil).
	function mare._check_config(t, layer, flush_deferred)
		if flush_deferred then
			return check_deferred_plugins(t)
		end
		local previous = validation_layer
		validation_layer = layer
		local ok, err = pcall(check_options, t)
		validation_layer = previous
		if not ok then
			error(err, 0)
		end
		return t
	end

	return { check_options = check_options, check_plugin = check_plugin }
end
