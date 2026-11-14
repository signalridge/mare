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

	local function list_has_media_kind(list, prefix)
		if type(list) ~= "table" then
			return false
		end
		local mime_prefix = prefix .. "/"
		local data_prefix = "data:" .. prefix .. "/"
		for _, item in ipairs(list) do
			if type(item) == "table" then
				local kind = item.kind or item.type
				local mime = type(item.mime) == "string" and item.mime:lower() or ""
				local url = type(item.url) == "string" and item.url:lower() or ""
				if
					kind == prefix
					or mime:sub(1, #mime_prefix) == mime_prefix
					or url:sub(1, #data_prefix) == data_prefix
				then
					return true
				end
			end
		end
		return false
	end

	local function has_video_input(opts)
		if type(opts) ~= "table" then
			return false
		end
		if type(opts.videos) == "table" and #opts.videos > 0 then
			return true
		end
		return list_has_media_kind(opts.attachments, "video")
			or list_has_media_kind(opts.content, "video")
			or list_has_media_kind(opts.images, "video")
	end

	local function has_audio_input(opts)
		if type(opts) ~= "table" then
			return false
		end
		if type(opts.audio) == "table" and next(opts.audio) ~= nil then
			return true
		end
		return list_has_media_kind(opts.attachments, "audio")
			or list_has_media_kind(opts.content, "audio")
			or list_has_media_kind(opts.images, "audio")
	end

	local function check_media_support(opts)
		if has_video_input(opts) then
			local ok, model = pcall(function()
				return ctx.llm:current()
			end)
			if not (ok and type(model) == "table" and model.video == true) then
				return "video input is unsupported: no video-capable backend or model is available"
			end
			return "video input transport is not implemented for the active model"
		end
		if has_audio_input(opts) then
			return "audio input in prompt is unsupported: no audio-capable backend or model is available"
		end
		return nil
	end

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

	local function validate_output_schema(opts)
		if not opts or opts.output_schema == nil then
			return nil
		end
		local ok, compiled = pcall(mare.schema.compile_output, opts.output_schema)
		if not ok then
			return "invalid output_schema: " .. tostring(compiled)
		end
		opts.output_schema = compiled
		return nil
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
	-- The token belongs to this provider instance. Snapshot the raw table graph because
	-- messages() exposes mutable tables, including nested message content.
	-- Identity and contents are both checked; cycles and shared tables are supported.
	local revisions = setmetatable({}, { __mode = "k" })
	local function roots()
		return {
			A.session_id,
			A.messages,
			A.tool_states,
			A.resume_request,
			A.steer,
			A.follow,
			A.pending,
			A.persist_error,
			A.persist_inflight,
		}
	end
	local table_revision = require("mare_lib.table_revision")
	function agent.session_revision(_, _)
		local current = roots()
		local token = {}
		revisions[token] = { roots = current, graph = table_revision.snapshot(current) }
		return token
	end
	function agent.check_session_revision(_, _, token)
		if #A.pending > 0 or A.persist_error or A.persist_inflight > 0 then
			return false
		end
		local revision = revisions[token]
		if not revision then
			return false
		end
		local current = roots()
		for i = 1, 9 do
			if not rawequal(current[i], revision.roots[i]) then
				return false
			end
		end
		return table_revision.unchanged(revision.graph)
	end
	-- Session publication: deliberately synchronous and event-free. The session plugin
	-- emits messages-replaced after its state and writer have been installed together.
	function agent.adopt_session(_, _, snapshot)
		if mare.exec.current() then
			error("agent session publication is unavailable inside a tool call", 0)
		end
		if
			type(snapshot) ~= "table"
			or type(snapshot.id) ~= "string"
			or type(snapshot.messages) ~= "table"
			or type(snapshot.tool_states) ~= "table"
		then
			error("invalid prepared agent session", 0)
		end
		local queue = snapshot.queue
		if queue ~= nil and type(queue) ~= "table" then
			error("invalid session queue", 0)
		end
		local steer, queued = queue and queue.steer or {}, queue and queue.follow or {}
		if type(steer) ~= "table" or type(queued) ~= "table" then
			error("invalid session queue", 0)
		end
		if not agent.check_session_revision(nil, nil, snapshot.revision) then
			error("agent context changed during session preparation", 0)
		end
		-- Build everything that can fail before the first mutation.
		local follow = {}
		for _, t in ipairs(steer) do
			follow[#follow + 1] = t
		end
		for _, t in ipairs(queued) do
			follow[#follow + 1] = t
		end
		A.session_id = snapshot.id
		A.messages = snapshot.messages
		A.tool_states = snapshot.tool_states
		A.resume_request = nil
		A.steer, A.follow = {}, follow
		A.next_turn, A.pending_custom = {}, {}
	end

	function agent.set_messages(_, _, msgs, opts)
		A.messages = msgs or {}
		A.next_turn, A.pending_custom = {}, {}
		if not (opts and opts.notify == false) then
			ctx:emit("agent/messages-replaced", { messages = A.messages })
		end
	end
	--- restore recorded tool call states (session resume): orphan calls get their outcome
	function agent.set_tool_states(_, _, states)
		A.tool_states = states or {}
	end
	function agent.set_session_id(_, _, id)
		A.session_id = id
	end
	--- restore a request that never got a reply (session resume after a crash, SPEC §3.6 part
	--- four): record `aborted`, count the attempt and persist it first, then retry with backoff
	--- (TUI: automatically once idle; other frontends: on continue). Past `request_retries` it
	--- stays "request interrupted" for the user. Half-written tool calls / thinking were never
	--- stored, so nothing of it runs or is resent. opts.clean: the session was closed cleanly
	--- after the marker (shutdown mid-request) — not a crash, so the attempt isn't counted
	--- (pi durable counts only real crashes).
	function agent.set_pending_request(self, caller, rec, opts)
		if type(rec) ~= "table" or type(rec.request_id) ~= "string" then
			A.resume_request = nil
			return
		end
		local prev = math.floor(tonumber(rec.attempt) or 0)
		local clean = type(opts) == "table" and opts.clean == true
		local attempt = clean and prev or prev + 1
		if clean then
			-- the session closed cleanly: a crash-guard mark still left for this request is no
			-- crash (the next begin must not count one); earlier real crashes keep their count
			pcall(mare.crash.release, "req:" .. rec.request_id)
		end
		local ok, err = persist({
			kind = "request-aborted",
			durable = true,
			payload = { request_id = rec.request_id, attempt = prev },
		})
		if not ok then
			return nil, err
		end
		if attempt > cfg.request_retries then
			A.resume_request = nil
			pcall(mare.crash.finish, "req:" .. rec.request_id)
			ctx:emit("agent/notice", {
				level = "warning",
				text = ("the last request was interrupted %d times; not retried automatically — /continue or a new prompt"):format(
					prev
				),
			})
			return
		end
		ok, err =
			persist({ kind = "request", durable = true, payload = { request_id = rec.request_id, attempt = attempt } })
		if not ok then
			return nil, err
		end
		A.resume_request = { id = rec.request_id, attempt = attempt }
		ctx:emit("agent/request-resumed", { request_id = rec.request_id, attempt = attempt, clean = clean or nil })
		if mare.mode == "tui" then
			local delay = math.min(cfg.request_retry_base_ms * 2 ^ (attempt - 1), cfg.request_retry_max_ms)
			ctx:spawn(function()
				mare.task.sleep(delay)
				if A.resume_request and not A.busy and agent.interrupted(self, caller) then
					agent.continue(self, caller)
				end
			end)
		end
	end
	function agent.pending_request(_, _)
		return A.resume_request
	end
	--- restore queued inputs (session resume after a crash): they run as follow-ups
	function agent.set_queued(_, _, q)
		D.inputs.restore(q)
	end

	function agent.queued(_, _)
		return D.inputs.snapshot()
	end
	function agent.prepare_commit(_, _, q, messages, turn_id)
		return D.inputs.prepare(q, messages, turn_id)
	end
	function agent.edit_queued(_, _, id, text, images, image_markers)
		return D.inputs.mutate(function(q)
			for _, kind in ipairs({ "steer", "follow" }) do
				for i, item in ipairs(q[kind]) do
					if item.id == id then
						if text == nil then
							table.remove(q[kind], i)
						else
							item.text, item.images, item.image_markers = text, images, image_markers
						end
						return true
					end
				end
			end
			return false, false
		end)
	end
	function agent.move_queued(_, _, target)
		assert(target == "steer" or target == "follow", "invalid queue target")
		return D.inputs.mutate(function(q)
			local all = {}
			for _, kind in ipairs({ "steer", "follow" }) do
				for _, item in ipairs(q[kind]) do
					all[#all + 1] = item
				end
				q[kind] = {}
			end
			q[target] = all
		end)
	end
	--- the persistence fault (SPEC §3.6 part four): the error of the session write that
	--- failed, nil once the missing records are written again
	function agent.persist_error(_, _)
		return A.persist_error or (A.persist_inflight > 0 and "session persistence in progress" or nil)
	end
	function agent.state(_, _)
		local m = ctx.llm:current()
		return {
			busy = A.busy,
			turn_id = A.busy and A.turn_id or nil,
			turn_cancelled = A.token ~= nil and A.token:is_cancelled() or false,
			model = m and m.ref,
			effort = ctx.llm:effort(),
			message_count = #A.messages,
			session_id = A.session_id,
			queued = #A.steer + #A.follow,
		}
	end

	-- disposing the agent (e.g. /reload) cancels the running turn and its tool tasks
	ctx:on_dispose(function()
		if A.token then
			A.token:cancel()
		end
	end)

	ctx:provide("agent", agent)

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
	-- The ID check prevents a disconnect from cancelling a different, newer turn.
	ctx:on("frontend/abort-turn", function(req)
		if A.busy and req.turn_id == A.turn_id and A.token then
			-- Transport loss cannot return drafts to its caller. Retain the durable inbox.
			A.token:cancel()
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
