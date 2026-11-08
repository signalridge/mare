-- theme-default: assigns the named styles (Neovim highlight-group style). Restrained palette:
-- default fg + grays + one accent. Override any style in init.lua:
--   mare.ui.style("MareAccent", { fg = "#7aa2f7" })
--   mare.setup { theme = { MareToolName = { fg = "#7aa2f7", bold = true }, MareDim = "#5c6370" } }
-- A theme package is just a plugin like this one (plus optional component overrides).
--
-- Flavors (Yazi): a dark and a light set. `mare.o.flavor = "auto"` (default) picks one from the
-- terminal background (OSC 11, queried after the first frame → event `ui/background`).

local function palette(p)
	return {
		MareText = {},
		MareAccent = { fg = p.accent },
		MareMuted = { fg = p.muted },
		MareDim = { fg = p.dim },
		MareSubtle = { fg = p.subtle },
		MareBorder = { fg = p.border },
		MareError = { fg = p.red },
		MareWarning = { fg = p.yellow },
		MareSuccess = { fg = p.green },
		MareInfo = { fg = p.blue },
		MareUserMessage = { fg = p.muted },
		MareUserPrompt = { fg = p.muted },
		MareAssistantMarker = {},
		MareThinking = { fg = p.dim, italic = true },
		MareToolName = { bold = true },
		MareToolArgs = {},
		MareToolOk = { fg = p.green },
		MareToolError = { fg = p.red },
		MareToolPending = { fg = p.accent },
		MareToolResult = { fg = p.muted },
		MareToolGutter = { fg = p.dim },
		MareHeading = { fg = p.accent, bold = true },
		MareLink = { fg = p.blue },
		MareInlineCode = { fg = p.purple },
		MareCodeBlock = { bg = p.code_bg },
		MareQuote = { fg = p.muted },
		MareDiffAdd = { bg = p.add_bg },
		MareDiffDelete = { bg = p.del_bg },
		MareDiffAddText = { fg = p.green },
		MareDiffDeleteText = { fg = p.red },
		MareDiffAddWord = { bg = p.add_word },
		MareDiffDeleteWord = { bg = p.del_word },
		MareSelection = { bg = p.selection },
		MareSpinner = { fg = p.accent },
		MareStatus = { fg = p.muted },
		MareStatusDim = { fg = p.dim },
		MarePopupTitle = { fg = p.accent, bold = true },
		MarePopupSelected = { fg = p.accent, bold = true },
		MareHint = { fg = p.dim },
		-- interface shell (SPEC §6.3.1, lazygit activeBorderColor / searchingActiveBorderColor …)
		MareBorderActive = { fg = p.accent, bold = true },
		MareBorderSearch = { fg = p.cyan, bold = true },
		MareTitle = { fg = p.accent, bold = true },
		MareSelectionInactive = { bold = true },
		MareKeyHint = { fg = p.accent },
		MareModeSafe = { fg = p.on_color, bg = p.green, bold = true },
		MareModeAuto = { fg = p.on_color, bg = p.blue, bold = true },
		MareModeYolo = { fg = "#ffffff", bg = p.alarm, bold = true },
		MareNotifyInfo = { fg = p.green, bold = true },
		MareNotifyWarn = { fg = p.yellow, bold = true },
		MareNotifyError = { fg = p.red, bold = true },
		MareScrollbar = { fg = p.muted },
		-- file types (Yazi filetype): completion items, read/edit summaries
		MareFileDir = { fg = p.blue, bold = true },
		MareFileCode = { fg = p.accent },
		MareFileDoc = { fg = p.text },
		MareFileConfig = { fg = p.yellow },
		MareFileMedia = { fg = p.purple },
		MareFileArchive = { fg = p.red },
		MareFileDefault = {},
	}
end

local FLAVORS = {
	dark = palette({
		accent = "#d7875f",
		muted = "#8a8a8a",
		dim = "#6c6c6c",
		subtle = "#4e4e4e",
		border = "#5f5f5f",
		text = "#d0d0d0",
		red = "#e06c75",
		yellow = "#e5c07b",
		green = "#98c379",
		blue = "#61afef",
		cyan = "#56b6c2",
		purple = "#c6a0f6",
		alarm = "#d73a49",
		on_color = "#1c1c1c",
		code_bg = "#262626",
		add_bg = "#1f3a26",
		del_bg = "#452125",
		add_word = "#2e5c3a",
		del_word = "#6e3036",
		selection = "#3a3a3a",
	}),
	light = palette({
		accent = "#b5532a",
		muted = "#6a6a6a",
		dim = "#8a8a8a",
		subtle = "#b8b8b8",
		border = "#a8a8a8",
		text = "#303030",
		red = "#c0392b",
		yellow = "#9a6a00",
		green = "#2e7d32",
		blue = "#1f6fc5",
		cyan = "#00838f",
		purple = "#7b4bb7",
		alarm = "#c62828",
		on_color = "#ffffff",
		code_bg = "#f0f0f0",
		add_bg = "#dcf5e0",
		del_bg = "#fbe0e0",
		add_word = "#a8e0b0",
		del_word = "#f3b0b0",
		selection = "#dcdcdc",
	}),
}

return {
	name = "theme-default",
	config = {
		-- flavor packages can add sets here: mare.plugin("theme-default", { flavors = { ... } })
		flavors = nil,
	},
	apply = function(ctx, cfg)
		local set = mare.ui.theme_style
		local flavors = cfg.flavors or FLAVORS
		local function apply(name)
			for sname, spec in pairs(flavors[name] or flavors.dark) do
				set(sname, spec)
			end
			for sname, spec in pairs(mare.config.theme or {}) do
				set(sname, type(spec) == "string" and { fg = spec } or spec)
			end
			-- explicit mare.ui.style(...) calls (init.lua, other plugins) win over the theme
			for sname, spec in pairs(mare.ui.style_overrides()) do
				set(sname, spec)
			end
		end
		local function wanted()
			local f = (mare.o and mare.o.flavor) or mare.config.flavor or "auto"
			return f
		end
		local detected = nil -- "dark" | "light" from ui/background
		local function current()
			local f = wanted()
			if f == "auto" then
				return detected or "dark"
			end
			return f
		end
		apply(current())
		ctx:on("ui/background", function(ev)
			detected = ev and ev.dark == false and "light" or "dark"
			if wanted() == "auto" then
				apply(current())
			end
		end)
		ctx:on("option/changed", function(ev)
			-- mare.o.theme = { MareX = ... } takes effect on the next frame (SPEC §9.1)
			if ev.name == "theme" and type(ev.value) == "table" then
				for name, spec in pairs(ev.value) do
					set(name, type(spec) == "string" and { fg = spec } or spec)
				end
			elseif ev.name == "flavor" then
				apply(current())
			end
		end)
	end,
}
