-- agent.service: the `agent` service, notification turns, dispose, session and frontend events;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply.
-- Request receipts live in agent.receipts, turn state in agent.turn_state, method bodies in agent.ops;
-- this file keeps the public method table, the service state `s`, and event wiring.
local outcome = require("agent.outcome")
local wakeup = require("agent.wakeup")(outcome)
local lazy = require("mare_lib").lazy
-- receipts, turn_state and ops load on their first call, not while the plugin applies (the
-- startup require budget); each is still built once, from this file's `wakeup` instance.
local load_receipts = lazy(function()
	return require("agent.receipts")
end)
local load_turn_state = lazy(function()
	return require("agent.turn_state")(wakeup)
end)
local load_ops = lazy(function()
	return require("agent.ops")(wakeup, load_turn_state())
end)
local poison_reason = mare.task.session_error

local function forward(loader, name)
	return function(...)
		return loader()[name](...)
	end
end

local enqueue = forward(load_receipts, "enqueue")
local copy_result = forward(load_receipts, "copy_result")
local valid_receipt_result = forward(load_receipts, "valid_receipt_result")
local replay_result_table = forward(load_receipts, "replay_result_table")
local begin_session_op = forward(load_receipts, "begin_session_op")
local build_session_op = forward(load_receipts, "build_session_op")
local validate_request_id = forward(load_receipts, "validate_request_id")
local settled_receipt = forward(load_receipts, "settled_receipt")
local record_receipt = forward(load_receipts, "record_receipt")
local reset_turn_cache = forward(load_turn_state, "reset_turn_cache")
local switching = forward(load_turn_state, "switching")
local compacting = forward(load_turn_state, "compacting")
local writable_session_state = forward(load_turn_state, "writable_session_state")
local complete_run = forward(load_turn_state, "complete_run")
local project_messages = forward(load_turn_state, "project_messages")
local publish_end = forward(load_turn_state, "publish_end")
local register_turn_live = forward(load_turn_state, "register_turn_live")
local claim_prompt = forward(load_turn_state, "claim_prompt")
local finish_prompt = forward(load_turn_state, "finish_prompt")
local has_tool_call = forward(load_turn_state, "has_tool_call")
local route_frontend = forward(load_turn_state, "route_frontend")
local agent_wait = forward(load_turn_state, "agent_wait")
local agent_prompt = forward(load_ops, "agent_prompt")
local agent_continue = forward(load_ops, "agent_continue")
local agent_steer = forward(load_ops, "agent_steer")
local agent_notify = forward(load_ops, "agent_notify")
local agent_append = forward(load_ops, "agent_append")
local agent_queue_custom = forward(load_ops, "agent_queue_custom")
local agent_cancel = forward(load_ops, "agent_cancel")

