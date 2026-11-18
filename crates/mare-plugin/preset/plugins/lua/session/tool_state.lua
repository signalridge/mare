-- Execution-state acknowledgements share the session's serialized writer.
return function(D)
	local S = D.S
	local lib = require("mare_lib")

	local function validate_external_id(ext_id)
		if ext_id == nil then
			return nil
		end
		if type(ext_id) ~= "string" or ext_id == "" then
			lib.fail("invalid_arguments", "tool state entry id must be a nonempty string")
		end
		if S.entries[ext_id] then
			lib.fail("invalid_arguments", "duplicate entry id: " .. ext_id)
		end
		if S.partial and S.path then
			D.history.ensure_full()
			if S.entries[ext_id] then
				lib.fail("invalid_arguments", "duplicate entry id: " .. ext_id)
			end
		end
		return ext_id
	end

	local function write(ev)
		if type(ev) ~= "table" then
			lib.fail("invalid_arguments", "expected a tool state object")
		end
		if
			(ev.session_id ~= nil or ev.generation ~= nil)
			and (ev.session_id ~= S.id or ev.generation ~= S.generation)
		then
			lib.fail("stale_session", "session changed before the agent record could be persisted")
		end
		if type(ev.call_id) ~= "string" or ev.call_id == "" or type(ev.name) ~= "string" or ev.name == "" then
			lib.fail("invalid_arguments", "call_id and name must be nonempty strings")
		end
		if ev.state ~= "prepared" and ev.state ~= "started" and ev.state ~= "completed" then
			lib.fail("invalid_arguments", "unknown execution phase")
		end
		if
			ev.side_effect ~= nil
			and ev.side_effect ~= "read"
			and ev.side_effect ~= "write"
			and ev.side_effect ~= "external"
		then
			lib.fail("invalid_arguments", "invalid side_effect")
		end
		if ev.idempotent ~= nil and type(ev.idempotent) ~= "boolean" then
			lib.fail("invalid_arguments", "idempotent must be boolean")
		end
		if ev.durable ~= nil and type(ev.durable) ~= "boolean" then
			lib.fail("invalid_arguments", "durable must be boolean")
		end
		if ev.cancel ~= nil and not mare.task.is_token(ev.cancel) then
			lib.fail("invalid_arguments", "cancel must be a token")
		end
		local ext_id = validate_external_id(ev.id)
		local owner = { id = ev.session_id or S.id, generation = ev.generation or S.generation }
		local cancel, durable = ev.cancel, ev.durable == true
		local skip_q = ev._skip_quarantine == true
		if S.readonly then
			local side_effect = ev.side_effect or "external"
			if side_effect ~= "read" and ev.state ~= "prepared" then
				lib.fail("persist_failed", "tool state could not be saved: durable execution state is unavailable")
			end
			local id = ext_id or D.store.new_id()
			S.tool_states[ev.call_id] = {
				state = ev.state,
				side_effect = side_effect,
				idempotent = ev.idempotent == true,
			}
			return { status = "read_only", id = id }
		end
		if S.unstable or (durable and D.disabled) then
			lib.fail("persist_failed", "tool state could not be saved: durable execution state is unavailable")
		end
		local id, qpath, qerr
		local ok, err = D.store.run_host(function(valid)
			if cancel and cancel:is_cancelled() then
				return nil, "aborted"
			end
			if valid and not valid() then
				return nil, "stale session owner"
			end
			if ext_id ~= nil and S.entries[ext_id] then
				return nil, "duplicate entry id: " .. ext_id
			end
			id = ext_id or D.store.new_id()
			local entry = {
				type = "tool_state",
				id = id,
				call_id = ev.call_id,
				name = ev.name,
				state = ev.state,
				side_effect = ev.side_effect or "external",
				idempotent = ev.idempotent == true,
				timestamp = mare.task.now(),
			}
			local written, reason, qp, qe = D.store.add(entry, not D.disabled, durable, valid, function()
				S.tool_states[entry.call_id] = {
					state = entry.state,
					side_effect = entry.side_effect,
					idempotent = entry.idempotent,
				}
			end, skip_q and { skip_quarantine = true } or nil)
			qpath, qerr = qp, qe
			if not written then
				return nil, reason
			end
			return true
		end, owner)
		if not ok then
			if tostring(err):find("stale", 1, true) then
				lib.fail("stale_session", "session changed before the agent record could be persisted")
			end
			lib.fail("persist_failed", "session write failed: " .. tostring(err), {
				quarantine_path = qpath,
				quarantine_error = qerr,
				quarantined_current = qpath ~= nil,
			})
		end
		return id
	end

	function D.session.record_tool_state(_, _, ev)
		return write(ev)
	end

	-- Public tool_state API for nested / sandbox orchestrators.
	function D.session.tool_state(_, _, call, state, info, owner)
		if type(call) ~= "table" or type(info) ~= "table" then
			return nil, "invalid tool state"
		end
		owner = owner or { id = S.id, generation = S.generation }
		local execution = mare.exec.current()
		local ok, err = pcall(write, {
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
		if not ok then
			return nil, type(err) == "table" and err.message or tostring(err)
		end
		return true
	end
end
