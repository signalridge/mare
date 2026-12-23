-- agent.turn_state: turn lifecycle for the `agent` service: live and settling turn records, claiming
-- and finishing a turn, publishing its end, waiting on a turn (`agent.wait`), and the session and
-- admission checks the operations share; part of the `agent` plugin. Built once by agent.service
-- with its shared `wakeup` instance.
local outcome = require("agent.outcome")

return function(wakeup)
	local function register_turn_live(s, turn_id)
		s.turns_live[turn_id] = {
			turn_id = turn_id,
			session_gen = s.turn_session_gen,
			session_id = s.A.session_id,
			started_at_ms = require("mare_lib").to_epoch_ms(mare.task.now()),
			waiters = {},
		}
	end

	local function reset_turn_cache(s)
		s.turn_session_gen = (s.turn_session_gen or 0) + 1
		s.turns = {}
		s.turn_order = {}
		s.last_turn_id = nil
	end

	local function remove_settling_turn(s, entry)
		for i = #s.settling_turns, 1, -1 do
			if s.settling_turns[i] == entry then
				table.remove(s.settling_turns, i)
				return
			end
		end
	end

	local function current_settling_turn(s)
		for i = #s.settling_turns, 1, -1 do
			local entry = s.settling_turns[i]
			if entry.session_gen == s.turn_session_gen and entry.session_id == s.A.session_id then
				return entry.turn_id
			end
		end
		return nil
	end

	local function switching(s)
		local session = s.D.follow.session()
		return session and require("mare_lib").callable(session.switching) and session:switching()
	end

	local function compacting(s)
		local compact = s.D.follow and s.D.follow.compact and s.D.follow.compact()
		return compact and require("mare_lib").callable(compact.busy) and compact:busy()
	end

	local function writable_session_state(s, require_durable, check_inflight)
		local sess = s.D.follow.session and s.D.follow.session()
		local info = sess and sess:info()
		if require_durable then
			if
				mare.mode == "child"
				or not info
				or info.ephemeral
				or info.readonly
				or info.unstable
				or info.resume_error
			then
				return nil, nil, "session is not durable and writable", "rejected"
			end
		elseif info and (info.readonly or info.unstable or info.resume_error) then
			return nil, nil, "session is not writable and ready", "rejected"
		end
		if check_inflight then
			if s.A.persist_error or s.A.persist_inflight > 0 or #s.A.pending > 0 then
				return nil, nil, "session is not writable and ready", "rejected"
			end
			if s.A.token and s.A.token:is_cancelled() then
				return nil, nil, "automatic admission is blocked while cancellation settles", "rejected"
			end
		end
		return sess, info
	end

	-- Keep the run busy until its completed boundary is persisted, so a switch
	-- cannot publish a different owner while the marker is being written.
	local function complete_run(s, ok, res)
		if ok and not res.error then
			local written, err = s.persist({ kind = "run-end", payload = { run_id = s.A.turn_id }, durable = true })
			if not written then
				res.error = require("mare_lib").format_save_error(
					err,
					s.A.quarantine_paths or s.A.quarantine_path,
					s.A.quarantine_error
				)
				res.error_kind = "save_failed"
				res.termination_reason = "error"
			end
		end
		return ok, res
	end

	local function project_messages(s, messages, opts)
		if not messages then
			return nil
		end
		if not mare.projection.active() then
			return messages
		end
		return (s.D.persist.project_messages(messages, opts))
	end

	local function publish_end(s, res, turn_id)
		local lib = require("mare_lib")
		local ended_token = s.A.token
		res.turn_id = turn_id
		local live = s.turns_live[turn_id]
		local turn_session_gen = (live and live.session_gen) or s.turn_session_gen
		local turn_session_id = (live and live.session_id) or s.A.session_id
		local settling_entry = {
			turn_id = turn_id,
			session_gen = turn_session_gen,
			session_id = turn_session_id,
		}
		s.settling_turns[#s.settling_turns + 1] = settling_entry
		local settled_record = false
		-- Keep `s.turns_live[turn_id]` and `settling_entry` registered while `turn/completed`
		-- and `agent/settled` run so both explicit `agent.wait(turn_id)` and implicit
		-- `agent.wait()` resolve to this turn until its record is committed.
		local _live_guard <close> = setmetatable({}, {
			__close = function()
				remove_settling_turn(s, settling_entry)
				if not settled_record and s.turns_live[turn_id] == live then
					s.turns_live[turn_id] = nil
				end
			end,
		})
		local err_text = lib.error_message(res.error)
		local status = (res.termination_reason == "interrupted") and "cancelled"
			or ((err_text and err_text ~= "") and "failed" or "completed")
		local ev_err = lib.structured_error(
			res.error,
			res.error_code or res.error_kind or (status == "cancelled" and "cancelled") or "error",
			res.error_data
		)
		-- `turn/completed` dispatches still running (a listener may run a whole nested prompt).
		s.settling = s.settling + 1
		do
			local _guard <close> = setmetatable({}, {
				__close = function()
					s.settling = s.settling - 1
				end,
			})
			s.ctx.bus:emit("turn/completed", {
				turn_id = turn_id,
				status = status,
				termination_reason = res.termination_reason,
				cancellation_cause = res.cancellation_cause,
				text = res.text,
				structured = res.structured,
				usage = res.usage,
				error = ev_err,
				error_kind = res.error_kind,
				not_sent = res.not_sent,
				output_truncated = res.truncated,
				stop_reason = res.stop_reason,
			})
		end
		if not s.A.busy and s.A.turn_id == turn_id then
			s.A.turn_id = nil
		end
		-- Cancelled end listeners cannot immediately restart an automatic chain. Once
		-- that boundary settles, a later explicit resume may use idle admission again.
		if s.A.token == ended_token and ended_token and ended_token:is_cancelled() and not s.A.busy then
			s.A.token = nil
		end
		-- After every end listener returned: busy when another run, or an outer end dispatch, is
		-- still in progress (listeners wanting "idle" wait for busy == false).
		s.ctx.bus:emit("agent/settled", { turn_id = turn_id, busy = s.A.busy or s.settling > 0 })
		local record = {
			turn_id = turn_id,
			status = status,
			error = ev_err,
			error_kind = res.error_kind,
			termination_reason = res.termination_reason,
			cancellation_cause = res.cancellation_cause,
			save_warning = res.save_warning and mare.projection.project(res.save_warning, { lossy = true }) or nil,
			usage = res.usage or { input = 0, output = 0, total = 0 },
			text = res.text and mare.projection.project(res.text, { lossy = true }) or nil,
			messages = project_messages(s, res.messages, { lossy = true }),
			structured = res.structured and mare.projection.project(res.structured, { lossy = true }) or nil,
			not_sent = res.not_sent,
			truncated = res.truncated,
			stop_reason = res.stop_reason,
			started_at_ms = (live and live.started_at_ms) or require("mare_lib").to_epoch_ms(mare.task.now()),
			completed_at_ms = require("mare_lib").to_epoch_ms(mare.task.now()),
		}
		s.turns_live[turn_id] = nil
		remove_settling_turn(s, settling_entry)
		settled_record = true
		if turn_session_gen == s.turn_session_gen and turn_session_id == s.A.session_id then
			s.turns[turn_id] = record
			s.last_turn_id = turn_id
			s.turn_order[#s.turn_order + 1] = turn_id
			if #s.turn_order > 64 then
				local oldest = table.remove(s.turn_order, 1)
				s.turns[oldest] = nil
			end
		end
		if live then
			for _, ch in ipairs(live.waiters) do
				ch:send(record)
			end
		end
	end

	local function claim_prompt(s, opts)
		s.A.busy = true
		s.A.run_id = s.A.run_id + 1
		s.A.token = mare.task.token()
		s.A.cancel_reason = nil
		-- turn id; every event of the run is tagged with it
		s.A.turn_id = (opts and opts.turn_id) or mare.crypto.random_hex(8)
		register_turn_live(s, s.A.turn_id)
		return s.A.turn_id
	end

	local function finalize_turn(s, run_session_id, ok, res, turn_id)
		ok, res = complete_run(s, ok, res)
		s.A.busy = false
		if not ok then
			res = outcome.failure(res)
		end
		wakeup.park_failed_inputs(s, res)
		publish_end(s, res, turn_id)
		if not s.disposed and s.A.session_id == run_session_id and not (res and res.not_sent) then
			wakeup.wake_pending(s, run_session_id)
		end
		return res
	end

	local function finish_prompt(s, text, opts, turn_id)
		-- a new prompt abandons an interrupted request
		s.A.resume_request = nil
		local voters_before_transform = s.D.inputs.has_input_ready_voters()
		local run_opts = opts
		if voters_before_transform then
			run_opts = table.copy(opts or {})
			run_opts.initial_voters_seen = true
		end
		local run_session_id = s.A.session_id
		local ok, res = pcall(function()
			-- `source`: who sent a prompt that isn't the user's (e.g. "peer": another session's
			-- message) — listeners that count user turns (jobs' wake-up limit) skip those
			s.ctx.bus:emit("turn/started", {
				turn_id = turn_id,
				trigger = opts.source or (opts.queued and "queued") or "prompt",
				text = text and mare.projection.project(text),
				images = opts.images and s.D.persist.project_content(opts.images),
				content = opts.content and s.D.persist.project_content(opts.content),
				image_markers = opts.image_markers and mare.projection.project(opts.image_markers),
				source = opts.source,
			})
			if run_opts.queued then
				return s.run(nil, run_opts)
			end
			local user = s.build_user(
				text,
				run_opts.images,
				run_opts.content,
				run_opts.source,
				run_opts.peer_message,
				nil,
				run_opts.image_markers
			)
			if run_opts.transition_id then
				user.transition_id = run_opts.transition_id
			end
			return s.run(user, run_opts)
		end)
		return finalize_turn(s, run_session_id, ok, res, turn_id)
	end

	local function has_tool_call(msg)
		if type(msg) ~= "table" or msg.role ~= "assistant" or type(msg.content) ~= "table" then
			return false
		end
		for _, b in ipairs(msg.content) do
			if type(b) == "table" and b.type == "tool_call" then
				return true
			end
		end
		return false
	end

	-- `expected_session` = the session a caller keyed its idempotency record to (RPC `requestId`).
	-- Checked with no yield before the queue or turn is claimed, so a prompt can't be admitted into
	-- a session other than the one its receipt belongs to.
	local function session_moved(s, expected)
		if expected == nil then
			return false
		end
		local session = s.D.follow.session()
		local info = session and session:info()
		return type(expected) ~= "table"
			or not info
			or info.session_id ~= expected.session_id
			or info.session_epoch ~= expected.session_epoch
	end
	local SESSION_MOVED = "the session changed before this prompt was admitted; retry"

	local function strip_expected_session(opts)
		if not opts or opts.expected_session == nil then
			return nil, opts
		end
		local own = table.copy(opts)
		own.expected_session = nil
		return opts.expected_session, own
	end

	local function validate_tools_opt(tools)
		if tools == nil then
			return nil
		end
		if type(tools) ~= "table" then
			return "tools must be an array of tool names or definitions"
		end
		for _, t in pairs(tools) do
			if type(t) ~= "string" and (type(t) ~= "table" or type(t.name) ~= "string") then
				return "each tool entry must be a string or table with a string `name`"
			end
		end
		return nil
	end

	local function route_frontend(s, op, text, opts)
		local routed = s.ctx.bus:bail("agent/frontend-route", { op = op, text = text, opts = opts })
		if type(routed) == "table" and routed.handled then
			if routed.error ~= nil then
				if type(routed.error) == "table" and type(routed.error.code) == "string" then
					require("mare_lib").fail(
						routed.error.code,
						routed.error.message or "rejected by active frontend",
						routed.error.data
					)
				end
				error(routed.error, 0)
			end
			return true, routed.result
		end
		return false
	end

	local function agent_wait(s, _, _, turn_id, opts)
		if type(turn_id) == "table" and opts == nil then
			opts = turn_id
			turn_id = opts.turn_id
		end
		if turn_id ~= nil and type(turn_id) ~= "string" then
			require("mare_lib").fail("invalid_arguments", "turn_id must be a string")
		end
		if opts ~= nil and type(opts) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.wait options must be a table")
		end
		opts = opts or {}
		local function live_for_current_session(id)
			local entry = id and s.turns_live[id] or nil
			if entry and entry.session_gen == s.turn_session_gen and entry.session_id == s.A.session_id then
				return entry
			end
			return nil
		end
		local has_main = turn_id ~= nil
			and turn_id ~= ""
			and (s.turns[turn_id] ~= nil or live_for_current_session(turn_id) ~= nil)
		if not has_main then
			local handled, routed = route_frontend(s, "wait", nil, {
				turn_id = turn_id,
				timeout_ms = opts.timeout_ms,
			})
			if handled then
				return routed
			end
		end
		local target_id = turn_id or (s.A.busy and s.A.turn_id) or current_settling_turn(s) or s.last_turn_id
		if not target_id or target_id == "" then
			require("mare_lib").fail("invalid_arguments", "no active or completed turn to wait on")
		end
		local settled = s.turns[target_id]
		if settled then
			return settled
		end
		local live = live_for_current_session(target_id)
		if not live then
			require("mare_lib").fail("invalid_arguments", "unknown turn_id: " .. tostring(target_id))
		end
		local tx, rx = mare.task.channel()
		live.waiters[#live.waiters + 1] = tx
		-- Re-check after registering in case the turn completed right as we registered.
		if s.turns[target_id] then
			return s.turns[target_id]
		end
		if type(opts.timeout_ms) == "number" then
			local ok, rec = mare.task.timeout(math.floor(opts.timeout_ms), function()
				return rx:recv()
			end)
			if not ok then
				return {
					turn_id = target_id,
					status = "running",
					timed_out = true,
					started_at_ms = live.started_at_ms,
				}
			end
			return rec
		end
		return rx:recv()
	end

	return {
		register_turn_live = register_turn_live,
		reset_turn_cache = reset_turn_cache,
		switching = switching,
		compacting = compacting,
		writable_session_state = writable_session_state,
		complete_run = complete_run,
		project_messages = project_messages,
		publish_end = publish_end,
		claim_prompt = claim_prompt,
		finalize_turn = finalize_turn,
		finish_prompt = finish_prompt,
		has_tool_call = has_tool_call,
		session_moved = session_moved,
		SESSION_MOVED = SESSION_MOVED,
		strip_expected_session = strip_expected_session,
		validate_tools_opt = validate_tools_opt,
		route_frontend = route_frontend,
		agent_wait = agent_wait,
	}
end
