-- agent.service: the `agent` service, notification turns, dispose, session and frontend events;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
local outcome = require("agent.outcome")
local poison_reason = mare.task.session_error

local wake_if_noted -- defined below (needs run_notes)

local function enqueue(s, queue, text, opts)
	local kind = queue == s.A.steer and "steer" or "follow"
	local ok, err = pcall(
		s.D.inputs.mutate,
		function(q)
			q[kind][#q[kind] + 1] = s.entry(text, opts)
			return true, true, opts and opts.operation
		end,
		kind == "steer" and s.A.turn_id or nil,
		function()
			if opts and opts.turn_id then
				s.ctx.bus:emit("agent/commit", { turn_id = opts.turn_id, kind = "queued" })
			end
		end,
		opts and opts.cancel
	)
	if not ok then
		return nil, tostring(err)
	end
	return true
end

local function switching(s)
	local session = s.D.follow.session()
	return session and require("mare_lib").callable(session.switching) and session:switching()
end

local function compacting(s)
	local compact = s.D.follow.compact()
	return compact and require("mare_lib").callable(compact.busy) and compact:busy()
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

local function turn_status_of(res)
	if res and res.termination_reason == "interrupted" then
		return "cancelled"
	end
	if res and (res.error or (res.termination_reason and res.termination_reason ~= "completed")) then
		return "failed"
	end
	return "completed"
end

local function publish_end(s, res, turn_id)
	local ended_token = s.A.token
	res.turn_id = turn_id
	-- `turn/completed` dispatches still running (a listener may run a nested prompt).
	s.settling = s.settling + 1
	do
		local _guard <close> = setmetatable({}, {
			__close = function()
				s.settling = s.settling - 1
			end,
		})
		s.ctx.bus:emit("turn/completed", {
			turn_id = turn_id,
			status = turn_status_of(res),
			termination_reason = res.termination_reason,
			text = res.text,
			structured = res.structured,
			usage = res.usage,
			error = res.error,
			error_kind = res.error_kind,
			not_sent = res.not_sent,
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
end

local function claim_prompt(s, opts)
	s.A.busy = true
	s.A.run_id = s.A.run_id + 1
	s.A.token = mare.task.token()
	-- turn id (RPC `prompt` → turnId; every event of the run is tagged with it)
	s.A.turn_id = opts.turn_id or mare.crypto.random_hex(8)
	return s.A.turn_id
end

local function finish_prompt(s, text, opts, turn_id)
	-- a new prompt abandons an interrupted request: it won't be retried, its crash mark ends
	if s.A.resume_request then
		local okc, reset_path = pcall(mare.crash.finish, "req:" .. s.A.resume_request.id)
		if okc and reset_path then
			local note = ("crash guard state was corrupt and reset (backup: %s); crash counts were cleared"):format(
				tostring(reset_path)
			)
			mare.log("warn", note)
			if mare.ui and mare.ui.notify then
				mare.ui.notify(note, "warning")
			end
		end
		s.A.resume_request = nil
	end
	local ok, res = pcall(function()
		-- `source`: who sent a prompt that isn't the user's (e.g. "peer": another session's
		-- message) — listeners that count user turns (jobs' wake-up limit) skip those
		s.ctx.bus:emit("turn/started", {
			turn_id = turn_id,
			trigger = opts.source or (opts.queued and "queued") or "prompt",
			text = text and mare.projection.project(text),
			images = opts.images and mare.projection.project(opts.images),
			content = opts.content and mare.projection.project(opts.content),
			image_markers = opts.image_markers and mare.projection.project(opts.image_markers),
			source = opts.source,
		})
		if opts.queued then
			return s.run(nil, opts)
		end
		local user = s.build_user(text, opts.images, opts.content, opts.source, opts.peer_message)
		if opts.transition_id then
			user._transition_id = opts.transition_id
		end
		return s.run(user, opts)
	end)
	ok, res = complete_run(s, ok, res)
	s.A.busy = false
	wake_if_noted(s)
	if not ok then
		res = outcome.failure(res)
	end
	publish_end(s, res, turn_id)
	return res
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

--- Run the queued notifications as a new turn (the agent was idle).
local function run_notes(s)
	-- A replacement provider can appear before reload completes; wait before
	-- consuming notifications or the request readiness check can reject them.
	s.ctx.kernel:reload_barrier()
	if switching(s) or compacting(s) then
		s.A.wake = true
		return
	end
	if s.A.busy or #s.A.notes == 0 then
		return
	end
	s.A.busy = true
	s.A.run_id = s.A.run_id + 1
	s.A.token = mare.task.token()
	s.A.turn_id = mare.crypto.random_hex(8)
	local turn_id = s.A.turn_id
	s.ctx.bus:emit("turn/started", { turn_id = turn_id, trigger = "notification" })
	local ok, res = pcall(function()
		return s.run(s.note_message(s.drain(s.A.notes)), {})
	end)
	ok, res = complete_run(s, ok, res)
	s.A.busy = false
	if not ok then
		res = outcome.failure(res)
	end
	publish_end(s, res, turn_id)
	wake_if_noted(s)
end

wake_if_noted = function(s)
	if not s.A.busy and not switching(s) and not compacting(s) and s.A.wake and #s.A.notes > 0 then
		s.A.wake = false
		s.ctx:spawn(function()
			run_notes(s)
		end)
	end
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
		or info.id ~= expected.session_id
		or info.generation ~= expected.generation
end
local SESSION_MOVED = "the session changed before this prompt was admitted; retry"

local function strip_expected_session(opts)
	if not opts or opts.expected_session == nil then
		return nil, opts
	end
	local own = {}
	for k, v in pairs(opts) do
		own[k] = v
	end
	own.expected_session = nil
	return opts.expected_session, own
end

local function route_frontend(s, op, text, opts)
	local routed = s.ctx.bus:bail("agent/frontend-route", { op = op, text = text, opts = opts })
	if type(routed) == "table" and routed.handled then
		return true, routed.result
	end
	return false
end

local function agent_prompt(s, _, _, text, opts)
	local failure = poison_reason()
	if failure then
		return { error = failure, rejected = true }
	end
	local handled, routed = route_frontend(s, "prompt", text, opts)
	if handled then
		return routed
	end
	local expected
	expected, opts = strip_expected_session(opts or {})
	local media_err = s.check_media_support(opts)
	if media_err then
		return { error = media_err, error_kind = "unsupported", rejected = true }
	end
	if switching(s) then
		return { error = "session switch in progress; retry", error_kind = "busy", rejected = true }
	end
	local schema_err = s.validate_output_schema(opts)
	if schema_err then
		return {
			text = "",
			messages = mare.json.array(),
			usage = {},
			error = schema_err,
			error_kind = "invalid",
			rejected = true,
		}
	end
	if s.A.busy then
		if opts.output_schema ~= nil then
			return {
				error = "output_schema is not supported when queueing a follow-up on a busy agent",
				error_kind = "invalid",
				rejected = true,
			}
		end
		if session_moved(s, expected) then
			return { error = SESSION_MOVED, error_kind = "stale_session", rejected = true }
		end
		local accepted, err = enqueue(s, s.A.follow, text, opts)
		if not accepted then
			-- a queue write that failed (persistence, policy, owner change) is not the caller's to
			-- act on: no error_kind, so frontends treat it as internal
			return { error = err, rejected = true }
		end
		return { queued = true }
	end
	if compacting(s) then
		return { error = "compaction in progress; retry", error_kind = "busy", rejected = true }
	end
	if opts.messages then
		s.A.messages = opts.messages
		local target = s.ctx.llm:current()
		if opts.history_model and target and opts.history_model ~= target.ref then
			local ok, err = pcall(function()
				local spi = s.ctx.llm --[[@as mare.LlmSpi]]
				spi:select_model(opts.history_model, { save = false, restoring = true, checked = true })
				spi:select_model(target.ref, { save = false, checked = true })
			end)
			if not ok then
				return outcome.failure(err, s.A.messages)
			end
		end
	end
	if session_moved(s, expected) then
		return { error = SESSION_MOVED, error_kind = "stale_session", rejected = true }
	end
	local turn_id = claim_prompt(s, opts)
	s.ctx.bus:emit("agent/commit", { turn_id = turn_id, kind = "started" })
	if opts.wait == false then
		s.ctx:spawn(function()
			finish_prompt(s, text, opts, turn_id)
		end)
		return { started = true, queued = false, turn_id = turn_id }
	end
	local done_tx, done_rx = mare.task.channel()
	s.ctx:spawn(function()
		local ok, res = pcall(finish_prompt, s, text, opts, turn_id)
		done_tx:send({ ok = ok, res = res })
	end)
	local msg = done_rx:recv()
	if not msg.ok then
		error(msg.res, 0)
	end
	return msg.res
end

local function agent_continue(s, self, caller, opts)
	local failure = poison_reason()
	if failure then
		return { error = failure }
	end
	local handled, routed = route_frontend(s, "continue", nil, opts)
	if handled then
		return routed
	end
	if switching(s) then
		return { error = "session switch in progress; retry" }
	end
	if s.A.busy then
		return { error = "busy" }
	end
	if compacting(s) then
		return { error = "compaction in progress; retry" }
	end
	if not self.interrupted(self, caller) then
		return { error = "nothing to continue" }
	end
	local schema_err = s.validate_output_schema(opts)
	if schema_err then
		return { text = "", messages = mare.json.array(), usage = {}, error = schema_err, error_kind = "invalid" }
	end
	s.A.busy = true
	s.A.run_id = s.A.run_id + 1
	s.A.token = mare.task.token()
	s.A.turn_id = (opts and opts.turn_id) or mare.crypto.random_hex(8)
	local turn_id = s.A.turn_id
	s.ctx.bus:emit("turn/started", { turn_id = turn_id, trigger = "continue" })
	local ok, res = pcall(s.run, nil, opts or {})
	ok, res = complete_run(s, ok, res)
	s.A.busy = false
	wake_if_noted(s)
	if not ok then
		res = outcome.failure(res)
	end
	publish_end(s, res, turn_id)
	return res
end

local function agent_steer(s, _, _, text, opts)
	local failure = poison_reason()
	if failure then
		error(failure, 0)
	end
	local handled, routed = route_frontend(s, "steer", text, opts)
	if handled then
		return routed
	end
	local media_err = s.check_media_support(opts)
	if media_err then
		error(media_err, 0)
	end
	if s.A.busy then
		local ok, err = enqueue(s, s.A.steer, text, opts)
		if not ok then
			error(err, 0)
		end
	else
		local ok, err = enqueue(s, s.A.follow, text, opts)
		if not ok then
			error(err, 0)
		end
	end
	return true
end

local function agent_follow_up(s, _, _, text, opts)
	local failure = poison_reason()
	if failure then
		error(failure, 0)
	end
	local handled, routed = route_frontend(s, "follow_up", text, opts)
	if handled then
		return routed
	end
	local expected
	expected, opts = strip_expected_session(opts)
	if expected ~= nil and session_moved(s, expected) then
		error(SESSION_MOVED, 0)
	end
	local media_err = s.check_media_support(opts)
	if media_err then
		error(media_err, 0)
	end
	local ok, err = enqueue(s, s.A.follow, text, opts)
	if not ok then
		error(err, 0)
	end
	return true
end

local function agent_notify(s, _, _, text, opts)
	local failure = poison_reason()
	if failure then
		error(failure, 0)
	end
	table.insert(s.A.notes, mare.projection.project(text))
	if opts and opts.wake then
		s.A.wake = true
	end
	if not s.A.busy then
		wake_if_noted(s)
	end
end

local function agent_append(s, _, _, msg, opts)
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
				local out, lossy = mare.projection.project(msg, { lossy = true })
				if lossy and mare.ui and mare.ui.notify then
					mare.ui.notify("session entry contained non-UTF-8 bytes; replaced lossily with U+FFFD", "warning")
				end
				msg = out
			else
				msg = mare.projection.project(msg)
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
	msg = mare.projection.project(msg)
	msg.timestamp = msg.timestamp or mare.task.now()
	return s.append(msg)
end

local function agent_queue_custom(s, _, _, msg, mode)
	local failure = poison_reason()
	if failure then
		error(failure, 0)
	end
	msg = mare.projection.project(msg)
	if mode == "next_turn" then
		table.insert(s.A.next_turn, msg)
	elseif mode == "pending" then
		table.insert(s.A.pending_custom, msg)
	else
		error("invalid custom queue mode: " .. tostring(mode), 0)
	end
	return true
end

local function agent_abort(s, _, _, opts)
	local request_id = opts and type(opts.request_id) == "string" and opts.request_id ~= "" and opts.request_id or nil
	local claim, identity
	local committed = false
	local session = s.D.follow.session()
	if request_id and session and session.claim_operation then
		identity = {
			request_id = request_id,
			kind = "agent/abort",
			fingerprint = mare.crypto.sha256("{}"),
		}
		local err
		claim, err = session:claim_operation(identity, mare.task.token())
		if not claim then
			return nil, err, tostring(err):find("conflict", 1, true) ~= nil
		end
		if claim.status == "replayed" then
			local result = claim.receipt and claim.receipt.result
			return (result and mare.json.array(result.cancelled or {})) or mare.json.array(), nil, false, true
		end
	end
	local release_guard <close> = setmetatable({}, {
		__close = function()
			if claim and not committed and session and session.release_operation then
				pcall(session.release_operation, session, claim, "aborted before commit")
			end
		end,
	})
	-- Cancelling active work is independent of whether the inbox can be written.
	if s.A.token then
		s.A.token:cancel()
	end
	local compact = s.D.follow.compact()
	if
		compact
		and require("mare_lib").callable(compact.busy)
		and compact:busy()
		and require("mare_lib").callable(compact.abort)
	then
		pcall(compact.abort, compact)
	end
	if opts and opts.keep_inbox then
		return mare.json.array()
	end
	local queued = s.D.inputs.mutate(function(q)
		local all = s.D.inputs.drain_entries(q)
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
		mare.ui.set_editor(table.concat(texts, "\n\n"), { prepend = true, images = images, image_markers = markers })
	end
	return mare.json.array(queued)
end

return function(D)
	local validate = require("agent.service_validate")(D.ctx)
	local s = {
		D = D,
		ctx = D.ctx,
		cfg = D.cfg,
		A = D.A,
		settling = 0,
		append = D.persist.append,
		persist = D.persist.persist,
		orphans = D.persist.orphans,
		drain = D.inputs.drain,
		build_user = D.inputs.build_user,
		note_message = D.inputs.note_message,
		entry = D.inputs.entry,
		run = D.loop.run,
		check_media_support = validate.check_media_support,
		validate_output_schema = validate.validate_output_schema,
	}

	local agent = {}
	function agent.register_activity(_, caller, name, provider)
		return D.activity.register(caller, name, provider)
	end
	function agent.activity(_, _)
		return D.activity.snapshot()
	end
	--- step_participant(name, prepare, opts?) -> remove: stage per-step state (and, with
	--- output = "transaction", disclosures) committed atomically before each model request.
	function agent.step_participant(_, caller, name, prepare, opts)
		return D.steps.register(caller, name, prepare, opts)
	end
	function agent.step_state(_, _, name)
		return D.steps.state(name)
	end
	function agent.step_preview(_, _, name, step_id)
		return D.steps.preview(name, step_id)
	end
	--- prompt(text, opts) -> {text, messages, usage, structured?, error?, error_kind?, termination_reason?}
	--- opts: {images=, system=, tools={names}, messages={history to start from}, history_model=, source=, output_schema=}
	function agent.prompt(self, caller, text, opts)
		return agent_prompt(s, self, caller, text, opts)
	end
	-- Public idle admission shares the normal prompt reservation and run lifecycle.
	agent.try_prompt = require("agent.admission")({
		ctx = s.ctx,
		follow = s.D.follow,
		A = s.A,
		switching = function()
			return switching(s)
		end,
		compacting = function()
			return compacting(s)
		end,
		poison_reason = poison_reason,
		check_media_support = s.check_media_support,
		claim = function(opts)
			return claim_prompt(s, opts)
		end,
		finish = function(text, opts, turn_id)
			return finish_prompt(s, text, opts, turn_id)
		end,
	})
	--- interrupted(): true when the context ends mid-turn (last message is a user message,
	--- a tool result, or an assistant message with unanswered tool calls, e.g. after a crash)
	--- — the loop can continue without a new prompt
	function agent.interrupted(_, _)
		local last = s.A.messages[#s.A.messages]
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
		return agent_continue(s, self, caller, opts)
	end
	function agent.steer(self, caller, text, opts)
		return agent_steer(s, self, caller, text, opts)
	end
	function agent.follow_up(self, caller, text, opts)
		return agent_follow_up(s, self, caller, text, opts)
	end
	--- notify(text, {wake=bool}): deliver a notification to the model. While busy it joins the
	--- next step (several notifications share one message); when idle and wake = true it
	--- starts a new turn, otherwise it waits for the next prompt.
	function agent.notify(self, caller, text, opts)
		return agent_notify(s, self, caller, text, opts)
	end
	--- append a message to the context without running the model (e.g. `!cmd` output)
	function agent.append(self, caller, msg, opts)
		return agent_append(s, self, caller, msg, opts)
	end
	--- queue_custom(msg, mode): queue a custom message for `"next_turn"` or `"pending"` (end of run)
	function agent.queue_custom(self, caller, msg, mode)
		return agent_queue_custom(s, self, caller, msg, mode)
	end
	--- Cancel the active turn and/or drain queued inputs; `turn_id` restricts cancellation to that
	--- turn, and `soft = true` stops before the next request with `reason` as the run error.
	function agent.cancel(self, caller, opts)
		if type(opts) == "table" and opts.soft == true then
			if s.A.busy then
				s.A.halt = s.A.halt or tostring(opts.reason or "halted")
			end
			return
		end
		local handled, routed = route_frontend(s, "cancel", nil, opts)
		if handled then
			return routed
		end
		if type(opts) == "table" and opts.turn_id ~= nil then
			local turn_id = opts.turn_id
			if type(turn_id) ~= "string" or turn_id == "" then
				error("agent.cancel({ turn_id }) needs non-empty turn_id", 2)
			end
			if not (s.A.busy and s.A.token) then
				return false, "no active turn to interrupt"
			end
			if s.A.turn_id ~= turn_id then
				return false, ("expected active turn id %s but found %s"):format(turn_id, tostring(s.A.turn_id))
			end
			s.A.token:cancel()
			return true
		end
		if
			type(opts) == "table"
			and next(opts) ~= nil
			and opts.keep_inbox == nil
			and opts.cause == nil
			and opts.request_id == nil
		then
			error("agent.cancel: invalid options", 2)
		end
		return agent_abort(s, self, caller, opts)
	end
	function agent.busy(_, _)
		local handled, routed = route_frontend(s, "busy")
		if handled then
			return routed
		end
		return s.A.busy
	end
	function agent.messages(_, _)
		return s.A.messages
	end
	function agent.baseline_cut(_, _)
		local items = s.D.activity.baseline_items(true)
		local skeletons = s.D.activity.baseline_items(false)
		local function project_queue(q, delivery)
			if s.D.inputs and type(s.D.inputs.queue_view_items) == "function" then
				local deliveries = {}
				for i = 1, #(q or {}) do
					deliveries[i] = delivery
				end
				return mare.json.array(s.D.inputs.queue_view_items(q or {}, deliveries))
			end
			return mare.json.array()
		end
		local steer = project_queue(s.A.steer, "steer")
		local follow = project_queue(s.A.follow, "follow")
		local page_slice = require("mare_lib.baseline_page")
		return {
			retained = {
				state = s.A.busy and "running" or "idle",
				queue = { steer = steer, follow = follow },
				active_turn = s.A.busy and { turn_id = s.A.turn_id } or nil,
				active_items = mare.json.array(skeletons),
			},
			parts = {
				{
					name = "active_items",
					page = function(cursor, max_bytes)
						return page_slice(items, #items, cursor, max_bytes)
					end,
				},
			},
		}
	end
	function agent.list_messages(_, _)
		return { data = mare.json.array(mare.projection.project(s.A.messages, { preserve_invalid = true })) }
	end

	s.ctx:on("session/switch-complete", function()
		wake_if_noted(s)
	end)
	s.ctx:on("compact/completed", function()
		wake_if_noted(s)
	end)
	s.ctx:on("compact/idle", function()
		wake_if_noted(s)
	end)
	-- A disposed session can no longer publish switch-complete. Retry once a replacement
	-- service is installed, after its own state is ready.
	s.ctx:inject({ "session" }, function()
		wake_if_noted(s)
	end)

	require("agent.service_session")({
		ctx = s.ctx,
		cfg = s.cfg,
		A = s.A,
		persist = s.persist,
		D = s.D,
		agent = agent,
		route_frontend = function(op, text, opts)
			return route_frontend(s, op, text, opts)
		end,
	})
	require("agent.service_events")({
		ctx = s.ctx,
		A = s.A,
		orphans = s.orphans,
		agent = agent,
	})
end
