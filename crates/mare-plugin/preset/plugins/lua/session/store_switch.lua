-- session.store_switch: turn/switch lease coordination, side-request draining,
-- snapshot/revision capture, and atomic session publication;
-- helper submodule of `session.store` (SPEC §3.2.1).
return function(opts)
	local D, warn, checked_call, close_file = opts.D, opts.warn, opts.checked_call, opts.close_file
	local ctx, S, dir = D.ctx, D.S, D.dir
	local session_guard, poison, poison_reason, session_spawn =
		mare.task.publish, mare.task.fail_session, mare.task.session_error, mare.task.spawn_completion
	local call_sync = mare.task.call_sync

	-- busy can turn false before agent/end listeners finish; track the whole event dispatch.
	local turns_in_flight = ctx.agent:busy() and 1 or 0
	ctx:on("agent/start", function()
		turns_in_flight = turns_in_flight + 1
	end, { priority = math.maxinteger })
	ctx:on("agent/end", function()
		turns_in_flight = math.max(0, turns_in_flight - 1)
	end, { priority = math.mininteger })
	local function turn_active()
		return turns_in_flight > 0 or ctx.agent:busy()
	end
	-- All public session switches share this guard, including RPC and plugin callers.
	local function require_idle()
		if turn_active() then
			error("Cannot switch sessions while a turn is running or ending", 0)
		end
		local failure = ctx.agent:persist_error()
		if failure then
			error("Cannot switch sessions while persistence records are pending: " .. tostring(failure), 0)
		end
	end

	-- Only the transaction owner may release this lease. The to-be-closed scope
	-- runs on normal exit, errors and cancellation of a Lua async call.
	local switch_lease
	local disposed = false
	local function switching()
		return switch_lease ~= nil or poison_reason() ~= nil
	end
	local function is_transferred()
		return not not (switch_lease and switch_lease.transferred)
	end
	local function release_switch(lease)
		if switch_lease ~= lease then
			return
		end
		switch_lease = nil
		if poison_reason() then
			return
		end
		pcall(ctx.spawn, ctx, function()
			ctx:emit("session/switch-complete", {})
		end)
	end
	local function begin_switch()
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		if disposed then
			error("Cannot switch sessions: session service was disposed", 0)
		end
		if mare.exec.current() then
			error("Cannot switch sessions from inside a tool call", 0)
		end
		if switch_lease then
			error("Cannot switch sessions while another switch is in progress; retry", 0)
		end
		local lease = {}
		switch_lease = lease
		return setmetatable(lease, {
			__close = function(self)
				if not self.transferred then
					if self.stage then
						pcall(self.stage.close, self.stage)
					end
					if self.target then
						pcall(self.discard_target and self.target.discard or self.target.close, self.target)
					end
					release_switch(self)
				end
			end,
		})
	end
	local function poison_interrupted_completion()
		if switch_lease and switch_lease.transferred then
			poison("session completion was interrupted by service disposal")
		end
	end
	ctx:on_dispose(function()
		disposed = true
		poison_interrupted_completion()
		if switch_lease and switch_lease.stage then
			pcall(switch_lease.stage.close, switch_lease.stage)
		end
		if switch_lease and switch_lease.target then
			pcall(
				switch_lease.discard_target and switch_lease.target.discard or switch_lease.target.close,
				switch_lease.target
			)
		end
		switch_lease = nil
	end)

	-- A switch must not close the writer while an auxiliary request can still
	-- report usage. Non-yieldable callers fail rather than switch unsafely.
	local function requests_pending(owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		return (llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner))
			or (compact and type(compact.busy) == "function" and compact:busy())
	end

	local function drain_side(wait_turn, expected_owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		local owner = expected_owner or S.id
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		local function side_pending()
			return llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner)
		end
		if side_pending() then
			if type(llm.cancel_side_requests) ~= "function" then
				return nil, "Cannot switch sessions: side requests cannot be cancelled"
			end
			llm:cancel_side_requests(owner)
		end
		if compact and type(compact.busy) == "function" and compact:busy() then
			if type(compact.abort) ~= "function" then
				return nil, "Cannot switch sessions: compaction cannot be cancelled"
			end
			compact:abort()
		end
		local function pending()
			return (wait_turn and wait_turn()) or requests_pending(owner)
		end
		if not pending() then
			return true
		end
		if not coroutine.isyieldable() then
			return nil, "Cannot switch sessions: requests are still stopping; try again"
		end
		local deadline = mare.task.clock() + 1000
		while pending() do
			if S.id ~= owner then
				return nil, "Could not start a new session: the active session changed"
			end
			if mare.task.clock() >= deadline then
				if wait_turn and wait_turn() then
					return nil, "Could not start a new session: the previous turn did not stop in time"
				end
				return nil, "Cannot switch sessions: side requests did not stop in time"
			end
			mare.task.sleep(10)
		end
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		return true
	end

	-- A detached state for a pending load. No live session or agent state is touched.
	local function new_snapshot()
		local id = mare.crypto.uuid()
		return {
			id = id,
			generation = mare.crypto.uuid(),
			created = mare.task.now(),
			planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(id, -8)),
			entries = {},
			list = {},
			operations = {},
			labels = {},
			tool_states = {},
			model_recs = {},
			prunes = {},
			ids = setmetatable({}, { __mode = "k" }),
			partial = false,
			msg_count = 0,
		}
	end

	local table_revision = require("mare_lib.table_revision")
	local function revision()
		return {
			id = S.id,
			leaf = S.leaf,
			count = #S.list,
			file = S.file,
			state = table_revision.snapshot(S),
			agent_provider = ctx:service("agent"),
			agent = session_guard(function()
				local token, err = ctx.agent:session_revision()
				if (token == nil or token == false) and err ~= nil then
					error(tostring(err), 0)
				end
				return token
			end),
		}
	end

	local function source_matches(lease)
		return not lease.source_file
			or (
				lease.source_file:matches_path(lease.source_path)
				and (not lease.source_revision or mare.store.snapshot_matches(lease.source_file, lease.source_revision))
			)
	end

	local function target_matches(lease, snapshot, target)
		return not target
			or (
				snapshot.path
				and target:matches_path(snapshot.path)
				and (not lease.target_revision or mare.store.snapshot_matches(target, lease.target_revision))
			)
	end

	local function verify_agent_revision(agent, rev)
		-- Provider lookup and revision checking can execute arbitrary Lua. A throw or
		-- yield here is ambiguous, so the Rust guard poisons before returning it.
		local ok, valid = pcall(session_guard, function()
			local valid, err = agent:check_session_revision(ctx, rev.agent)
			if type(valid) ~= "boolean" or (valid == false and err ~= nil) then
				error(tostring(err or "invalid agent revision result"), 0)
			end
			return valid
		end)
		if not ok then
			error("agent revision check failed or yielded: " .. tostring(valid), 0)
		end
		if not valid then
			error("Cannot switch sessions: agent context changed", 0)
		end
	end

	local function activate_and_adopt(lease, snapshot, rev, messages, agent)
		local target = snapshot.file
		local activated, activation_err = pcall(session_guard, function()
			if target then
				checked_call(target.activate, target)
			end
		end)
		if not activated then
			local restored, restore_err = true, nil
			if S.file then
				restored, restore_err = pcall(checked_call, S.file.activate, S.file)
			end
			error(
				"target journal activation failed: "
					.. tostring(activation_err)
					.. (not restored and "; previous journal restore failed: " .. tostring(restore_err) or ""),
				0
			)
		end
		local adopted, err = pcall(session_guard, function()
			local adopt = agent.adopt_session
			if type(adopt) ~= "function" then
				error("agent service does not support atomic session publication", 0)
			end
			if not rawequal(ctx:service("agent"), agent) or not table_revision.unchanged(rev.state) then
				error("the active session or agent provider changed during publication", 0)
			end
			checked_call(adopt, agent, ctx, {
				id = snapshot.id,
				messages = messages,
				tool_states = snapshot.tool_states,
				queue = snapshot.queue,
				revision = rev.agent,
			})
			if not target_matches(lease, snapshot, target) or not source_matches(lease) then
				error("the source or target file changed during agent publication", 0)
			end
		end)
		if not adopted then
			local restored, restore_err = true, nil
			if S.file then
				restored, restore_err = pcall(checked_call, S.file.activate, S.file)
			end
			error(
				"agent session publication failed or yielded: "
					.. tostring(err)
					.. (not restored and "; previous journal restore failed: " .. tostring(restore_err) or ""),
				0
			)
		end
	end

	local function retire_deferred_old(lease, deferred_old)
		local checked, bound = pcall(function()
			return deferred_old:matches_path(deferred_old:path())
		end)
		local marked, marker_err, retire
		if not checked or type(bound) ~= "boolean" then
			marked = false
			marker_err = "old session binding could not be verified: " .. tostring(bound)
			retire = deferred_old.discard
		elseif not bound then
			-- The validated snapshot has already been installed. A detached writer
			-- cannot publish another marker or checkpoint at its former path.
			marked, retire = true, deferred_old.discard
			lease.retirement_warning =
				"Previous session file or lock changed externally; continuing from the captured snapshot"
		else
			marked, marker_err = pcall(
				checked_call,
				deferred_old.append,
				deferred_old,
				{ type = "state", state = "closed", timestamp = mare.task.now() },
				{ sync = true }
			)
			retire = deferred_old.close
		end
		local retired, retire_err = pcall(checked_call, retire, deferred_old)
		if not marked or not retired then
			local fallback_error
			if not retired then
				local discarded, err = pcall(function()
					checked_call(deferred_old.discard, deferred_old)
				end)
				if not discarded then
					fallback_error = err
				end
			end
			local err = not marked and marker_err or retire_err
			local message = "session publication failed: old session close failed: " .. tostring(err)
			if fallback_error then
				message = message .. "; fallback discard failed: " .. tostring(fallback_error)
			end
			poison(message)
			error(message, 0)
		end
	end

	-- Commit is non-yielding: agent adoption is a synchronous service contract, then
	-- the journal and the shared session table are handed over in the same Lua turn.
	local function publish(lease, snapshot, revision, messages)
		return call_sync(function()
			if disposed or switch_lease ~= lease then
				error("Cannot switch sessions: session service was disposed", 0)
			end
			require_idle()
			if
				S.id ~= revision.id
				or S.leaf ~= revision.leaf
				or #S.list ~= revision.count
				or S.file ~= revision.file
				or not table_revision.unchanged(revision.state)
			then
				error("Cannot switch sessions: the active session changed; agent context may also have changed", 0)
			end
			local agent = ctx:service("agent")
			if not rawequal(agent, revision.agent_provider) then
				error("Cannot switch sessions: agent provider changed", 0)
			end
			local target = snapshot.file
			if not target_matches(lease, snapshot, target) or not source_matches(lease) then
				error("Cannot switch sessions: the file changed while it was being prepared", 0)
			end
			if snapshot.queue ~= nil then
				require("mare_lib").validate_inbox(snapshot.queue)
			end
			verify_agent_revision(agent, revision)
			if not rawequal(ctx:service("agent"), agent) or not table_revision.unchanged(revision.state) then
				error("Cannot switch sessions: the active session or agent provider changed", 0)
			end
			if not target_matches(lease, snapshot, target) or not source_matches(lease) then
				error("Cannot switch sessions: the file changed while it was being prepared", 0)
			end
			activate_and_adopt(lease, snapshot, revision, messages, agent)
			local old_source = lease.defer_source_close or lease.source_file
			local deferred_old = old_source and rawequal(old_source, S.file) and S.file or nil
			if deferred_old then
				-- A source that is also the active writer must retain its lock until the
				-- new state is installed; retire that writer immediately afterwards.
				S.file = nil
			elseif target and target == S.file then
				S.file = nil
			end
			local closed, close_err = close_file()
			if not closed then
				poison("session publication failed: " .. tostring(close_err))
				error("session publication failed: " .. tostring(close_err), 0)
			end
			local checked, matches = pcall(function()
				return target_matches(lease, snapshot, target) and source_matches(lease)
			end)
			if not checked or not matches then
				if deferred_old then
					S.file = deferred_old
				end
				local err = "session publication failed: source or target changed during old session close"
				poison(err .. (not checked and ": " .. tostring(matches) or ""))
				error(err, 0)
			end
			for k in pairs(S) do
				S[k] = nil
			end
			for k, v in pairs(snapshot) do
				S[k] = v
			end
			if deferred_old then
				retire_deferred_old(lease, deferred_old)
			end
			-- Keep the source lock until the new live state is installed, then discard
			-- its inactive reservation before completion can fail to start.
			if lease.discard_target and lease.target and lease.target ~= target then
				local discarded, discard_err = pcall(checked_call, lease.target.discard, lease.target)
				if not discarded then
					poison("session publication failed: target discard failed: " .. tostring(discard_err))
					error("session publication failed: target discard failed: " .. tostring(discard_err), 0)
				end
			end
			lease.target = nil
		end)
	end

	local function finish_switch(lease, fn)
		local tx, rx = mare.task.channel()
		local ok, task = pcall(session_spawn, ctx, function()
			local sent = false
			if poison_reason() then
				return
			end
			local finish <close> = setmetatable({}, {
				__close = function()
					if not sent then
						poison("session completion was interrupted")
						tx:send(table.pack(false, "session completion was interrupted"))
					end
					release_switch(lease)
				end,
			})
			if lease.retirement_warning then
				local note = lease.retirement_warning
				lease.retirement_warning = nil
				pcall(warn, note)
			end
			local failure
			local function attempt(step, critical)
				local ok, err = pcall(step)
				if not ok then
					if critical then
						poison("session completion failed: " .. tostring(err))
					end
					failure = failure or err
				end
			end
			local result = table.pack(pcall(fn, attempt))
			if result[1] and failure then
				result = table.pack(false, "session committed but completion failed: " .. tostring(failure))
			elseif not result[1] then
				poison("session completion failed unexpectedly: " .. tostring(result[2]))
				result[2] = "session committed but completion failed: " .. tostring(result[2])
			end
			if not result[1] then
				ctx:log("error", result[2])
			end
			sent = true
			tx:send(result)
		end)
		if not ok then
			poison("session committed but completion could not start: " .. tostring(task))
			release_switch(lease)
			error("session committed but completion could not start: " .. tostring(task), 0)
		end
		lease.transferred = true
		local result = rx:recv()
		if not result then
			error("session committed but completion was interrupted", 0)
		end
		if not result[1] then
			error(result[2], 0)
		end
		return table.unpack(result, 2, result.n)
	end

	return {
		drain_side = drain_side,
		require_idle = require_idle,
		turn_active = turn_active,
		switching = switching,
		begin_switch = begin_switch,
		poison_interrupted_completion = poison_interrupted_completion,
		release_switch = release_switch,
		requests_pending = requests_pending,
		new_snapshot = new_snapshot,
		revision = revision,
		publish = publish,
		finish_switch = finish_switch,
		is_transferred = is_transferred,
	}
end
