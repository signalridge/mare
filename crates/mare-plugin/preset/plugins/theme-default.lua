-- Default theme provider; all registration/selection uses the public theme contract.
return {
	name = "theme-default",
	config_types = { dirs = "table", flavors = "table", colors = "table", ratios = "table" },
	provide = { "theme" },
	config = { dirs = nil, flavors = nil, colors = nil, ratios = nil, blend_background = true },
	apply = function(ctx, cfg)
		require("theme-default.service")(ctx, cfg, require("theme-default.defaults"))
	end,
}
