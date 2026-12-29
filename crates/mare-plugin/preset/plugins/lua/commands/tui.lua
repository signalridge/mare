-- /tui [fullscreen|inline]: implementation of the command registered by plugins/commands.lua;
-- loaded on first use. Switches the running TUI; the choice is not saved.
local BLOCKED = {
	["transcript-open"] = "Close the transcript first, then switch the TUI mode",
	["handed-off"] = "Another program has the terminal; switch the TUI mode when it is done",
	["no-tui"] = "There is no TUI to switch",
}

return function(args)
	local function refuse(err)
		ui.notify(err, "warning")
		return false, err
	end
	local want = string.match(args or "", "^%s*(.-)%s*$")
	if want == "" then
		want = ui.caps().alternate_screen and "inline" or "fullscreen"
	elseif want ~= "fullscreen" and want ~= "inline" then
		return refuse("usage: /tui [fullscreen|inline]")
	end
	local r = ui.set_fullscreen(want == "fullscreen")
	if r.status == "blocked" then
		return refuse(BLOCKED[r.reason])
	end
	local msg = r.status == "unchanged" and ("Already in %s mode"):format(want)
		or ('%s mode for this session. To keep it, set `mare.o.terminal.alternate_screen = "%s"` in init.lua.'):format(
			want == "inline" and "Inline" or "Fullscreen",
			want == "inline" and "never" or "always"
		)
	ui.notify(msg)
	return msg
end
