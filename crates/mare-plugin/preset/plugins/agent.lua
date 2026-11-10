-- agent: the agent loop. Builds requests, calls the model, dispatches tool calls, handles the
-- steer queue (inject while running) and follow-up queue (run after the current prompt), abort.
--
-- Events (emit): agent/start, agent/message {message}, agent/stream {event}, agent/turn-start,
--   agent/tool-start {call}, agent/tool-update {call, partial}, agent/tool-end {call, result},
--   agent/turn-end {message, results}, agent/end {messages, error}, agent/error {error},
--   agent/request-error {error, kind} (dsh), agent/notice {level, text}
--   agent/steer {text} (the user interjected while the agent was busy)
--   agent/queue {steer, follow} (queued inputs changed; the session persists them, dsh inbox)
-- Hooks: waterfall input/transform(msg), context/transform(messages), request/build(req),
--   tool/after(result, call); tool/rewrite, policy tool/before and tool/approval run inside
--   the host's tools:execute entry (tools plugin), which this loop calls
--   (SPEC §3.6: every listener votes, deny > ask > allow, failures deny);
--   info = {side_effect, idempotent, unconfined}. bail agent/persist {message} and
--   agent/tool-state {call_id, name, state = "prepared"|"started"|"completed", side_effect,
--   idempotent} -> true | {error} (the session stores them).
--   bail agent/request {request_id, attempt} before every model request (the request marker,
--   SPEC §3.6 part four), agent/request-end {request_id} when it ended without a reply message,
--   agent/request-aborted {request_id, attempt} when a resume finds a request that never got a
--   reply. Only markers are stored — streamed partial replies are never written piecemeal.

