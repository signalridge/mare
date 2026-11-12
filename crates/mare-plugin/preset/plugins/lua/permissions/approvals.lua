-- permissions.approvals: the tool/before listener, approval results (caches, increments, rules)
-- and hints after a denial; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local P, child, copy = D.P, D.child, D.copy
	local shared, record, persist_rule = D.shared, D.record, D.persist_rule
	local LIKE, LEVEL = D.presets.LIKE, D.presets.LEVEL
	local inc_narrow, inc_union = D.escalation.inc_narrow, D.escalation.inc_union
	local vote = D.vote.vote

	-- the agent stores the last vote per call so the result handler knows the cache key
	local pending = setmetatable({}, { __mode = "k" })
	ctx:on("tool/before", function(call, info)
		shared.refresh() -- rules another session or this session's parent saved since
		local v = vote(call, info or {})
		-- A shell may write metadata indirectly (scripts, tools, aliases, variables). When the
		-- backend cannot protect existing paths, require informed approval for the exact call.
		if v.decision ~= "deny" and D.vote.SHELL_TOOLS[call.name] then
			local policy
			if v.sandbox == nil then
				policy = mare.proc.sandbox.current()
			else
				policy = mare.proc.sandbox.policy(v.sandbox, call.cwd)
			end
			local gap = false
			local protection_detail
			for _, cap in ipairs(policy and policy.unavailable or {}) do
				if cap == "fs_protect" then
					gap = true
				end
			end
			if policy then
				local ok, protected, detail = pcall(mare.proc.sandbox.preflight_protection, policy, call.cwd)
				local preflight_gap = not ok or protected ~= true
				gap = gap or preflight_gap
				if preflight_gap then
					protection_detail = ok and detail or tostring(protected)
				end
			end
			if gap then
				local accepted = false
				for _, cap in ipairs(policy.accept_partial or {}) do
					if cap == "fs_protect" then
						accepted = true
					end
				end
				-- An explicit configuration already accepts this gap; preserve other approval rules.
				if not accepted then
					local key = "fs-protect|"
						.. mare.crypto.sha256(mare.json.encode({
							name = call.name,
							cwd = call.cwd or mare.cwd,
							arguments = call.arguments or {},
						}))
					policy.accept_partial = policy.accept_partial or {}
					policy.accept_partial[#policy.accept_partial + 1] = "fs_protect"
					v.sandbox = policy
					if v.decision ~= "allow" or not P.session_cache[key] then
						local reason =
							"This sandbox cannot protect .mare or existing .git paths; this command may modify them"
						if protection_detail then
							reason = reason .. " · " .. protection_detail
						end
						v.reason = v.reason and (v.reason .. " · " .. reason) or reason
						v.decision = "ask"
						v.original_key, v.key = v.key, key
						-- A normal saved argv rule does not express acceptance of this capability gap.
						v.amendment = nil
					end
				end
			end
		end
		-- other plugins (org policy…) vote on the verdict: a policy event, so they can only
		-- tighten it (allow → ask → deny); an error, timeout or invalid vote counts as deny
		-- (SPEC §3.2: security-relevant extension points never use waterfall/bail)
		local extra = ctx:policy("permission/verdict", { call = call, info = info, preset = P.preset, verdict = v })
		if extra.decision == "deny" then
			v = { decision = "deny", reason = extra.reason or extra.block, abort = extra.abort }
			record("result", {
				tool = call.name,
				command = call.arguments and call.arguments.command,
				decision = "deny",
				source = "permission/verdict",
				reason = v.reason,
			})
		elseif extra.decision == "ask" and v.decision == "allow" then
			v.decision = "ask"
			v.reason = extra.reason or v.reason or "a policy plugin asks before this call"
			v.key = v.key or (call.name .. "|=" .. tostring(call.arguments and call.arguments.command or ""))
		end
		if v.key then
			pending[call] = v
		end
		-- the kernel validates votes strictly (SPEC §3.2): only the vote fields go out
		return {
			decision = v.decision,
			reason = v.reason,
			abort = v.decision == "deny" and v.abort or nil,
			sandbox_grant = v.decision ~= "deny" and v.sandbox or nil,
			sandbox_constraints = v.decision ~= "deny" and extra.sandboxes or nil,
			amendment = v.decision ~= "deny" and v.amendment or nil,
		}
	end)

	-- approvals for "this turn" end with the turn
	ctx:on("agent/end", function()
		P.approved.turn = {}
	end)

	ctx:on("tool/approval-result", function(ev)
		local call, d = ev.call, ev.decision
		local v = call and pending[call]
		record("result", {
			tool = call and call.name,
			command = call and call.arguments and call.arguments.command,
			decision = d,
			source = ev.source,
		})
		if not (d == "allow" or d == "allow_session" or d == "allow_amend") then
			P.streak = { key = nil, n = 0 }
			return
		end
		if v and (d == "allow_session" or d == "allow_amend") then
			P.session_cache[v.key] = true
			if v.original_key then
				P.session_cache[v.original_key] = true
			end
		end
		-- approved escalation scopes, per kind (Codex handlers/mod.rs): the approval is
		-- intersected with the request first; "allow" alone covers this call only
		-- `all` (unsandboxed) is never stored: it would turn one approved command into a
		-- full-access session; repeating that exact command is covered by the session key
		if v and v.request and not v.request.all then
			local granted = inc_narrow(v.request, ev.permissions)
			if d == "allow_session" or d == "allow_amend" then
				P.approved.session = inc_union(P.approved.session, granted)
			elseif ev.scope == "turn" then
				P.approved.turn = inc_union(P.approved.turn, granted)
			end
		end
		-- "always allow" (Codex `core/src/exec_policy.rs:437-484`): a remembered rule goes into
		-- the shared table, written by the top-level session — for a sub-agent's call too (its
		-- request reaches us with `call.origin`), never from a child VM — so the parent, the
		-- other sub-agents and later sessions all see it. A sub-agent's rule is the one it
		-- proposed, exactly as the parent's dialog showed it: the host hands that object over
		-- once, by the token of the answer (Codex `session/handlers.rs:381` persists the
		-- approved amendment as proposed); a rule arriving any other way is not saved. A
		-- session-scoped rule stays with the agent whose call it was, like "allow for this
		-- session" (SPEC §5.9 part six).
		if d == "allow_amend" and type(ev.amendment) == "table" then
			local rule = copy(ev.amendment)
			rule.description = nil
			local own = not (call and call.origin)
			if rule.expires == "session" then
				if own then
					P.session_rules[#P.session_rules + 1] = rule
				end
			elseif not child then
				if not own then
					rule = mare.agent and mare.agent.take_rule and mare.agent.take_rule(ev.rule_token) or nil
				end
				if rule then
					persist_rule(rule)
				end
			end
		end
		-- consecutive approvals of the same kind: offer a wider preset (Cursor CLI)
		local kind = (call and call.arguments and call.arguments.sandbox_permissions) or (call and call.name)
		if P.streak.key == kind then
			P.streak.n = P.streak.n + 1
		else
			P.streak = { key = kind, n = 1 }
		end
		if P.streak.n >= cfg.suggest_after and LIKE[P.preset] ~= "full-access" and mare.ui.connected() then
			P.streak.n = 0
			mare.ui.notify(
				("You approved %d similar requests — /permission switches to a wider preset"):format(
					cfg.suggest_after
				),
				"info"
			)
		end
	end)

	---------------------------------------------------------------------------
	-- hints after a denial: targeted only with reliable evidence
	---------------------------------------------------------------------------
	ctx:on("tool/after", function(res, call)
		if type(res) ~= "table" or LIKE[P.preset] == "full-access" then
			return res
		end
		local evidence = res.sandbox_denials or (res.details and res.details.sandbox_denials)
		local text = type(res.content) == "string" and res.content or nil
		if not text then
			return res
		end
		local hint
		if type(evidence) == "table" and #evidence > 0 then
			local d = evidence[1]
			local scope
			if d.host or d.sandbox_denied == "network" then
				scope = d.host and ("network:" .. d.host) or "network"
			elseif d.path then
				-- the parent directory, `/` or `\` separated (Windows paths)
				local dir = tostring(d.path):match("^(.*)[/\\][^/\\]*$") or d.path
				scope = "write:" .. dir
			end
			-- what was refused, by name: "write to /etc/x", "network access to example.com"
			local what = d.host and ("network access to " .. d.host)
				or d.path and (d.sandbox_denied == "read" and "read of " or "write to ") .. d.path
				or "access"
			if scope then
				hint = ("[sandbox: %s denied under %s mode. To run it with more access, call the tool again with sandbox_permissions = %q and a justification. It may have partly run — check the actual state first.]"):format(
					what,
					LEVEL[P.preset] or "custom",
					scope
				)
			end
		elseif
			res.is_error
			and (
				text:find("Permission denied", 1, true)
				or text:find("Operation not permitted", 1, true)
				-- Windows (cmd, native tools) when the output names no path
				or text:find("Access is denied", 1, true)
			)
		then
			hint = "[this may be related to the sandbox ("
				.. (LEVEL[P.preset] or "custom")
				.. " mode); the cause is uncertain]"
		end
		if hint then
			res.content = text .. "\n" .. hint
		end
		return res
	end)
end
