-- /hotkeys: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /hotkeys (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx)
	local lines = {}
	for _, k in ipairs(mare.keymap.list()) do
		lines[#lines + 1] = ui.Line({
			ui.Span(("%-14s"):format(k.key)):hl("MareAccent"),
			ui.Span(k.desc or ""):hl("MareMuted"),
		})
	end
	lines[#lines + 1] = ui.Gap()
	lines[#lines + 1] = ui.Line({
		ui.Span('Change in init.lua: mare.keymap.set("editor", "<C-o>", "transcript")'):hl("MareDim"),
	})
	ui.overlay("Key bindings", ui.Lines(lines))
end
