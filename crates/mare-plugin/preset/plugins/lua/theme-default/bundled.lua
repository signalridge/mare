-- Built-in bundled syntax theme registry aggregator for theme-default.
-- Each theme family lives in its own data module (<=750 lines) with exact upstream license headers;
-- see THIRD_PARTY_NOTICES.md and licenses/ for per-theme upstream notices.

local function ansi_pair(item)
	return {
		name = item.name,
		label = item.label,
		variants = {
			dark = { base = "dark", palette = {}, syntax = item.doc },
			light = { base = "light", palette = {}, syntax = item.doc },
		},
	}
end

local out = {}
local function append(items)
	for _, item in ipairs(items) do
		out[#out + 1] = item.doc and ansi_pair(item) or item
	end
end

append(require("theme-default.bundled_ansi"))
append(require("theme-default.bundled_base16_256"))
out[#out + 1] = require("theme-default.bundled_base16_eighties")
out[#out + 1] = require("theme-default.bundled_base16_mocha")
out[#out + 1] = require("theme-default.bundled_base16_ocean_dark")
out[#out + 1] = require("theme-default.bundled_base16_ocean_light")
out[#out + 1] = require("theme-default.bundled_inspired_github_b")
out[#out + 1] = require("theme-default.bundled_dark_neon_b")
append(require("theme-default.bundled_codex_models"))

return out
