-- agent.service: the `agent` service, notification turns, dispose, session and frontend events;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local outcome = require("agent.outcome")
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local append, persist, orphans = D.persist.append, D.persist.persist, D.persist.orphans
	local drain, build_user = D.inputs.drain, D.inputs.build_user
	local note_message, entry = D.inputs.note_message, D.inputs.entry
	local run = D.loop.run

	local wake_if_noted -- defined below (needs run)
	local poison_reason = mare.task.session_error

	local function enqueue(queue, text, opts)
		local kind = queue == A.steer and "steer" or "follow"
		local ok, err = pcall(D.inputs.mutate, function(q)
			q[kind][#q[kind] + 1] = entry(text, opts)
		end, kind == "steer" and A.turn_id or nil)
		if not ok then
			return nil, tostring(err)
		end
		return true
	end

	local agent = {}
	function agent.register_activity(_, caller, name, provider)
		return D.activity.register(caller, name, provider)
	end
	function agent.activity(_, _)
		return D.activity.snapshot()
	end
	local function switching()
		local session = ctx:inject("session")
		return session and type(session.switching) == "function" and session:switching()
	end

	local validate = require("agent.service_validate")(ctx)
	local check_media_support, validate_output_schema = validate.check_media_support, validate.validate_output_schema

	-- Keep the run busy until its completed boundary is persisted, so a switch
	-- cannot publish a different owner while the marker is being written.
	local function complete_run(ok, res)
		if ok and not res.error then
			local written, err = persist({ kind = "run-end", payload = { run_id = A.turn_id }, durable = true })
			if not written then
				res.error = "session write failed: " .. tostring(err)
				res.termination_reason = "error"
			end
		end
		return ok, res
	end

	local function publish_end(res, turn_id)
		local ended_token = A.token
		res.turn_id = turn_id
		ctx:emit("agent/end", res)
		-- Cancelled end listeners cannot immediately restart an automatic chain. Once
		-- that boundary settles, a later explicit resume may use idle admission again.
		if A.token == ended_token and ended_token and ended_token:is_cancelled() and not A.busy then
			A.token = nil
		end
	end

	local function claim_prompt(opts)
		A.busy = true
		A.run_id = A.run_id + 1
		A.token = mare.task.token()
		-- turn id (RPC `prompt` → turnId; every event of the run is tagged with it)
		A.turn_id = opts.turn_id or mare.crypto.random_hex(8)
		return A.turn_id
	end

	local function finish_prompt(text, opts, turn_id)
		-- a new prompt abandons an interrupted request: it won't be retried, its crash mark ends
		if A.resume_request then
			pcall(mare.crash.finish, "req:" .. A.resume_request.id)
			A.resume_request = nil
		end
		local ok, res = pcall(function()
			-- `source`: who sent a prompt that isn't the user's (e.g. "peer": another session's
			-- message) — listeners that count user turns (jobs' wake-up limit) skip those
			ctx:emit("agent/start", {
				text = text,
				images = opts.images,
				content = opts.content,
				image_markers = opts.image_markers,
				turn_id = turn_id,
				source = opts.source,
			})
			if opts.queued then
				return run(nil, opts)
			end
			local user = build_user(text, opts.images, opts.content)
			if opts.transition_id then
				user._transition_id = opts.transition_id
			end
			return run(user, opts)
		end)
		ok, res = complete_run(ok, res)
		A.busy = false
		wake_if_noted()
		if not ok then
			res = outcome.failure(res)
			ctx:emit("agent/error", { error = res.error })
		end
		publish_end(res, turn_id)
		return res
	end

	--- prompt(text, opts) -> {text, messages, usage, structured?, error?, error_kind?, termination_reason?}
	--- opts: {images=, system=, tools={names}, messages={history to start from}, history_model=, source=, output_schema=}
	function agent.prompt(_, _, text, opts)
		opts = opts or {}
		local failure = poison_reason()
		if failure then
			return { error = failure }
		end
		local media_err = check_media_support(opts)
		if media_err then
			return { error = media_err }
		end
		if switching() then
			return { error = "session switch in progress; retry" }
		end
		local schema_err = validate_output_schema(opts)
		if schema_err then
			return { text = "", messages = mare.json.array(), usage = {}, error = schema_err, error_kind = "invalid" }
		end
		if A.busy then
			if opts.output_schema ~= nil then
				return { error = "output_schema is not supported when queueing a follow-up on a busy agent" }
			end
			local accepted, err = enqueue(A.follow, text, opts)
			if not accepted then
				return { error = err }
			end
			ctx:emit("agent/steer", { text = text })
			return { queued = true }
		end
		if opts.messages then
			A.messages = opts.messages
			local target = ctx.llm:current()
			if opts.history_model and target and opts.history_model ~= target.ref then
				local ok, err = pcall(function()
					ctx.llm:set_model(opts.history_model, { save = false, restoring = true, checked = true })
					ctx.llm:set_model(target.ref, { save = false, checked = true })
				end)
				if not ok then
					return outcome.failure(err, A.messages)
				end
			end
		end
		local turn_id = claim_prompt(opts)
		return finish_prompt(text, opts, turn_id)
	end

	-- Public idle admission shares the normal prompt reservation and run lifecycle.
	agent.try_prompt = require("agent.admission")({
		ctx = ctx,
		A = A,
		switching = switching,
		poison_reason = poison_reason,
		check_media_support = check_media_support,
		claim = claim_prompt,
		finish = finish_prompt,
	})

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

	--- interrupted(): true when the context ends mid-turn (last message is a user message,
	--- a tool result, or an assistant message with unanswered tool calls, e.g. after a crash)
	--- — the loop can continue without a new prompt
	function agent.interrupted(_, _)
		local last = A.messages[#A.messages]
		-- the user stopped that turn on purpose: nothing to continue
		if last and last.turn_aborted then
			return false
		end
		return last ~= nil
			and (last.role == "user" or last.role == "tool_result" or last.role == "custom" or has_tool_call(last))
	end

	--- continue(): resume an interrupted turn from the existing context (pi agentLoopContinue);
	--- unfinished tool calls get synthesized "aborted" results by the request normalization
	function agent.continue(self, caller, opts)
		local failure = poison_reason()
		if failure then
			return { error = failure }
		end
		if switching() then
			return { error = "session switch in progress; retry" }
		end
		if A.busy then
			return { error = "busy" }
		end
		if not self.interrupted(self, caller) then
			return { error = "nothing to continue" }
		end
		local schema_err = validate_output_schema(opts)
		if schema_err then
			return { text = "", messages = mare.json.array(), usage = {}, error = schema_err, error_kind = "invalid" }
		end
		A.busy = true
		A.run_id = A.run_id + 1
		A.token = mare.task.token()
		A.turn_id = (opts and opts.turn_id) or mare.crypto.random_hex(8)
		local turn_id = A.turn_id
		ctx:emit("agent/start", { text = nil, continue = true, turn_id = turn_id })
		local ok, res = pcall(run, nil, opts or {})
		ok, res = complete_run(ok, res)
		A.busy = false
		wake_if_noted()
		if not ok then
			res = outcome.failure(res)
			ctx:emit("agent/error", { error = res.error })
		end
		publish_end(res, turn_id)
		return res
	end

	function agent.steer(_, _, text, opts)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		local media_err = check_media_support(opts)
		if media_err then
			error(media_err, 0)
		end
		if A.busy then
			local ok, err = enqueue(A.steer, text, opts)
			if not ok then
				error(err, 0)
			end
			ctx:emit("agent/steer", { text = text })
		else
			local ok, err = enqueue(A.follow, text, opts)
			if not ok then
				error(err, 0)
			end
		end
		return true
	end
	function agent.follow_up(_, _, text, opts)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		local media_err = check_media_support(opts)
		if media_err then
			error(media_err, 0)
		end
		local ok, err = enqueue(A.follow, text, opts)
		if not ok then
			error(err, 0)
		end
		if A.busy then
			ctx:emit("agent/steer", { text = text })
		end
		return true
	end

	--- Run the queued notifications as a new turn (the agent was idle).
	local function run_notes()
		-- A replacement provider can appear before reload completes; wait before
		-- consuming notifications or the request readiness check can reject them.
		ctx:reload_barrier()
		if switching() then
			A.wake = true
			return
		end
		if A.busy or #A.notes == 0 then
			return
		end
		A.busy = true
		A.run_id = A.run_id + 1
		A.token = mare.task.token()
		A.turn_id = mare.crypto.random_hex(8)
		local turn_id = A.turn_id
		ctx:emit("agent/start", { text = nil, notification = true, turn_id = turn_id })
		local ok, res = pcall(function()
			return run(note_message(drain(A.notes)), {})
		end)
		ok, res = complete_run(ok, res)
		A.busy = false
		if not ok then
			res = outcome.failure(res)
			ctx:emit("agent/error", { error = res.error })
		end
		publish_end(res, turn_id)
		wake_if_noted()
	end
	wake_if_noted = function()
		if not A.busy and not switching() and A.wake and #A.notes > 0 then
			A.wake = false
			ctx:spawn(run_notes)
		end
	end

	ctx:on("session/switch-complete", function()
		wake_if_noted()
	end)
	-- A disposed session can no longer publish switch-complete. Retry once a replacement
	-- service is installed, after its own state is ready.
	ctx:with_service("session", function()
		wake_if_noted()
	end)

	--- notify(text, {wake=bool}): deliver a notification to the model. While busy it joins the
	--- next step (several notifications share one message); when idle and wake = true it
	--- starts a new turn, otherwise it waits for the next prompt.
	function agent.notify(_, _, text, opts)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		table.insert(A.notes, text)
		if opts and opts.wake then
			A.wake = true
		end
		if not A.busy then
			wake_if_noted()
		end
	end
	--- append a message to the context without running the model (e.g. `!cmd` output)
	function agent.append(_, _, msg)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		if switching() then
			return nil, "session switch in progress; retry"
		end
		msg.timestamp = msg.timestamp or mare.task.now()
		return append(msg)
	end
	--- queue_custom(msg, mode): queue a custom message for `"next_turn"` or `"pending"` (end of run)
	function agent.queue_custom(_, _, msg, mode)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		if mode == "next_turn" then
			table.insert(A.next_turn, msg)
		elseif mode == "pending" then
			table.insert(A.pending_custom, msg)
		else
			error("invalid custom queue mode: " .. tostring(mode), 0)
		end
		return true
	end
	--- Abort returns the complete queued inputs; the editor receives the same attachments.
	function agent.abort(_, _, opts)
		local request_id = opts and type(opts.request_id) == "string" and opts.request_id ~= "" and opts.request_id
			or nil
		local claim, identity
		local committed = false
		if request_id and ctx.session and ctx.session.claim_operation then
			identity = {
				request_id = request_id,
				kind = "agent/abort",
				fingerprint = mare.crypto.sha256("{}"),
			}
			local err
			claim, err = ctx.session:claim_operation(identity, mare.task.token())
			if not claim then
				return nil, err, tostring(err):find("conflict", 1, true) ~= nil
			end
			if claim.status == "replayed" then
				local result = claim.receipt and claim.receipt.result
				return (result and result.cancelled) or {}, nil, false, true
			end
		end
		local release_guard <close> = setmetatable({}, {
			__close = function()
				if claim and not committed and ctx.session and ctx.session.release_operation then
					pcall(ctx.session.release_operation, ctx.session, claim, "aborted before commit")
				end
			end,
		})
		-- Cancelling active work is independent of whether the inbox can be written.
		if A.token then
			A.token:cancel()
		end
		if opts and opts.keep_inbox then
			return {}
		end
		local queued = D.inputs.mutate(function(q)
			local all = {}
			for _, kind in ipairs({ "steer", "follow" }) do
				for _, item in ipairs(q[kind]) do
					all[#all + 1] = item
				end
				q[kind] = {}
			end
			local operation
			if claim and identity then
				operation = {
					request_id = identity.request_id,
					kind = identity.kind,
					fingerprint = identity.fingerprint,
					claim_id = claim.claim_id,
					result = { ok = true, cancelled = mare.json.array(all) },
				}
			end
			return all, #all > 0, operation
		end)
		committed = true
		local texts, images, markers, text_offset = {}, {}, {}, 0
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
					-- An external image has no editor marker identity. Append an explicit one
					-- instead of guessing that a lookalike in prose belongs to this image.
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
		return queued
	end

	--- halt(reason): end the running run before its next request, with `reason` as its error
	--- (not an interrupt: no turn_aborted marker); e.g. compaction can't free room (SPEC §5.5.1).
	--- Idle: nothing to stop.
	function agent.halt(_, _, reason)
		if A.busy then
			A.halt = A.halt or tostring(reason or "halted")
		end
	end
	function agent.busy(_, _)
		return A.busy
	end
	function agent.messages(_, _)
		return A.messages
	end
	require("agent.service_session")({
		ctx = ctx,
		cfg = cfg,
		A = A,
		persist = persist,
		D = D,
		agent = agent,
	})
	require("agent.service_events")({
		ctx = ctx,
		A = A,
		orphans = orphans,
		agent = agent,
	})
end
