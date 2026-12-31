-- agent-approvals.line: sub-agent approvals waiting their turn as one
-- line under the editor — `! approval needed: <child> (+N)` — while the host's
-- `agent/approval-queue { pending = [origin, …] }` lists any.
local T = mare.i18n.bind("agent-approvals")
local M = {}

--- what the line calls a waiting request: its label (or agent id), and the run it belongs to
function M.label_of(o)
	local function s(k)
		local v = type(o) == "table" and o[k] or nil
		if type(v) == "string" and v ~= "" then
			return v
		end
	end
	local l = s("label") or s("agent_id") or T("sub-agent")
	local r = s("run_id")
	return r and (l .. " · " .. T("run {id}", { id = r })) or l
end

local PRETTY = { left = "←", right = "→", up = "↑", down = "↓" }

local function editor_is_empty()
	if mare and mare.ui and type(mare.ui.get_editor) == "function" then
		local ok, txt = pcall(mare.ui.get_editor)
		if ok and type(txt) == "string" then
			return txt == ""
		end
	end
	return true
end

--- the shortest currently-reachable input key bound to the `agents` action, as a hint shows it ("←"), or nil
function M.agents_key(empty)
	if empty == nil then
		empty = editor_is_empty()
	end
	local resolve = mare and mare.keymap and mare.keymap.resolve
	local best
	for _, k in ipairs(mare.keymap.hint("agents", "editor")) do
		local active = true
		if type(resolve) == "function" then
			local res = resolve("editor", k, { editor_empty = empty })
			local cand = type(res) == "table" and type(res.candidates) == "table" and res.candidates[1]
			active = cand ~= nil and cand.action == "agents"
		elseif empty == false then
			active = false
		end
		if active and (not best or #k < #best or (#k == #best and k < best)) then
			best = k
		end
	end
	return best and (PRETTY[best] or best) or nil
end

--- the line for `labels` (strings or origin tables, oldest first), or nil when nobody waits
function M.render(labels)
	local first = labels[1]
	if not first then
		return nil
	end
	if type(first) == "table" then
		first = M.label_of(first)
	end
	local U = mare.ui
	local spans = {
		U.Span("! ", "MareNotifyWarn"):bold(),
		U.Span(T("approval needed: "), "MareMuted"),
		U.Span(first, "MareTitle"),
	}
	if #labels > 1 then
		spans[#spans + 1] = U.Span((" (+%d)"):format(#labels - 1), "MareDim")
	end
	spans[#spans + 1] = U.Span(T("  · answered in order"), "MareDim")
	-- where to see them: the agents screen, only while a bound key reaches `agents`
	local key = M.agents_key()
	if key then
		spans[#spans + 1] = U.Span(" · " .. T("{key} for agents", { key = key }), "MareDim")
	end
	return U.Line(spans):wrapped()
end

return M
