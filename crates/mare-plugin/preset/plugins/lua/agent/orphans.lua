-- Tool calls left without a result (crash, kill, dispose mid-run — SPEC §3.6 part four), for the
-- `agent` plugin (the entry, plugins/agent.lua); loaded on first use (SPEC §3.2.1).
-- `D` = {ctx, A (the agent's state), append (the persistence barrier for a message)}.
--
-- Every call ends with exactly one result in the session history: the missing ones are written
-- (through `append`, i.e. `session:persist_message`) when a crashed session is resumed, when a fork is
-- made, and before the next run; what can't be written there (a gap in the middle of an older
-- history) is only patched into the request copy.
return function(D)
	local ctx, A, append = D.ctx, D.A, D.append
	local M = {}

	--- Result text for a call that has no result, by its recorded state (SPEC §3.6): never
	--- auto-replayed; side-effecting calls that may have started are `outcome_unknown` — the model
	--- must check the real state first.
	function M.text(call)
		-- judged by evidence, not declarations (SPEC §3.6 part 4): only the persisted result
		-- proves completion. `completed` without a result, `started`, or no record at all
		-- (older session) all mean the call may have run.
		local st = A.tool_states[call.id]
		if st and st.state == "prepared" then
			return "interrupted: this call never started; it is safe to run it again if still needed."
		end
		local se = st and st.side_effect
		if not se and ctx.tools.side_effect then
			se = ctx.tools:side_effect(call.name)
		end
		if (se or "external") ~= "read" then
			-- idempotent or not: never replayed automatically
			return "outcome_unknown: this call may or may not have completed, and processes it started may still be running; check the actual state before re-running it."
		end
		return "interrupted: this call did not finish; it is safe to run it again."
	end

	local function result(call)
		return {
			role = "tool_result",
			tool_call_id = call.id,
			tool_name = call.name,
			content = mare.json.array({ { type = "text", text = M.text(call) } }),
			is_error = true,
		}
	end

	--- Every tool call needs a result, or the API rejects the request: missing results are
	--- synthesized (Codex ensure_call_outputs_present) and results without a matching call are
	--- dropped (remove_orphan_outputs). Request copy only; stored history is untouched.
	function M.repair(history)
		local have, calls = {}, {}
		for _, m in ipairs(history) do
			if m.role == "tool_result" and m.tool_call_id then
				have[m.tool_call_id] = true
			elseif m.role == "assistant" then
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" then
						calls[b.id] = true
					end
				end
			end
		end
		local out, changed = {}, false
		local i = 1
		while i <= #history do
			local m = history[i]
			if m.role == "tool_result" and not calls[m.tool_call_id] then
				changed = true -- orphan output: dropped
			else
				out[#out + 1] = m
				if m.role == "assistant" then
					-- keep the results that directly follow, then add the missing ones
					while history[i + 1] and history[i + 1].role == "tool_result" do
						i = i + 1
						out[#out + 1] = history[i]
					end
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" and not have[b.id] then
							changed = true
							out[#out + 1] = result(b)
						end
					end
				end
			end
			i = i + 1
		end
		return changed and out or history
	end

	--- Write the missing results into the history (SPEC §3.6 part 4). Only for the last
	--- assistant message followed by nothing but its results — results must directly follow
	--- their calls, so an older gap stays a request-time repair. Idempotent: a call that has a
	--- result (written by an earlier resume) gets nothing.
	function M.settle()
		local n = #A.messages
		local k = n
		while k >= 1 and A.messages[k].role == "tool_result" do
			k = k - 1
		end
		local m = A.messages[k]
		if not m or m.role ~= "assistant" then
			return
		end
		local have = {}
		for i = k + 1, n do
			have[A.messages[i].tool_call_id or ""] = true
		end
		for _, b in ipairs(m.content or {}) do
			if b.type == "tool_call" and not have[b.id] then
				local r = result(b)
				r.timestamp = mare.task.now()
				append(r)
			end
		end
	end

	--- A loaded session settles its orphans at once, so they are in the file (and in any fork
	--- made from it) before anything else happens: after a resume of a session whose last run
	--- crashed (the session service says so, and only then is its file open for writing), and
	--- after a fork (written to the new file). Tree navigation never writes: the results of a
	--- call may be on another branch. Never while a run is going or session writes are failing.
	--- `why`: the reason `session/changed` gave ("resume" | "fork").
	function M.on_loaded(ev, why)
		if (ev and ev.navigated) or A.busy or #A.pending > 0 then
			return
		end
		if why == "resume" then
			local session = D.follow.session()
			local ok, info = pcall(function()
				return session and session:info()
			end)
			if not (ok and type(info) == "table" and info.crashed and not info.readonly) then
				return
			end
		elseif why ~= "fork" then
			return
		end
		M.settle()
	end

	return M
end
