-- mcp.search: the tool_search tool and its catalog;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local servers, loaded_deferred = D.servers, D.loaded_deferred
	local enabled = D.approvals.enabled
	local order, blocked = D.config.order, D.config.blocked
	local tool_tier, resolve_tier = D.exposure.tool_tier, D.exposure.resolve_tier
	local connect, register = D.connection.connect, D.connection.register

	-- ---- tool_search (after Claude Code's ToolSearch) and the resource tools ----------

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

	local resource_defs = {} -- name → tool definition (registered directly or via tool_search)
	local resources_registered = {}
	local resource_tools_created = {}
	local function catalog()
		-- deferred servers without a cached tool list connect now (first use)
		for _, n in ipairs(order) do
			local e = servers[n]
			if resolve_tier(e.tier) == "deferred" and not e.client and not e.cached and not blocked(e) then
				if connect(n, true) then
					e.cached = true
				end
			end
		end
		local out = {}
		for _, n in ipairs(order) do
			local e = servers[n]
			if not blocked(e) then
				for _, t in ipairs(e.tools or {}) do
					if tool_tier(e, t.name) == "deferred" and e.names[t.name] then
						out[#out + 1] = { server = n, tool = t, name = e.names[t.name] }
					end
				end
			end
		end
		for rname, def in pairs(resource_defs) do
			if not resources_registered[rname] then
				out[#out + 1] =
					{ resource = true, tool = { name = rname, description = def.description }, name = rname }
			end
		end
		table.sort(out, function(a, b)
			return a.name < b.name
		end)
		return out
	end
	local function register_resource_tool(rname, opts)
		if opts and opts.exposure == "deferred" then
			if not resource_tools_created[rname] then
				resource_tools_created[rname] = true
				local def = table.copy(resource_defs[rname])
				def.exposure = "deferred"
				def.is_loaded = function()
					return loaded_deferred[rname] == true
				end
				ctx.tools:register(rname, def)
			end
			return
		end
		if not resources_registered[rname] then
			resources_registered[rname] = true
			loaded_deferred[rname] = true
			if not resource_tools_created[rname] then
				resource_tools_created[rname] = true
				ctx.tools:register(rname, resource_defs[rname])
			end
		end
	end

	if has_tier("deferred") then
		ctx.tools:register("tool_search", {
			description = "Find MCP tools that aren't loaded yet and load them. Query with keywords "
				.. '(e.g. "github issues"), or "select:<tool>,<tool>" for exact names. Loaded tools can '
				.. "be called from your next step.",
			parameters = {
				type = "object",
				properties = {
					query = { type = "string", description = 'Keywords, or "select:name1,name2"' },
					max_results = { type = "integer", description = "Maximum tools to load (default 5)" },
				},
				required = { "query" },
			},
			readonly = true,
			side_effect = "read",
			summary = function(a)
				return tostring(a.query or "")
			end,
			execute = function(a)
				local q = tostring(a.query or "")
				local limit = tonumber(a.max_results) or cfg.search_results or 5
				local all = catalog()
				local hits = {}
				local sel = q:match("^%s*select:(.+)$")
				if sel then
					for want in sel:gmatch("[^,%s]+") do
						for _, c in ipairs(all) do
							if c.name == want or c.tool.name == want then
								hits[#hits + 1] = c
							end
						end
					end
				else
					local words = {}
					for w in q:lower():gmatch("[%w_%-]+") do
						words[#words + 1] = w
					end
					local scored = {}
					for _, c in ipairs(all) do
						local e = c.server and servers[c.server]
						local name = ((c.server or "mcp") .. " " .. c.tool.name):lower()
						local desc = (tostring(c.tool.description or "") .. " " .. tostring(
							e and e.srv.description or ""
						)):lower()
						local score = 0
						for _, w in ipairs(words) do
							if name:find(w, 1, true) then
								score = score + 2
							end
							if desc:find(w, 1, true) then
								score = score + 1
							end
						end
						if score > 0 then
							scored[#scored + 1] = { c = c, score = score }
						end
					end
					table.sort(scored, function(x, y)
						return x.score > y.score or (x.score == y.score and x.c.name < y.c.name)
					end)
					for i = 1, math.min(limit, #scored) do
						hits[#hits + 1] = scored[i].c
					end
				end
				if #hits == 0 then
					return { content = ("No MCP tools match %q (%d deferred tools known)."):format(q, #all) }
				end
				local llm_svc = ctx:inject("llm")
				local current_model = llm_svc and llm_svc:current() or nil
				local native_defer = current_model and current_model.defer_loading == true
				local lines, loaded, bumped = {}, {}, false
				for _, c in ipairs(hits) do
					local was_loaded = loaded_deferred[c.name] == true
					loaded_deferred[c.name] = true
					if c.resource then
						register_resource_tool(c.name)
					else
						register(servers[c.server], c.tool, { exposure = "deferred" })
					end
					if not native_defer and not was_loaded and not bumped then
						ctx.tools:touch()
						bumped = true
					end
					loaded[#loaded + 1] = c.name
					lines[#lines + 1] = ("- %s: %s"):format(c.name, c.tool.description or c.tool.name)
				end
				ctx:emit("mcp/loaded", { tools = loaded })
				return {
					content = "Loaded these tools; call them from your next step:\n" .. table.concat(lines, "\n"),
					details = { loaded_tools = loaded },
				}
			end,
		})
	end

	return {
		has_tier = has_tier,
		resource_defs = resource_defs,
		register_resource_tool = register_resource_tool,
	}
end
