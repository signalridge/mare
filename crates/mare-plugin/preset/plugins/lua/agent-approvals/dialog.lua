-- agent-approvals.dialog: the parent's dialog for a sub-agent's approval —
-- the same choices as the tools service's own dialog, titled with the sub-agent and its task —
-- and the text of the rule it offers to remember. Presentation only: the host decides when it
-- is asked (one at a time, only with a UI and no `tool/approval` listener), keeps the rule it
-- stores (this gets a copy) and builds the vote from the `choice` returned here.
local T = mare.i18n.bind("agent-approvals")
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
		what = T("commands that start with `{cmd}`", { cmd = table.concat(argv, " ") })
	elseif s("tool") then
		what = T("`{tool}` calls", { tool = s("tool") })
	else
		return T("this rule: {rule}", { rule = mare.json.encode(rule) })
	end
	local d = s("decision")
	local text
	if d == "allow" then
		text = T("don't ask again for {what}", { what = what })
	elseif d == "prompt" then
		text = T("always ask before {what}", { what = what })
	elseif d == "forbidden" then
		text = T("always refuse {what}", { what = what })
	else
		text = T("{decision} {what}", { decision = d or T("(no decision)"), what = what })
	end
	if s("scope") then
		text = text .. T(", with `{scope}` access", { scope = s("scope") })
	end
	if #argv > 0 then
		text = text .. (s("cwd") and T(", in {cwd}", { cwd = s("cwd") }) or T(", in any directory"))
		local deny = words("deny_args")
		if #deny > 0 then
			text = text .. T(" (not with {args})", { args = table.concat(deny, " ") })
		end
	end
	local expires = s("expires")
	if expires and expires ~= "never" then
		text = text
			.. (
				expires == "session" and T(", for this sub-agent's session")
				or T(", expires {expires}", { expires = expires })
			)
	end
	return text
end

--- `agent/approval-dialog {call, info, verdict, rule?}` → `{choice?, reason?}`: an explicit Deny
--- asks why, and the reason reaches the child's tool result; no choice = dismissed.
---@param ev mare.event.agent__approval_dialog
---@param cancel? mare.Token
function M.ask(ev, cancel)
	local call, info, verdict = ev.call or {}, ev.info, ev.verdict
	local rule = ev.rule and M.describe(ev.rule)
	local o = call.origin or {}
	-- the source agent: primary label, run/phase/task deduplicated so identical label & task
	-- (e.g. when a subagent has description only) never repeat as `X · X`
	local function non_empty(v)
		if type(v) ~= "string" then
			return nil
		end
		local trimmed = v:match("^%s*(.-)%s*$")
		return trimmed ~= "" and trimmed or nil
	end
	local primary = non_empty(o.label)
		or non_empty(o.name)
		or non_empty(o.agent_id)
		or non_empty(o.subagent_id)
		or T("sub-agent")
	local parts = { primary }
	local seen = { [primary] = true }
	local function add_part(v)
		v = non_empty(v)
		if v and not seen[v] then
			seen[v] = true
			parts[#parts + 1] = v
		end
	end
	local run_id = non_empty(o.run_id)
	if run_id then
		add_part(T("run {id}", { id = run_id }))
	end
	add_part(o.phase)
	add_part(o.task)
	local who = table.concat(parts, " · ")
	local scoped = (info and info.permission_request) or (verdict and verdict.permission_scope ~= nil)
	local session_allowed = not call.protected_arguments
		and (not scoped or (verdict and verdict.permission_scope == "session"))
	local choices = { "allow" }
	if session_allowed then
		choices[#choices + 1] = "allow_session"
	end
	-- the proposed rule as its own fields say (never the child's description)
	if rule and not call.protected_arguments then
		choices[#choices + 1] = "allow_amend"
	end
	choices[#choices + 1] = "deny"
	choices[#choices + 1] = "abort"
	-- an explicit Deny (not Esc, not Ctrl+C) asks why, as the main approval box does: the child's
	-- model reads it in the tool result; Enter on an empty line or Esc skips it
	local function why()
		local w = mare.ui.input({
			title = T("Tell the sub-agent why (optional — Enter to skip)"),
			placeholder = T("e.g. use the staging database instead"),
			subagent_id = o.subagent_id,
			cancel = cancel,
		})
		w = type(w) == "string" and mare.text.sanitize(w):match("^%s*(.-)%s*$") or ""
		return w ~= "" and w or nil
	end
	local rb = call.approval_binding
	---@type mare.ApprovalBinding|nil
	local binding
	if
		type(rb) == "table"
		and type(rb.owner) == "string"
		and type(rb.turn) == "string"
		and type(rb.request) == "string"
		and type(rb.snapshot) == "string"
	then
		binding = {
			owner = rb.owner,
			turn = rb.turn,
			request = rb.request,
			snapshot = rb.snapshot,
		}
	end
	if not binding then
		return { choice = "deny", reason = "missing approval binding" }
	end
	local choice, human_approval = mare.ui.approve({
		approval_binding = binding,
		approval_arguments = call.arguments,
		tool = tostring(call.name),
		choices = choices,
		amendment_description = rule,
		origin = o,
		reason = verdict and verdict.reason,
		unconfined = info and info.unconfined,
		protected_arguments = call.protected_arguments,
		scoped = scoped,
		cancel = cancel,
		wait_kind = "approval",
		wait_title = T("[{who}] Allow {tool}?", { who = who, tool = tostring(call.name) }),
	})
	if cancel and cancel:is_cancelled() then
		return { choice = "deny", reason = "approval cancelled" }
	end
	if choice == "deny" then
		return { choice = "deny", reason = why() }
	end
	return { choice = choice, human_approval = human_approval }
end

return M