return function(D)
	local validate = require("agent.service_validate")(D.ctx, D.follow)
	D.validate = validate
	local s = {
		D = D,
		ctx = D.ctx,
		cfg = D.cfg,
		A = D.A,
		disposed = false,
		parked_inputs = nil,
		settling = 0,
		settling_turns = {},
		turn_session_gen = 0,
		turns_live = {},
		turns = {},
		turn_order = {},
		last_turn_id = nil,
		prompt_receipts = {},
		prompt_pending = {},
		steer_receipts = {},
		steer_pending = {},
		cancel_receipts = {},
		enqueue_receipts = {},
		-- forwarders: persist, inputs and loop load on their first call, not while wiring here
		append = function(...)
			return D.persist.append(...)
		end,
		persist = function(...)
			return D.persist.persist(...)
		end,
		orphans = function(...)
			return D.persist.orphans(...)
		end,
		drain = function(...)
			return D.inputs.drain(...)
		end,
		build_user = function(...)
			return D.inputs.build_user(...)
		end,
		note_message = function(...)
			return D.inputs.note_message(...)
		end,
		take_notes = function(...)
			return D.inputs.take_notes(...)
		end,
		entry = function(...)
			return D.inputs.entry(...)
		end,
		run = function(...)
			return D.loop.run(...)
		end,
		switching = switching,
		compacting = compacting,
		complete_run = complete_run,
		publish_end = publish_end,
		register_turn_live = register_turn_live,
		claim_prompt = claim_prompt,
		finish_prompt = finish_prompt,
		spawn_turn = D.spawn_turn,
		normalize_input = validate.normalize_input,
		check_media_support = validate.check_media_support,
		validate_media = validate.validate_media,
		store_media = validate.store_media,
		validate_output_schema = validate.validate_output_schema,
	}
	local CONSUMED_INPUT_TURN_CAP = 256
	s.consumed_input_turns = {}
	local function record_consumed_input_turns(session_id, ids, turn_id)
		if type(session_id) ~= "string" or session_id == "" or type(turn_id) ~= "string" or turn_id == "" then
			return
		end
		local bucket = s.consumed_input_turns[session_id]
		if not bucket then
			bucket = { by_id = {}, order = {} }
			s.consumed_input_turns[session_id] = bucket
		end
		for _, id in ipairs(ids or {}) do
			if type(id) == "string" and id ~= "" then
				if bucket.by_id[id] == nil then
					bucket.order[#bucket.order + 1] = id
				end
				bucket.by_id[id] = turn_id
				while #bucket.order > CONSUMED_INPUT_TURN_CAP do
					local old = table.remove(bucket.order, 1)
					bucket.by_id[old] = nil
				end
			end
		end
	end
	D.on_consume_inputs = function(ids, turn_id)
		if s.parked_inputs then
			for _, id in ipairs(ids or {}) do
				s.parked_inputs[id] = nil
			end
		end
		record_consumed_input_turns(s.A.session_id, ids, turn_id or s.A.turn_id)
	end
	D.is_input_parked = function(id)
		return s.parked_inputs ~= nil and id ~= nil and s.parked_inputs[id] == true
	end

	local ENQUEUE_PUBLIC_KEYS = {
		cancel = true,
		delivery = true,
		source = true,
		input_context = true,
		request_id = true,
		images = true,
		image_markers = true,
		attachments = true,
	}
	local function pick_enqueue_opts(raw_opts)
		if raw_opts == nil then
			return {}
		end
		local lib = require("mare_lib")
		if type(raw_opts) ~= "table" then
			lib.fail("invalid_arguments", "enqueue options must be a table")
		end
		if raw_opts.custom_message ~= nil or raw_opts.notification ~= nil then
			lib.fail("invalid_arguments", "enqueue does not accept internal message classification fields")
		end
		local out = {}
		for k in pairs(ENQUEUE_PUBLIC_KEYS) do
			if raw_opts[k] ~= nil then
				out[k] = raw_opts[k]
			end
		end
		return out
	end
	local agent = {}
	function agent.capabilities(_, _)
		return { input_admission = 1 }
	end
	function agent.enqueue(_, _, raw_input, owner, raw_opts)
		local lib = require("mare_lib")
		local opts = pick_enqueue_opts(raw_opts)
		local rid = validate_request_id(opts)
		local delivery = opts.delivery or "follow_up"
		if delivery ~= "follow_up" and delivery ~= "steer" then
			lib.fail("invalid_arguments", "delivery must be `follow_up` or `steer`")
		end
		local text, images, image_markers, content = s.normalize_input(raw_input, opts)
		if text:match("^%s*$") and not (images and #images > 0) and not (content and #content > 0) then
			lib.fail("invalid_arguments", "enqueue input must not be empty")
		end
		local run_opts = table.copy(opts)
		run_opts.images = images and lib.copy_deep(images) or nil
		run_opts.image_markers = image_markers and lib.copy_deep(image_markers) or nil
		run_opts.content = content and lib.copy_deep(content) or nil
		if opts.input_context ~= nil then
			run_opts.input_context = mare.projection.project(copy_result(opts.input_context))
		end
		local media_err, media_cap = s.check_media_support(run_opts)
		if media_err then
			lib.fail("unsupported", media_err, { capability = media_cap })
		end
		local pending_media = s.validate_media(run_opts)
		local sess, info, ready_err, ready_status = writable_session_state(s, true, false)
		if not info then
			return { status = ready_status, durable = false, error = ready_err }
		end
		if
			type(owner) ~= "table"
			or owner.session_id ~= info.session_id
			or owner.session_epoch ~= info.session_epoch
		then
			return {
				status = "stale",
				durable = false,
				error = "active session changed before enqueue",
				session_id = info.session_id,
				session_epoch = info.session_epoch,
			}
		end
		local sess_owner = sess.identity and sess:identity() or nil
		local enqueue_owner = {
			session_id = owner.session_id,
			session_epoch = owner.session_epoch,
			owner = sess_owner,
		}
		local failure = poison_reason()
		if failure then
			return { status = "rejected", durable = false, error = tostring(failure) }
		end
		if switching(s) then
			return { status = "rejected", durable = false, error = "session switch in progress; retry" }
		end
		if opts.cancel and opts.cancel:is_cancelled() then
			return { status = "cancelled", durable = false, error = "cancelled" }
		end
		local function post_claim_ready()
			local post_sess, post_info, post_err, post_status = writable_session_state(s, true, false)
			if not post_info then
				return nil, nil, { status = post_status, durable = false, error = post_err }
			end
			if not rawequal(post_sess, sess) then
				return nil,
					nil,
					{
						status = "stale",
						durable = false,
						error = "session provider changed before enqueue",
						session_id = post_info.session_id,
						session_epoch = post_info.session_epoch,
					}
			end
			if owner.session_id ~= post_info.session_id or owner.session_epoch ~= post_info.session_epoch then
				return nil,
					nil,
					{
						status = "stale",
						durable = false,
						error = "active session changed before enqueue",
						session_id = post_info.session_id,
						session_epoch = post_info.session_epoch,
					}
			end
			local post_failure = poison_reason()
			if post_failure then
				return nil, nil, { status = "rejected", durable = false, error = tostring(post_failure) }
			end
			if switching(s) then
				return nil, nil, { status = "rejected", durable = false, error = "session switch in progress; retry" }
			end
			if opts.cancel and opts.cancel:is_cancelled() then
				return nil, nil, { status = "cancelled", durable = false, error = "cancelled" }
			end
			return post_sess, post_info, nil
		end
		local skey, fp, cached_replay
		if rid then
			if not (sess and sess.claim_operation) then
				return {
					status = "rejected",
					durable = false,
					error = "session provider does not support atomic idempotency receipts",
				}
			end
			skey = tostring(info.session_id or s.A.session_id or "")
			fp = mare.crypto.sha256(mare.json.encode_strict({
				session_id = info.session_id,
				delivery = delivery,
				text = text,
				images = run_opts.images or false,
				image_markers = run_opts.image_markers or false,
				content = run_opts.content or false,
				source = opts.source or false,
				input_context_present = opts.input_context ~= nil,
				input_context = opts.input_context ~= nil and run_opts.input_context or false,
			}))
			cached_replay = settled_receipt(s.enqueue_receipts, skey, rid, fp)
			if cached_replay then
				local _, _, gate_err = post_claim_ready()
				if gate_err then
					return gate_err
				end
				return cached_replay
			end
		end
		local session_op, session_replayed, op_err = begin_session_op(s, rid, "agent.enqueue", fp, {
			cancel = opts.cancel,
			return_typed_error = true,
		}, nil, enqueue_owner, sess)
		if op_err then
			if op_err.code == "cancelled" then
				return { status = "cancelled", durable = false, error = "cancelled" }
			elseif op_err.code == "stale_session" then
				return { status = "stale", durable = false, error = tostring(op_err) }
			end
			return { status = "rejected", durable = false, error = tostring(op_err) }
		end
		local _release_op <close> = session_op and session_op.guard
		local post_sess, post_info, gate_err = post_claim_ready()
		if gate_err then
			return gate_err
		end
		if session_replayed then
			local orig = copy_result(session_op)
			if rid then
				record_receipt(s.enqueue_receipts, skey, rid, fp, orig)
			end
			return replay_result_table(orig)
		end
		local target_queue = delivery == "steer" and s.A.steer or s.A.follow
		local ok_store, store_err = pcall(s.store_media, pending_media)
		if not ok_store then
			error(store_err, 0)
		end
		local committed_receipt
		local input_id, err, attempted_eid = enqueue(s, target_queue, text, run_opts, function(eid)
			committed_receipt = {
				status = "queued",
				durable = true,
				input_id = eid,
				session_id = post_info.session_id,
				session_epoch = post_info.session_epoch,
			}
			return build_session_op(session_op, committed_receipt)
		end, function(eid)
			if session_op then
				session_op.state.committed = true
			end
			wakeup.park_input(s, eid)
			if rid then
				record_receipt(s.enqueue_receipts, skey, rid, fp, committed_receipt)
			end
		end, enqueue_owner, post_sess)
		if not input_id then
			local err_code = type(err) == "table" and err.code or nil
			local err_phase = type(err) == "table" and err.phase or nil
			if
				rid
				and (err_phase == "committed" or err_code == "post_commit_failed" or err_code == "missing_operation_receipt" or err_code == "cancelled" or (opts.cancel and opts.cancel:is_cancelled()))
				and type(post_sess.operation_receipt) == "function"
			then
				local ok_rec, rec_res, rec_err, rec_code = pcall(post_sess.operation_receipt, post_sess, {
					request_id = rid,
					kind = "agent.enqueue",
					fingerprint = fp,
					owner = sess_owner,
				})
				if
					ok_rec
					and type(rec_res) == "table"
					and rec_res.status == "replayed"
					and valid_receipt_result(rec_res.receipt, rid, "agent.enqueue", fp)
				then
					local orig = copy_result(rec_res.receipt.result)
					wakeup.park_input(s, orig.input_id)
					record_receipt(s.enqueue_receipts, skey, rid, fp, orig)
					return orig
				elseif ok_rec and rec_code == "conflict" then
					lib.fail(
						"request_id_conflict",
						tostring(rec_err or ("request_id %q was already used for a different payload"):format(rid))
					)
				end
			end
			if
				err_phase == "committed"
				or err_code == "post_commit_failed"
				or err_code == "missing_operation_receipt"
			then
				return {
					status = "indeterminate",
					input_id = attempted_eid,
					error = tostring(err),
				}
			end
			if err_code == "cancelled" or (opts.cancel and opts.cancel:is_cancelled()) then
				return { status = "cancelled", durable = false, error = "cancelled" }
			end
			if err_code == "stale_session" then
				return { status = "stale", durable = false, error = tostring(err) }
			end
			return { status = "rejected", durable = false, error = tostring(err) }
		end
		return committed_receipt
	end
	function agent.resume_input(_, _, owner, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "resume_input options must be a table")
		end
		opts = opts or {}
		if opts.input_id ~= nil and (type(opts.input_id) ~= "string" or opts.input_id == "") then
			lib.fail("invalid_arguments", "input_id must be a non-empty string")
		end
		if
			type(owner) ~= "table"
			or type(owner.session_id) ~= "string"
			or owner.session_id == ""
			or type(owner.session_epoch) ~= "string"
			or owner.session_epoch == ""
		then
			lib.fail("invalid_arguments", "session owner must provide non-empty session_id and session_epoch")
		end
		local function fail_resume_state(status, msg)
			if status == "stale" then
				lib.fail("stale_session", tostring(msg or "session owner mismatch"))
			elseif status == "busy" then
				lib.fail("busy", tostring(msg or "agent is busy"))
			end
			lib.fail("agent.rejected", tostring(msg or "input resume rejected"))
		end
		for _ = 1, 4 do
			local gen = s.A.run_id
			local seq = s.A.session_seq
			local sess, info, pre_err, pre_status = writable_session_state(s, true, true)
			if not info then
				fail_resume_state(pre_status, pre_err)
			end
			if owner.session_id ~= info.session_id or owner.session_epoch ~= info.session_epoch then
				lib.fail("stale_session", "session owner mismatch")
			end
			if s.A.busy then
				lib.fail("busy", "agent is busy")
			end
			local sw_busy = switching(s)
			local cmp_busy = compacting(s)
			if sw_busy or cmp_busy then
				lib.fail("busy", "compaction or switch in progress")
			end
			local failure = poison_reason()
			if failure then
				lib.fail("agent.rejected", tostring(failure))
			end
			if s.A.busy then
				lib.fail("busy", "agent is busy")
			end
			local cur_sess, cur_info, cur_err, cur_status
			local ok_sync, sync_err = pcall(mare.task.call_sync, function()
				cur_sess, cur_info, cur_err, cur_status = writable_session_state(s, true, true)
				if not cur_info then
					return
				end
				if cur_sess and lib.callable(cur_sess.switching) and cur_sess:switching() then
					cur_err, cur_status = "compaction or switch in progress", "busy"
				end
				local compact = s.D.follow and s.D.follow.compact and s.D.follow.compact()
				if not cur_err and compact and lib.callable(compact.busy) and compact:busy() then
					cur_err, cur_status = "compaction or switch in progress", "busy"
				end
			end)
			if not ok_sync then
				lib.fail("busy", tostring(sync_err or "session state check failed"))
			end
			if cur_err then
				fail_resume_state(cur_status, cur_err)
			end
			if
				not cur_info
				or owner.session_id ~= cur_info.session_id
				or owner.session_epoch ~= cur_info.session_epoch
			then
				lib.fail("stale_session", "session owner mismatch")
			end
			if
				not s.A.busy
				and s.A.run_id == gen
				and s.A.session_seq == seq
				and cur_sess ~= nil
				and rawequal(cur_sess, sess)
			then
				local target_id
				if opts.input_id then
					for _, queue in ipairs({ s.A.steer, s.A.follow }) do
						for _, item in ipairs(queue or {}) do
							if item.input_id == opts.input_id then
								target_id = item.input_id
								break
							end
						end
						if target_id then
							break
						end
					end
					if not target_id then
						return { status = "empty", error = "queued input not found: " .. tostring(opts.input_id) }
					end
					if s.parked_inputs then
						s.parked_inputs[target_id] = nil
					end
				else
					local head = (s.A.steer and s.A.steer[1]) or (s.A.follow and s.A.follow[1])
					if not head or not head.input_id then
						return { status = "empty", error = "no queued inputs to resume" }
					end
					target_id = head.input_id
					s.parked_inputs = nil
				end
				local run_opts = {
					queued = true,
					input_id = opts.input_id,
					skip_parked = opts.input_id ~= nil or nil,
				}
				local turn_id = claim_prompt(s, run_opts)
				if s.ctx and s.ctx.kernel and s.ctx.kernel.mark_call_committed then
					s.ctx.kernel:mark_call_committed()
				end
				if not s.spawn_turn(function()
					finish_prompt(s, nil, run_opts, turn_id)
				end) then
					s.A.busy = false
					s.A.turn_id = nil
				end
				return { status = "started", turn_id = turn_id, input_id = target_id }
			end
		end
		lib.fail("busy", "agent state changed while resuming")
	end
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
	--- prompt(text, opts) -> {status, turn_id?, input_id?, ...}
	--- opts: {when_busy=, request_id=, expected_session=, output_schema=, system=, tools=, source=, effort=, ...}
	function agent.prompt(self, caller, raw_input, opts)
		local clean_opts = opts
		if type(opts) == "table" then
			clean_opts = {}
			for k, v in pairs(opts) do
				if k ~= "internal_notification" and k ~= "notification" then
					clean_opts[k] = v
				end
			end
		end
		return agent_prompt(s, self, caller, raw_input, clean_opts)
	end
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
	--- continue(): resume an interrupted turn from the existing context;
	--- unfinished tool calls get synthesized "aborted" results by the request normalization
	function agent.continue(self, caller, opts)
		return agent_continue(s, self, caller, opts)
	end
	function agent.steer(self, caller, raw_input, opts)
		return agent_steer(s, self, caller, raw_input, opts)
	end
	function agent.cancel(self, caller, opts)
		return agent_cancel(s, self, caller, opts)
	end
	function agent.wait(self, caller, turn_id, opts)
		return agent_wait(s, self, caller, turn_id, opts)
	end
	--- notify(text, {wake=bool}): deliver a notification to the model. While busy it joins the
	--- next step (several notifications share one message); when idle and wake = true it
	--- starts a new turn, otherwise it waits for the next prompt.
	function agent.notify(self, caller, text, opts)
		return agent_notify(s, self, caller, text, opts)
	end
	function D.notify_output(text, opts)
		if s.disposed then
			return false, "active_output_unavailable"
		end
		agent_notify(s, nil, nil, text, opts)
		return true
	end
	--- append a message to the context without running the model (e.g. `!cmd` output)
	function agent.append(self, caller, msg, opts)
		return agent_append(s, self, caller, msg, opts)
	end
	--- queue_custom(msg, mode, opts?): queue a custom message for `"next_turn"`, `"pending"`, `"steer"`, or `"follow_up"`
	function agent.queue_custom(self, caller, msg, mode, opts)
		return agent_queue_custom(s, self, caller, msg, mode, opts)
	end
	---@param opts? {cursor?: string, limit?: integer}
	function agent.list_messages(_, _, opts)
		local projected = project_messages(s, s.A.messages, { preserve_invalid = true }) or {}
		if type(opts) == "table" and (opts.cursor ~= nil or opts.limit ~= nil) then
			return require("mare_lib").paginate(projected, { cursor = opts.cursor, limit = opts.limit })
		end
		return { data = mare.json.array(projected) }
	end
	function agent.input_turn(_, _, input_id)
		local bucket = s.consumed_input_turns[s.A.session_id]
		local turn_id = bucket and bucket.by_id and bucket.by_id[input_id] or nil
		return turn_id and { turn_id = turn_id } or {}
	end
	function agent.messages(_, _)
		return s.A.messages
	end
	function agent.baseline_cut(_, _)
		local items = s.D.activity.baseline_items(true)
		local skeletons = s.D.activity.baseline_items(false)
		local function project_queue(q, delivery)
			if type(s.D.queue_view_items) == "function" then
				local deliveries = {}
				for i = 1, #(q or {}) do
					deliveries[i] = delivery
				end
				return mare.json.array(s.D.queue_view_items(q or {}, deliveries))
			end
			return mare.json.array()
		end
		local steer = project_queue(s.A.steer, "steer")
		local follow_up = project_queue(s.A.follow, "follow_up")
		local page_slice = require("mare_lib.baseline_page")
		return {
			retained = {
				state = s.A.busy and "running" or "idle",
				queue = { steer = steer, follow_up = follow_up },
				active_turn = s.A.busy and { turn_id = s.A.turn_id } or nil,
				active_items = mare.json.array(skeletons),
			},
			parts = {
				{
					name = "active_items",
					page = function(cursor, max_bytes, limit)
						return page_slice(items, #items, cursor, max_bytes, limit)
					end,
				},
			},
		}
	end

	s.ctx:on("session/switch-completed", function()
		wakeup.wake_pending(s)
	end)
	s.ctx:on("session/deleted", function(ev)
		if ev and type(ev.session_id) == "string" and ev.session_id ~= "" then
			local skey = ev.session_id
			s.prompt_receipts[skey] = nil
			s.prompt_pending[skey] = nil
			s.steer_receipts[skey] = nil
			s.steer_pending[skey] = nil
			s.cancel_receipts[skey] = nil
			s.enqueue_receipts[skey] = nil
			s.consumed_input_turns[skey] = nil
		end
	end)
	-- compaction finished: the built-in compact signals every release (`compact/idle`, which
	-- covers summarize_only and early exits); a replacement compact service signals through the
	-- public `compact/completed`. Waking is idempotent, so both arriving runs the pending work once.
	s.ctx:on("compact/completed", function()
		wakeup.wake_pending(s)
	end)
	s.ctx:on("compact/idle", function()
		wakeup.wake_pending(s)
	end)
	-- A disposed session can no longer publish switch-complete. Retry once a replacement
	-- service is installed, after its own state is ready.
	s.ctx:inject({ "session" }, function()
		wakeup.wake_pending(s)
	end)

	require("agent.service_session")({
		ctx = s.ctx,
		cfg = s.cfg,
		A = s.A,
		persist = s.persist,
		D = s.D,
		agent = agent,
		spawn_turn = s.spawn_turn,
		on_restore = function()
			wakeup.park_existing_inputs(s)
		end,
		on_session_change = function()
			reset_turn_cache(s)
		end,
		route_frontend = function(op, text, opts)
			return route_frontend(s, op, text, opts)
		end,
	})
	require("agent.service_events")({
		ctx = s.ctx,
		A = s.A,
		orphans = s.orphans,
		agent = agent,
		on_dispose = function()
			s.disposed = true
			D.disposed = true
		end,
	})
end
