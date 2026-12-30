-- /doctor: implementation of the command registered by plugins/commands.lua; loaded on first use
-- . Runs in the commands plugin's env. The checks `mare doctor` gathers from
-- plugins (the `doctor` event: credentials, MCP servers, packages, skills …) plus what the
-- running session knows (plugin problems, config warnings, the terminal), as an overlay.
-- Directory permissions and `--fix` stay with `mare doctor`.
local T = mare.i18n.bind("commands")
return function(ctx)
	local fmt = require("commands.fmt")
	local connected = ui.connected and ui.connected()
	local T = fmt.translator(connected)
	local checks = require("commands.doctor_checks").collect(ctx)
	local display = {}
	local col_w = 16
	for i, c in ipairs(checks) do
		local name = connected and fmt.translate_doctor_name(T, c.name) or c.name
		local detail = connected and fmt.translate_doctor_detail(T, c.name, c.detail or "") or (c.detail or "")
		display[i] = { ok = c.ok, warn = c.warn, name = name, detail = detail }
		col_w = math.max(col_w, mare.text.width(name))
	end
	local lines, failed = {}, 0
	for _, c in ipairs(display) do
		local mark, style = "✓", "MareSuccess"
		if not c.ok then
			mark, style = c.warn and "!" or "✗", c.warn and "MareWarning" or "MareError"
			failed = failed + (c.warn and 0 or 1)
		end
		lines[#lines + 1] = ui.Paragraph(
			ui.Line({
				ui.Span(mark .. " "):hl(style),
				ui.Span(fmt.pad_col(c.name, col_w + 1, 1)):hl("MareAccent"),
				ui.Span(c.detail):hl(c.ok and "MareMuted" or style),
			}),
			{ ui.Span(string.rep(" ", 2 + col_w + 1)) }
		)
	end
	lines[#lines + 1] = ui.Gap()
	local summary = failed == 0 and T("All checks passed")
		or (failed == 1 and T("{n} check failed", { n = failed }) or T("{n} checks failed", { n = failed }))
	lines[#lines + 1] = ui.Paragraph(ui.Line({
		ui.Span(summary .. T(" · directory permissions and --fix: `mare doctor`")):hl("MareHint"),
	}))
	local node = ui.Lines(lines)
	if connected then
		ui.overlay(T("Doctor"), node)
	elseif mare.mode == "print" or mare.mode == "tui" then
		-- Never print() plain text when stdout carries a protocol stream (rpc/acp/json/child).
		for _, c in ipairs(checks) do
			print(("%s %s: %s"):format(c.ok and "ok" or "FAIL", c.name, c.detail or ""))
		end
	end
	return checks, ui.render_text(node, 120)
end
