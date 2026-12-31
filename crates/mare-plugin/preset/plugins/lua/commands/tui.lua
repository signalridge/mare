-- /tui [fullscreen|inline]: implementation of the command registered by plugins/commands.lua;
-- loaded on first use. Switches the running TUI; the choice is not saved.
local T = mare.i18n.bind("commands")
local function blocked_reason(reason)
	if reason == "transcript-open" then
		return T("Close the transcript first, then switch the TUI mode")
	elseif reason == "handed-off" then
		return T("Another program has the terminal; switch the TUI mode when it is done")
	elseif reason == "no-tui" then
		return T("There is no TUI to switch")
	end
	return tostring(reason)
end

return function(args)
	local function refuse(err)
		ui.notify(err, "warning")
		return false, err
	end
	local want = string.match(args or "", "^%s*(.-)%s*$")
	if want == "" then
		want = ui.caps().alternate_screen and "inline" or "fullscreen"
	elseif want ~= "fullscreen" and want ~= "inline" then
		return refuse(T("usage: /tui [fullscreen|inline]"))
	end
	local r = ui.set_fullscreen(want == "fullscreen")
	if r.status == "blocked" then
		return refuse(blocked_reason(r.reason))
	end
	local msg = r.status == "unchanged" and T("Already in {mode} mode", { mode = want })
		or T(
			'{mode} mode for this session. To keep it, set `mare.o.terminal.alternate_screen = "{setting}"` in init.lua.',
			{
				mode = want == "inline" and T("Inline") or T("Fullscreen"),
				setting = want == "inline" and "never" or "always",
			}
		)
	ui.notify(msg)
	return msg
end
