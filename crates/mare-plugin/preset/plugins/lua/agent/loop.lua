-- agent.loop: the agent loop (run: requests, retries, tool dispatch, steering); part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local model_snapshot = require("agent.model_snapshot")
	local outcome = require("agent.outcome")
	local orphans, append, append_with_status, persist =
		D.persist.orphans, D.persist.append, D.persist.append_with_status, D.persist.persist
	local tool_calls, result_message = D.tool_exec.tool_calls, D.tool_exec.result_message
	local tool_state, run_tool = D.tool_exec.tool_state, D.tool_exec.run_tool
	local text_msg, drain, note_message = D.inputs.text_msg, D.inputs.drain, D.inputs.note_message
	local build_user = D.inputs.build_user

	local function add_usage(total, u)
		if not u then
			return
		end
		for k, v in pairs(u) do
			if type(v) == "number" then
				total[k] = (total[k] or 0) + v
			end
		end
	end

	--- Run the loop until the model stops and the follow-up queue is empty.
	local function run(first_user, opts)
		local new_msgs = {}
		local usage = {}
		local last_text, final_text, run_error, structured = "", "", nil, nil
		local termination_reason, error_kind = "completed", nil
		local function interrupt()
			run_error = "aborted"
			termination_reason = "interrupted"
			error_kind = "aborted"
		end
		local compiled_output_schema = nil
		if opts and opts.output_schema ~= nil then
			local ok_schema, compiled = pcall(mare.schema.compile_output, opts.output_schema)
			if not ok_schema then
				run_error = "invalid output_schema: " .. tostring(compiled)
				error_kind = "invalid"
				ctx:emit("agent/error", { error = run_error })
			else
				compiled_output_schema = compiled
			end
		end
		local token = A.token
		A.run_msgs = mare.json.array()
		A.halt = nil
		-- a previous run that died mid-tool (crash, kill, dispose): record what is known
		orphans().settle()
		local turns = 0
		-- false while nothing went to the model: a refused readiness vote says "not sent"
		local requested = false
		-- consecutive context overflows answered by compaction (Kimi: at most 3, then stop)
		local overflow_rounds = 0
		local image_rounds = 0 -- image-limit offloads in a row (at most 2: older, then all)
		-- freshness before the first request (SPEC §3.6 part 6): listeners refresh what the
		-- request depends on (instruction files, skills; MCP servers marked `required = true`
		-- are waited for without a cap, `direct` ones are not waited for). Later updates wait
		-- for the next prompt.
		local prepared, prepare_error = pcall(function()
			ctx:emit_checked("request/prepare", { model = ctx.llm:current(), cancel = token })
		end)
		-- Both preparation failures and readiness denials stop before request/build,
		-- persistence or provider I/O. The readiness vote is repeated for every prompt.
		if token:is_cancelled() then
			interrupt()
		elseif not prepared then
			run_error = tostring(prepare_error)
			termination_reason = "error"
			ctx:emit("agent/error", { error = run_error })
		else
			-- Own the entire admission callback scope without placing an opaque token in
			-- the public policy payload. Cancellation closes nested provider preparation too.
			local _, readiness = mare.task.select(function()
				return ctx:policy("request/ready", { model = ctx.llm:current() })
			end, function()
				token:wait()
			end)
			if token:is_cancelled() then
				interrupt()
			elseif not readiness or readiness.decision ~= "allow" then
				run_error = (readiness and readiness.reason) or "request readiness was not approved"
				termination_reason = "error"
				ctx:emit("agent/error", { error = run_error })
			end
		end
		-- Acquire the first request lease before consuming queued inputs or appending the first
		-- user message: a lease failure (reload/poison/concurrent request) refuses the prompt
		-- with `not_sent = true`, so nothing may be consumed or persisted yet.
		local first_lease <close> = (function()
			if run_error then
				return nil
			end
			if token:is_cancelled() then
				run_error = "aborted"
				return nil
			end
			if 1 > cfg.max_turns then
				run_error = "max turns exceeded"
				return nil
			end
			local lease, lease_error = mare.request_lease()
			if not lease then
				run_error = lease_error or "request readiness was not approved"
				ctx:emit("agent/error", { error = run_error })
				return nil
			end
			return lease
		end)()
		-- a refused prompt (preparation or readiness: a blocking plugin failure, an init.lua
		-- error, a hook's veto) is not part of the conversation: the frontend gives its text
		-- back to the input box (SPEC §3.6 part five, Claude Code), so sending it again
		-- doesn't repeat it. An interrupt keeps it, as does a turn of notifications (no one
		-- would send those again); pending notifications wait for the next prompt.
		local refused = run_error and termination_reason ~= "interrupted"
		if first_user and (not refused or first_user.notification) then
			append(first_user)
		end
		if not run_error and opts.queued then
			local messages, input_error = D.inputs.consume("all", token)
			if not messages then
				run_error = input_error
			end
		end
		-- notifications that waited for this prompt go in before the first request
		if not refused and #A.notes > 0 then
			append(note_message(drain(A.notes)))
		end
		if not refused and #A.next_turn > 0 then
			for _, m in ipairs(drain(A.next_turn)) do
				append(m)
			end
		end
		-- the tool list is stable (SPEC §5.5): it's re-read between requests only when tools
		-- were added or removed (e.g. MCP tools loaded by tool_search) or the model changed —
		-- one provider cache invalidation, recorded in /profile; never inside a request
		local tool_defs, tool_defs_model, tool_defs_gen = nil, nil, nil
		local used_first_lease = false
		while not run_error do
			if token:is_cancelled() then
				run_error = "aborted"
				break
			end
			turns = turns + 1
			if turns > cfg.max_turns then
				run_error = "max turns exceeded"
				termination_reason = "turn_limit"
				error_kind = "max_turns"
				break
			end
			-- A request owns the reload gate from assembly through streaming. Closing the Lua
			-- scope (including cancellation/error) releases it; tool execution happens later.
			local lease, lease_error
			if not used_first_lease and first_lease then
				used_first_lease = true
				lease = first_lease
			else
				lease, lease_error = mare.request_lease()
			end
			if not lease then
				run_error = lease_error or "request readiness was not approved"
				ctx:emit("agent/error", { error = run_error })
				break
			end
			local request_lease <close> = lease
			-- Establish the turn boundary before context and request hooks can yield. Subscribers
			-- such as MCP must not replace tools while this request is being assembled.
			requested = true
			ctx:emit("agent/turn-start", { turn = turns })
			-- Hooks and schema callbacks receive an isolated model value; no request may
			-- silently change the model after its declarations have been constructed.
			local model = model_snapshot.copy(ctx.llm:current())
			local frozen_model = model_snapshot.copy(model)
			-- a sub-agent's prompt is assembled for it (its agent-layer sections, SPEC §5.5)
			local agent = mare.mode == "child" and mare.args and mare.args.agent_label or nil
			local system = opts.system or (ctx.context and ctx.context:system_prompt(model, agent)) or ""
			local history = orphans().repair(table.copy(A.messages))
			history = ctx:waterfall("context/transform", history, model) or history
			-- a context listener stopped the run (agent:halt, e.g. compaction can't free room):
			-- nothing is sent
			if A.halt then
				run_error = A.halt
				ctx:emit("agent/error", { error = run_error })
				break
			end
			local req = {
				model = model,
				system = system,
				messages = history,
				tools = (function()
					local gen = ctx.tools.generation and ctx.tools:generation() or 0
					if
						not tool_defs
						or not model_snapshot.equal(tool_defs_model, frozen_model)
						or tool_defs_gen ~= gen
					then
						tool_defs, tool_defs_model = ctx.tools:definitions(model, opts.tools), frozen_model
						tool_defs_gen = gen
						local names = {}
						for _, d in ipairs(tool_defs or {}) do
							if not d.defer_loading then
								names[#names + 1] = d.name or ""
							end
						end
						local sig = table.concat(names, ",")
						if A.tools_sig and A.tools_sig ~= sig then
							ctx:profile_mark("prompt cache invalidated: tool list changed")
						end
						A.tools_sig = sig
					end
					return tool_defs
				end)(),
				cancel = token,
				session_id = A.session_id,
				output_schema = compiled_output_schema and compiled_output_schema:value() or nil,
			}
			req = ctx:waterfall("request/build", req) or req
			if req.model ~= model or not model_snapshot.equal(req.model, frozen_model) then
				error("request/build changed the request model after tool declaration")
			end
			local declared_tools, request_tools = ctx.tools:bind_declarations(req.tools)
			req.tools = request_tools
			-- A fallback is a new provider request and may enable different tools or produce a
			-- different dynamic schema. Bind its actual declarations to its response, not to
			-- the primary model's request.
			req._rebuild_tool_declarations = function(fallback_req)
				local fallback_model = model_snapshot.copy(fallback_req.model)
				local frozen_fallback_model = model_snapshot.copy(fallback_model)
				fallback_req.model = fallback_model
				fallback_req.tools = ctx.tools:definitions(fallback_model, opts.tools)
				fallback_req = ctx:waterfall("request/build", fallback_req) or fallback_req
				if
					fallback_req.model ~= fallback_model
					or not model_snapshot.equal(fallback_req.model, frozen_fallback_model)
				then
					error("request/build changed the fallback model after tool declaration")
				end
				local bound, wire = ctx.tools:bind_declarations(fallback_req.tools)
				fallback_req.tools, declared_tools = wire, bound
				D.activity.request(fallback_req)
				return fallback_req
			end
			-- Deltas are coalesced and emitted in chunks (≤ ~20/s), never per token: listeners
			-- (UI, RPC, ACP) see the same text with far fewer calls into Lua (SPEC §3.1 / §6.2).
			local pend, last_emit = nil, 0
			local native = mare.stream.coalescer()
			local message_started = false
			local stream_message = {
				role = "assistant",
				provider = model and model.provider or nil,
				model = model and model.id or nil,
			}
			local function emit_stream(ev)
				if not message_started then
					message_started = true
					ctx:emit("agent/message-start", { message = stream_message })
				end
				ctx:emit("agent/stream", ev)
				ctx:emit("agent/message-update", { message = stream_message, event = ev })
			end
			local function flush()
				local ev = native:take_pending()
				if ev then
					last_emit = mare.task.clock()
					native:mark_emitted(last_emit)
					emit_stream(ev)
				end
			end
			local function sink(ev)
				D.activity.delta(ev)
				local t = ev.type
				if t == "text_delta" or t == "thinking_delta" or t == "tool_call_delta" then
					local delta = ev.delta or ""
					if not native:append(t, ev.id, delta) then
						flush()
						-- A synchronous listener may mutate this event or install a pending
						-- event while the previous delta is dispatched. Re-read valid fields.
						delta = ev.delta or ""
						assert(ev.id == nil or type(ev.id) == "string", "stream event id must be a string or nil")
						assert(type(delta) == "string", "stream event delta must be a string")
						native:append_after_flush(t, ev.id, delta)
					end
					if native:due(mare.task.clock()) then
						flush()
					end
				else
					flush()
					emit_stream(ev)
				end
			end
			-- request marker (SPEC §3.6 part four): a stable id, generated on the first submission
			-- and reused by network retries (llm) and crash retries (resume); written durably
			-- before the request is sent. Only the marker — never streamed partial replies.
			local rr = A.resume_request
			A.resume_request = nil
			local rid = rr and rr.id or mare.crypto.random_hex(12)
			local attempt0 = rr and rr.attempt or 0
			persist({ kind = "request", durable = true, payload = { request_id = rid, attempt = attempt0 } })
			req.request_id, req.attempt = rid, attempt0
			req.purpose = req.purpose or "agent" -- llm/usage: the conversation's own requests
			-- during a persistence fault neither the retry layer nor a fallback model may run
			-- on their own (SPEC §3.6 part four: they would repeat what already happened while
			-- the record is stale); llm reads `no_fallback` once the request has ended
			req.no_fallback = A.persist_error ~= nil or nil
			req.on_attempt = function(n)
				-- no automatic retry during a persistence fault (SPEC §3.6 part four)
				if A.persist_error then
					req.no_fallback = true
					return false
				end
				local ok = persist({ kind = "request", durable = true, payload = { request_id = rid, attempt = n } })
					== true
				if not ok then
					req.no_fallback = true
				end
				return ok
			end
			D.activity.request(req)
			local msg = ctx.llm:stream(req, sink)
			D.activity.settled()
			request_lease:release()
			flush()
			msg.timestamp = mare.task.now()
			add_usage(usage, msg.usage)
			if msg.stop_reason == "error" then
				ctx:emit("agent/request-error", { error = msg.error, kind = msg.error_kind })
			end
			-- context overflow (pi/dsh/Codex/Kimi): drop the failed reply, run the staged
			-- compaction (SPEC §5.5.1) and retry — at most `max_overflow_compactions` rounds in
			-- a row, then stop with an error
			-- (compact injects agent, so it's looked up at call time, not declared as a dependency)
			local K = msg.stop_reason == "error" and msg.error_kind == "context_overflow" and ctx:inject("compact")
			if K then
				local max_rounds = cfg.max_overflow_compactions or 3
				if overflow_rounds < max_rounds then
					overflow_rounds = overflow_rounds + 1
					local ok = K:run(nil, { cancel = token, reason = "overflow" })
					if ok then
						if message_started then
							ctx:emit("agent/message-end", { message = msg })
						end
						turns = turns - 1
						goto continue
					end
				else
					msg.error = ("the context still exceeds the model's window after %d compactions in a row (%s)"):format(
						max_rounds,
						tostring(msg.error)
					)
				end
			elseif msg.stop_reason ~= "error" then
				overflow_rounds = 0
				image_rounds = 0
			end
			-- too many / too large images (SPEC §5.5.1): drop the failed reply, offload images to
			-- files (the older ones first, then every one) and send again; nothing left to offload
			-- → the error stands
			local KI = msg.stop_reason == "error"
				and msg.error_kind == "image_limit"
				and image_rounds < 2
				and ctx:inject("compact")
			if KI and KI.offload_images ~= nil and type(KI.offload_images) ~= "function" then
				ctx:emit(
					"agent/notice",
					{ level = "warning", text = "compact.offload_images must be a function when provided" }
				)
			elseif KI and KI.offload_images then
				local n = 0
				while image_rounds < 2 and n == 0 do
					image_rounds = image_rounds + 1
					n = KI:offload_images({ keep = image_rounds > 1 and 0 or nil }) or 0
				end
				if n > 0 then
					ctx:emit("agent/notice", {
						level = "info",
						text = ("the provider refused the images (%s); %d moved to files, sending again"):format(
							tostring(msg.error),
							n
						),
					})
					turns = turns - 1
					if message_started then
						ctx:emit("agent/message-end", { message = msg })
					end
					goto continue
				end
			end
			-- an interrupted/failed response keeps what was streamed (marked interrupted, dsh);
			-- one with nothing in it is not added to the history at all
			local empty = #(msg.content or {}) == 0
			if not (empty and (msg.stop_reason == "error" or msg.stop_reason == "aborted")) then
				append(msg, { message_started = message_started })
			else
				if message_started then
					ctx:emit("agent/message-end", { message = msg })
				end
				-- the request ended without a reply message: not a crash on the next resume
				persist({ kind = "request-end", payload = { request_id = rid } })
			end
			local truncated = msg.stop_reason == "length"
			if truncated then
				-- Codex: say so instead of silently stopping
				local note = "Response truncated (max output tokens reached)."
				ctx:emit("agent/notice", { level = "warning", text = note })
				if mare.ui.connected() then
					mare.ui.notify(note, "warning")
				end
			end
			if msg.stop_reason == "error" then
				run_error = msg.error or "model error"
				error_kind = msg.error_kind
				termination_reason = outcome.model_error(error_kind)
				ctx:emit("agent/error", { error = run_error })
				break
			end
			if msg.stop_reason == "aborted" or token:is_cancelled() then
				interrupt()
				break
			end
			if msg.stop_reason == "paused" then
				-- Anthropic pause_turn (Kimi anthropic.ts:62-91, jcode provider-anthropic:384): send
				-- the turn back as it is to let the server continue — no user message is added
				goto continue
			end
			if msg.stop_reason == "filtered" then
				-- refused / content-filtered: say so, never retried (pi anthropic-messages.ts:1946)
				local note = tostring(msg.error or "the model declined to answer")
				ctx:emit("agent/notice", { level = "warning", text = note })
				if mare.ui.connected() then
					mare.ui.notify(note, "warning")
				end
			end
			local text = ctx.llm:text_of(msg)
			final_text = text
			if text ~= "" then
				last_text = text
			end
			local calls = tool_calls(msg)
			local results = mare.json.array()
			local images = {}
			-- Consecutive read-only calls run concurrently; anything with side effects runs alone,
			-- in order (so writes — including to the same file — are serialized). Results keep the
			-- original call order.
			local function run_one(call)
				if truncated then
					-- pi failToolCallsFromTruncatedMessage: the arguments may be cut off mid-way
					return {
						content = "Not run: the response hit the output token limit, so this call's arguments may be incomplete. Retry with a smaller step.",
						is_error = true,
					}
				elseif call.parse_error then
					-- never run with silently-empty arguments (SPEC §3.6)
					return {
						content = "Not run: the arguments are not valid JSON ("
							.. tostring(call.parse_error)
							.. "): "
							.. tostring(call.raw_arguments or ""):sub(1, 500),
						is_error = true,
					}
				elseif token:is_cancelled() then
					return { content = "Aborted by user.", is_error = true, cancelled = true }
				elseif A.halt then
					return {
						content = "Not run: " .. tostring(A.halt),
						is_error = true,
						error_code = A.persist_error and "persist_failed" or nil,
					}
				elseif #A.steer > 0 then
					return { content = "Skipped: the user sent a new message.", is_error = true }
				end
				return run_tool(call, token, declared_tools)
			end
			local function commit(k, res)
				-- image blocks can't go in every provider's tool result: keep the text there and
				-- attach the images in a user message right after this turn's results
				local rm = result_message(calls[k], res)
				local kept = mare.json.array()
				for _, b in ipairs(rm.content) do
					if b.type == "image" then
						images[#images + 1] = b
					else
						kept[#kept + 1] = b
					end
				end
				rm.content = kept
				local appended, append_error, message_persisted = append_with_status(rm)
				if not appended then
					error(append_error or "tool result could not be committed")
				end
				results[k] = rm
				local status = res._mare_result_status
				if not status then
					if res.error_code == "persist_failed" then
						status = "persist-failed"
					elseif res.refused then
						status = "denied"
					elseif res.cancelled then
						status = "cancelled"
					else
						status = res.is_error and "error" or "success"
					end
				end
				-- one logical commit: the result, then the completion marker
				local st = A.tool_states[calls[k].id]
				local completion_persisted = false
				if st and st.state == "started" then
					completion_persisted = tool_state(calls[k], "completed", st) == true
					if not completion_persisted then
						status = "persist-failed"
					end
				end
				if not message_persisted and not completion_persisted then
					status = "persist-failed"
				end
				ctx:emit("agent/tool-result", {
					call = calls[k],
					message = rm,
					result_status = status,
					execution_status = "unknown",
				})
			end
			-- dsh tool-executor-native: consecutive concurrency-safe calls (decided per call from its
			-- arguments) overlap, at most cfg.max_parallel at a time; anything else is an exclusive
			-- barrier and runs alone. Results are committed one by one in the model's order as soon as
			-- every earlier call has finished.
			local function safe(call)
				if ctx.tools.concurrency_safe then
					return ctx.tools:concurrency_safe(call)
				end
				return ctx.tools:readonly(call.name)
			end
			local i = 1
			while i <= #calls do
				local j = i
				if not truncated and safe(calls[i]) then
					while j + 1 <= #calls and safe(calls[j + 1]) do
						j = j + 1
					end
				end
				if j == i then
					commit(i, run_one(calls[i]))
				else
					local done_tx, done_rx = mare.task.channel()
					local batch, next_launch, next_commit, running = {}, i, i, 0
					local function launch()
						local k = next_launch
						next_launch = next_launch + 1
						running = running + 1
						-- tasks belong to the plugin's ctx: disposing the agent cancels them
						ctx:spawn(function()
							local ok, res = pcall(run_one, calls[k])
							done_tx:send({
								k = k,
								res = ok and res or { content = "Tool error: " .. tostring(res), is_error = true },
							})
						end)
					end
					local limit = math.max(1, tonumber(cfg.max_parallel) or 10)
					while next_launch <= j and running < limit do
						launch()
					end
					while next_commit <= j do
						local d = done_rx:recv()
						running = running - 1
						batch[d.k] = d.res
						while batch[next_commit] do
							commit(next_commit, batch[next_commit])
							next_commit = next_commit + 1
						end
						if next_launch <= j then
							launch()
						end
					end
				end
				i = j + 1
			end
			if #images > 0 then
				local note = text_msg("user", "[image output from the tool calls above]")
				for _, img in ipairs(images) do
					table.insert(note.content, img)
				end
				append(note)
			end
			ctx:emit("agent/turn-end", { message = msg, results = results, usage = msg.usage })
			if A.halt then
				run_error = A.halt
				termination_reason = "error"
				ctx:emit("agent/error", { error = run_error })
				break
			end
			if token:is_cancelled() then
				interrupt()
				break
			end
			local steered, input_error = D.inputs.consume("steer", token)
			if not steered then
				run_error = input_error
				if token:is_cancelled() then
					interrupt()
				else
					termination_reason = "error"
				end
				break
			end
			-- notifications that arrived meanwhile join this step as one message
			local noted = #A.notes > 0
			if noted then
				append(note_message(drain(A.notes)))
			end
			if #calls == 0 and #steered == 0 and not noted then
				local follow, input_error = D.inputs.consume("follow", token)
				if not follow then
					run_error = input_error
					if token:is_cancelled() then
						interrupt()
					else
						termination_reason = "error"
					end
					break
				end
				if #follow == 0 then
					-- agent/turn-stopping (bail): a listener may keep the loop going (goal / Ralph loop)
					-- by returning a message (string or {message=}) that is appended as a user message
					local cont = ctx:bail("agent/turn-stopping", { message = msg, turn = turns })
					if token:is_cancelled() then
						run_error = "aborted"
						break
					end
					if type(cont) == "table" then
						cont = cont.message
					end
					if type(cont) ~= "string" or cont == "" then
						break
					end
					append(build_user(cont))
				end
			end
			::continue::
		end
		if termination_reason == "interrupted" then
			-- Codex: a model-visible marker, so the next turn knows the previous one was cut off
			-- (calls that didn't finish already carry "Aborted" results)
			local m = text_msg(
				"user",
				"<turn_aborted>The user interrupted the previous turn. Anything not reported as done above did not complete.</turn_aborted>"
			)
			m.notification = true
			m.turn_aborted = true
			append(m)
		end
		if #A.pending_custom > 0 then
			for _, m in ipairs(drain(A.pending_custom)) do
				append(m)
			end
		end
		if not run_error and compiled_output_schema then
			local ok_out, parsed = pcall(compiled_output_schema.validate_text, compiled_output_schema, final_text)
			if not ok_out then
				run_error = "output schema validation failed: " .. tostring(parsed)
				error_kind = "invalid_output"
				ctx:emit("agent/error", { error = run_error })
			else
				structured = parsed
			end
		end
		new_msgs = A.run_msgs or mare.json.array()
		A.run_msgs = nil
		if run_error and termination_reason == "completed" then
			termination_reason = "error"
		end
		-- `error_kind` lets frontends map the outcome (headless exit code 4 for the turn limit)
		error_kind = error_kind
			or (run_error == "max turns exceeded" and "max_turns")
			or (run_error == "aborted" and "aborted")
			or nil
		return {
			text = last_text,
			structured = structured,
			messages = new_msgs,
			usage = usage,
			error = run_error,
			error_kind = error_kind,
			termination_reason = termination_reason,
			-- stopped before any request (preparation or readiness refused, e.g. a blocking
			-- plugin failure): the frontend says "not sent", not how long it worked
			not_sent = (run_error and termination_reason ~= "interrupted" and not requested) or nil,
		}
	end

	return { run = run }
end
