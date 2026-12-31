-- agent.ops: the bodies of the `agent` service's prompt, continue, steer, notify, append, queue_custom
-- and cancel methods; part of the `agent` plugin. Built once by agent.service with its shared
-- `wakeup` and `turn_state` instances; agent.service keeps the public method table.
local outcome = require("agent.outcome")
local receipts = require("agent.receipts")
local poison_reason = mare.task.session_error
local COMPACTING =
	"Cannot send message while compaction in progress; please wait until compaction finishes and try again."

return function(wakeup, turn_state)
	local enqueue = receipts.enqueue
	local copy_result = receipts.copy_result
	local session_receipt_key = receipts.session_receipt_key
	local replay_result_table = receipts.replay_result_table
	local begin_session_op = receipts.begin_session_op
	local build_session_op = receipts.build_session_op
	local validate_request_id = receipts.validate_request_id
	local settled_receipt = receipts.settled_receipt
	local record_receipt = receipts.record_receipt
	local claim_request = receipts.claim_request
	local switching = turn_state.switching
	local compacting = turn_state.compacting
	local writable_session_state = turn_state.writable_session_state
	local claim_prompt = turn_state.claim_prompt
	local finalize_turn = turn_state.finalize_turn
	local finish_prompt = turn_state.finish_prompt
	local session_moved = turn_state.session_moved
	local SESSION_MOVED = turn_state.SESSION_MOVED
	local strip_expected_session = turn_state.strip_expected_session
	local validate_tools_opt = turn_state.validate_tools_opt
	local route_frontend = turn_state.route_frontend

	local function agent_prompt(s, _, _, raw_input, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "agent.prompt options must be a table")
		end
		local expected
		expected, opts = strip_expected_session(opts or {})
		local when_busy = opts.when_busy or "queue"
		if when_busy ~= "queue" and when_busy ~= "reject" then
			lib.fail("invalid_arguments", "when_busy must be `queue` or `reject`")
		end
		local rid = validate_request_id(opts)
		local text, images, image_markers, content = s.normalize_input(raw_input, opts)
		if
			not (opts and opts.queued == true)
			and text:match("^%s*$")
			and not (images and #images > 0)
			and not (content and #content > 0)
			and not opts.custom_message
		then
			lib.fail("invalid_arguments", "prompt input must not be empty")
		end
		local tools_err = validate_tools_opt(opts.tools)
		if tools_err then
			lib.fail("invalid_arguments", tools_err)
		end
		local run_opts = table.copy(opts)
		run_opts.internal_notification = nil
		run_opts.notification = nil
		run_opts.images = images and lib.copy_deep(images) or nil
		run_opts.image_markers = image_markers and lib.copy_deep(image_markers) or nil
		run_opts.content = content and lib.copy_deep(content) or nil
		run_opts.tools = run_opts.tools and lib.copy_deep(run_opts.tools) or nil
		run_opts.output_schema = run_opts.output_schema and lib.copy_deep(run_opts.output_schema) or nil
		local schema_err = s.validate_output_schema(run_opts)
		if schema_err then
			lib.fail("invalid_arguments", schema_err)
		end
		local pending_media
		if not (opts and opts.queued == true) then
			local media_err, media_cap = s.check_media_support(run_opts)
			if media_err then
				lib.fail("unsupported", media_err, { capability = media_cap })
			end
			pending_media = s.validate_media(run_opts)
		end
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end

		local skey, fp, claim
		if rid then
			skey = session_receipt_key(s)
			fp = mare.crypto.sha256(mare.json.encode({
				input = raw_input,
				when_busy = when_busy,
				queue_only = opts.queue_only,
				output_schema = opts.output_schema,
				system = opts.system,
				tools = opts.tools,
				effort = opts.effort,
			}))
			local replayed
			claim, replayed = claim_request(s.prompt_receipts, s.prompt_pending, skey, rid, fp, "prompt")
			if replayed then
				return replayed
			end
		end
		local function settle_ok(res)
			if claim then
				claim.ok(res)
			end
		end
		local function settle_err(err_val)
			if claim then
				claim.err(err_val)
			end
		end
		local function fail_settled(code, msg, data)
			local _, err_obj = pcall(lib.fail, code, msg, data)
			settle_err(err_obj)
			error(err_obj, 0)
		end
		local _close_pending <close> = claim and claim.guard

		if session_moved(s, expected) then
			fail_settled("stale_session", SESSION_MOVED)
		end
		if switching(s) then
			fail_settled("busy", "session switch in progress; retry")
		end
		do
			local sess = s.D.follow.session and s.D.follow.session()
			local sess_info = sess and sess:info()
			if sess_info and type(sess_info.resume_error) == "string" and sess_info.resume_error ~= "" then
				fail_settled(
					"unavailable",
					("startup blocked: %s — session.create or session.load can fix it"):format(sess_info.resume_error)
				)
			end
		end

		local ok_route, handled, routed = pcall(route_frontend, s, "prompt", text, run_opts)
		if not ok_route then
			settle_err(handled)
			error(handled, 0)
		end
		if handled then
			settle_ok(routed)
			return routed
		end

		local session_op, session_replayed = begin_session_op(s, rid, "agent.prompt", fp, opts, settle_err)
		local _release_op <close> = session_op and session_op.guard
		if session_replayed then
			local orig = copy_result(session_op)
			settle_ok(orig)
			return replay_result_table(orig)
		end
		-- An idle compaction holds the input like a running turn does: it is queued and
		-- `compact/idle` wakes it.
		local held = compacting(s)
		if s.A.busy or held or run_opts.queue_only == true then
			if when_busy == "reject" and (s.A.busy or held) then
				fail_settled("busy", s.A.busy and "agent is busy" or COMPACTING)
			end
			if opts.output_schema ~= nil then
				fail_settled(
					"invalid_arguments",
					"output_schema is not supported when queueing a follow-up on a busy agent"
				)
			end
			local ok_store, store_err = pcall(s.store_media, pending_media)
			if not ok_store then
				settle_err(store_err)
				error(store_err, 0)
			end
			local input_id, err = enqueue(s, s.A.follow, text, run_opts, function(eid)
				return build_session_op(session_op, { status = "queued", input_id = eid })
			end, function(eid)
				if session_op then
					session_op.state.committed = true
				end
				if run_opts.queue_only then
					wakeup.park_input(s, eid)
				end
				settle_ok({ status = "queued", input_id = eid })
			end)
			if not input_id then
				if tostring(err):find(SESSION_MOVED, 1, true) then
					fail_settled("stale_session", tostring(err))
				end
				settle_err(err)
				error(err, 0)
			end
			if not s.A.busy then
				wakeup.wake_pending(s)
			end
			return { status = "queued", input_id = input_id }
		end
		if session_op then
			if session_op.session and session_op.session.release_operation then
				pcall(
					session_op.session.release_operation,
					session_op.session,
					session_op.claim,
					"released for asynchronous turn"
				)
			end
			session_op.state.committed = true
			session_op = nil
		end
		if compacting(s) then
			fail_settled("busy", COMPACTING)
		end
		if when_busy == "reject" then
			local _, _, ready_err = writable_session_state(s, false, true)
			if ready_err then
				fail_settled("agent.rejected", ready_err)
			end
		end
		if run_opts.messages then
			s.A.messages = run_opts.messages
			local target = s.ctx.llm:current()
			if run_opts.history_model and target and run_opts.history_model ~= target.ref then
				local ok, err = pcall(function()
					s.ctx.llm:restore_selection({
						model = run_opts.history_model,
						effort = run_opts.history_effort,
					})
					s.ctx.llm:set_model(target.ref, { target = "session" })
				end)
				if not ok then
					local failure_res = outcome.failure(err, s.A.messages)
					fail_settled("agent.rejected", failure_res.error)
				end
			end
		end
		local ok_store, store_err = pcall(s.store_media, pending_media)
		if not ok_store then
			settle_err(store_err)
			error(store_err, 0)
		end
		local turn_id = claim_prompt(s, run_opts)
		local started = { status = "started", turn_id = turn_id }
		settle_ok(started)
		if s.ctx and s.ctx.kernel and s.ctx.kernel.mark_call_committed then
			s.ctx.kernel:mark_call_committed()
		end
		s.ctx.bus:emit("agent/commit", { turn_id = turn_id, kind = "started" })
		if not s.spawn_turn(function()
			finish_prompt(s, text, run_opts, turn_id)
		end) then
			s.A.busy = false
			s.A.turn_id = nil
		end
		return started
	end

	local function agent_continue(s, self, caller, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "agent.continue options must be a table")
		end
		local expected
		expected, opts = strip_expected_session(opts or {})
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		local handled, routed = route_frontend(s, "continue", nil, opts)
		if handled then
			return routed
		end
		if session_moved(s, expected) then
			lib.fail("stale_session", SESSION_MOVED)
		end
		if switching(s) then
			lib.fail("busy", "session switch in progress; retry")
		end
		do
			local sess = s.D.follow.session and s.D.follow.session()
			local sess_info = sess and sess:info()
			if sess_info and type(sess_info.resume_error) == "string" and sess_info.resume_error ~= "" then
				lib.fail(
					"unavailable",
					("startup blocked: %s — session.create or session.load can fix it"):format(sess_info.resume_error)
				)
			end
		end
		if s.A.busy then
			lib.fail("busy", "agent is busy")
		end
		if compacting(s) then
			lib.fail(
				"busy",
				"Cannot continue turn while compaction in progress; please wait until compaction finishes and try again."
			)
		end
		local run_opts = table.copy(opts)
		if not self.interrupted(self, caller) then
			if #s.A.steer > 0 or #s.A.follow > 0 then
				run_opts.queued = true
			else
				lib.fail("agent.no_pending_work", "nothing to continue")
			end
		end
		local tools_err = validate_tools_opt(opts.tools)
		if tools_err then
			lib.fail("invalid_arguments", tools_err)
		end
		local schema_err = s.validate_output_schema(run_opts)
		if schema_err then
			lib.fail("invalid_arguments", schema_err)
		end
		local run_session_id = s.A.session_id
		local ok_store, store_err = pcall(s.store_media, pending_media)
		if not ok_store then
			settle_err(store_err)
			error(store_err, 0)
		end
		local turn_id = claim_prompt(s, run_opts)
		if s.ctx and s.ctx.kernel and s.ctx.kernel.mark_call_committed then
			s.ctx.kernel:mark_call_committed()
		end
		if
			not s.spawn_turn(function()
				s.ctx.bus:emit(
					"turn/started",
					{ turn_id = turn_id, trigger = run_opts.queued and "queued" or "continue" }
				)
				local ok, res = pcall(s.run, nil, run_opts)
				finalize_turn(s, run_session_id, ok, res, turn_id)
			end)
		then
			s.A.busy = false
			s.A.turn_id = nil
		end
		return { turn_id = turn_id }
	end

	local function agent_steer(s, _, _, raw_input, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "agent.steer options must be a table")
		end
		opts = opts or {}
		local rid = validate_request_id(opts)
		local expected_turn = opts.expected_turn_id
		local text, images, image_markers, content = s.normalize_input(raw_input, opts)
		if
			text:match("^%s*$")
			and not (images and #images > 0)
			and not (content and #content > 0)
			and not opts.custom_message
		then
			lib.fail("invalid_arguments", "steer input must not be empty")
		end
		local run_opts = table.copy(opts)
		run_opts.internal_notification = nil
		run_opts.notification = nil
		run_opts.images = images and lib.copy_deep(images) or nil
		run_opts.image_markers = image_markers and lib.copy_deep(image_markers) or nil
		run_opts.content = content and lib.copy_deep(content) or nil
		run_opts.tools = run_opts.tools and lib.copy_deep(run_opts.tools) or nil
		run_opts.output_schema = run_opts.output_schema and lib.copy_deep(run_opts.output_schema) or nil
		local media_err, media_cap = s.check_media_support(run_opts)
		if media_err then
			lib.fail("unsupported", media_err, { capability = media_cap })
		end
		local pending_media = s.validate_media(run_opts)
		local skey, fp, claim
		if rid then
			skey = session_receipt_key(s)
			fp = mare.crypto.sha256(mare.json.encode({
				input = raw_input,
				expected_turn_id = expected_turn or false,
			}))
			local replayed
			claim, replayed = claim_request(s.steer_receipts, s.steer_pending, skey, rid, fp, "steer")
			if replayed then
				return replayed
			end
		end
		local _close_pending <close> = claim and claim.guard
		local ok, res = pcall(function()
			local handled, routed = route_frontend(s, "steer", text, run_opts)
			if handled then
				return routed
			end
			if not s.A.busy then
				lib.fail("agent.no_active_turn", "no active turn to steer")
			end
			if expected_turn ~= nil and expected_turn ~= s.A.turn_id then
				lib.fail("agent.turn_mismatch", "active turn changed", { turn_id = s.A.turn_id })
			end
			local failure = poison_reason()
			if failure then
				error(failure, 0)
			end
			local session_op, session_replayed = begin_session_op(s, rid, "agent.steer", fp, opts)
			local _release_op <close> = session_op and session_op.guard
			if session_replayed then
				local orig = copy_result(session_op)
				if claim then
					claim.ok(orig)
				end
				return replay_result_table(orig)
			end
			-- A steer received after cancellation belongs to the next turn.
			s.store_media(pending_media)
			local cancelling = s.A.token and s.A.token:is_cancelled()
			local target_queue = cancelling and s.A.follow or s.A.steer
			local input_id, err = enqueue(s, target_queue, text, run_opts, function(eid)
				return build_session_op(session_op, { input_id = eid })
			end, function(eid)
				if session_op then
					session_op.state.committed = true
				end
				if claim then
					claim.ok({ input_id = eid })
				end
			end)
			if not input_id then
				error(err, 0)
			end
			if not s.A.busy then
				wakeup.wake_pending(s)
			end
			return {
				input_id = input_id,
				client_id = (type(run_opts.client_id) == "string" and run_opts.client_id ~= "") and run_opts.client_id
					or nil,
			}
		end)
		if not ok then
			if claim then
				claim.err(res)
			end
			error(res, 0)
		end
		if claim then
			claim.ok(res)
		end
		return res
	end

	local function agent_notify(s, _, _, text, opts)
		if type(text) ~= "string" then
			require("mare_lib").fail("invalid_arguments", "agent.notify requires a text string")
		end
		if opts ~= nil and type(opts) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.notify options must be a table")
		end
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		s.D.inputs.notify_enqueue(text, switching(s), opts and opts.display)
		if opts and opts.wake then
			s.A.wake = true
		end
		if not s.A.busy then
			wakeup.wake_pending(s)
		end
	end

	local function agent_append(s, _, _, msg, opts)
		if opts ~= nil and type(opts) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.append options must be a table")
		end
		if not (opts and opts.operation ~= nil) and type(msg) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.append requires a message table")
		end
		if (opts and opts.operation ~= nil) and msg ~= nil and type(msg) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.append message must be a table")
		end
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		if switching(s) then
			return nil, "session switch in progress; retry"
		end
		if opts and opts.operation ~= nil then
			local prepared = {}
			if msg ~= nil then
				if mare.projection.active() then
					local out, lossy = s.D.persist.project_message(msg, { lossy = true })
					if lossy and mare.ui and mare.ui.notify then
						mare.ui.notify(
							"session entry contained non-UTF-8 bytes; replaced lossily with U+FFFD",
							"warning"
						)
					end
					msg = out
				else
					msg = s.D.persist.project_message(msg)
				end
				msg.timestamp = msg.timestamp or mare.task.now()
				prepared[1] = msg
			end
			local ok, err = pcall(s.D.inputs.mutate, function()
				return true, false, opts.operation, prepared
			end)
			if not ok then
				return nil, tostring(err)
			end
			return true
		end
		msg = s.D.persist.project_message(msg)
		msg.timestamp = msg.timestamp or mare.task.now()
		return s.append(msg)
	end

	local function agent_queue_custom(s, _, _, msg, mode, opts)
		if type(msg) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.queue_custom requires a message table")
		end
		if opts ~= nil and type(opts) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.queue_custom options must be a table")
		end
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		msg = copy_result(s.D.persist.project_message(msg))
		if type(msg) == "table" then
			msg.notification = nil
		end
		if mode == "next_turn" or mode == "pending" then
			if type(msg) == "table" and msg.role == "user" then
				require("mare_lib").fail(
					"invalid_arguments",
					"user-role messages cannot use " .. tostring(mode) .. "; use steer or follow_up"
				)
			end
		end
		if mode == "next_turn" then
			table.insert(s.A.next_turn, msg)
		elseif mode == "pending" then
			table.insert(s.A.pending_custom, msg)
		elseif mode == "steer" or mode == "follow_up" then
			local queue = mode == "steer" and s.A.steer or s.A.follow
			local text = opts and type(opts.text) == "string" and opts.text or ""
			local eid, err = enqueue(s, queue, text, {
				custom_message = msg,
				operation = opts and opts.operation or nil,
			})
			if not eid then
				error(err, 0)
			end
			return eid
		else
			require("mare_lib").fail("invalid_arguments", "invalid custom queue mode: " .. tostring(mode))
		end
		return true
	end

	local function restore_queued_editor(queued)
		local texts, images, text_offset = {}, {}, 0
		---@type {text: string, offset: integer}[]
		local markers = {}
		for _, q in ipairs(queued) do
			local text, shift = q.text or "", 0
			for i, image in ipairs(q.images or {}) do
				images[#images + 1] = image
				local marker = q.image_markers and q.image_markers[i]
				local label = "[Image #" .. #images .. "]"
				local offset = marker and marker.offset + shift
				if marker and text:sub(offset + 1, offset + #marker.text) == marker.text then
					text = text:sub(1, offset) .. label .. text:sub(offset + #marker.text + 1)
					markers[#images] = { text = label, offset = text_offset + offset }
					shift = shift + #label - #marker.text
				else
					markers[#images] = { text = label, offset = text_offset + #text + 1 }
					text = text .. " " .. label
				end
			end
			texts[#texts + 1] = text
			text_offset = text_offset + #text + 2
		end
		if #queued > 0 and mare.ui.connected() then
			mare.ui.set_editor(
				table.concat(texts, "\n\n"),
				{ prepend = true, images = images, image_markers = markers }
			)
		end
	end

	local function agent_cancel(s, _, _, opts)
		if opts ~= nil and type(opts) ~= "table" then
			require("mare_lib").fail("invalid_arguments", "agent.cancel options must be a table")
		end
		opts = opts or {}
		local rid = validate_request_id(opts)
		local turn_id = type(opts.turn_id) == "string" and opts.turn_id ~= "" and opts.turn_id or nil
		if opts.turn_id ~= nil and turn_id == nil then
			require("mare_lib").fail("invalid_arguments", "turn_id must be a non-empty string")
		end
		local mode = opts.mode or "cancel"
		if mode ~= "cancel" and mode ~= "halt" then
			require("mare_lib").fail("invalid_arguments", "mode must be `cancel` or `halt`")
		end
		if mode == "cancel" then
			local handled, routed = route_frontend(s, "cancel", nil, opts)
			if handled then
				return routed
			end
		end
		local clear_queue = mode == "halt" and opts.clear_queue == true
			or (mode == "cancel" and opts.clear_queue ~= false)
		local skey, fp
		if rid then
			skey = session_receipt_key(s)
			fp = mare.crypto.sha256(mare.json.encode({
				turn_id = turn_id or false,
				clear_queue = clear_queue,
				mode = mode,
				reason = opts.reason or false,
			}))
			local replayed = settled_receipt(s.cancel_receipts, skey, rid, fp)
			if replayed then
				return replayed
			end
		end
		local session = s.D.follow.session()
		local info = session and session:info()
		local session_op, session_replayed
		if rid and poison_reason() == nil and not (info and info.readonly) then
			session_op, session_replayed = begin_session_op(s, rid, "agent.cancel", fp, opts)
		end
		local _release_op <close> = session_op and session_op.guard
		if session_replayed then
			local orig = copy_result(session_op)
			record_receipt(s.cancel_receipts, skey, rid, fp, orig)
			return replay_result_table(orig)
		end
		local function finish(res)
			if rid then
				record_receipt(s.cancel_receipts, skey, rid, fp, res)
			end
			return res
		end

		local res_turn_id = nil
		local should_drain = false

		if mode == "halt" then
			if s.A.busy and (turn_id == nil or turn_id == s.A.turn_id) then
				s.A.halt = s.A.halt or tostring(opts.reason or "halted")
			end
			should_drain = clear_queue
		else
			local turn_mismatch = turn_id ~= nil and (not s.A.busy or turn_id ~= s.A.turn_id)
			if not turn_mismatch then
				local compact = s.D.follow and s.D.follow.compact and s.D.follow.compact()
				if
					compact
					and require("mare_lib").callable(compact.busy)
					and compact:busy()
					and require("mare_lib").callable(compact.cancel)
				then
					pcall(compact.cancel, compact)
				end
				if s.A.busy then
					res_turn_id = s.A.turn_id
					-- Cancelling active work is independent of whether the session barrier or reload gate is open.
					if s.A.token then
						if not s.A.token:is_cancelled() then
							local reason = { source = "user" }
							local prefix = "mare.cancel-cause:"
							if
								mare.mode == "child"
								and type(opts.reason) == "string"
								and opts.reason:sub(1, #prefix) == prefix
							then
								local ok, cause = pcall(mare.json.decode, opts.reason:sub(#prefix + 1))
								if ok and type(cause) == "table" and type(cause.source) == "string" then
									reason = cause
								end
							elseif
								opts.reason == "user"
								or opts.reason == "parent"
								or opts.reason == "hook"
								or opts.reason == "disposed"
							then
								reason = { source = opts.reason }
							elseif opts.reason then
								reason.detail = opts.reason
							end
							s.A.cancel_reason = reason
						end
						if not clear_queue and not s.A.token:is_cancelled() then
							-- A retained pre-cancel inbox is visible but does not itself restart work.
							-- Inputs accepted after cancellation remain wakeable.
							wakeup.park_existing_inputs(s)
						end
						s.A.token:cancel()
					end
				end
				should_drain = clear_queue
			end
		end

		local res
		if poison_reason() ~= nil then
			local removed_items = {}
			if should_drain and (#s.A.steer > 0 or #s.A.follow > 0) then
				local entries, deliveries = s.D.inputs.drain_in_memory()
				if #entries > 0 then
					restore_queued_editor(entries)
					removed_items = s.D.queue_view_items(entries, deliveries, true)
				end
			end
			res = { removed = mare.json.array(removed_items) }
			if res_turn_id ~= nil then
				res.turn_id = res_turn_id
			end
		elseif session_op ~= nil or (should_drain and (#s.A.steer > 0 or #s.A.follow > 0)) then
			local out = s.D.inputs.mutate(function(q)
				local e, d = {}, {}
				if should_drain and (#q.steer > 0 or #q.follow_up > 0) then
					e, d = s.D.inputs.drain_entries(q)
				end
				local items = #e > 0 and s.D.queue_view_items(e, d, true) or {}
				local result = { removed = mare.json.array(items) }
				if res_turn_id ~= nil then
					result.turn_id = res_turn_id
				end
				local op = build_session_op(session_op, result)
				return { entries = e, result = result }, #e > 0, op
			end)
			if session_op then
				session_op.state.committed = true
			end
			if #out.entries > 0 then
				restore_queued_editor(out.entries)
			end
			res = out.result
		else
			res = { removed = mare.json.array() }
			if res_turn_id ~= nil then
				res.turn_id = res_turn_id
			end
		end

		return finish(res)
	end

	return {
		agent_prompt = agent_prompt,
		agent_continue = agent_continue,
		agent_steer = agent_steer,
		agent_notify = agent_notify,
		agent_append = agent_append,
		agent_queue_custom = agent_queue_custom,
		agent_cancel = agent_cancel,
	}
end
