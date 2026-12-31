-- Runtime tree shown by /plugins tree or /plugins list.
local T = mare.i18n.bind("plugins")
return function(ctx)
	local lines = {}
	local plugins = ctx.kernel:plugins()
	local name_w = 24
	for _, p in ipairs(plugins) do
		name_w = math.max(name_w, mare.text.width(p.name) + 2)
	end
	for _, p in ipairs(plugins) do
		local pad = string.rep(" ", math.max(1, name_w - mare.text.width(p.name)))
		lines[#lines + 1] = ui.Line({
			ui.Span(p.active and "● " or "○ "):hl(p.active and "MareSuccess" or "MareDim"),
			ui.Span(p.name .. pad),
			ui.Span(p.origin):hl("MareMuted"),
		})
		-- a higher-origin plugin replaced a same-name definition
		if p.overrides then
			local what = p.overrides == "builtin" and T("built-in") or T("{origin} plugin", { origin = p.overrides })
			lines[#lines]:push(
				ui.Span(T("  overrides {what} {name}", { what = what, name = p.name })):hl("MareWarning")
			)
		end
	end
	-- plugins stuck loading, unloading or waiting past `stall_ms` (observed, not aborted)
	for _, s in ipairs(ctx.kernel:stalled()) do
		lines[#lines + 1] = ui.Line({ ui.Span("… " .. s.summary):hl("MareWarning") })
	end
	-- every recorded failure with its traceback (one Line per line), until a full /reload clears it
	for _, pr in ipairs(ctx.kernel:problems()) do
		local first = true
		for l in (tostring(pr) .. "\n"):gmatch("([^\n]*)\n") do
			lines[#lines + 1] = ui.Line({ ui.Span((first and "! " or "  ") .. l:gsub("\t", "  ")):hl("MareWarning") })
			first = false
		end
	end
	ui.overlay(T("Plugins"), ui.Lines(lines))
end
