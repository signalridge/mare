-- agent.service: the `agent` service, notification turns, dispose, session and frontend events;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local append, persist, orphans = D.persist.append, D.persist.persist, D.persist.orphans
	local queue_changed, drain, build_user = D.inputs.queue_changed, D.inputs.drain, D.inputs.build_user
	local note_message, entry = D.inputs.note_message, D.inputs.entry
	local run = D.loop.run

	local wake_if_noted -- defined below (needs run)

	local agent = {}

	--- prompt(text, opts) -> {text, messages, usage, error}
	--- opts: {images=, system=, tools={names}, messages={history to start from}, source=}
	function agent.prompt(_, _, text, opts)
		opts = opts or {}
		if A.busy then
			table.insert(A.follow, entry(text, opts))
			queue_changed()
			ctx:emit("agent/steer", { text = text })
			return { queued = true }
		end
		if opts.messages then
			A.messages = opts.messages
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
		ctx:emit("agent/start", { text = text, turn_id = A.turn_id, source = opts.source })
		local ok, res = pcall(run, build_user(text, opts.images), opts)
		A.busy = false
		wake_if_noted()
		if not ok then
			res = { text = "", messages = {}, usage = {}, error = tostring(res) }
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
		A.busy = false
		wake_if_noted()
		if not ok then
			res = { text = "", messages = {}, usage = {}, error = tostring(res) }
			ctx:emit("agent/error", { error = res.error })
		end
		ctx:emit("agent/end", res)
		return res
	end

	function agent.steer(_, _, text, opts)
		if A.busy then
			table.insert(A.steer, entry(text, opts))
			ctx:emit("agent/steer", { text = text })
		else
			table.insert(A.follow, entry(text, opts))
		end
		queue_changed()
	end
	function agent.follow_up(_, _, text, opts)
		table.insert(A.follow, entry(text, opts))
		queue_changed()
		if A.busy then
			ctx:emit("agent/steer", { text = text })
		end
	end

	--- Run the queued notifications as a new turn (the agent was idle).
	local function run_notes()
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
		A.busy = false
		if not ok then
			res = { text = "", messages = {}, usage = {}, error = tostring(res) }
			ctx:emit("agent/error", { error = res.error })
		end
		ctx:emit("agent/end", res)
		wake_if_noted()
	end
	wake_if_noted = function()
		if not A.busy and A.wake and #A.notes > 0 then
			A.wake = false
			ctx:spawn(run_notes)
		end
	end

	--- notify(text, {wake=bool}): deliver a notification to the model. While busy it joins the
	--- next step (several notifications share one message); when idle and wake = true it
	--- starts a new turn, otherwise it waits for the next prompt.
	function agent.notify(_, _, text, opts)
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
		msg.timestamp = msg.timestamp or mare.task.now()
		append(msg)
	end
	--- abort: cancel the run; queued steer/follow-up texts go back to the editor (pi)
	function agent.abort(_, _)
		local queued = {}
		for _, q in ipairs(A.steer) do
			queued[#queued + 1] = type(q) == "table" and q.text or q
		end
		for _, q in ipairs(A.follow) do
			queued[#queued + 1] = type(q) == "table" and q.text or q
		end
		A.follow = {}
		A.steer = {}
		if #queued > 0 then
			queue_changed()
		end
		if A.token then
			A.token:cancel()
		end
		-- above a draft, not over it (pi restoreQueuedMessagesToEditor joins with a blank line)
		if #queued > 0 and mare.ui.connected() then
			mare.ui.set_editor(table.concat(queued, "\n\n"), { prepend = true })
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
		persist({
			kind = "request-aborted",
			durable = true,
			payload = { request_id = rec.request_id, attempt = prev },
		})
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
		persist({ kind = "request", durable = true, payload = { request_id = rec.request_id, attempt = attempt } })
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
		A.steer, A.follow = {}, {}
		for _, t in ipairs(q and q.steer or {}) do
			A.follow[#A.follow + 1] = t
		end
		for _, t in ipairs(q and q.follow or {}) do
			A.follow[#A.follow + 1] = t
		end
	end
	function agent.queued(_, _)
		return { steer = A.steer, follow = A.follow }
	end
	--- the persistence fault (SPEC §3.6 part four): the error of the session write that
	--- failed, nil once the missing records are written again
	function agent.persist_error(_, _)
		return A.persist_error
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
	ctx:on("frontend/steer", function(req)
		agent.steer(agent, ctx, req.text, req.opts)
		return true
	end)
	ctx:on("frontend/follow-up", function(req)
		agent.follow_up(agent, ctx, req.text)
		return true
	end)
	ctx:on("frontend/abort", function()
		agent.abort(agent, ctx)
		return true
	end)
	-- The ID check prevents a disconnect from cancelling a different, newer turn.
	ctx:on("frontend/abort-turn", function(req)
		if A.busy and req.turn_id == A.turn_id then
			agent.abort(agent, ctx)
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
