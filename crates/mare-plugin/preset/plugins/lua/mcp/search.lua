-- MCP resource definitions and deferred-server discovery for the tools service.
return function(D)
	local ctx, servers = D.ctx, D.servers
	local enabled = D.approvals.enabled
	local order, blocked = D.config.order, D.config.blocked
	local resolve_tier = D.exposure.resolve_tier
	local connect = D.connection.connect

	local function has_tier(tier)
		for _, e in pairs(servers) do
			if not e.rejected and enabled(e) and e.tier ~= "hidden" then
				if resolve_tier(e.tier) == tier then
					return true
				end
				for _, t in pairs(type(e.srv.tools) == "table" and e.srv.tools or {}) do
					if resolve_tier(t) == tier then
						return true
					end
				end
			end
		end
		return false
	end

	local resource_defs = {}
	local function register_resource_tool(name, opts)
		local def = table.copy(resource_defs[name])
		if opts and opts.exposure == "deferred" then
			def.exposure = "deferred"
		end
		ctx.tools:register(name, def)
	end

	if has_tier("deferred") and require("mare_lib").callable(ctx.tools.register_search_source) then
		ctx.tools:register_search_source({
			prepare = function()
				-- Uncached deferred servers connect on the first search.
				for _, n in ipairs(order) do
					local e = servers[n]
					if resolve_tier(e.tier) == "deferred" and not e.client and not e.cached and not blocked(e) then
						if connect(n, true) then
							e.cached = true
						end
					end
				end
			end,
		})
	end

	return {
		has_tier = has_tier,
		resource_defs = resource_defs,
		register_resource_tool = register_resource_tool,
	}
end
