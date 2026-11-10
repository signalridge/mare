-- /hotkeys: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /hotkeys (SPEC §3.2.1). Runs in the commands plugin's env.
-- Every binding with its description, plus the editor's own keys (commands.keys).
return function(_ctx)
	local lines = require("commands.keys").lines(18)
	lines[#lines + 1] = ui.Gap()
	lines[#lines + 1] = ui.Line({
		ui.Span('Change in init.lua: mare.keymap.set("editor", "<C-o>", "transcript")'):hl("MareDim"),
	})
	ui.overlay("Key bindings", ui.Lines(lines))
end
