-- tasks.fmt: shared duration, token and localized status helpers for `tasks.dock` and `tasks.view`.
local T = mare.i18n.bind("tasks")
local M = {}

function M.duration(ms)
	local s = math.max(0, math.floor((ms or 0) / 1000))
	if s < 60 then
		return s .. "s"
	elseif s < 3600 then
		return ("%dm%02ds"):format(s // 60, s % 60)
	end
	return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
end

function M.tokens(n)
	n = tonumber(n) or 0
	if n <= 0 then
		return nil
	end
	if n >= 1000 then
		return T("{n}k tok", { n = ("%.1f"):format(n / 1000) })
	end
	return T("{n} tok", { n = tostring(n) })
end

function M.tools(tc)
	return tc == 1 and T("{count} tool", { count = tc }) or T("{count} tools", { count = tc })
end

function M.agents(n)
	return n == 1 and T("{count} agent", { count = n }) or T("{count} agents", { count = n })
end

function M.status_word(status)
	if status == "running" then
		return T("running")
	elseif status == "completed" then
		return T("completed")
	elseif status == "failed" then
		return T("failed")
	elseif status == "cancelled" then
		return T("cancelled")
	elseif status == "interrupted" then
		return T("interrupted")
	elseif status == "finished" then
		return T("finished")
	elseif status == "pending" then
		return T("pending")
	end
	return tostring(status)
end

function M.waiting_text(t, lower)
	local place = t._waiting_place
	if place ~= nil then
		if place == 0 then
			return lower and T("waiting for approval") or T("Waiting for approval")
		end
		return lower and T("waiting for approval (#{place})", { place = place })
			or T("Waiting for approval (#{place})", { place = place })
	end
	if t.waiting_reason == "Waiting for approval" then
		return lower and T("waiting for approval") or T("Waiting for approval")
	end
	if t.waiting_reason then
		return t.waiting_reason
	end
	return lower and T("waiting for approval") or T("Waiting for approval")
end

function M.last_action(action)
	if action == "thinking" then
		return T("thinking")
	end
	return action
end

return M
