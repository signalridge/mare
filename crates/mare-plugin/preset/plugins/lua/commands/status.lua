-- /status: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /status (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx)
	local m = ctx.llm and ctx.llm:current()
	local s = ctx.session and ctx.session:info() or {}
	local p = m and ctx.llm:provider(m.provider)
	local function row(k, v)
		return ui.Line({ ui.Span(("%-12s"):format(k)):hl("MareMuted"), tostring(v or "—") })
	end
	local dirs = mare.workspace and table.concat(mare.workspace.dirs(), ", ") or mare.cwd
	local lines = {
		row("version", "mare " .. mare.version),
		row("model", m and m.ref or "none (/login, /model)"),
		row("effort", ctx.llm and ctx.llm:effort() or nil),
		row("auth", p and p.auth_mode and p.auth_mode() or (p and "configured") or nil),
		row("session", (s.name and (s.name .. "  ") or "") .. (s.id or "")),
		row("file", s.path or "(not saved yet)"),
		row("directory", dirs),
		row("plugins", #ctx:plugins()),
	}
	-- every provider's login: method, account (masked), OAuth expiry, and sources that
	-- are set but overridden (SPEC §3.3.2; Codex login.rs:424-469)
	if ctx.llm and ctx.llm.status_lines then
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = ui.Line({ ui.Span("Logins"):hl("MareTitle") })
		for _, l in ipairs(ctx.llm:status_lines()) do
			lines[#lines + 1] = ui.Line({
				ui.Span(l.text):hl(l.warning and "MareWarning" or (l.logged_in and "MareText" or "MareMuted")),
			})
		end
	end
	ui.overlay("Status", ui.Lines(lines))
end
