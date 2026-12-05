-- agent.loop_request: request assembly, stream coalescing, request execution, and recovery/outcome handling.
---@alias agent.CompactFollow { prepare_request?: (fun(self: any, prepared: mare.LlmRequest, original: table): { messages: mare.Message[], compacted: boolean }), [string]: any }
---@param D { ctx: mare.Ctx, cfg: table, A: { session_id?: string, turn_id?: string, messages: mare.Message[], tool_states: table, run_msgs?: mare.Message[], halt?: any, resume_request?: any, tools_sig?: any, entry_call_ids?: any, persist_error?: any }, persist: { orphans: (fun(): { repair: fun(history: mare.Message[]): mare.Message[] }), append: function, persist: function }, steps: table, follow: { context: function, compact: (fun(): agent.CompactFollow?), session?: function }, activity: table }
return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local model_snapshot = require("agent.model_snapshot")
	local outcome = require("agent.outcome")
	local orphans, append, persist = D.persist.orphans, D.persist.append, D.persist.persist

	---@param fallback_model? mare.Model
	local function add_usage(S, msg, fallback_model)
		local u = type(msg) == "table" and msg.usage or nil
		if type(u) ~= "table" then
			if type(msg) == "table" and not msg.subscription and msg.stop_reason ~= "error" then
				S.usage_cost_incomplete = true
				S.usage.cost = nil
				S.usage.cost_source = "unknown"
			end
			return
		end
		for k, v in pairs(u) do
			if k ~= "cost" and type(v) == "number" then
				S.usage[k] = (S.usage[k] or 0) + v
			end
		end
		local used_model = (
			type(msg.provider_id) == "string"
			and type(msg.model_id) == "string"
			and ctx.llm:resolve(msg.provider_id .. "/" .. msg.model_id)
		) or fallback_model
		local req_cost, req_source = require("mare_lib").usage_cost(used_model, u, msg.subscription)
		if req_cost == nil or S.usage_cost_incomplete then
			S.usage_cost_incomplete = true
			S.usage.cost = nil
			S.usage.cost_source = "unknown"
		else
			S.usage.cost = (S.usage.cost or 0) + req_cost
			local prev = S.usage.cost_source
			if not prev then
				S.usage.cost_source = req_source
			elseif prev ~= req_source and prev ~= "unknown" then
				S.usage.cost_source = "mixed"
			end
		end
	end

	---@param model mare.Model
	local function request_tool_defs(model, names, explicit_declarations)
		return ctx.tools:definitions(model, names, {
			include_deferred_candidates = true,
			explicit_declarations = explicit_declarations,
		})
	end

	-- the tool list is stable: it's re-read between requests only when tools
	-- were added or removed (e.g. plugin reload, MCP server connect) or the model changed —
	-- one provider cache invalidation, recorded in /profile; never inside a request
	---@param model mare.Model
	local function resolve_tool_defs(tool_cache, model, frozen_model, opt_tools, explicit_declarations)
		local gen = ctx.tools.revision and ctx.tools:revision() or 0
		if not tool_cache.defs or not model_snapshot.equal(tool_cache.model, frozen_model) or tool_cache.gen ~= gen then
			tool_cache.defs, tool_cache.model = request_tool_defs(model, opt_tools, explicit_declarations), frozen_model
			tool_cache.gen = gen
			local names = {}
			for _, d in ipairs(tool_cache.defs or {}) do
				if not d.defer_loading then
					names[#names + 1] = d.name or ""
				end
			end
			local sig = table.concat(names, ",")
			if A.tools_sig and A.tools_sig ~= sig then
				mare.profile.mark("prompt cache invalidated: tool list changed")
			end
			A.tools_sig = sig
		end
		return tool_cache.defs
	end

	-- A step that could not be admitted or committed ends the run without a request.
	local function fail_step(S, err, err_kind)
		if err_kind == "cancelled" or S.token:is_cancelled() then
			S.interrupt()
		else
			S.run_error = err
		end
	end

	---@param S { usage: table, last_text: string, final_text: string, run_error: any, structured: any, termination_reason: any, stop_reason: any, truncated: boolean, error_kind: any, turns: integer, requested: boolean, initial_admitted: boolean, skip_turn_aborted: boolean, overflow_rounds: integer, image_rounds: integer, token: mare.Token, compiled_output_schema: any, input_ready_voters_seen: boolean, no_images: any, unadmitted: any, interrupt: fun() }
	---@return mare.LlmRequest|nil, { base?: table, tools?: table, narrow?: function, prepare_fallback?: function }|nil
	local function build_request(S, opts, tool_cache, reservation, effective_tools, explicit_declarations)
		local active_tools = effective_tools ~= nil and effective_tools or opts.tools
		local lib = require("mare_lib")
		-- Hooks and schema callbacks receive an isolated model value; no request may
		-- silently change the model after its declarations have been constructed.
		local raw_model = ctx.llm:current()
		if not raw_model then
			error("no active model configured", 0)
		end
		local model = model_snapshot.copy(raw_model)
		local frozen_model = model_snapshot.copy(model)
		-- a sub-agent's prompt is assembled for it
		local agent = mare.mode == "child" and mare.args and mare.args.agent_label or nil
		local context = D.follow.context()
		---@type mare.Message[]
		local history = orphans().repair(lib.copy_deep(A.messages))
		---@type { messages: mare.Message[], model: mare.Model }
		local transform_in = { messages = history, model = model }
		local wf = ctx.bus:waterfall("context/transform", transform_in)
		if type(wf) == "table" and type(wf.messages) == "table" then
			history = wf.messages
		end
		-- a context listener stopped the run (agent:halt, e.g. compaction can't free room):
		-- nothing is sent
		if A.halt then
			S.run_error = A.halt
			return nil, nil
		end
		-- Commit the step's participant state and disclosures once, installing them into the
		-- active conversation before agent/message and agent/step-committed fire.
		local accepted, step_error, step_id, disclosures = D.steps.accept(
			S.turns,
			S.token,
			A.turn_id,
			history,
			reservation,
			---@param committed? mare.Message[]
			function(committed)
				for _, message in ipairs(committed or {}) do
					A.messages[#A.messages + 1] = message
					if A.run_msgs then
						A.run_msgs[#A.run_msgs + 1] = message
					end
					history[#history + 1] = message
				end
			end,
			active_tools
		)
		if not accepted then
			fail_step(S, step_error)
			return nil, nil
		end
		local baseline_history = lib.copy_deep(history)
		local function split_auto_system(system_text, base_auto)
			if base_auto and base_auto ~= "" and type(system_text) == "string" then
				local s, e = system_text:find(base_auto, 1, true)
				if s then
					return system_text:sub(1, s - 1), system_text:sub(e + 1)
				end
			end
			return nil, nil
		end
		local tool_defs = resolve_tool_defs(tool_cache, model, frozen_model, active_tools, explicit_declarations)
		local auto_system = (not opts.system and context) and context:system_prompt(model, agent, { tools = tool_defs })
			or nil
		---@type mare.LlmRequest
		local req = {
			model = model,
			system = opts.system or auto_system or "",
			messages = lib.copy_deep(history),
			tools = tool_defs,
			cancel = S.token,
			session_id = A.session_id,
			turn_id = A.turn_id,
			step_id = step_id,
			turn = S.turns,
			no_images = S.no_images or nil,
			output_schema = S.compiled_output_schema and S.compiled_output_schema:value() or nil,
		}
		req = ctx.bus:waterfall_checked("request/build", req) or req
		if req.model ~= model or not model_snapshot.equal(req.model, frozen_model) then
			error("request/build changed the request model after tool declaration")
		end
		local auto_prefix, auto_suffix = split_auto_system(req.system, auto_system)
		-- plugin tool constraints narrow the declarations before they are bound (llm:constrain_tools);
		-- they see the request's purpose, the conversation's own
		req.purpose = req.purpose or "agent"
		req = ctx.llm:constrain_request(req)
		local declared_tools, request_tools = ctx.tools:bind_declarations(req.tools)
		---@type { base?: table, tools?: table, narrow?: function, prepare_fallback?: function }
		local decl_holder = { base = declared_tools, tools = declared_tools }
		req.tools = request_tools
		local active_auto = auto_system
		if auto_prefix and context then
			active_auto = context:system_prompt(model, agent, { tools = request_tools })
			req.system = auto_prefix .. active_auto .. auto_suffix
		end
		local function narrow_declarations(names)
			local current = decl_holder.base
			if type(current) ~= "table" then
				return
			end
			local kept = {}
			for _, name in ipairs(names or {}) do
				kept[name] = true
			end
			local narrowed = {}
			for name, binding in pairs(current) do
				if kept[name] then
					narrowed[name] = binding
				end
			end
			decl_holder.tools = narrowed
		end
		local function prepare_parameters(prepared)
			local base = lib.output_limit(prepared.max_tokens, prepared.model.max_output)
			if not base then
				error("invalid request max_tokens or model max_output", 0)
			end
			---@type { body: table, headers: table }
			local wire = { body = { max_tokens = base }, headers = {} }
			local operations, effort, route, reserved = ctx.llm:apply_params(prepared, wire, { prepare = true })
			prepared.params_overlay = {
				body = wire.body,
				headers = wire.headers,
				operations = operations,
				effort = effort,
				route = route,
				reserved = reserved,
			}
		end
		---@param prepared mare.LlmRequest
		local function prepare(prepared, original)
			prepare_parameters(prepared)
			local compact = D.follow.compact()
			if compact and lib.callable(compact.prepare_request) then
				local result = compact:prepare_request(prepared, original)
				prepared.messages = result.messages
				return result.compacted
			end
			return false
		end
		-- Count each occurrence in the prepared message tree. Image data is already base64;
		-- derive its binary length and round back up to the encoded wire size.
		local function image_bytes(value, stack)
			if type(value) ~= "table" or stack[value] then
				return 0
			end
			stack[value] = true
			local total = 0
			if value.type == "image" and type(value.data) == "string" then
				local padding = value.data:match("(=*)$") or ""
				local bytes = math.max(0, math.floor(#value.data * 3 / 4) - #padding)
				total = math.max(#value.data, 4 * math.ceil(bytes / 3))
			else
				for _, child in pairs(value) do
					total = total + image_bytes(child, stack)
				end
			end
			stack[value] = nil
			return total
		end
		local function replace_images(value, replacements, stack)
			if type(value) ~= "table" or stack[value] or value.role == "assistant" then
				return
			end
			stack[value] = true
			for key, child in pairs(value) do
				if
					type(child) == "table"
					and child.type == "image"
					and type(child.data) == "string"
					and replacements[child.data]
				then
					value[key] = lib.copy_deep(replacements[child.data])
				else
					replace_images(child, replacements, stack)
				end
			end
			stack[value] = nil
		end
		local function preflight_images(prepared)
			local limit = tonumber(prepared.model.max_image_wire_bytes) or cfg.max_image_wire_bytes or 20 * 1024 * 1024
			local compact = D.follow.compact()
			if
				limit <= 0
				or image_bytes(prepared.messages, {}) <= limit
				or not compact
				or not lib.callable(compact.offload_images)
			then
				return nil
			end
			local before = lib.copy_deep(A.messages)
			local n, err = compact:offload_images({ keep = 0 })
			if not n or n <= 0 then
				ctx.bus:emit("host/notice", {
					level = "warning",
					text = "Image preflight could not offload images: " .. tostring(err or "nothing to offload"),
				})
				return nil
			end
			local replacements = {}
			for i, old in ipairs(before) do
				local new = A.messages[i]
				for j, block in ipairs(old.content or {}) do
					local replacement = new and new.content and new.content[j]
					if
						type(block) == "table"
						and block.type == "image"
						and type(block.data) == "string"
						and type(replacement) == "table"
						and replacement.type == "text"
					then
						replacements[block.data] = replacement
					end
				end
			end
			replace_images(prepared.messages, replacements, {})
			return replacements
		end
		prepare(req, baseline_history)
		preflight_images(req)
		if A.halt then
			S.run_error = A.halt
			return nil, nil
		end
		-- Each fallback starts from the primary envelope, without accumulating previous
		-- fallback hook mutations. Functions, token objects and model descriptors retain identity.
		---@param source mare.LlmRequest
		---@return mare.LlmRequest
		local function copy_request(source)
			---@type mare.LlmRequest
			local out = {
				model = source.model,
				system = source.system,
				messages = lib.copy_deep(source.messages),
				tools = source.tools ~= nil and lib.copy_deep(source.tools) or nil,
				tool_choice = type(source.tool_choice) == "table" and lib.copy_deep(source.tool_choice)
					or source.tool_choice,
				max_tokens = source.max_tokens,
				effort = source.effort,
				output_schema = source.output_schema ~= nil and lib.copy_deep(source.output_schema) or nil,
				params = source.params ~= nil and lib.copy_deep(source.params) or nil,
				native = source.native ~= nil and lib.copy_deep(source.native) or nil,
				routes = source.routes ~= nil and lib.copy_deep(source.routes) or nil,
				params_overlay = source.params_overlay ~= nil and lib.copy_deep(source.params_overlay) or nil,
				cancel = source.cancel,
				cache = source.cache,
				cache_retention = source.cache_retention,
				session_id = source.session_id,
				request_id = source.request_id,
				turn_id = source.turn_id,
				step_id = source.step_id,
				turn = source.turn,
				no_fallback = source.no_fallback,
				no_images = source.no_images,
				purpose = source.purpose,
				subagent = source.subagent,
				attempt = source.attempt,
				header_timeout_ms = source.header_timeout_ms,
				idle_timeout_ms = source.idle_timeout_ms,
				first_event_timeout_ms = source.first_event_timeout_ms,
				sse_max_event_bytes = source.sse_max_event_bytes,
				sse_max_line_bytes = source.sse_max_line_bytes,
				fresh_connection = source.fresh_connection,
			}
			return out
		end
		local request_base = copy_request(req)
		-- A fallback is a new provider request and may enable different tools or produce a
		-- different dynamic schema. Bind its actual declarations to its response, not to
		-- the primary model's request.
		decl_holder.narrow = narrow_declarations
		---@param fallback_req mare.LlmRequest
		decl_holder.prepare_fallback = function(fallback_req)
			local target_model = fallback_req.model
			if not target_model then
				error("missing fallback request model", 0)
			end
			local fallback_model = model_snapshot.copy(target_model)
			local frozen_fallback_model = model_snapshot.copy(fallback_model)
			local fallback_history = lib.copy_deep(A.messages)
			local incoming = fallback_req
			fallback_req = copy_request(request_base)
			fallback_req.params_overlay = nil
			fallback_req.request_id = incoming.request_id
			fallback_req.attempt = incoming.attempt
			fallback_req.no_fallback = incoming.no_fallback
			fallback_req.model = fallback_model
			fallback_req.tools = request_tool_defs(fallback_model, active_tools, explicit_declarations)
			fallback_req = ctx.bus:waterfall_checked("request/build", fallback_req) or fallback_req
			if
				fallback_req.model ~= fallback_model
				or not model_snapshot.equal(fallback_req.model, frozen_fallback_model)
			then
				error("request/build changed the fallback model after tool declaration")
			end
			local fb_prefix, fb_suffix = split_auto_system(fallback_req.system, active_auto)
			fallback_req = ctx.llm:constrain_request(fallback_req)
			if fallback_req.effort ~= nil then
				fallback_req.effort = ctx.llm:clamp_effort(fallback_model, fallback_req.effort)
			end
			local bound, wire = ctx.tools:bind_declarations(fallback_req.tools)
			fallback_req.tools, decl_holder.base, decl_holder.tools = wire, bound, bound
			if fb_prefix and context then
				local fb_auto = context:system_prompt(fallback_model, agent, { tools = wire })
				fallback_req.system = fb_prefix .. fb_auto .. fb_suffix
			end
			if prepare(fallback_req, fallback_history) then
				local start = lib.find_history(request_base.messages, fallback_history)
				if start then
					request_base.messages =
						lib.replace_history(request_base.messages, start, #fallback_history, A.messages)
				end
			end
			local replacements = preflight_images(fallback_req)
			if replacements then
				replace_images(request_base.messages, replacements, {})
			end
			if A.halt then
				error(A.halt, 0)
			end
			D.activity.request(fallback_req)
			return fallback_req
		end
		return req, decl_holder
	end

	-- Deltas are coalesced and emitted in chunks (≤ ~20/s), never per token: listeners
	-- (UI, RPC, ACP) see the same text with far fewer calls into Lua.
	local function create_stream_sink(model, step_id)
		local native = mare.stream.coalescer()
		local message_started = false
		local pre_id = mare.crypto.random_hex(8)
		local offsets = { text = 0, reasoning = 0, tool_arguments = 0, event = 0 }
		local stream_message = {
			role = "assistant",
			provider_id = model and model.provider or nil,
			model_id = model and model.id or nil,
		}
		local function emit_stream(ev)
			if not message_started then
				message_started = true
				ctx.bus:emit("item/started", {
					turn_id = A.turn_id,
					item_id = pre_id,
					step_id = step_id,
					item = { type = "assistant_message", message = stream_message },
				})
			end
			local t = ev.type
			if t == "text_delta" then
				local delta = ev.delta or ""
				local off = offsets.text
				offsets.text = off + #delta
				ctx.bus:emit("item/delta", {
					turn_id = A.turn_id,
					item_id = pre_id,
					kind = "text",
					delta = delta,
					offset = off,
				})
			elseif t == "reasoning_delta" then
				local delta = ev.delta or ""
				local off = offsets.reasoning
				offsets.reasoning = off + #delta
				ctx.bus:emit("item/delta", {
					turn_id = A.turn_id,
					item_id = pre_id,
					kind = "reasoning",
					delta = delta,
					offset = off,
				})
			elseif t == "tool_call_delta" then
				local delta = ev.delta or ""
				local off = offsets.tool_arguments
				offsets.tool_arguments = off + #delta
				ctx.bus:emit("item/delta", {
					turn_id = A.turn_id,
					item_id = pre_id,
					kind = "tool_arguments",
					delta = delta,
					offset = off,
					tool_call_id = ev.tool_call_id,
				})
			else
				local off = offsets.event
				offsets.event = off + 1
				ctx.bus:emit("item/delta", {
					turn_id = A.turn_id,
					item_id = pre_id,
					kind = "event",
					delta = "",
					offset = off,
					event = ev,
				})
			end
		end
		local function flush()
			local ev = native:take_pending()
			if ev then
				native:mark_emitted(mare.task.clock())
				emit_stream(ev)
			end
		end
		local function sink(ev)
			local t = ev.type
			if (t == "text_delta" or t == "reasoning_delta") and (ev.delta == nil or ev.delta == "") then
				return
			end
			D.activity.delta(ev)
			if t == "text_delta" or t == "reasoning_delta" or t == "tool_call_delta" then
				local delta = ev.delta or ""
				if not native:append(t, ev.tool_call_id, delta) then
					flush()
					-- A synchronous listener may mutate this event or install a pending
					-- event while the previous delta is dispatched. Re-read valid fields.
					delta = ev.delta or ""
					assert(
						ev.tool_call_id == nil or type(ev.tool_call_id) == "string",
						"stream event tool_call_id must be a string or nil"
					)
					assert(type(delta) == "string", "stream event delta must be a string")
					native:append_after_flush(t, ev.tool_call_id, delta)
				end
				if native:due(mare.task.clock()) then
					flush()
				end
			else
				flush()
				emit_stream(ev)
			end
		end
		local function is_message_started()
			return message_started
		end
		local function get_id()
			return pre_id
		end
		local function reset_id(status, final_msg)
			native:take_pending()
			if message_started then
				ctx.bus:emit("item/completed", {
					turn_id = A.turn_id,
					item_id = pre_id,
					status = status or "cancelled",
					item = { type = "assistant_message", message = final_msg or stream_message },
				})
			end
			pre_id = mare.crypto.random_hex(8)
			message_started = false
			offsets = { text = 0, reasoning = 0, tool_arguments = 0, event = 0 }
		end
		return sink, flush, is_message_started, get_id, reset_id
	end

	---@param S { usage: table, last_text: string, final_text: string, run_error: any, structured: any, termination_reason: any, stop_reason: any, truncated: boolean, error_kind: any, turns: integer, requested: boolean, initial_admitted: boolean, skip_turn_aborted: boolean, overflow_rounds: integer, image_rounds: integer, token: mare.Token, compiled_output_schema: any, input_ready_voters_seen: boolean, no_images: any, unadmitted: any, interrupt: fun() }
	---@param req mare.LlmRequest
	---@return mare.Message, string
	local function execute_request(S, req, request_lease, sink, flush, reset_id, decl_holder)
		-- request marker: a stable id, generated on the first submission
		-- and reused by network retries (llm) and crash retries (resume); written durably
		-- before the request is sent. Only the marker — never streamed partial replies.
		local rr = A.resume_request
		A.resume_request = nil
		local rid = rr and rr.request_id or mare.crypto.random_hex(12)
		local attempt0 = rr and rr.attempt or 0
		persist({ kind = "request", durable = true, payload = { request_id = rid, attempt = attempt0 } })
		req.request_id, req.attempt = rid, attempt0
		req.purpose = req.purpose or "agent" -- llm/usage: the conversation's own requests
		-- during a persistence fault neither the retry layer nor a fallback model may run
		-- on their own (they would repeat what already happened while
		-- the record is stale); llm reads `no_fallback` once the request has ended
		req.no_fallback = A.persist_error ~= nil or nil
		---@type mare.LlmStreamControl
		local control = {
			prepare_fallback = decl_holder and decl_holder.prepare_fallback or nil,
			tools_selected = decl_holder and decl_holder.narrow or nil,
			reset = function(status)
				if decl_holder then
					decl_holder.tools = decl_holder.base
				end
				if reset_id then
					reset_id(status)
				end
			end,
			before_retry = function(n)
				-- no automatic retry during a persistence fault
				if A.persist_error then
					req.no_fallback = true
					return false
				end
				local ok = persist({ kind = "request", durable = true, payload = { request_id = rid, attempt = n } })
					== true
				if not ok then
					req.no_fallback = true
				elseif decl_holder then
					decl_holder.tools = decl_holder.base
				end
				return ok
			end,
		}
		local off_fallback = ctx:on("llm/fallback", function() end)
		local _cleanup <close> = setmetatable({}, {
			__close = function()
				off_fallback()
			end,
		})
		D.activity.request(req)
		local msg = ctx.llm:stream(req, sink, control)
		D.activity.settled()
		request_lease:release()
		flush()
		msg.timestamp = require("mare_lib").to_epoch_ms(mare.task.now())
		add_usage(S, msg, req.model)
		return msg, rid
	end

	local function try_recover_response(S, msg, message_started, message_id, reset_id)
		-- too many / too large / unsupported images: drop the failed reply, offload images to
		-- files (or text references if compact is unavailable) and send again; for payload_too_large,
		-- fall back to context compaction if no inline images could be offloaded.
		local is_image_err = msg.stop_reason == "error"
			and (msg.error_kind == "image_limit" or msg.error_kind == "payload_too_large")
			and S.image_rounds < 2
		local image_unsupported = is_image_err
			and msg.error_kind == "image_limit"
			and type(msg.error_data) == "table"
			and msg.error_data.image_unsupported == true
		local KI = is_image_err and D.follow.compact() or nil
		if KI and KI.offload_images ~= nil and not require("mare_lib").callable(KI.offload_images) then
			ctx.bus:emit(
				"host/notice",
				{ level = "warning", text = "compact.offload_images must be a function when provided" }
			)
		elseif KI and KI.offload_images then
			local n = 0
			while S.image_rounds < 2 and n == 0 do
				S.image_rounds = S.image_rounds + 1
				local keep = (image_unsupported or S.image_rounds > 1) and 0 or nil
				n = KI:offload_images({ keep = keep }) or 0
				if image_unsupported then
					break
				end
			end
			if n > 0 then
				ctx.bus:emit("host/notice", {
					level = "info",
					text = ("the provider refused the images (%s); %d moved to files, sending again"):format(
						tostring(msg.error),
						n
					),
				})
				S.turns = S.turns - 1
				return "retry"
			end
		end
		if image_unsupported and not S.no_images then
			local has_images = false
			for _, m in ipairs(A.messages or {}) do
				if m.role ~= "assistant" then
					for _, b in ipairs(m.content or {}) do
						if type(b) == "table" and b.type == "image" then
							has_images = true
							break
						end
					end
				end
				if has_images then
					break
				end
			end
			if has_images then
				S.no_images = true
				S.image_rounds = S.image_rounds + 1
				ctx.bus:emit("host/notice", {
					level = "info",
					text = ("the provider refused the images (%s); replacing inline images with text references and sending again"):format(
						tostring(msg.error)
					),
				})
				S.turns = S.turns - 1
				return "retry"
			end
		end
		-- context overflow or oversized payload: drop the failed reply, run the staged
		-- compaction and retry — at most `max_overflow_compactions` rounds in a row
		-- (compact injects agent, so it's looked up at call time, not declared as a dependency)
		local K = msg.stop_reason == "error"
			and (msg.error_kind == "context_overflow" or (msg.error_kind == "payload_too_large" and type(msg.error_data) == "table" and msg.error_data.source == "preflight"))
			and D.follow.compact()
		if K then
			local max_rounds = cfg.max_overflow_compactions or 3
			if S.overflow_rounds < max_rounds then
				S.overflow_rounds = S.overflow_rounds + 1
				local reply = ctx.bus:waterfall("compact/overflow", {
					cancel = function()
						return S.token
					end,
				})
				local called = type(reply) == "table" and reply.succeeded == true
				local res = type(reply) == "table" and reply.res or nil
				if called and type(res) == "table" and res.status == "compacted" then
					S.turns = S.turns - 1
					return "retry"
				end
			else
				msg.error = ("the context still exceeds the model's window after %d compactions in a row (%s)"):format(
					max_rounds,
					tostring(msg.error)
				)
			end
		elseif msg.stop_reason ~= "error" then
			S.overflow_rounds = 0
			S.image_rounds = 0
		end
		return "proceed"
	end

	local function scan_message_call_ids(used, m)
		if type(m) ~= "table" then
			return
		end
		if m.role == "assistant" then
			for _, b in ipairs(m.content or {}) do
				if
					type(b) == "table"
					and b.type == "tool_call"
					and not b.hosted
					and type(b.id) == "string"
					and b.id ~= ""
				then
					used[b.id] = true
				end
			end
		elseif m.role == "tool_result" and type(m.tool_call_id) == "string" and m.tool_call_id ~= "" then
			used[m.tool_call_id] = true
		end
	end

	local function scan_entry_call_ids(used, e)
		if type(e) ~= "table" then
			return
		end
		if e.type == "tool_state" and type(e.tool_call_id) == "string" and e.tool_call_id ~= "" then
			used[e.tool_call_id] = true
		elseif e.type == "message" then
			scan_message_call_ids(used, e.message)
		end
	end

	local function collect_session_call_ids()
		local used = {}
		for _, m in ipairs(A.messages or {}) do
			scan_message_call_ids(used, m)
		end
		for cid in pairs(A.tool_states or {}) do
			if type(cid) == "string" and cid ~= "" then
				used[cid] = true
			end
		end
		local session = D.follow.session and D.follow.session()
		if session and session.entries then
			local ok, entries = pcall(session.entries, session, { expand = false })
			if ok and type(entries) == "table" then
				local ok_info, info = pcall(function()
					return session.info and session:info() or nil
				end)
				local sid = ok_info and type(info) == "table" and info.session_id or nil
				local epoch = ok_info and type(info) == "table" and info.session_epoch or nil
				local cache = A.entry_call_ids
				if
					not cache
					or cache.session_id ~= sid
					or cache.session_epoch ~= epoch
					or not rawequal(cache.tbl, entries)
					or #entries < cache.len
				then
					cache = { session_id = sid, session_epoch = epoch, tbl = entries, len = 0, ids = {} }
					A.entry_call_ids = cache
				end
				for i = cache.len + 1, #entries do
					scan_entry_call_ids(cache.ids, entries[i])
				end
				cache.len = #entries
				for cid in pairs(cache.ids) do
					used[cid] = true
				end
			end
		end
		return used
	end

	local function normalize_tool_call_ids(msg)
		if type(msg) ~= "table" or msg.role ~= "assistant" or type(msg.content) ~= "table" then
			return
		end
		local has_call = false
		for _, b in ipairs(msg.content) do
			if type(b) == "table" and b.type == "tool_call" and not b.hosted then
				has_call = true
				break
			end
		end
		if not has_call then
			return
		end
		local used = collect_session_call_ids()
		for _, b in ipairs(msg.content) do
			if type(b) == "table" and b.type == "tool_call" and not b.hosted then
				local raw_id = b.id
				if type(raw_id) ~= "string" or raw_id == "" or used[raw_id] then
					if raw_id ~= nil and raw_id ~= "" and b.provider_call_id == nil then
						b.provider_call_id = raw_id
					end
					local cand
					repeat
						cand = "call_" .. mare.crypto.random_hex(8)
					until not used[cand]
					b.id = cand
				end
				used[b.id] = true
			end
		end
	end

	---@param msg mare.Message
	local function handle_response_outcome(S, msg, rid, message_started, message_id, reset_id)
		-- an interrupted/failed response keeps what was streamed (marked interrupted);
		-- one with nothing in it is not added to the history at all. Unexecuted local tool_call
		-- blocks from an aborted, failed, or filtered model response are stripped before persistence;
		-- filtered refusals still persist even when empty so their stop_reason and error stay recorded.
		if msg.stop_reason == "aborted" or msg.stop_reason == "error" or msg.stop_reason == "filtered" then
			---@type table[]
			local kept = {}
			for _, b in ipairs(msg.content or {}) do
				if type(b) ~= "table" or b.type ~= "tool_call" or b.hosted then
					kept[#kept + 1] = b
				end
			end
			msg.content = mare.json.array(kept)
		end
		local empty = #(msg.content or {}) == 0
		if not (empty and (msg.stop_reason == "error" or msg.stop_reason == "aborted")) then
			normalize_tool_call_ids(msg)
			append(msg, { message_started = message_started, id = message_id })
		else
			if message_started and reset_id then
				reset_id(msg.stop_reason == "aborted" and "cancelled" or "failed", msg)
			end
			-- the request ended without a reply message: not a crash on the next resume
			persist({ kind = "request-end", payload = { request_id = rid } })
		end
		local truncated = msg.stop_reason == "length"
		S.stop_reason = msg.stop_reason
		S.truncated = truncated
		if truncated then
			-- Warn visibly instead of silently stopping.
			local note = "Response truncated (max output tokens reached)."
			ctx.bus:emit("host/notice", { level = "warning", text = note })
			if mare.ui.connected() then
				mare.ui.notify(note, "warning")
			end
		end
		if msg.stop_reason == "error" then
			S.run_error = msg.error or "model error"
			S.error_kind = msg.error_kind
			S.termination_reason = outcome.model_error(S.error_kind)
			return "break", truncated
		end
		if msg.stop_reason == "aborted" or S.token:is_cancelled() then
			S.interrupt()
			return "break", truncated
		end
		if msg.stop_reason == "paused" then
			-- Anthropic pause_turn: send
			-- the turn back as it is to let the server continue — no user message is added
			return "continue", truncated
		end
		if msg.stop_reason == "filtered" then
			-- refused / content-filtered: say so, never retried
			local note = tostring(msg.error or "the model declined to answer")
			ctx.bus:emit("host/notice", { level = "warning", text = note })
			if mare.ui.connected() then
				mare.ui.notify(note, "warning")
			end
		end
		local text = ctx.llm:text_of(msg)
		S.final_text = text
		if text ~= "" then
			S.last_text = text
		end
		return "ok", truncated
	end

	return {
		build_request = build_request,
		fail_step = fail_step,
		create_stream_sink = create_stream_sink,
		execute_request = execute_request,
		try_recover_response = try_recover_response,
		handle_response_outcome = handle_response_outcome,
	}
end
