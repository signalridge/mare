-- llm.catalog: model overrides, the cached provider model lists, models.dev and catalogue refresh;
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local providers, models, overrides, llm = D.providers, D.models, D.overrides, D.llm

	--- `max_output_default`: the model's max_output is the provider's fallback, not a known limit
	--- (the Responses wire then sends no output cap); a configured max_output clears it
	local function apply_overrides(m)
		local p = m.provider and providers[m.provider]
		if p and p.defer_loading == true and m.defer_loading == nil then
			m.defer_loading = true
		end
		if p and type(p.model_defaults) == "table" then
			-- apply from most specific (last) to least specific for fields left unset on the model
			local matches = D.matching_model_globs(p.model_defaults, m, true)
			for i = #matches, 1, -1 do
				local defaults = matches[i].value
				if type(defaults) == "table" then
					for k, v in pairs(defaults) do
						if m[k] == nil then
							m[k] = v
						end
					end
				end
			end
		end
		local o = overrides[m.ref]
		if o then
			for k, v in pairs(o) do
				m[k] = v
			end
			if o.max_output ~= nil then
				m.max_output_default = nil
			end
		end
		local derived = D.lib.model_images(m)
		if derived ~= nil then
			m.images = derived
		end
		return m
	end

	-- model catalogue: listed models only add to the static table (never replace an entry)
	local catalog_dir = mare.paths.state .. "/models-cache"
	local function catalog_path(name)
		return ("%s/%s.json"):format(catalog_dir, (name:gsub("[^%w_%-]", "_")))
	end
	local function read_catalog(name)
		local ok, j = pcall(function()
			return mare.json.decode(mare.fs.read(catalog_path(name)) or "")
		end)
		return ok and type(j) == "table" and type(j.models) == "table" and j or nil
	end
	--- a listed model keeps what the listing (merged with models.dev) says — reasoning, efforts,
	--- input modalities, price, limits; only what nobody knows gets the conservative defaults.
	--- A static entry is never replaced; an earlier listed one is (fresher metadata).
	local function add_listed(p, list, replace)
		local added, removed = 0, 0
		if replace then
			local keep = {}
			for _, l in ipairs(list or {}) do
				if type(l) == "table" and type(l.id) == "string" then
					keep[p.name .. "/" .. l.id] = true
				end
			end
			for ref, m in pairs(models) do
				if m.provider == p.name and m.listed and not keep[ref] then
					models[ref] = nil
					removed = removed + 1
				end
			end
		end
		for _, l in ipairs(list or {}) do
			local ref = type(l) == "table" and type(l.id) == "string" and (p.name .. "/" .. l.id)
			if ref and (not models[ref] or models[ref].listed) then
				if not models[ref] then
					added = added + 1
				end
				local images
				if type(l.images) == "boolean" then
					images = l.images
				end
				models[ref] = apply_overrides({
					id = l.id,
					name = l.name or l.id,
					provider = p.name,
					ref = ref,
					listed = true,
					hidden = l.hidden == true or nil,
					context_window = tonumber(l.context_window) or p.default_context or 128000,
					max_output = tonumber(l.max_output) or p.default_max_output or 16384,
					max_output_default = tonumber(l.max_output) == nil or nil,
					reasoning = l.reasoning,
					reasoning_summary = l.reasoning_summary,
					verbosity = type(l.verbosity) == "string" and l.verbosity or nil,
					truncation = type(l.truncation) == "table" and l.truncation or nil,
					efforts = type(l.efforts) == "table" and l.efforts or nil,
					default_effort = type(l.default_effort) == "string" and l.default_effort or nil,
					edit_tool = type(l.edit_tool) == "string" and l.edit_tool or nil,
					input = type(l.input) == "table" and l.input or nil,
					images = images,
					cost = type(l.cost) == "table" and l.cost or nil,
					-- models.dev's wire protocol for the model (llm/routes layer 4)
					protocol = type(l.protocol) == "string" and l.protocol or nil,
				})
			end
		end
		return added, removed
	end

	-- models.dev v1 SDK packages → wire protocols (the v2 protocol keys; pi
	-- catalog/providers/opencode.ts:46-76 maps them the same way)
	local NPM_PROTOCOL = {
		["@ai-sdk/openai"] = "responses",
		["@ai-sdk/anthropic"] = "messages",
		["@ai-sdk/openai-compatible"] = "chat-completions",
		["@ai-sdk/google"] = "generate-content",
	}

	-- models.dev (SPEC §3.3.2; the source pi / opencode use for their catalogues): only read
	-- when a provider list is refreshed (background), never on the startup path
	local mdev_path = catalog_dir .. "/models.dev.json"
	local mdev_mem
	local function models_dev(force)
		if cfg.models_dev == false then
			return nil
		end
		local c = mdev_mem
		if not c then
			local ok, j = pcall(function()
				return mare.json.decode(mare.fs.read(mdev_path) or "")
			end)
			c = ok and type(j) == "table" and type(j.providers) == "table" and j or nil
		end
		local age = c and (os.time() - (tonumber(c.fetched_at) or 0)) * 1000 or math.huge
		-- development builds (tests) don't reach the real models.dev unless pointed elsewhere
		local default_url = cfg.models_dev_url == "https://models.dev/api.json"
		if (force or age >= (cfg.catalog_refresh_ms or 0)) and not (mare.debug_build and default_url) then
			local ok, r = pcall(mare.http.request, { method = "GET", url = cfg.models_dev_url, timeout_ms = 15000 })
			local j = ok and r.ok and r:json()
			if type(j) == "table" then
				local trimmed = {}
				for _, p in pairs(providers) do
					local pid = p.models_dev or p.name
					local pv = j[pid]
					if type(pv) == "table" and type(pv.models) == "table" then
						local ms = {}
						for id, e in pairs(pv.models) do
							if type(e) == "table" then
								-- a model's own `provider.npm` overrides the provider's
								local npm = type(e.provider) == "table" and e.provider.npm or pv.npm
								ms[id] = {
									protocol = NPM_PROTOCOL[npm or ""],
									name = e.name,
									reasoning = e.reasoning,
									limit = e.limit,
									input = type(e.modalities) == "table" and e.modalities.input or nil,
									cost = e.cost,
								}
							end
						end
						trimmed[pid] = ms
					end
				end
				c = { fetched_at = os.time(), providers = trimmed }
				if mare.mode ~= "child" then
					pcall(mare.fs.write, mdev_path, mare.json.encode(c), { atomic = true })
				end
			elseif not ok or not (r and r.ok) then
				mare.log("info", "models.dev: " .. tostring(ok and r.status or r))
			end
		end
		mdev_mem = c
		return c
	end
	--- fill what a listing didn't say from a models.dev entry (never overriding the listing)
	local function enrich(l, e)
		if type(e) ~= "table" then
			return
		end
		local lim = type(e.limit) == "table" and e.limit or {}
		l.name = l.name or (type(e.name) == "string" and e.name or nil)
		l.context_window = l.context_window or tonumber(lim.context)
		l.max_output = l.max_output or tonumber(lim.output)
		l.protocol = l.protocol or (type(e.protocol) == "string" and e.protocol or nil)
		if l.reasoning == nil and e.reasoning ~= nil then
			l.reasoning = e.reasoning == true
		end
		if l.input == nil and type(e.input) == "table" then
			local inp = {}
			for _, x in ipairs(e.input) do
				if x == "text" or x == "image" then
					inp[#inp + 1] = x
				end
			end
			l.input = #inp > 0 and inp or nil
		end
		if l.cost == nil and type(e.cost) == "table" then
			l.cost = {
				input = tonumber(e.cost.input),
				output = tonumber(e.cost.output),
				cache_read = tonumber(e.cost.cache_read),
				cache_write = tonumber(e.cost.cache_write),
			}
		end
	end

	local function is_array(t)
		if type(t) ~= "table" then
			return false
		end
		local n = #t
		local count = 0
		for k in pairs(t) do
			if type(k) ~= "number" or k < 1 or k > n or k % 1 ~= 0 then
				return false
			end
			count = count + 1
		end
		return count == n
	end

	-- model catalogue refresh: in the background after ui/ready (never on the startup path),
	-- for providers whose cache is older than catalog_refresh_ms; a failure keeps what's there
	function llm.refresh_models(_, _, name, opts)
		local p = providers[name]
		if not (p and p.list_models) then
			return 0
		end
		local list = p.list_models()
		if not is_array(list) then
			return 0
		end
		local md = models_dev(opts and opts.force)
		local pm = md and md.providers[p.models_dev or name]
		for _, l in ipairs(list) do
			if type(l) == "table" and type(l.id) == "string" then
				enrich(l, pm and pm[l.id])
			end
		end
		if mare.mode ~= "child" then
			mare.fs.write(
				catalog_path(name),
				mare.json.encode({ fetched_at = os.time(), models = list }),
				{ atomic = true }
			)
		end
		local added, removed = add_listed(p, list, true)
		if added > 0 or removed > 0 then
			ctx.bus:emit("llm/providers-changed")
		end
		return added
	end
	--- refresh_catalog{ name?, min_age_ms?, force?, configured?, on_open? } -> { [provider] = added | err }:
	--- the lists older than min_age_ms (default catalog_refresh_ms); `configured` only the
	--- providers with credentials (a listing needs them). Refresh points (SPEC §3.3.2): after
	--- ui/ready, after /login, when /model opens, `mare models refresh`.
	function llm.refresh_catalog(_, caller, opts)
		opts = opts or {}
		local out = {}
		local min_age = opts.force and 0
			or opts.min_age_ms
			or (opts.on_open and cfg.catalog_open_refresh_ms)
			or cfg.catalog_refresh_ms
			or 0
		if opts.force then
			pcall(models_dev, true) -- once for all providers
		end
		for name, p in pairs(providers) do
			local wanted = p.list_models
				and (not opts.name or opts.name == name)
				and (not opts.configured or not p.is_configured or p.is_configured())
			local c = wanted and read_catalog(name)
			local age = c and (os.time() - (tonumber(c.fetched_at) or 0)) * 1000 or math.huge
			if wanted and age >= min_age then
				local ok, res = pcall(llm.refresh_models, llm, caller, name)
				out[name] = ok and res or tostring(res)
				if not ok then
					mare.log("info", ("model catalogue %s: %s"):format(name, tostring(res)))
				end
			end
		end
		return out
	end

	return { apply_overrides = apply_overrides, read_catalog = read_catalog, add_listed = add_listed }
end
