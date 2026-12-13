local LIMITS = {
	max_response_bytes = { 1, 5000000 },
	max_output_bytes = { 1, 1000000 },
	timeout_ms = { 1, 2147483647 },
	max_redirects = { 0, 20 },
}

return {
	name = "web-fetch-http",
	-- it registers a fetch provider on web (a mare_lib.service)
	inject = { "web" },
	config_schema = {
		max_response_bytes = {
			type = "integer",
			default = 5000000,
			desc = "Maximum raw HTTP response body size in bytes.",
		},
		max_output_bytes = {
			type = "integer",
			default = 100000,
			desc = "Maximum extracted text/markdown output size in bytes.",
		},
		timeout_ms = {
			type = "integer",
			default = 30000,
			desc = "Overall fetch request timeout in milliseconds.",
		},
		max_redirects = {
			type = "integer",
			default = 5,
			desc = "Maximum number of HTTP redirects to follow.",
		},
		redirect = {
			type = "string",
			default = "same-origin",
			desc = "Redirect policy: same-origin, follow, or manual.",
		},
		user_agent = {
			type = "string",
			default = "mare-web-fetch/1",
			desc = "User-Agent header sent on fetch requests.",
		},
		allow_private_hosts = {
			type = "list",
			items = { type = "string" },
			default = {},
			desc = "User-scoped list of private or local host patterns web_fetch may reach.",
		},
	},
	apply = function(ctx, cfg)
		local sources = type(mare.config_sources) == "function" and mare.config_sources() or nil
		if type(sources) == "table" then
			local prefix = "plugins.web-fetch-http.allow_private_hosts"
			for k, src in pairs(sources) do
				if
					(k == prefix or k:sub(1, #prefix + 1) == prefix .. ".")
					and type(src) == "table"
					and src.layer == "project"
				then
					error("allow_private_hosts is user-scoped and cannot be set in project config", 0)
				end
			end
		end
		assert(type(cfg.allow_private_hosts) == "table", "allow_private_hosts must be a list of host patterns")
		for _, host in ipairs(cfg.allow_private_hosts) do
			local core = type(host) == "string" and host:gsub("^%*%*%.", ""):gsub("^%*%.", "") or ""
			assert(
				type(host) == "string"
					and host ~= ""
					and not host:find("[%c%s]")
					and core ~= ""
					and not core:find("*", 1, true)
					and host ~= "*"
					and host ~= "**",
				"invalid allow_private_hosts entry"
			)
		end
		for key, bounds in pairs(LIMITS) do
			local val = cfg[key]
			assert(type(val) == "number" and val >= bounds[1] and val % 1 == 0, key .. " must be an integer in range")
			assert(val <= bounds[2], "fetch limit exceeds safety ceiling")
		end
		assert(
			cfg.redirect == "manual" or cfg.redirect == "follow" or cfg.redirect == "same-origin",
			"invalid redirect policy"
		)
		assert(
			cfg.user_agent == nil
				or (type(cfg.user_agent) == "string" and cfg.user_agent ~= "" and not cfg.user_agent:find("[%c]")),
			"invalid user_agent"
		)
		ctx.web:register_fetch({
			provider_id = "http-text",
			fetch = function(request, call)
				return require("web-fetch-http.fetch")(request, call, cfg)
			end,
		})
	end,
}
