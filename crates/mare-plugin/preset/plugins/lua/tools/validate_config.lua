-- tools.validate_config: validate --tools and --exclude-tools entries against registered
-- tools and MCP servers. Loaded lazily on app/ready and reload/completed.
return function(ctx, registry, order)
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
