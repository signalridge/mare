-- agent.service: the `agent` service, notification turns, dispose, session and frontend events;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local append, persist, orphans = D.persist.append, D.persist.persist, D.persist.orphans
	local queue_changed, drain, build_user = D.inputs.queue_changed, D.inputs.drain, D.inputs.build_user
	local note_message, entry = D.inputs.note_message, D.inputs.entry
	local run = D.loop.run

	local wake_if_noted -- defined below (needs run)
	local poison_reason = mare.task._session_poison_reason

	local function enqueue(queue, text, opts)
		local e = entry(text, opts)
		table.insert(queue, e)
		local ok, err = pcall(queue_changed)
		if not ok then
			for i, candidate in ipairs(queue) do
				if candidate == e then
					table.remove(queue, i)
					break
				end
			end
			return nil, tostring(err)
		end
		return true
	end

	local agent = {}
	local function switching()
		local session = ctx:inject("session")
		return session and type(session.switching) == "function" and session:switching()
	end

	-- Keep the run busy until its completed boundary is persisted, so a switch
	-- cannot publish a different owner while the marker is being written.
	local function complete_run(ok, res)
		if ok and not res.error then
			local written, err = persist({ kind = "run-end", payload = { run_id = A.turn_id }, durable = true })
			if not written then
				res.error = "session write failed: " .. tostring(err)
			end
		end
		return ok, res
	end

	--- prompt(text, opts) -> {text, messages, usage, error}
	--- opts: {images=, system=, tools={names}, messages={history to start from}, history_model=, source=}
	function agent.prompt(_, _, text, opts)
		opts = opts or {}
		local failure = poison_reason()
		if failure then
			return { error = failure }
		end
		if switching() then
			return { error = "session switch in progress; retry" }
		end
		if A.busy then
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
					return { text = "", messages = A.messages, usage = {}, error = tostring(err) }
				end
			end
		end
		-- a new prompt abandons an interrupted request: it won't be retried, its crash mark ends
		if A.resume_request then
			pcall(mare.crash.finish, "req:" .. A.resume_request.id)
			A.resume_request = nil
		end
		A.busy = true
		A.run_id = A.run_id + 1
		A.token = mare.task.token()
		-- turn id (RPC `prompt` → turnId; every event of the run is tagged with it)
		A.turn_id = opts.turn_id or mare.crypto.random_hex(8)
		-- `source`: who sent a prompt that isn't the user's (e.g. "peer": another session's
		-- message) — listeners that count user turns (jobs' wake-up limit) skip those
		ctx:emit("agent/start", { text = text, images = opts.images, turn_id = A.turn_id, source = opts.source })
		local ok, res = pcall(run, build_user(text, opts.images), opts)
		ok, res = complete_run(ok, res)
		A.busy = false
		wake_if_noted()
		if not ok then
			res = { text = "", messages = mare.json.array(), usage = {}, error = tostring(res) }
			ctx:emit("agent/error", { error = res.error })
		end
		ctx:emit("agent/end", res)
		return res
	end

	--- interrupted(): true when the context ends mid-turn (last message is a user message or a
	--- tool result, e.g. after a crash) — the loop can continue without a new prompt
	function agent.interrupted(_, _)
		local last = A.messages[#A.messages]
		-- the user stopped that turn on purpose: nothing to continue
		if last and last.turn_aborted then
			return false
		end
		return last ~= nil and (last.role == "user" or last.role == "tool_result")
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
		A.busy = true
		A.run_id = A.run_id + 1
		A.token = mare.task.token()
		A.turn_id = (opts and opts.turn_id) or mare.crypto.random_hex(8)
		ctx:emit("agent/start", { text = nil, continue = true, turn_id = A.turn_id })
		local ok, res = pcall(run, nil, opts or {})
		ok, res = complete_run(ok, res)
		A.busy = false
		wake_if_noted()
		if not ok then
			res = { text = "", messages = mare.json.array(), usage = {}, error = tostring(res) }
			ctx:emit("agent/error", { error = res.error })
		end
		ctx:emit("agent/end", res)
		return res
	end

	function agent.steer(_, _, text, opts)
		local failure = poison_reason()
		if failure then
			error(failure, 0)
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
		ctx:emit("agent/start", { text = nil, notification = true, turn_id = A.turn_id })
		local ok, res = pcall(function()
			return run(note_message(drain(A.notes)), {})
		end)
		ok, res = complete_run(ok, res)
		A.busy = false
		if not ok then
			res = { text = "", messages = mare.json.array(), usage = {}, error = tostring(res) }
			ctx:emit("agent/error", { error = res.error })
		end
		ctx:emit("agent/end", res)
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
	--- Abort returns the complete queued inputs; the editor receives the same attachments.
	function agent.abort(_, _)
		-- Cancelling active work is independent of whether the inbox can be written.
		if A.token then
			A.token:cancel()
		end
		local queued, texts, images = {}, {}, {}
		for _, list in ipairs({ A.steer, A.follow }) do
			for _, q in ipairs(list) do
				queued[#queued + 1] = q
				local text = q.text
				local blocks = q.images or {}
				local offset, count = #images, 0
				-- Each submitted draft numbers its own attachments. Rebase before joining;
				-- set_editor then resolves collisions with anything typed since submission.
				text = string.gsub(text or "", "%[Image #%d+%]", function(marker)
					if count >= #(blocks or {}) then
						return marker
					end
					count = count + 1
					return "[Image #" .. (offset + count) .. "]"
				end)
				for i, img in ipairs(blocks or {}) do
					images[#images + 1] = img
					if i > count then
						text = text .. " [Image #" .. (offset + i) .. "]"
					end
				end
				texts[#texts + 1] = text
			end
		end
		local previous_follow, previous_steer = A.follow, A.steer
		A.follow = {}
		A.steer = {}
		if #queued > 0 then
			local ok, err = pcall(queue_changed)
			if not ok then
				A.follow, A.steer = previous_follow, previous_steer
				error(err, 0)
			end
		end
		if #queued > 0 and mare.ui.connected() then
			mare.ui.set_editor(table.concat(texts, "\n\n"), { prepend = true, images = images })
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
	-- messages() and queued() expose mutable tables, including nested message content.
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
		A.claimed, A.claim_order = {}, {}
		A.session_id = snapshot.id
		A.messages = snapshot.messages
		A.tool_states = snapshot.tool_states
		A.resume_request = nil
		A.steer, A.follow = {}, follow
	end

	function agent.set_messages(_, _, msgs)
		A.messages = msgs or {}
		ctx:emit("agent/messages-replaced", { messages = A.messages })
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
		require("agent.queue_shape")(q)
		A.claimed, A.claim_order = {}, {}
		A.steer, A.follow = {}, {}
		for _, t in ipairs(q and q.steer or {}) do
			A.follow[#A.follow + 1] = t
		end
		for _, t in ipairs(q and q.follow or {}) do
			A.follow[#A.follow + 1] = t
		end
	end
	function agent.persist_queued(_, _)
		queue_changed()
		return true
	end
	function agent.queued(_, _)
		return { steer = A.steer, follow = A.follow }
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
	ctx:on("frontend/abort", function()
		return answer(function()
			return { ok = true, cancelled = mare.json.array(agent.abort(agent, ctx)) }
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
