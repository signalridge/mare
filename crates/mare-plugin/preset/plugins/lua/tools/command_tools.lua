-- tools.command_tools: user-defined command tools (mare.tool.command) and tools.disable;
-- part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local tools = D.registry.tools
	local clean_output = D.bash_output.clean_output

	---------------------------------------------------------------------------
	-- user-defined command tools (SPEC §5.6): mare.tool.command { name, command = {...}, params }
	---------------------------------------------------------------------------
	function tools.command(self, caller, def)
		local props, required, defaults = {}, {}, {}
		for pname, p in pairs(def.params or {}) do
			props[pname] = { type = p.type or "string", description = p.description }
			if p.required then
				required[#required + 1] = pname
			end
			if p.default ~= nil then
				defaults[pname] = p.default
			end
		end
		table.sort(required)
		local first = def.command[1]
		local argv_template = {}
		for i, item in ipairs(def.command) do
			argv_template[i] = item
		end
		self.register(self, caller, def.name, {
			snippet = def.snippet or def.description,
			-- safe default: a command may have side effects unless it declares readonly = true
			readonly = def.readonly == true,
			side_effect = def.side_effect or (def.readonly == true and "read" or "external"),
			idempotent = def.idempotent,
			command_tool = true,
			command = {
				argv = argv_template,
				defaults = next(defaults) ~= nil and defaults or nil,
			},
			description = def.description,
			sensitive_inputs = def.sensitive_inputs,
			parameters = { type = "object", properties = props, required = mare.json.array(required) },
			timeout_ms = def.timeout_ms,
			summary = function(a)
				local parts = {}
				for _, pn in ipairs(required) do
					parts[#parts + 1] = tostring(a[pn])
				end
				return ("%s(%s)"):format(def.name, table.concat(parts, ", "))
			end,
			execute = function(a, t)
				local argv = {}
				for i, item in ipairs(def.command) do
					if i > 1 then
						local only = string.match(item, "^{([%w_]+)}$")
						if only then
							local v = a[only]
							if v == nil and def.params[only] then
								v = def.params[only].default
							end
							if v ~= nil then
								argv[#argv + 1] = tostring(v)
							end
						else
							argv[#argv + 1] = (
								string.gsub(item, "{([%w_]+)}", function(k)
									local v = a[k]
									if v == nil and def.params[k] then
										v = def.params[k].default
									end
									return v ~= nil and tostring(v) or ""
								end)
							)
						end
					end
				end
				local pol = tools.env_policy(tools, ctx)
				local r = mare.proc.run({
					cmd = first,
					args = argv,
					stderr = "merge",
					cancel = t.cancel,
					env = tools.process_env(tools, ctx),
					env_include = pol.env_include,
					env_exclude = pol.env_exclude,
					timeout_ms = def.timeout_ms or cfg.bash_timeout_ms,
				})
				local out = clean_output(r.stdout or "")
				if out == "" then
					out = (r.code == 1) and "No results." or "(no output)"
				end
				return {
					content = out,
					is_error = r.code ~= 0 and r.code ~= 1,
					max_line_chars = cfg.max_line_chars,
					details = { output = out },
				}
			end,
			render = function(_, res, expanded)
				local text = string.gsub((res.details and res.details.output) or "", "%s+$", "")
				local n = select(2, string.gsub(text, "\n", "")) + (text ~= "" and 1 or 0)
				if not expanded then
					return ui.Line({ ui.Span(("%d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
				end
				return ui.Paragraph(ui.Line({ ui.Span(text):hl("MareMuted") }))
			end,
		})
	end

	for _, def in ipairs(mare.config.tool_commands or {}) do
		local ok, err = pcall(tools.command, tools, ctx, def)
		if not ok then
			mare.log("warn", "tool.command " .. tostring(def.name) .. ": " .. tostring(err))
		end
	end

	-- mare.tools.disable { ... }: hidden from requests and refused at execution
	local disabled = {}
	for _, n in ipairs(mare.config.tools_disabled or {}) do
		disabled[n] = true
	end
	function tools.disable(_, _, name)
		disabled[name] = true
	end
	function tools.enable(_, _, name)
		disabled[name] = nil
	end
	tools.is_disabled = function(_, _, name)
		return disabled[name] == true
	end
end
