-- provider-opencode-go.provider: the `opencode-go` provider — catalogue, credentials, the route
-- of each model (llm/routes), each route's endpoint and the hand-off to that route's wire. Part
-- of the `provider-opencode-go` plugin (plugins/provider-opencode-go.lua), loaded in its apply.
return function(D)
	local ctx, cfg, llm = D.ctx, D.cfg, D.llm
	local NAME, LABEL, ENVS = "opencode-go", "opencode Go", { "OPENCODE_API_KEY" }

	-- the old place of this provider's settings: `mare.plugin("provider-openai", { opencode_go =
	-- { base_url, session_header, drop_fields, custom_tools } })`, still read (base_url is the
	-- responses route's full address) with a deprecation warning
	local legacy = ((mare.config.plugins or {})["provider-openai"] or {}).opencode_go
	legacy = type(legacy) == "table" and legacy or {}
	local deprecated
	if next(legacy) ~= nil then
		deprecated = 'mare.plugin("provider-openai", { opencode_go = … }) is deprecated: use '
			.. 'mare.plugin("provider-opencode-go", { … }) (its `opencode_go.base_url` is the responses route\'s address)'
		ctx:log("warn", deprecated)
	end
	local session_header = legacy.session_header or cfg.session_header
	local custom_tools = legacy.custom_tools == true or cfg.custom_tools == true

	local function routes()
		local out = {}
		for name, rc in pairs(type(cfg.routes) == "table" and cfg.routes or {}) do
			if type(rc) == "table" then
				out[name] = rc
			end
		end
		return out
	end
	local function route_names()
		local names = {}
		for name in pairs(routes()) do
			names[#names + 1] = name
		end
		table.sort(names)
		return table.concat(names, ", ")
	end

	local function api_key()
		return llm:api_key(NAME, ENVS)
	end

	-- the responses route's base (…/openai/v1): the legacy address, then `mare.provider(
	-- "opencode-go", { base_url })` (which has always meant this address), then the gateway's
	local function responses_base(rc)
		return legacy.base_url or llm:base_url(NAME, cfg.base_url .. (rc.path or "/openai/v1"))
	end

	--- the address of `route` without the wire's own path (the responses route keeps its legacy
	--- and `mare.provider` addresses)
	local function route_base(route, rc)
		if route == "responses" then
			return responses_base(rc)
		end
		return cfg.base_url .. (rc.path or "")
	end

	--- the address of `route`: its base and the wire's path (`describe`); nil while the wire
	--- isn't registered
	local function route_url(route, rc)
		local d = llm:describe_wire(rc.wire)
		return d and (route_base(route, rc) .. (d.path or ""))
	end

	--- the endpoint of `route` for the request (the wire's `endpoint` table): the same fields
	--- on every route; the gateway takes the key as Bearer unless the route says otherwise
	local function endpoint(route, rc, req, key)
		local e = {
			provider = NAME,
			label = LABEL,
			route = route,
			url = route_url(route, rc),
			key = key,
			auth = rc.auth or "bearer",
			transport = "auto",
			headers = {},
			session_header = session_header,
			drop_fields = rc.drop_fields or (route == "responses" and legacy.drop_fields) or {},
			custom_tools = custom_tools,
		}
		if session_header and req.session_id then
			e.headers[session_header] = req.session_id
		end
		local m = req.model
		if m.replay_unsigned_thinking ~= nil then
			e.replay_unsigned_thinking = m.replay_unsigned_thinking
		else
			e.replay_unsigned_thinking = rc.replay_unsigned_thinking == true
		end
		return e
	end

	--- why `model` can't be sent on its route, or nil: the route isn't configured, or its wire's
	--- plugin is disabled / failed (only the models on that route are refused, SPEC §3.3 "归咎要精确")
	local function unavailable_for(model)
		local route, src = llm:route_of(model)
		local rc = route and routes()[route]
		if not rc then
			return ("provider %s has no route %s (chosen by %s; configured: %s)"):format(
				NAME,
				tostring(route),
				tostring(src),
				route_names()
			)
		end
		if llm:wire(rc.wire) then
			return nil
		end
		-- the plugin declaring the wire (`wires = { … }` in its definition), even while it is off
		local plugin = llm:wire_owner(rc.wire)
		local why
		local st = plugin and mare.plugins and mare.plugins.status(plugin)
		if st and st.disabled then
			why = ("plugin %s is disabled"):format(plugin)
		elseif st and st.failure then
			why = ("plugin %s failed: %s"):format(plugin, tostring(st.failure.summary))
		end
		return ("provider %s route %s unavailable (%s)"):format(
			NAME,
			route,
			why or ("no plugin provides the %s wire"):format(tostring(rc.wire))
		)
	end

	-- the gateway's 400 MissingSessionID is a configuration error on either route
	local function map_error(err)
		local msg = type(err) == "table" and tostring(err.message or "") or tostring(err)
		if msg:find("MissingSessionID", 1, true) then
			local e = type(err) == "table" and err or { message = msg }
			e.kind, e.retryable = "invalid", false
			e.message = msg
				.. (" — the gateway wants a %s header on every request (session_header)"):format(
					tostring(session_header)
				)
			return e
		end
		return err
	end

	local function stream(req, sink)
		local key = api_key()
		if not key then
			error({
				message = "opencode Go is not configured: run /login opencode-go or set OPENCODE_API_KEY",
				retryable = false,
				kind = "auth",
			})
		end
		local why = unavailable_for(req.model)
		if why then
			error({ message = why, retryable = false, kind = "invalid" })
		end
		local route = req._routes and req._routes.gateway or llm:route_of(req.model)
		local rc = routes()[route]
		local wire = llm:wire(rc.wire)
		local ok, msg = pcall(wire, endpoint(route, rc, req, key), req, sink)
		if not ok then
			error(map_error(msg), 0)
		end
		msg.route = route
		return msg
	end

	-- the Anthropic route's effort mapping for the gateway's models: adaptive thinking with
	-- output_config.effort, as Claude Code sends glm through this gateway (a local capture);
	-- off disables thinking (prompt design §5.3). The match outranks provider-anthropic's
	-- route-wide rules inside the provider layer.
	llm:define_params({
		match = NAME .. "/*",
		route = "anthropic",
		define = {
			effort = {
				options = { { value = "off", wire = { anthropic = { ["thinking.type"] = "disabled" } } } },
				wire = { anthropic = { ["thinking.type"] = "adaptive", ["output_config.effort"] = "$value" } },
			},
		},
	})

	local configured = {}
	for name, rc in pairs(routes()) do
		configured[name] = rc
	end

	llm:register_provider({
		name = NAME,
		label = LABEL,
		models_dev = "opencode",
		login = function(lio)
			llm:login_api_key(NAME, "opencode Go API key", lio)
		end,
		list_models = function()
			local key = api_key()
			if not key then
				return nil
			end
			local resp = mare.http.request({
				method = "GET",
				url = responses_base(routes().responses or {}) .. "/models",
				headers = { authorization = "Bearer " .. key, accept = "application/json" },
				timeout_ms = 15000,
			})
			if not resp.ok then
				error(("%s GET /models: HTTP %s"):format(NAME, tostring(resp.status)))
			end
			local j = resp:json() or {}
			local out = {}
			for _, m in ipairs(type(j.data) == "table" and j.data or {}) do
				if type(m) == "table" and type(m.id) == "string" then
					out[#out + 1] = { id = m.id, name = type(m.name) == "string" and m.name or nil }
				end
			end
			return out
		end,
		login_label = "opencode Go subscription (API key)",
		default_model = "glm-5.3-flash",
		default_context = 1000000,
		default_max_output = 32000,
		-- shared by both routes: Responses call ids and Anthropic's ^[a-zA-Z0-9_-]+$ (the
		-- Anthropic wire cleans other characters) are at most 64 characters
		tool_id_policy = { max = 64 },
		default_reasoning = true,
		is_configured = function()
			return llm:has_api_key(NAME, ENVS)
		end,
		auth_mode = function()
			return llm:has_api_key(NAME, ENVS) and "api_key" or nil
		end,
		-- per-model routes (llm/routes)
		route = cfg.default_route or "responses",
		routes = configured,
		model_routes = cfg.model_routes,
		models_dev_routes = cfg.models_dev_routes == true,
		unavailable_for = unavailable_for,
		deprecated = deprecated,
		stream = stream,
		models = {
			-- models.dev (2026-11): billed against the Go subscription (billing_source "go"). No
			-- `route`: every built-in model stays on the default (responses) route
			{
				id = "glm-5.3-flash",
				name = "GLM 5.3 Flash",
				context_window = 1000000,
				max_output = 131072,
				reasoning = true,
				-- the model layer's default effort (prompt design §1.5.2): medium, chosen by the
				-- glm A/B — high wins on quality, but with the default prompt it multiplies
				-- thinking and cost (~4-5x, one 19-minute runaway); `/effort high` when wanted
				params = { effort = "medium" },
				cost = { input = 0.15, output = 0.50, cache_read = 0.03, cache_write = 0 },
			},
			{
				id = "deepseek-v4.1-flash",
				name = "DeepSeek V4.1 Flash",
				context_window = 1000000,
				max_output = 384000,
				reasoning = true,
				-- DeepSeek V4's levels are low|high|max (off → "none"); max is sent as max, never
				-- collapsed to high, and xhigh maps to max as DeepSeek's own API reads it. The
				-- reasoning comes back as a summary-only reasoning item, which the gateway turns
				-- back into `reasoning_content` when it is replayed (interleaved thinking).
				efforts = { "off", "low", "high", "max" },
				effort_map = { xhigh = "max" },
				cost = { input = 0.15, output = 0.60, cache_read = 0.003, cache_write = 0 },
			},
			-- still served by /models but no longer in the Go docs' model list
			{
				id = "crouton-alpha-free",
				name = "Crouton Alpha (free)",
				context_window = 1000000,
				max_output = 32000,
				reasoning = true,
				cost = { input = 0, output = 0, cache_read = 0, cache_write = 0 },
			},
		},
	})

	-- `mare doctor` / `/doctor`: each route's address and wire, and the deprecated config (a
	-- route whose wire isn't registered shows its base address)
	ctx:on("doctor", function(checks)
		local parts = {}
		for name, rc in pairs(routes()) do
			local url = route_url(name, rc)
			parts[#parts + 1] = ("%s → %s (%s%s)"):format(
				name,
				url or route_base(name, rc),
				tostring(rc.wire),
				url and "" or ", unavailable"
			)
		end
		table.sort(parts)
		checks[#checks + 1] = {
			name = "opencode Go routes",
			ok = deprecated == nil,
			warn = deprecated ~= nil,
			detail = table.concat(parts, "; ") .. (deprecated and (" · " .. deprecated) or ""),
		}
	end)
end
