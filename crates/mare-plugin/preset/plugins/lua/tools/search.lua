-- Generic deferred-tool discovery and owner-bound search sources.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local tools, loaded = D.registry.tools, D.registry.loaded
	local native_defer, excluded = D.registry.native_defer, D.registry.excluded
	local sources, sequence = {}, 0

	function tools.register_search_source(_, caller, def)
		assert(type(def) == "table" and type(def.prepare) == "function", "search source requires prepare")
		sequence = sequence + 1
		local id = sequence
		sources[id] = def.prepare
		local function remove()
			if sources[id] then
				sources[id] = nil
				tools:invalidate(ctx)
			end
		end
		remove = require("mare_lib").owned(caller, remove, "tool search source")
		tools:invalidate(ctx)
		return remove
	end

	local function catalog()
		local out = {}
		for _, def in ipairs(tools.list(tools, ctx)) do
			-- a tool the user excluded is never declared, so it is never reported as loaded
			-- (Kimi Code toolSelectService.test.ts:1291 reports such names as policy-denied)
			if def.exposure == "deferred" and not excluded(def.name) then
				out[#out + 1] = def
			end
		end
		table.sort(out, function(a, b)
			return a.name < b.name
		end)
		return out
	end

	tools.register(tools, ctx, "tool_search", {
		description = "Find tools that aren't loaded yet and load them. Query with keywords "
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
		enabled = function()
			return next(sources) ~= nil or #catalog() > 0
		end,
		summary = function(a)
			return tostring(a.query or "")
		end,
		execute = function(a)
			for i = 1, sequence do
				local prepare = sources[i]
				if prepare then
					local ok, err = pcall(prepare)
					if not ok then
						mare.log("warn", "tool search source: " .. tostring(err))
					end
				end
			end
			local q = tostring(a.query or "")
			local limit = tonumber(a.max_results) or cfg.search_results or 5
			local all, hits = catalog(), {}
			local sel = q:match("^%s*select:(.+)$")
			if sel then
				for want in sel:gmatch("[^,%s]+") do
					for _, def in ipairs(all) do
						local aliases = def.search and def.search.aliases or {}
						if def.name == want or table.find(aliases, want) then
							hits[#hits + 1] = def
						end
					end
				end
			else
				local words = {}
				for w in q:lower():gmatch("[%w_%-]+") do
					words[#words + 1] = w
				end
				local scored = {}
				for _, def in ipairs(all) do
					local search = def.search or {}
					local name = (def.name .. " " .. table.concat(search.aliases or {}, " ")):lower()
					local description = type(def.description) == "string" and def.description or ""
					local desc = (description .. " " .. (search.text or "")):lower()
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
						scored[#scored + 1] = { def = def, score = score }
					end
				end
				table.sort(scored, function(x, y)
					return x.score > y.score or (x.score == y.score and x.def.name < y.def.name)
				end)
				for i = 1, math.min(limit, #scored) do
					hits[#hits + 1] = scored[i].def
				end
			end
			if #hits == 0 then
				return { content = ("No tools match %q (%d deferred tools known)."):format(q, #all) }
			end
			local llm = D.svc.llm
			local model = llm and llm:current() or nil
			local native = native_defer(model)
			local lines, names, bumped = {}, {}, false
			for _, def in ipairs(hits) do
				local was_loaded = loaded[def.name] == true
				loaded[def.name] = true
				if not native and not was_loaded and not bumped then
					tools:touch(ctx)
					bumped = true
				end
				names[#names + 1] = def.name
				local description = type(def.description) == "string" and def.description or ""
				lines[#lines + 1] = ("- %s: %s"):format(def.name, description)
			end
			ctx.bus:emit("tools/loaded", { tools = names })
			return {
				content = "Loaded these tools; call them from your next step:\n" .. table.concat(lines, "\n"),
				details = { loaded_tools = names },
			}
		end,
	})
end
