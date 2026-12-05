-- mcp.exposure: tool names (hash suffix), per-tool tiers, enabled/disabled filters, eager;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
return function(D)
	local ctx = D.ctx
	local owned, TIERS, MAX_NAME, glob_match, sanitize = D.owned, D.TIERS, D.MAX_NAME, D.glob_match, D.sanitize

	-- ---- tool names ---------------------------------------------------------------

	local function hashed(base, server, tool, extra)
		local h = mare.crypto.sha256(server .. "/" .. tool):sub(1, 8)
		local suffix = "_" .. h .. (extra or "")
		return base:sub(1, MAX_NAME - #suffix) .. suffix
	end
	--- Resolve model-facing tool names across all active servers (`overrides[server] = tools`
	--- optionally supplies an updated tool list for `server`), computing collision groups across
	--- the full active catalog so every colliding member receives a deterministic hash suffix.
	local function resolve_all_names(overrides)
		local candidates = {}
		local counts = {}
		local servers = D.servers or {}
		local blocked = D.config and D.config.blocked
		local server_names = {}
		local seen = {}
		for sname, srv in pairs(servers) do
			local list = overrides and overrides[sname]
			if list ~= nil or ((not blocked or not blocked(srv)) and type(srv.tools) == "table") then
				seen[sname] = true
				server_names[#server_names + 1] = sname
			end
		end
		if overrides then
			for sname in pairs(overrides) do
				if not seen[sname] then
					server_names[#server_names + 1] = sname
				end
			end
		end
		table.sort(server_names)

		for _, sname in ipairs(server_names) do
			local srv = servers[sname]
			local list = (overrides and overrides[sname]) or (srv and srv.tools)
			for _, t in ipairs(type(list) == "table" and list or {}) do
				if type(t) == "table" and type(t.name) == "string" then
					local base = "mcp__" .. sanitize(sname) .. "__" .. sanitize(t.name)
					counts[base] = (counts[base] or 0) + 1
					candidates[#candidates + 1] = { server = sname, tool = t.name, base = base }
				end
			end
		end

		table.sort(candidates, function(a, b)
			if a.server ~= b.server then
				return a.server < b.server
			end
			return a.tool < b.tool
		end)

		local used = {}
		local by_server = {}
		for _, sname in ipairs(server_names) do
			by_server[sname] = {}
		end
		for _, c in ipairs(candidates) do
			local s = c.base
			local non_mcp_taken = (not owned[s]) and (ctx.tools:get(s) ~= nil)
			local resolved = s
			if #s > MAX_NAME or (counts[s] or 0) > 1 or non_mcp_taken then
				resolved = hashed(s, c.server, c.tool)
				local n = 2
				while used[resolved] or ((not owned[resolved]) and ctx.tools:get(resolved) ~= nil) do
					resolved = hashed(s, c.server, c.tool, "_" .. tostring(n))
					n = n + 1
				end
			end
			used[resolved] = true
			by_server[c.server][c.tool] = resolved
		end
		return by_server
	end

	--- tool name → registered name for one server's list (uses the shared collision-group resolver)
	local function name_tools(e, tools)
		return resolve_all_names({ [e.name] = tools })[e.name] or {}
	end

	local function requested_tier(e, tool)
		local map = type(e.srv.tools) == "table" and e.srv.tools or {}
		local t = map[tool]
		if not TIERS[t or ""] then
			for pat, tier in pairs(map) do
				if type(pat) == "string" and pat:find("*", 1, true) and glob_match(pat, tool) and TIERS[tier] then
					t = tier
					break
				end
			end
		end
		return TIERS[t or ""] and t or e.tier
	end
	local function resolve_tier(tier)
		if tier == "codemode" and not ctx.tools:executor(tier) then
			return "deferred"
		end
		return tier
	end
	local function tool_tier(e, tool)
		return resolve_tier(requested_tier(e, tool))
	end
	--- a per-tool `direct` override on a server of another tier: those tools are declared from
	--- the start (from the cached list, or by connecting in the background)
	local function has_direct_tools(e)
		for _, t in pairs(type(e.srv.tools) == "table" and e.srv.tools or {}) do
			if t == "direct" then
				return true
			end
		end
		return false
	end
	--- connects at startup (in the background; only `required` ones are waited for)
	local function eager(e)
		return e.tier == "direct" or e.srv.required == true or (has_direct_tools(e) and not e.cached)
	end
	--- enabled_tools / disabled_tools (`*` patterns:205:206)
	local function tool_allowed(e, tool)
		local function any(list)
			for _, p in ipairs(type(list) == "table" and list or {}) do
				if type(p) == "string" and glob_match(p, tool) then
					return true
				end
			end
			return false
		end
		if type(e.srv.enabled_tools) == "table" and not any(e.srv.enabled_tools) then
			return false
		end
		return not any(e.srv.disabled_tools)
	end
	local function filter_tools(e, tools)
		local out = {}
		for _, t in ipairs(type(tools) == "table" and tools or {}) do
			if type(t) == "table" and type(t.name) == "string" and tool_allowed(e, t.name) then
				out[#out + 1] = t
			end
		end
		return out
	end

	return {
		resolve_all_names = resolve_all_names,
		name_tools = name_tools,
		tool_tier = tool_tier,
		requested_tier = requested_tier,
		resolve_tier = resolve_tier,
		has_direct_tools = has_direct_tools,
		eager = eager,
		filter_tools = filter_tools,
	}
end
