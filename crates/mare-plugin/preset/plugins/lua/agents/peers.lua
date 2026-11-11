-- agents.peers: the Peers tab of /agents (agents-ui sessions.md §2.4, user decision 2026-11-12):
-- the other mare sessions on this machine from the peer registry (SPEC §5.11) — name, directory,
-- busy or idle (the unified status, §5.10), messages held for that user's answer
-- (`plugins.status.held`) and the session open there (`plugins.session`). Read-only here; Enter
-- hands over to `/peers` (the peers plugin, mare-plugins) to message it.
return function(ctx)
	local M = {}

	local STATE = {
		working = { "●", "MareAccent" },
		blocked = { "◐", "MareWarning" },
		idle = { "○", "MareDim" },
	}

	--- the tab's items and their actions
	function M.items(list)
		local items, map = {}, {}
		for _, p in ipairs(list) do
			local state = p.status.state or "idle"
			local sym, hl = (STATE[state] or STATE.idle)[1], (STATE[state] or STATE.idle)[2]
			local word = state
			if (p.held or 0) > 0 then
				sym, hl = "!", "MareError"
				word = ("%d held"):format(p.held)
			end
			local dir = p.cwd and ui.display_path(p.cwd, 30) or ""
			local detail = word .. (dir ~= "" and ("  " .. dir) or "")
			items[#items + 1] = {
				id = "peer/" .. tostring(p.pid),
				label = p.name,
				detail = detail .. (p.session.name and ("  " .. p.session.name) or ""),
				lines = {
					ui.Line({
						ui.Span(sym .. " "):hl(hl),
						ui.Span(mare.text.trunc_width(p.name, 28)),
						ui.Span("  " .. word):hl((p.held or 0) > 0 and "MareError" or "MareMuted"),
						ui.Span(dir ~= "" and ("  " .. dir) or ""):hl("MareDim"),
					}),
				},
			}
			map[#items] = { peer = p }
		end
		return items, map
	end

	--- the highlighted peer: where, what it does, the session open there, held messages
	function M.preview(p)
		local function meta(k, v)
			return ui.Line({ ui.Span(("%-8s"):format(k)):hl("MareDim"), ui.Span(tostring(v)) })
		end
		local out = { ui.Line({ ui.Span(p.name):hl("MareTitle") }) }
		if p.cwd then
			out[#out + 1] = meta("dir", ui.display_path(p.cwd, 60))
		end
		if p.session.id then
			out[#out + 1] = meta(
				"session",
				(p.session.name and (p.session.name .. " ") or "") .. "(" .. string.sub(p.session.id, 1, 8) .. ")"
			)
		end
		local msg = p.status.message ~= "" and p.status.message or nil
		out[#out + 1] = meta("status", (p.status.state or "idle") .. (msg and (" · " .. msg) or ""))
		out[#out + 1] = meta("held", (p.held or 0) > 0 and tostring(p.held) or "—")
		out[#out + 1] =
			meta("pid", tostring(p.pid) .. (p.started and (" · since " .. mare.date("%H:%M", p.started)) or ""))
		return ui.Lines(out)
	end

	--- Enter: message it through /peers (not a sub-agent: peers are other sessions)
	function M.message(p)
		if not (ctx.commands and ctx.commands:run("/peers " .. p.name)) then
			ui.notify(("/peers (the peers plugin) messages %s"):format(p.name), "warning")
		end
	end

	return M
end
