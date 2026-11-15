local LIMITS = {
	max_response_bytes = { 1, 5000000 },
	max_output_bytes = { 1, 1000000 },
	timeout_ms = { 1, 2147483647 },
	max_redirects = { 0, 20 },
	max_url_length = { 1, 65536 },
	max_html_tags = { 1, 100000 },
	max_html_nodes = { 1, 50000 },
	max_html_depth = { 1, 128 },
}

return {
	name = "web-fetch-http",
	inject = { "web" },
	config = {
		max_response_bytes = 5000000,
		max_output_bytes = 100000,
		timeout_ms = 30000,
		max_redirects = 5,
		redirect = "same-origin",
		user_agent = "mare-web-fetch/1",
		max_url_length = 8192,
		max_html_tags = 100000,
		max_html_nodes = 50000,
		max_html_depth = 128,
	},
	apply = function(ctx, cfg)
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
			id = "http-text",
			fetch = function(request, call)
				return require("web-fetch-http.fetch")(request, call, cfg)
			end,
		})
	end,
}
