-- agent-approvals.line: sub-agent approvals waiting their turn (SPEC §5.9 part six, §6.3) as one
-- line under the editor — `! approval needed: <child> (+N)` — while the host's
-- `agent/approval-queue { pending = [origin, …] }` lists any. After Codex
-- `tui/src/bottom_pane/pending_thread_approvals.rs:40-55` (a red `!` and the thread that needs an
-- approval), drawn in mare's own colors.
local M = {}

--- what the line calls a waiting request: its label (or agent id), and the run it belongs to
function M.label_of(o)
	local function s(k)
		local v = type(o) == "table" and o[k] or nil
		if type(v) == "string" and v ~= "" then
			return v
		end
	end
	local l = s("label") or s("agent_id") or "sub-agent"
	local r = s("run_id")
	return r and (l .. " · run " .. r) or l
end

--- the line for `labels` (oldest first), or nil when nobody waits
function M.render(labels)
	local first = labels[1]
	if not first then
		return nil
	end
	local U = mare.ui
	local spans = {
		U.Span("! ", "MareNotifyWarn"):bold(),
		U.Span("approval needed: ", "MareMuted"),
		U.Span(first, "MareTitle"),
	}
	if #labels > 1 then
		spans[#spans + 1] = U.Span((" (+%d)"):format(#labels - 1), "MareDim")
	end
	spans[#spans + 1] = U.Span("  · answered in order", "MareDim")
	return U.Line(spans):wrapped()
end

return M
