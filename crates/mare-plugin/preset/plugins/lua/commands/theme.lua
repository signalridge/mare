-- /theme [flavor]: implementation of the command registered by plugins/commands.lua; loaded on
-- first use (SPEC §3.2.1). Runs in the commands plugin's env. A picker of the theme flavors
-- (Claude Code /theme): auto (the terminal background decides), dark, light, plus flavors added
-- with `mare.plugin("theme-default", { flavors = {…} })`. The highlighted one previews live; Esc
-- restores the previous one; the choice is saved in state.json (`flavor`; init.lua still wins).
return function(ctx, args)
	local names = { "auto", "dark", "light" }
	local extra = mare.config.plugins
		and mare.config.plugins["theme-default"]
		and mare.config.plugins["theme-default"].flavors
	local more = {}
	for n in pairs(type(extra) == "table" and extra or {}) do
		if not table.find(names, n) then
			more[#more + 1] = n
		end
	end
	table.sort(more)
	for _, n in ipairs(more) do
		names[#names + 1] = n
	end
	local function apply(name, save)
		mare.o.flavor = name
		if save then
			require("mare_lib").save_state(ctx, "flavor", name, true)
			local src = (mare.config_sources() or {}).flavor
			local layer = src and src.layer
			local note = (layer and layer ~= "default" and layer ~= "state")
					and (" — note: %s sets `flavor`, which wins on the next start"):format(layer)
				or ""
			ui.notify("Theme: " .. name .. note, note ~= "" and "warning" or "info")
		end
	end
	if args ~= "" then
		if not table.find(names, args) then
			ui.notify(("Unknown flavor %q — one of %s"):format(args, table.concat(names, ", ")), "warning")
			return
		end
		apply(args, true)
		return
	end
	local before = mare.o.flavor or "auto"
	local items, sel = {}, 1
	local DESC = { auto = "follow the terminal background", dark = "Mocha-based dark", light = "Latte-based light" }
	for i, n in ipairs(names) do
		items[i] = { label = n, detail = (n == before and "current · " or "") .. (DESC[n] or "flavor package") }
		if n == before then
			sel = i
		end
	end
	local sample = ui.Lines({
		ui.Line({
			ui.Span("Heading"):hl("MareHeading"),
			ui.Span("  muted"):hl("MareMuted"),
			ui.Span("  dim"):hl("MareDim"),
		}),
		ui.Line({
			ui.Span("ok"):hl("MareSuccess"),
			ui.Span("  warning"):hl("MareWarning"),
			ui.Span("  error"):hl("MareError"),
			ui.Span("  `code`"):hl("MareInlineCode"),
		}),
		ui.Diff({ old = "local x = 1\n", new = "local x = 2\n", path = "a.lua" }),
	})
	local i = ui.select({
		title = "Theme",
		items = items,
		selected = sel,
		on_highlight = function(idx)
			if names[idx] and names[idx] ~= mare.o.flavor then
				pcall(apply, names[idx], false)
			end
			return sample
		end,
	})
	if i then
		apply(names[i], true)
	elseif mare.o.flavor ~= before then
		apply(before, false)
	end
end
