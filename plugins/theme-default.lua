-- theme-default: assigns the named styles (Neovim highlight-group style). Restrained palette:
-- default fg + grays + one accent. Override any style in init.lua:
--   mare.ui.style("MareAccent", { fg = "#7aa2f7" })
--   mare.setup { theme = { MareToolName = { fg = "#7aa2f7", bold = true }, MareDim = "#5c6370" } }
-- A theme package is just a plugin like this one (plus optional component overrides).

local ACCENT = "#d7875f"
local MUTED = "#8a8a8a"
local DIM = "#6c6c6c"

local STYLES = {
	MareText = {},
	MareAccent = { fg = ACCENT },
	MareMuted = { fg = MUTED },
	MareDim = { fg = DIM },
	MareSubtle = { fg = "#4e4e4e" },
	MareBorder = { fg = "#5f5f5f" },
	MareError = { fg = "#e06c75" },
	MareWarning = { fg = "#e5c07b" },
	MareSuccess = { fg = "#98c379" },
	MareInfo = { fg = "#61afef" },
	MareUserMessage = { fg = MUTED },
	MareUserPrompt = { fg = MUTED },
	MareAssistantMarker = {},
	MareThinking = { fg = DIM, italic = true },
	MareToolName = { bold = true },
	MareToolArgs = {},
	MareToolOk = { fg = "#98c379" },
	MareToolError = { fg = "#e06c75" },
	MareToolPending = { fg = ACCENT },
	MareToolResult = { fg = MUTED },
	MareToolGutter = { fg = DIM },
	MareHeading = { fg = ACCENT, bold = true },
	MareLink = { fg = "#61afef" },
	MareInlineCode = { fg = "#c6a0f6" },
	MareCodeBlock = { bg = "#262626" },
	MareQuote = { fg = MUTED },
	MareDiffAdd = { bg = "#1f3a26" },
	MareDiffDelete = { bg = "#452125" },
	MareDiffAddText = { fg = "#98c379" },
	MareDiffDeleteText = { fg = "#e06c75" },
	MareSelection = { bg = "#3a3a3a" },
	MareSpinner = { fg = ACCENT },
	MareStatus = { fg = MUTED },
	MareStatusDim = { fg = DIM },
	MarePopupTitle = { fg = ACCENT, bold = true },
	MarePopupSelected = { fg = ACCENT, bold = true },
	MareHint = { fg = DIM },
}

return {
	name = "theme-default",
	config = {},
	apply = function()
		local set = mare.ui._raw_style or mare.ui.style
		for name, spec in pairs(STYLES) do
			set(name, spec)
		end
		for name, spec in pairs(mare.config.theme or {}) do
			set(name, type(spec) == "string" and { fg = spec } or spec)
		end
		-- explicit mare.ui.style(...) calls (init.lua, other plugins) win over the theme
		for name, spec in pairs(mare.ui._style_overrides or {}) do
			set(name, spec)
		end
	end,
}
