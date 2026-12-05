-- mcp.discovery: which tiers the servers use, and the tools-service search source that connects
-- uncached deferred servers on the first tool_search;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
return function(D)
	local ctx, servers = D.ctx, D.servers
	local enabled = D.approvals.enabled
	local order, blocked = D.config.order, D.config.blocked
	local resolve_tier = D.exposure.resolve_tier
	local connect = D.connection.connect

	local function server_has_tier(e, tier)
		if resolve_tier(e.tier) == tier then
			return true
		end
		for _, tool_tier in pairs(type(e.srv.tools) == "table" and e.srv.tools or {}) do
			if resolve_tier(tool_tier) == tier then
				return true
			end
		end
		return false
	end

	local function has_tier(tier)
		for _, e in pairs(servers) do
			if not e.rejected and enabled(e) and e.tier ~= "hidden" then
				if server_has_tier(e, tier) then
					return true
				end
			end
		end
		return false
	end

	local function deferred_sources()
		local out = {}
		for _, n in ipairs(order) do
			local e = servers[n]
			if e and not blocked(e) and server_has_tier(e, "deferred") then
				out[#out + 1] = D.approvals.source_id(e)
			end
		end
		return out
	end

	local search_registered = false
	local function sync_search_source()
		if
			not search_registered
			and has_tier("deferred")
			and require("mare_lib").callable(ctx.tools.register_search_source)
		then
			search_registered = true
			ctx.tools:register_search_source({
				sources = deferred_sources,
				prepare = function()
					if D.startup and D.startup.ensure_loaded then
						D.startup.ensure_loaded()
					end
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
	end

	return { has_tier = has_tier, sync_search_source = sync_search_source }
end
