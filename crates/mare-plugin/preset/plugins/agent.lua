-- agent: the agent loop. Builds requests, calls the model, dispatches tool calls, handles the
-- steer queue (inject while running) and follow-up queue (run after the current prompt), abort.
--
-- Events (emit): agent/start, agent/message {message}, agent/stream {event}, agent/turn-start,
--   agent/tool-start {call}, agent/tool-update {call, partial}, agent/tool-end {call, result},
--   agent/turn-end {message, results}, agent/end {messages, error}, agent/error {error},
--   agent/request-error {error, kind} (dsh), agent/notice {level, text}
-- Hooks: waterfall input/transform(msg), context/transform(messages), request/build(req),
--   tool/after(result, call); bail tool/before(call) -> {block="reason"}

return {
	name = "agent",
	inject = { "llm", "tools" },
	optional = { "context" },
	provide = { "agent" },
	config = { max_turns = 200 },
	apply = function(ctx, cfg)
		local A = {
			messages = {},
			steer = {},
			follow = {},
			busy = false,
			token = nil,
			run_id = 0,
		}

		local function text_msg(role, text)
			return { role = role, content = { { type = "text", text = text } }, timestamp = mare.task.now() }
		end

		local function append(msg)
			table.insert(A.messages, msg)
			if A.run_msgs then
				-- messages of the current run, tracked by identity (robust to mid-run compaction)
				table.insert(A.run_msgs, msg)
			end
			ctx:emit("agent/message", { message = msg })
		end

		local INTERRUPTED = "Interrupted: the tool call did not complete."

		--- pi transform-messages: every tool call needs a result, or the API rejects the request
		--- (e.g. after a crash mid-tool). Synthesize "interrupted" results for orphans (request
		--- copy only; stored history is untouched).
		local function repair_orphans(history)
			local have = {}
			for _, m in ipairs(history) do
				if m.role == "tool_result" and m.tool_call_id then
					have[m.tool_call_id] = true
				end
			end
			local out, changed = {}, false
			local i = 1
			while i <= #history do
				local m = history[i]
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
								content = { { type = "text", text = INTERRUPTED } },
								is_error = true,
							}
						end
					end
				end
				i = i + 1
			end
			return changed and out or history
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

		local function run_tool(call, token)
			local blocked = ctx:bail("tool/before", call)
			if blocked and blocked.block then
				return { content = "Tool call blocked: " .. tostring(blocked.block), is_error = true }
			end
			ctx:emit("agent/tool-start", { call = call })
			local ok, res = pcall(function()
				return ctx.tools:execute(call, {
					cancel = token,
					on_update = function(partial)
						ctx:emit("agent/tool-update", { call = call, partial = partial })
					end,
				})
			end)
			if not ok then
				res = { content = "Tool error: " .. tostring(res), is_error = true }
			end
			res = ctx:waterfall("tool/after", res, call) or res
			ctx:emit("agent/tool-end", { call = call, result = res })
			return res
		end

		local function drain(queue)
			local out = {}
			while #queue > 0 do
				out[#out + 1] = table.remove(queue, 1)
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

		--- Run the loop until the model stops and the follow-up queue is empty.
		local function run(first_user, opts)
			local new_msgs = {}
			local usage = {}
			local last_text, run_error = "", nil
			local token = A.token
			A.run_msgs = {}
			append(first_user)
			local turns = 0
			local overflow_retried = false
			while true do
				turns = turns + 1
				if turns > cfg.max_turns then
					run_error = "max turns exceeded"
					break
				end
				local model = ctx.llm:current()
				local system = opts.system or (ctx.context and ctx.context:system_prompt(model)) or ""
				local history = repair_orphans(table.copy(A.messages))
				history = ctx:waterfall("context/transform", history, model) or history
				local req = {
					model = model,
					system = system,
					messages = history,
					tools = ctx.tools:definitions(model, opts.tools),
					cancel = token,
					session_id = A.session_id,
				}
				req = ctx:waterfall("request/build", req) or req
				ctx:emit("agent/turn-start", { turn = turns })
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
				local msg = ctx.llm:stream(req, sink)
				flush()
				msg.timestamp = mare.task.now()
				add_usage(usage, msg.usage)
				if msg.stop_reason == "error" then
					ctx:emit("agent/request-error", { error = msg.error, kind = msg.error_kind })
				end
				-- context overflow (pi/dsh/Codex): compact once and retry the request
				if
					msg.stop_reason == "error"
					and msg.error_kind == "context_overflow"
					and not overflow_retried
					and ctx.compact
				then
					overflow_retried = true
					local ok = ctx.compact:run(nil, { cancel = token })
					if ok then
						turns = turns - 1
						goto continue
					end
				end
				append(msg)
				if msg.stop_reason == "length" then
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
					if token:is_cancelled() then
						return { content = "Aborted by user.", is_error = true }
					elseif #A.steer > 0 then
						return { content = "Skipped: the user sent a new message.", is_error = true }
					end
					return run_tool(call, token)
				end
				local i = 1
				while i <= #calls do
					local j = i
					if ctx.tools:readonly(calls[i].name) then
						while j + 1 <= #calls and ctx.tools:readonly(calls[j + 1].name) do
							j = j + 1
						end
					end
					local batch = {}
					if j > i then
						-- tasks belong to the plugin's ctx: disposing the agent cancels them
						local tasks = {}
						for k = i, j do
							local call = calls[k]
							tasks[k] = ctx:spawn(function()
								local ok, res = pcall(run_one, call)
								batch[k] = ok and res or { content = "Tool error: " .. tostring(res), is_error = true }
							end)
						end
						for k = i, j do
							pcall(tasks[k].wait, tasks[k])
							batch[k] = batch[k] or { content = "Aborted.", is_error = true }
						end
					else
						batch[i] = run_one(calls[i])
					end
					for k = i, j do
						local rm = result_message(calls[k], batch[k])
						-- image blocks can't go in every provider's tool result: keep the text there and
						-- attach the images in a user message right after this turn's results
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
				if token:is_cancelled() then
					run_error = "aborted"
					break
				end
				local steered = drain(A.steer)
				for _, s in ipairs(steered) do
					append(build_queued(s))
				end
				if #calls == 0 and #steered == 0 then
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
			new_msgs = A.run_msgs or {}
			A.run_msgs = nil
			return { text = last_text, messages = new_msgs, usage = usage, error = run_error }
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
		--- opts: {images=, system=, tools={names}, messages={history to start from}}
		function agent.prompt(_, _, text, opts)
			opts = opts or {}
			if A.busy then
				table.insert(A.follow, entry(text, opts))
				return { queued = true }
			end
			if opts.messages then
				A.messages = opts.messages
			end
			A.busy = true
			A.run_id = A.run_id + 1
			A.token = mare.task.token()
			ctx:emit("agent/start", { text = text })
			local ok, res = pcall(run, build_user(text, opts.images), opts)
			A.busy = false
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
			else
				table.insert(A.follow, entry(text, opts))
			end
		end
		function agent.follow_up(_, _, text, opts)
			table.insert(A.follow, entry(text, opts))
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
			if A.token then
				A.token:cancel()
			end
			if #queued > 0 and mare.ui.connected() then
				mare.ui.set_editor(table.concat(queued, "\n"))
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
		function agent.set_session_id(_, _, id)
			A.session_id = id
		end
		function agent.queued(_, _)
			return { steer = A.steer, follow = A.follow }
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
		ctx:on("frontend/busy", function()
			return agent.busy(agent, ctx)
		end)
		ctx:on("frontend/state", function()
			return agent.state(agent, ctx)
		end)
	end,
}
