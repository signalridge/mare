-- Public execution-state acknowledgements share the session's serialized writer.
return function(D)
	local S = D.S
	local function write(ev)
		local function failure(reason)
			return { error = "tool state could not be saved: " .. reason }
		end
		if type(ev) ~= "table" then
			return failure("expected an event object")
		end
		if type(ev.session_id) ~= "string" or type(ev.generation) ~= "string" then
			return failure("explicit session_id and generation are required")
		end
		if ev.session_id ~= S.id or ev.generation ~= S.generation then
			return failure("stale session owner")
		end
		if type(ev.call_id) ~= "string" or ev.call_id == "" or type(ev.name) ~= "string" or ev.name == "" then
			return failure("call_id and name must be nonempty strings")
		end
		if ev.state ~= "prepared" and ev.state ~= "started" and ev.state ~= "completed" then
			return failure("unknown execution phase")
		end
		if
			ev.side_effect ~= nil
			and ev.side_effect ~= "read"
			and ev.side_effect ~= "write"
			and ev.side_effect ~= "external"
		then
			return failure("invalid side_effect")
		end
		if ev.idempotent ~= nil and type(ev.idempotent) ~= "boolean" then
			return failure("idempotent must be boolean")
		end
		if ev.durable ~= nil and type(ev.durable) ~= "boolean" then
			return failure("durable must be boolean")
		end
		if ev.cancel ~= nil and not mare.task.is_token(ev.cancel) then
			return failure("cancel must be a token")
		end
		local owner = { id = ev.session_id, generation = ev.generation }
		local cancel, durable = ev.cancel, ev.durable == true
		local entry = {
			type = "tool_state",
			call_id = ev.call_id,
			name = ev.name,
			state = ev.state,
			side_effect = ev.side_effect or "external",
			idempotent = ev.idempotent == true,
			timestamp = mare.task.now(),
		}
		local ok, err = D.store.run_host(function(valid)
			if cancel and cancel:is_cancelled() then
				return nil, "aborted"
			end
			if valid and not valid() then
				return nil, "stale session owner"
			end
			if S.readonly then
				if entry.side_effect ~= "read" and entry.state ~= "prepared" then
					return nil, "durable execution state is unavailable"
				end
				S.tool_states[entry.call_id] = {
					state = entry.state,
					side_effect = entry.side_effect,
					idempotent = entry.idempotent,
				}
				return true
			end
			if S.unstable or (durable and D.disabled) then
				return nil, "durable execution state is unavailable"
			end
			local written, reason = D.store.add(entry, not D.disabled, durable, valid)
			if not written then
				return nil, reason
			end
			S.tool_states[entry.call_id] = {
				state = entry.state,
				side_effect = entry.side_effect,
				idempotent = entry.idempotent,
			}
			return true
		end, owner)
		if not ok then
			return failure(tostring(err))
		end
		return true
	end

	-- Public tool_state API for nested / sandbox orchestrators.
	function D.session.tool_state(_, _, call, state, info, owner)
		if type(call) ~= "table" or type(info) ~= "table" then
			return nil, "invalid tool state"
		end
		owner = owner or { id = S.id, generation = S.generation }
		local execution = mare.exec.current()
		local result = write({
			call_id = call.id,
			name = call.name,
			state = state,
			side_effect = info.side_effect,
			idempotent = info.idempotent,
			session_id = owner.id,
			generation = owner.generation,
			durable = not D.disabled,
			cancel = info.cancel or (execution and execution.cancel),
		})
		if result ~= true then
			return nil, type(result) == "table" and result.error or "tool state was not acknowledged"
		end
		return true
	end
end
