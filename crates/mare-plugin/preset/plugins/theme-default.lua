-- Default theme provider; all registration/selection uses the public theme contract.
return {
	name = "theme-default",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	provide = { "theme" },
	-- a native Cordis plugin (CK-3, §14); mare events go through ctx.bus (§14.12 ①)
	cordis = true,
	inject = { "bus" },
	config_schema = {
		dirs = {
			type = "list",
			items = { type = "string" },
			desc = "Theme directories; default `<config dir>/themes`.",
		},
		flavors = { type = "map", desc = "Flavors by name." },
		colors = { type = "map", desc = "Palette overrides by base (dark / light)." },
		ratios = { type = "map", desc = "Background blend ratios." },
		blend_background = {
			type = "boolean",
			default = true,
			desc = "Blend the palette with the terminal background.",
		},
	},
	apply = function(ctx, cfg)
		require("theme-default.service")(ctx, cfg, require("theme-default.defaults"))
	end,
}
