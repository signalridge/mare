-- /debug: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /debug (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx)
	local lines = {}
	local log = mare.fs.read(mare.paths.state .. "/log/mare.log") or ""
	local all = mare.text.split_lines(log)
	local from = math.max(1, #all - 99)
	lines[#lines + 1] = ui.Line({ ui.Span("log: " .. mare.paths.state .. "/log/mare.log"):hl("MareAccent") })
	for i = from, #all do
		lines[#lines + 1] = ui.Line({ ui.Span(all[i]):hl("MareMuted") })
	end
	local crashes = {}
	for _, e in ipairs(mare.fs.list(mare.paths.state .. "/log") or {}) do
		if string.match(e.name, "^crash") then
			crashes[#crashes + 1] = e.name
		end
	end
	table.sort(crashes)
	if #crashes > 0 then
		local last = crashes[#crashes]
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = ui.Line({
			ui.Span(("latest crash report (%d total): %s"):format(#crashes, last)):hl("MareError"),
		})
		local body = mare.fs.read(mare.paths.state .. "/log/" .. last) or ""
		local bl = mare.text.split_lines(body)
		for i = 1, math.min(40, #bl) do
			lines[#lines + 1] = ui.Line({ ui.Span(bl[i]):hl("MareMuted") })
		end
	else
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = ui.Line({ ui.Span("no crash reports"):hl("MareDim") })
	end
	ui.overlay("Debug", ui.Lines(lines))
end
