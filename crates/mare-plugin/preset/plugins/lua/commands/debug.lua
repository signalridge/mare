-- /debug: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /debug. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
return function(ctx)
	local connected = ui.connected and ui.connected()
	local T = require("commands.fmt").translator(connected)
	local lines = {}
	local log = mare.paths.log .. "/mare.log"
	lines[#lines + 1] = ui.Line({ ui.Span(T("log: {path}", { path = log })):hl("MareAccent") })
	local window = mare.fs.read_window(log, { offset = 1, limit = 1 })
	if window then
		window = mare.fs.read_window(log, { offset = math.max(1, window.total - 99), limit = 100 })
	end
	if window then
		for _, line in ipairs(window.lines) do
			lines[#lines + 1] = ui.Line({ ui.Span(line):hl("MareMuted") })
		end
	else
		lines[#lines + 1] = ui.Line({ ui.Span(T("no log yet ({path})", { path = log })):hl("MareDim") })
	end

	local crashes = {}
	for _, e in ipairs(mare.fs.list(mare.paths.crashes) or {}) do
		if e.kind == "dir" and string.match(e.name, "^%d+$") then
			crashes[#crashes + 1] = e.name
		end
	end
	table.sort(crashes, function(a, b)
		return tonumber(a) > tonumber(b)
	end)
	lines[#lines + 1] = ui.Gap()
	if #crashes > 0 then
		lines[#lines + 1] = ui.Line({
			ui.Span(T("crash reports: {n} (newest first)", { n = #crashes })):hl("MareError"),
		})
		for i = 1, math.min(5, #crashes) do
			local report = mare.paths.crashes .. "/" .. crashes[i] .. "/report.txt"
			local missing = mare.fs.exists(report) and "" or T(" (no report.txt)")
			local date = os.date("%Y-%m-%d %H:%M:%S", tonumber(crashes[i]) // 1000)
			lines[#lines + 1] = ui.Line({ ui.Span(date .. "  " .. report .. missing):hl("MareMuted") })
		end
		lines[#lines + 1] = ui.Gap()
		local report = mare.paths.crashes .. "/" .. crashes[1] .. "/report.txt"
		local body = mare.fs.read_window(report, { offset = 1, limit = 40 })
		for _, line in ipairs(body and body.lines or {}) do
			lines[#lines + 1] = ui.Line({ ui.Span(line):hl("MareMuted") })
		end
	else
		lines[#lines + 1] =
			ui.Line({ ui.Span(T("no crash reports ({path})", { path = mare.paths.crashes })):hl("MareDim") })
	end
	local node = ui.Lines(lines)
	local headless_client = (mare.mode == "rpc" or mare.mode == "acp") and not connected
	if not headless_client then
		ui.overlay(T("Debug"), node)
	end
	return ui.render_text(node, 120)
end
