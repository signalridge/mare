-- agent-approvals.dialog: the parent's dialog for a sub-agent's approval (SPEC §5.9 part six) —
-- the same choices as the tools service's own dialog, titled with the sub-agent and its task —
-- and the text of the rule it offers to remember. Presentation only: the host decides when it
-- is asked (one at a time, only with a UI and no `tool/approval` listener), keeps the rule it
-- stores (this gets a copy) and builds the vote from the `choice` returned here.
local M = {}

--- a rule field as it is shown: a string as written, anything else as JSON
local function show(v)
	return type(v) == "string" and v or mare.json.encode(v)
end

--- The rule's text, from its own fields (never the child's description, which the host strips):
--- what it matches (a command prefix or a tool), the decision, the scope it widens to, where it
--- applies and the arguments it excludes.
function M.describe(rule)
	local function s(k)
		local v = rule[k]
		if v ~= nil then
			return show(v)
		end
	end
	local function words(k)
		local out = {}
		if type(rule[k]) == "table" then
			for i, v in ipairs(rule[k]) do
				out[i] = show(v)
			end
		end
		return out
	end
	local argv = words("argv")
	local what
	if #argv > 0 then
		what = "commands that start with `" .. table.concat(argv, " ") .. "`"
	elseif s("tool") then
		what = "`" .. s("tool") .. "` calls"
	else
		return "this rule: " .. mare.json.encode(rule)
	end
	local d = s("decision")
	local text
	if d == "allow" then
		text = "don't ask again for " .. what
	elseif d == "prompt" then
		text = "always ask before " .. what
	elseif d == "forbidden" then
		text = "always refuse " .. what
	else
		text = (d or "(no decision)") .. " " .. what
	end
	if s("scope") then
		text = text .. ", with `" .. s("scope") .. "` access"
	end
	if #argv > 0 then
		text = text .. (s("cwd") and (", in " .. s("cwd")) or ", in any directory")
		local deny = words("deny_args")
		if #deny > 0 then
			text = text .. " (not with " .. table.concat(deny, " ") .. ")"
		end
	end
	local expires = s("expires")
	if expires and expires ~= "never" then
		text = text .. (expires == "session" and ", for this sub-agent's session" or (", expires " .. expires))
	end
	return text
end

--- `agent/approval-dialog {call, info, verdict, rule?}` → `{choice?, reason?}`: an explicit Deny
--- asks why, and the reason reaches the child's tool result; no choice = dismissed.
function M.ask(ev)
	local call, info, verdict = ev.call or {}, ev.info, ev.verdict
	local rule = ev.rule and M.describe(ev.rule)
	local o = call.origin or {}
	-- the source agent (Codex names the thread an approval comes from): label, the run it
	-- belongs to (a workflow's run / phase) and its task
	local who = tostring(o.label or o.agent_id or "sub-agent")
	if o.run_id then
		who = who .. " · run " .. tostring(o.run_id)
	end
	if o.phase then
		who = who .. " · " .. tostring(o.phase)
	end
	if o.task then
		who = who .. " · " .. tostring(o.task)
	end
	local a = call.arguments or {}
	local what = a.command or a.path
	what = what and (": " .. tostring(what)) or ""
	if #what > 120 then
		what = mare.text.cut(what, 119) .. "…"
	end
	local scoped = (info and info.permission_request) or (verdict and verdict.permission_scope ~= nil)
	local session_allowed = not scoped or (verdict and verdict.permission_scope == "session")
	local items = { scoped and "Allow requested access for this turn (y)" or "Allow once (y)" }
	local choices = { "allow" }
	if session_allowed then
		items[#items + 1] = scoped and "Allow requested access for this session (a)" or "Allow for this session (a)"
		choices[#choices + 1] = "allow_session"
	end
	local keys = {
		{ key = "ctrl+c", label = "deny and stop" },
		{ key = "y", label = scoped and "this turn" or "allow once" },
	}
	local by_key = { y = "allow", n = "deny" }
	if session_allowed then
		keys[#keys + 1] = { key = "a", label = "this session" }
		by_key.a = "allow_session"
	end
	-- the proposed rule as its own fields say (never the child's description)
	if rule then
		items[#items + 1] = "Allow and remember (A): " .. rule
		choices[#choices + 1] = "allow_amend"
		keys[#keys + 1] = { key = "A", label = "remember" }
		by_key.A = "allow_amend"
	end
	keys[#keys + 1] = { key = "n", label = "deny" }
	items[#items + 1] = "Deny, and tell the sub-agent why (n)"
	choices[#choices + 1] = "deny"
	items[#items + 1] = "Deny and stop the sub-agent's turn (ctrl+c)"
	choices[#choices + 1] = "abort"
	-- an explicit Deny (not Esc, not Ctrl+C) asks why, as the main approval box does: the child's
	-- model reads it in the tool result; Enter on an empty line or Esc skips it
	local function why()
		local w = mare.ui.input({
			title = "Tell the sub-agent why (optional — Enter to skip)",
			placeholder = "e.g. use the staging database instead",
		})
		w = type(w) == "string" and mare.text.sanitize(w):match("^%s*(.-)%s*$") or ""
		return w ~= "" and w or nil
	end
	local i, _, key = mare.ui.select({
		wait_kind = "approval",
		origin = o,
		title = ("[%s] Allow %s%s%s?%s"):format(
			who,
			tostring(call.name),
			what,
			(info and info.unconfined) and " (runs outside the local sandbox)" or "",
			(verdict and verdict.reason) and ("  " .. tostring(verdict.reason)) or ""
		),
		items = items,
		keys = keys,
	})
	if key == "ctrl+c" then
		return { choice = "abort" }
	end
	local choice
	if key and by_key[key] then
		choice = by_key[key]
	else
		choice = i and choices[i] or nil
	end
	if choice == "deny" then
		return { choice = "deny", reason = why() }
	end
	return { choice = choice }
end

return M
