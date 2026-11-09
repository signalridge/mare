-- /plugins: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /plugins (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx)
	local lines = {}
	for _, p in ipairs(ctx:plugins()) do
		lines[#lines + 1] = ui.Line({
			ui.Span(p.active and "● " or "○ "):hl(p.active and "MareSuccess" or "MareDim"),
			ui.Span(("%-24s"):format(p.name)),
			ui.Span(p.origin):hl("MareMuted"),
		})
	end
	for _, pr in ipairs(ctx:problems()) do
		lines[#lines + 1] = ui.Line({ ui.Span("! " .. pr):hl("MareWarning") })
	end
	ui.overlay("Plugins", ui.Lines(lines))
end
