-- agent.service_events: dispose hook, service publication, and orphan recovery.
return function(S)
	local ctx, A, orphans, agent = S.ctx, S.A, S.orphans, S.agent

	-- disposing the agent (e.g. /reload) cancels the running turn and its tool tasks
	ctx:effect(function()
		return function()
			if S.on_dispose then
				S.on_dispose()
			end
			if A.token then
				A.token:cancel()
			end
		end
	end, "agent running turn")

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
