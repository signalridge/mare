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
end
