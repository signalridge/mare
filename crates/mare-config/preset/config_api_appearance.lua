-- Appearance core options (language, borders, icons, spinner and markdown glyphs, theme flavor), merged into
-- the `mare.options` registry by config_api.lua when it builds the registry.

return function()
	return {
		locale = {
			type = "string",
			default = "auto",
			desc = 'interface language: "auto" (the system language) or a tag such as "zh-CN", "ja", "en"; model-facing text stays English',
		},
		border = {
			type = "enum",
			choices = { "rounded", "single", "plain", "double", "thick", "hidden", "none" },
			luals_type = '"rounded"|"single"|"plain"|"double"|"thick"|"hidden"|"none"',
			default = "rounded",
			desc = "panel/popup borders: rounded|single|plain|double|thick|hidden|none",
		},
		icons = {
			type = "enum",
			choices = { "nerd", "unicode", "ascii" },
			luals_type = '"nerd"|"unicode"|"ascii"',
			desc = "icon set: nerd|unicode|ascii (default: auto-detect)",
		},
		spinner = {
			type = "table",
			desc = 'spinner glyphs: a list { "a", "b", … } or { frames = {…}, still = "•" } (still: the marker under reduce_motion); default braille',
		},
		markdown = {
			type = "table",
			desc = 'Markdown rendering: { glyphs = { bullet1 = "•", rule = "─", … }, code_line_numbers = false, math = true }',
		},
		flavor = {
			type = "string",
			default = "auto",
			desc = "theme flavor: auto (OSC 11 background query)|dark|light|installed name",
		},
		flavor_dark = {
			type = "string",
			default = "dark",
			desc = "flavor selected by auto on a dark or unknown terminal background",
		},
		flavor_light = {
			type = "string",
			default = "light",
			desc = "flavor selected by auto on a light terminal background",
		},
	}
end
