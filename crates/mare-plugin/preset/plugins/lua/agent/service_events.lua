-- agent.service_events: dispose hook, service publication, orphan recovery, and frontend event handlers.
return function(S)
	local ctx, A, orphans, agent = S.ctx, S.A, S.orphans, S.agent

	-- disposing the agent (e.g. /reload) cancels the running turn and its tool tasks
	ctx:effect(function()
		return function()
			if A.token then
				A.token:cancel()
			end
		end
	end, "agent running turn")

	--- abort_turn({turn_id}) -> true | false, reason: cancel the active turn only when it is
	--- `turn_id` (Codex turn/interrupt { turnId }: a caller holding an older turn's id never cancels
	--- a newer one). The durable inbox stays, as for a disconnect; the turn ends interrupted.
	function agent.abort_turn(_, _, req)
		local turn_id = type(req) == "table" and req.turn_id or nil
		if type(turn_id) ~= "string" or turn_id == "" then
			error("agent.abort_turn needs { turn_id = <string> }", 2)
		end
		if not (A.busy and A.token) then
			return false, "no active turn to interrupt"
		end
		if A.turn_id ~= turn_id then
			return false, ("expected active turn id %s but found %s"):format(turn_id, tostring(A.turn_id))
		end
		A.token:cancel()
		return true
	end

	-- a mare.Service (SPEC 3.2, CK-3)
	require("mare_lib").service(ctx, "agent", agent)

	-- a resumed crashed session or a fork writes its missing tool results at once (SPEC §3.6 part 4)
	local load_reason -- `session/changed` names why the next `session/loaded` comes
	ctx:on("session/changed", function(ev)
		load_reason = ev and ev.reason
	end)
	ctx:on("session/loaded", function(ev)
		local why = load_reason
		load_reason = nil
		if why == "resume" or why == "fork" then
			orphans().on_loaded(ev, why)
		end
	end)

	-- frontend contract: the host (TUI, print, RPC, ACP, child agents) speaks these events
	-- instead of calling this service directly, so another plugin can implement the loop
	ctx:on("frontend/prompt", function(req)
		return agent.prompt(agent, ctx, req.text, req.opts)
	end)
	-- bail isolates listener exceptions; encode failures before crossing that boundary.
	local function answer(fn, ...)
		local ok, result = pcall(fn, ...)
		if not ok then
			return { error = tostring(result) }
		end
		return result
	end
	ctx:on("frontend/steer", function(req)
		return answer(agent.steer, agent, ctx, req.text, req.opts)
	end)
	ctx:on("frontend/follow-up", function(req)
		return answer(agent.follow_up, agent, ctx, req.text, req.opts)
	end)
	ctx:on("frontend/abort", function(req)
		return answer(function()
			local cancelled, err, conflict, replayed = agent.abort(agent, ctx, req)
			if not cancelled then
				return { error = tostring(err), conflict = conflict or nil }
			end
			return { ok = true, cancelled = mare.json.array(cancelled), replayed = replayed or nil }
		end)
	end)
	-- A disconnect cancels its own turn only (agent.abort_turn's ID check); transport loss cannot
	-- return drafts to its caller, so the durable inbox stays.
	ctx:on("frontend/abort-turn", function(req)
		if type(req) == "table" and type(req.turn_id) == "string" and req.turn_id ~= "" then
			agent.abort_turn(agent, ctx, req)
		end
		return true
	end)
	ctx:on("frontend/continue", function(req)
		return agent.continue(agent, ctx, req and req.opts)
	end)
	ctx:on("frontend/busy", function()
		return agent.busy(agent, ctx)
	end)
	ctx:on("frontend/state", function()
		return agent.state(agent, ctx)
	end)
end