return {
	name = "agent",
	inject = { "llm", "tools" },
	optional = { "context" },
	provide = { "agent" },
	config = {
		max_turns = 200,
		-- concurrency-safe tool calls of one turn run in parallel, at most this many at once
		-- (dsh tool-executor-native maxParallel); results are committed in the model's order
		max_parallel = 10,
		-- consecutive context overflow → compact → retry rounds (Kimi)
		max_overflow_compactions = 3,
		-- a request interrupted by a crash is retried on resume (SPEC §3.6 part four, pi durable):
		-- attempts shared with network retries, backoff from 2 s doubling to 60 s
		request_retries = 3,
		request_retry_base_ms = 2000,
		request_retry_max_ms = 60000,
	},
	apply = function(ctx, cfg)
		local A = {
			messages = {},
			steer = {},
			follow = {},
			notes = {}, -- notifications (e.g. finished background jobs) for the next step
			busy = false,
			token = nil,
			run_id = 0,
			-- call id -> {state, side_effect, idempotent} (this run, or restored on resume)
			tool_states = {},
			-- persistence fault (SPEC §3.6 part 4): set when a session write failed; pure
			-- conversation goes on, every tool call stops; cleared only once `pending` (the records
			-- that failed, in order) has been re-written durably
			persist_error = nil,
			pending = {},
			-- a request a resume found without a reply: {id, attempt} — the next model request
			-- reuses its id (crash count accumulates) and continues its attempt count
			resume_request = nil,
		}

		local function text_msg(role, text)
			return { role = role, content = { { type = "text", text = text } }, timestamp = mare.task.now() }
		end

		--- write one record through whoever stores the session (agent/persist for messages,
		--- agent/tool-state for call states). `durable` asks for an fsync (fault recovery).
		--- A persistent session requires an explicit acknowledgement. Only --no-session and
		--- child sessions may proceed without a persistence listener.
		local function write_record(rec, durable)
			local r
			durable = durable or rec.durable
			if rec.kind == "message" then
				r = ctx:bail("agent/persist", { message = rec.msg, durable = durable or nil })
			elseif rec.kind == "request" or rec.kind == "request-end" or rec.kind == "request-aborted" then
				local p = table.copy(rec.payload)
				p.durable = durable or nil
				r = ctx:bail("agent/" .. rec.kind, p)
			else
				local p = table.copy(rec.payload)
				p.durable = durable or nil
				r = ctx:bail("agent/tool-state", p)
			end
			if type(r) == "table" and r.error then
				return nil, tostring(r.error)
			end
			if r ~= true and not ((mare.args and mare.args.no_session) or mare.mode == "child") then
				return nil, "session persistence was not acknowledged; enable a session provider or use --no-session"
			end
			return true
		end

		--- Re-write the records that failed, in order, durably. The fault is cleared only when all
		--- of them made it (a later successful write alone never clears it — SPEC §3.6 part 4).
		local function flush_pending()
			while #A.pending > 0 do
				local ok, err = write_record(A.pending[1], true)
				if not ok then
					A.persist_error = err
					return false
				end
				table.remove(A.pending, 1)
			end
			if A.persist_error then
				A.persist_error = nil
				ctx:emit("agent/notice", { level = "info", text = "session writes recovered" })
			end
			return true
		end

		--- persistence barrier (SPEC §3.6): every record goes through here, in order. During a
		--- fault new records queue behind the missing ones (never written out of order).
		local function persist(rec)
			if #A.pending > 0 then
				flush_pending()
			end
			if #A.pending == 0 then
				local ok, err = write_record(rec)
				if ok then
					return true
				end
				if not A.persist_error then
					ctx:emit("agent/notice", { level = "error", text = err })
				end
				A.persist_error = err
			end
			table.insert(A.pending, rec)
			return nil, A.persist_error
		end

		local function append(msg)
			-- a failed write doesn't stop pure conversation, but no tool runs until the missing
			-- records are written again (checked in run_tool)
			persist({ kind = "message", msg = msg })
			table.insert(A.messages, msg)
			if A.run_msgs then
				-- messages of the current run, tracked by identity (robust to mid-run compaction)
				table.insert(A.run_msgs, msg)
			end
			ctx:emit("agent/message", { message = msg })
		end

		local apply_truncation_policy -- defined below (needs ctx.llm)
		local wake_if_noted -- defined below (needs run)

		--- Result text for a call that has no result (crash or kill mid-run), by its recorded state
		--- (SPEC §3.6): never auto-replayed; side-effecting non-idempotent calls that had
		--- started are `outcome_unknown` — the model must check the real state first.
		local function orphan_text(call)
			-- judged by evidence, not declarations (SPEC §3.6 part 4): only the persisted result
			-- proves completion. `completed` without a result, `started`, or no record at all
			-- (older session) all mean the call may have run.
			local st = A.tool_states[call.id]
			if st and st.state == "prepared" then
				return "interrupted: this call never started; it is safe to run it again if still needed."
			end
			local se = st and st.side_effect
			if not se and ctx.tools.side_effect then
				se = ctx.tools:side_effect(call.name)
			end
			if (se or "external") ~= "read" then
				-- idempotent or not: never replayed automatically
				return "outcome_unknown: this call may or may not have completed, and processes it started may still be running; check the actual state before re-running it."
			end
			return "interrupted: this call did not finish; it is safe to run it again."
		end

		--- Every tool call needs a result, or the API rejects the request (e.g. after a crash
		--- mid-tool): missing results become "aborted" (Codex ensure_call_outputs_present) and
		--- results without a matching call are dropped (remove_orphan_outputs). Request copy only;
		--- stored history is untouched.
		local function repair_orphans(history)
			local have, calls = {}, {}
			for _, m in ipairs(history) do
				if m.role == "tool_result" and m.tool_call_id then
					have[m.tool_call_id] = true
				elseif m.role == "assistant" then
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" then
							calls[b.id] = true
						end
					end
				end
			end
			local out, changed = {}, false
			local i = 1
			while i <= #history do
				local m = history[i]
				if m.role == "tool_result" and not calls[m.tool_call_id] then
					changed = true -- orphan output: dropped
				else
					out[#out + 1] = m
					if m.role == "assistant" then
						-- keep the results that directly follow, then add the missing ones
						while history[i + 1] and history[i + 1].role == "tool_result" do
							i = i + 1
							out[#out + 1] = history[i]
						end
						for _, b in ipairs(m.content or {}) do
							if b.type == "tool_call" and not have[b.id] then
								changed = true
								out[#out + 1] = {
									role = "tool_result",
									tool_call_id = b.id,
									tool_name = b.name,
									content = { { type = "text", text = orphan_text(b) } },
									is_error = true,
								}
							end
						end
					end
				end
				i = i + 1
			end
			return changed and out or history
		end

		--- Calls left without a result (crash, kill, dispose mid-run) get their result written
		--- into the history — not only patched into the request (SPEC §3.6 part 4). Only for the
		--- last assistant message followed by nothing but its results (anything else stays a
		--- request-time repair: results must directly follow their calls).
		local function settle_orphans()
			local n = #A.messages
			local k = n
			while k >= 1 and A.messages[k].role == "tool_result" do
				k = k - 1
			end
			local m = A.messages[k]
			if not m or m.role ~= "assistant" then
				return
			end
			local have = {}
			for i = k + 1, n do
				have[A.messages[i].tool_call_id or ""] = true
			end
			for _, b in ipairs(m.content or {}) do
				if b.type == "tool_call" and not have[b.id] then
					append({
						role = "tool_result",
						tool_call_id = b.id,
						tool_name = b.name,
						content = { { type = "text", text = orphan_text(b) } },
						is_error = true,
						timestamp = mare.task.now(),
					})
				end
			end
		end

		local function tool_calls(msg)
			local out = {}
			for _, b in ipairs(msg.content or {}) do
				if b.type == "tool_call" then
					out[#out + 1] = b
				end
			end
			return out
		end

		local function result_message(call, res)
			local content = res.content
			if type(content) == "string" then
				content = { { type = "text", text = content } }
			end
			return {
				role = "tool_result",
				tool_call_id = call.id,
				tool_name = call.name,
				content = content or {},
				is_error = res.is_error or false,
				details = res.details,
				timestamp = mare.task.now(),
			}
		end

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

		--- Model-specific output budget (Codex models.json truncation_policy): GPT models use a
		--- token budget (e.g. 10000 tokens ≈ 4 bytes/token); others keep the tools plugin's
		--- 2000 lines / 50KB. Keeps head and tail like the generic truncation.
		apply_truncation_policy = function(res)
			local m = ctx.llm and ctx.llm:current()
			local pol = m and m.truncation
			if not pol or not pol.limit or res.no_truncate then
				return res
			end
			local max_bytes = pol.mode == "tokens" and pol.limit * 4 or pol.limit
			local function cut(text)
				if #text <= max_bytes then
					return text
				end
				local t, info = mare.text.truncate(text, { max_lines = 1e9, max_bytes = max_bytes, keep = "middle" })
				return t
					.. ("\n[output truncated to the model's %d-%s budget: %d of %d lines shown]"):format(
						pol.limit,
						pol.mode == "tokens" and "token" or "byte",
						info.shown_lines,
						info.total_lines
					)
			end
			if type(res.content) == "string" then
				res.content = cut(res.content)
			elseif type(res.content) == "table" then
				for _, b in ipairs(res.content) do
					if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
						b.text = cut(b.text)
					end
				end
			end
			return res
		end

		--- record a tool call state durably (prepared → started → completed); nil, err on failure
		local function tool_state(call, state, info)
			local st = A.tool_states[call.id] or {}
			st.state, st.side_effect, st.idempotent = state, info.side_effect, info.idempotent
			A.tool_states[call.id] = st
			return persist({
				kind = "state",
				payload = {
					call_id = call.id,
					name = call.name,
					state = state,
					side_effect = info.side_effect,
					idempotent = info.idempotent,
				},
			})
		end

		--- Run one tool call through the built-in tools service (tools:execute: rewrite → frozen
		--- snapshot → policy vote → approval → re-check → controlled execution, SPEC §3.6 part
		--- one). The agent only supplies persistence: `prepared` / `started` records must reach
		--- the session before the entry goes on (a failure refuses the call).
		local function run_tool(call, token)
			-- persistence fault: every tool stops (read-only ones also write prepared + result)
			-- until the missing records are written again (SPEC §3.6 part 4)
			local function not_saved(err)
				A.halt = "the session can't be saved (" .. tostring(err) .. ")"
				return {
					content = "Not run: the session can't be saved ("
						.. tostring(err)
						.. "); no tool runs until session writes work again.",
					is_error = true,
				}
			end
			if A.persist_error and not flush_pending() then
				return not_saved(A.persist_error)
			end
			local ok, res = pcall(function()
				return ctx.tools:execute(call, {
					cancel = token,
					on_state = function(c, state, info)
						local sok, serr = tool_state(c, state, info)
						if sok and state == "started" then
							ctx:emit("agent/tool-start", { call = c, info = info })
						end
						return sok, serr
					end,
					on_update = function(partial)
						ctx:emit("agent/tool-update", { call = call, partial = partial })
					end,
				})
			end)
			if not ok then
				res = { content = "Tool error: " .. tostring(res), is_error = true }
			end
			if res.error_code == "persist_failed" then
				A.halt = A.halt or "the session can't be saved"
				return res
			end
			if res.refused then
				-- never started (denied, invalid, blocked): no tool/after, no truncation
				res.refused = nil
				return res
			end
			res = ctx:waterfall("tool/after", res, call) or res
			res = apply_truncation_policy(res)
			-- `completed` is written with the result (commit below): result first, then the
			-- marker; recovery goes by whether the result exists (SPEC §3.6 part 4)
			ctx:emit("agent/tool-end", { call = call, result = res })
			return res
		end

		--- queued inputs changed: listeners (the session) persist them so a crash doesn't lose
		--- what the user typed while the agent was busy (dsh inbox)
		local function queue_changed()
			local function texts(q)
				local out = {}
				for _, e in ipairs(q) do
					out[#out + 1] = type(e) == "table" and e.text or e
				end
				return out
			end
			ctx:emit("agent/queue", { steer = texts(A.steer), follow = texts(A.follow) })
		end

		local function drain(queue)
			local out = {}
			while #queue > 0 do
				out[#out + 1] = table.remove(queue, 1)
			end
			if (queue == A.steer or queue == A.follow) and #out > 0 then
				queue_changed()
			end
			return out
		end

		local function build_user(text, images)
			local msg = text_msg("user", text)
			for _, img in ipairs(images or {}) do
				table.insert(msg.content, img)
			end
			return ctx:waterfall("input/transform", msg) or msg
		end

		-- queued entries are strings or {text=, images=}
		local function build_queued(e)
			if type(e) == "table" then
				return build_user(e.text, e.images)
			end
			return build_user(e)
		end

		--- one user message carrying notifications (not user input: no input/transform)
		local function note_message(notes)
			local msg = text_msg("user", table.concat(notes, "\n\n"))
			msg.notification = true
			return msg
		end

		--- Run the loop until the model stops and the follow-up queue is empty.
		local function run(first_user, opts)
			local new_msgs = {}
			local usage = {}
			local last_text, run_error = "", nil
			local token = A.token
			A.run_msgs = {}
			A.halt = nil
			-- a previous run that died mid-tool (crash, kill, dispose): record what is known
			settle_orphans()
			if first_user then
				append(first_user)
			end
			-- notifications that waited for this prompt go in before the first request
			if #A.notes > 0 then
				append(note_message(drain(A.notes)))
			end
			local turns = 0
			-- false while nothing went to the model: a refused readiness vote says "not sent"
			local requested = false
			-- consecutive context overflows answered by compaction (Kimi: at most 3, then stop)
			local overflow_rounds = 0
			local image_rounds = 0 -- image-limit offloads in a row (at most 2: older, then all)
			-- freshness before the first request (SPEC §3.6 part 6): listeners refresh what the
			-- request depends on (instruction files, skills, MCP servers marked `direct` — each
			-- with its own cap, e.g. 10 s). Later updates wait for the next prompt.
			local prepared, prepare_error = pcall(function()
				ctx:emit_checked("request/prepare", { model = ctx.llm:current(), cancel = token })
			end)
			-- Both preparation failures and readiness denials stop before request/build,
			-- persistence or provider I/O. The readiness vote is repeated for every prompt.
			if token:is_cancelled() then
				run_error = "aborted"
			elseif not prepared then
				run_error = tostring(prepare_error)
				ctx:emit("agent/error", { error = run_error })
			else
				local readiness = ctx:policy("request/ready", { model = ctx.llm:current() })
				if not readiness or readiness.decision ~= "allow" then
					run_error = (readiness and readiness.reason) or "request readiness was not approved"
					ctx:emit("agent/error", { error = run_error })
				end
			end
			-- the tool list is stable (SPEC §5.5): it's re-read between requests only when tools
			-- were added or removed (e.g. MCP tools loaded by tool_search) or the model changed —
			-- one provider cache invalidation, recorded in /profile; never inside a request
			local tool_defs, tool_defs_model, tool_defs_gen = nil, nil, nil
			while not run_error do
				turns = turns + 1
				if turns > cfg.max_turns then
					run_error = "max turns exceeded"
					break
				end
				-- A request owns the reload gate from assembly through streaming. Closing the Lua
				-- scope (including cancellation/error) releases it; tool execution happens later.
				local lease, lease_error = mare._request_lease()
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
				local model = ctx.llm:current()
				local system = opts.system or (ctx.context and ctx.context:system_prompt(model)) or ""
				local history = repair_orphans(table.copy(A.messages))
				history = ctx:waterfall("context/transform", history, model) or history
				local req = {
					model = model,
					system = system,
					messages = history,
					tools = (function()
						local gen = ctx.tools.generation and ctx.tools:generation() or 0
						if not tool_defs or tool_defs_model ~= (model and model.ref) or tool_defs_gen ~= gen then
							tool_defs, tool_defs_model = ctx.tools:definitions(model, opts.tools), model and model.ref
							tool_defs_gen = gen
							local names = {}
							for _, d in ipairs(tool_defs or {}) do
								names[#names + 1] = d.name or ""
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
				}
				req = ctx:waterfall("request/build", req) or req
				-- Deltas are coalesced and emitted in chunks (≤ ~20/s), never per token: listeners
				-- (UI, RPC, ACP) see the same text with far fewer calls into Lua (SPEC §3.1 / §6.2).
				local pend, last_emit = nil, 0
				local function flush()
					if pend then
						local ev = pend
						pend = nil
						last_emit = mare.task.clock()
						ctx:emit("agent/stream", ev)
					end
				end
				local function sink(ev)
					local t = ev.type
					if t == "text_delta" or t == "thinking_delta" or t == "tool_call_delta" then
						if pend and (pend.type ~= t or pend.id ~= ev.id) then
							flush()
						end
						if not pend then
							pend = { type = t, id = ev.id, delta = "" }
						end
						pend.delta = pend.delta .. (ev.delta or "")
						if mare.task.clock() - last_emit >= 50 then
							flush()
						end
					else
						flush()
						ctx:emit("agent/stream", ev)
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
				local msg = ctx.llm:stream(req, sink)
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
				if KI and KI.offload_images then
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
						goto continue
					end
				end
				-- an interrupted/failed response keeps what was streamed (marked interrupted, dsh);
				-- one with nothing in it is not added to the history at all
				local empty = #(msg.content or {}) == 0
				if not (empty and (msg.stop_reason == "error" or msg.stop_reason == "aborted")) then
					append(msg)
				else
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
					ctx:emit("agent/error", { error = run_error })
					break
				end
				if msg.stop_reason == "aborted" or token:is_cancelled() then
					run_error = "aborted"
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
				if text ~= "" then
					last_text = text
				end
				local calls = tool_calls(msg)
				local results = {}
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
						return { content = "Aborted by user.", is_error = true }
					elseif A.halt then
						return { content = "Not run: " .. tostring(A.halt), is_error = true }
					elseif #A.steer > 0 then
						return { content = "Skipped: the user sent a new message.", is_error = true }
					end
					return run_tool(call, token)
				end
				local function commit(k, res)
					-- image blocks can't go in every provider's tool result: keep the text there and
					-- attach the images in a user message right after this turn's results
					local rm = result_message(calls[k], res)
					local kept = {}
					for _, b in ipairs(rm.content) do
						if b.type == "image" then
							images[#images + 1] = b
						else
							kept[#kept + 1] = b
						end
					end
					rm.content = kept
					append(rm)
					results[k] = rm
					-- one logical commit: the result, then the completion marker
					local st = A.tool_states[calls[k].id]
					if st and st.state == "started" then
						tool_state(calls[k], "completed", st)
					end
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
					ctx:emit("agent/error", { error = run_error })
					break
				end
				if token:is_cancelled() then
					run_error = "aborted"
					break
				end
				local steered = drain(A.steer)
				for _, s in ipairs(steered) do
					append(build_queued(s))
				end
				-- notifications that arrived meanwhile join this step as one message
				local noted = #A.notes > 0
				if noted then
					append(note_message(drain(A.notes)))
				end
				if #calls == 0 and #steered == 0 and not noted then
					local follow = drain(A.follow)
					if #follow == 0 then
						-- agent/turn-stopping (bail): a listener may keep the loop going (goal / Ralph loop)
						-- by returning a message (string or {message=}) that is appended as a user message
						local cont = ctx:bail("agent/turn-stopping", { message = msg, turn = turns })
						if type(cont) == "table" then
							cont = cont.message
						end
						if type(cont) ~= "string" or cont == "" then
							break
						end
						append(build_user(cont))
					else
						for _, f in ipairs(follow) do
							append(build_queued(f))
						end
					end
				end
				::continue::
			end
			if run_error == "aborted" then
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
			new_msgs = A.run_msgs or {}
			A.run_msgs = nil
			-- `error_kind` lets frontends map the outcome (headless exit code 4 for the turn limit)
			local error_kind = run_error == "max turns exceeded" and "max_turns"
				or run_error == "aborted" and "aborted"
				or nil
			return {
				text = last_text,
				messages = new_msgs,
				usage = usage,
				error = run_error,
				error_kind = error_kind,
				-- stopped before any request (preparation or readiness refused, e.g. a blocking
				-- plugin failure): the frontend says "not sent", not how long it worked
				not_sent = (run_error and run_error ~= "aborted" and not requested) or nil,
			}
		end

		--- steer(text, opts?) / follow_up(text, opts?) — opts.images: image blocks
		local function entry(text, opts)
			if opts and opts.images and #opts.images > 0 then
				return { text = text, images = opts.images }
			end
			return text
		end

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
		ctx:on("frontend/continue", function(req)
			return agent.continue(agent, ctx, req and req.opts)
		end)
		ctx:on("frontend/busy", function()
			return agent.busy(agent, ctx)
		end)
		ctx:on("frontend/state", function()
			return agent.state(agent, ctx)
		end)
	end,
}
