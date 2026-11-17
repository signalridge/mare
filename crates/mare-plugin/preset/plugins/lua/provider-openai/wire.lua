-- provider-openai.wire: the Responses wire format (input/tool conversion, compaction trim,
-- rate limits, error classification, the stream parser); pure functions, bound to the plugin
-- definition's `M` by apply (see the end of this file);
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded at the start of its apply (SPEC §3.2.1).
local M = {}

--- Convert provider usage to mare's uncached input and separate cache counts.
function M.usage(u)
	u = u or {}
	local cached = u.input_tokens_details and u.input_tokens_details.cached_tokens or 0
	local written = u.input_tokens_details and u.input_tokens_details.cache_write_tokens or 0
	return {
		input = math.max(0, (u.input_tokens or 0) - cached - written),
		output = u.output_tokens or 0,
		cache_read = cached,
		cache_write = written,
		reasoning = (u.output_tokens_details and tonumber(u.output_tokens_details.reasoning_tokens))
			or tonumber(u.reasoning_tokens),
	}
end

--- Codex compact_remote.rs `trim_function_call_history_to_fit_context_window` (Apache-2.0):
--- before /responses/compact, rewrite the newest tool outputs to a fixed note while the estimate
--- (instructions + items) exceeds the window; stops at the first item that isn't a tool output.
local TRUNCATED_OUTPUT = "Output exceeded the available model context and was truncated"
function M.trim_outputs_to_window(input, instructions, model)
	local window = model and model.context_window
	if not window then
		return input
	end
	-- the shared estimate: an inline image is a constant, not its base64 (SPEC §5.5.1)
	local function est(x)
		return mare.text.tokens(x)
	end
	local sizes, total = {}, est(instructions or "")
	for i, item in ipairs(input) do
		sizes[i] = est(item)
		total = total + sizes[i]
	end
	for i = #input, 1, -1 do
		if total <= window then
			break
		end
		local item = input[i]
		if item.type ~= "function_call_output" and item.type ~= "custom_tool_call_output" then
			break
		end
		local repl = table.copy(item)
		repl.output = TRUNCATED_OUTPUT
		total = total - sizes[i] + est(repl)
		input[i] = repl
	end
	return input
end

--- the main loop's output cap: min(model.max_output, what the window leaves after this request's
--- estimated input), after pi ai/src/api/simple-options.ts:14-35 `clampMaxTokensToContext` (the
--- margin keeps room for an input counted higher than estimated); nil when the model's
--- max_output isn't known (missing, or only the provider's fallback: no cap, as before). Sent so
--- the gateway's own (undocumented) default never applies silently.
function M.output_cap(model, instructions, input, tools)
	local max, window = model and model.max_output, model and model.context_window
	if not max or model.max_output_default then
		return nil
	end
	if not window or window <= 0 then
		return max
	end
	local used = mare.text.tokens(instructions or "") + mare.text.tokens(input or {}) + mare.text.tokens(tools or {})
	local room = window - used - math.max(4096, math.ceil(used * 0.15))
	if room < 32768 then
		room = math.min(32768, window - used - 4096)
	end
	return math.min(max, math.max(1, room))
end

--- Codex compact_remote.rs `should_keep_compacted_history_item`: of the server's compacted
--- history keep user / assistant messages and compaction items; drop developer messages (stale
--- instructions), reasoning, tool calls / outputs and anything unknown.
function M.keep_compacted_items(items)
	local out = {}
	for _, item in ipairs(items) do
		local t = item.type
		local keep
		if t == "message" or (t == nil and item.role) then
			keep = item.role == "user" or item.role == "assistant"
		else
			keep = t == "compaction" or t == "compaction_summary" or t == "context_compaction"
		end
		if keep then
			out[#out + 1] = item
		end
	end
	return out
end

--- Convert mare messages to Responses `input` items.
--- model_id: the request model. Encrypted reasoning is only replayed to the model that produced
--- it (pi transform-messages: reasoning is dropped when the model changes).
--- provider: the request provider ("openai" when omitted). A reasoning item is replayed to the
--- provider that produced it: opencode Go's items carry no encrypted_content, only the summary,
--- which the gateway turns back into DeepSeek's `reasoning_content` (interleaved thinking: an
--- assistant turn with tool calls must carry its reasoning in the next request).
local function is_deepseek_responses(model_id, provider)
	if type(model_id) ~= "string" or model_id:lower():find("deepseek", 1, true) == nil then
		return false
	end
	local p = type(provider) == "string" and provider:lower() or "openai"
	return p ~= "openai" and p ~= "xai" and p ~= "azure"
end

function M.convert_messages(messages, model_id, provider, opts)
	opts = opts or {}
	local deepseek_r = is_deepseek_responses(model_id, provider)
	local input = {}
	for _, m in ipairs(messages) do
		if m.compaction and type(m.remote) == "table" and m.remote.provider == "openai" and m.remote.items then
			-- remote compaction (Codex compact_remote.rs): the server's compacted history replaces
			-- the readable placeholder; developer items are dropped (stale instructions, Codex
			-- should_keep_compacted_history_item)
			for _, item in ipairs(m.remote.items) do
				if not (item.type == "message" and item.role == "developer") then
					input[#input + 1] = item
				end
			end
		elseif m.role == "user" then
			local content = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					content[#content + 1] = { type = "input_text", text = b.text }
				elseif b.type == "mention" then
					local label = b.name and ("@" .. b.path .. " (" .. b.name .. ")") or ("@" .. b.path)
					content[#content + 1] = { type = "input_text", text = label }
				elseif b.type == "image" then
					content[#content + 1] = {
						type = "input_image",
						image_url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data),
						detail = b.detail or "auto",
					}
				end
			end
			input[#input + 1] = { role = "user", content = content }
		elseif m.role == "assistant" then
			local same_provider = (m.provider == nil or m.provider == (provider or "openai"))
				and (model_id == nil or m.model == nil or m.model == model_id)
			local turn_items, has_reasoning, has_call = {}, false, false
			for _, b in ipairs(m.content) do
				if b.type == "thinking" then
					if same_provider and b.signature then
						local item = mare.json.decode(b.signature)
						if item then
							has_reasoning = true
							turn_items[#turn_items + 1] = item
						end
					end
				elseif b.type == "text" then
					local annotations = same_provider and type(b.annotations) == "table" and b.annotations
						or mare.json.array()
					turn_items[#turn_items + 1] = {
						type = "message",
						role = "assistant",
						content = { { type = "output_text", text = b.text, annotations = annotations } },
					}
				elseif b.type == "provider_raw" then
					if same_provider and b.provider == "openai" and type(b.raw) == "table" then
						turn_items[#turn_items + 1] = table.copy(b.raw)
					end
				elseif b.type == "tool_call" and b.custom then
					has_call = true
					-- freeform (custom) tool call: raw input, no JSON (Codex custom_tool_call)
					turn_items[#turn_items + 1] = {
						type = "custom_tool_call",
						call_id = b.id,
						name = b.name,
						input = (b.arguments or {}).input or "",
					}
				elseif b.type == "tool_call" then
					has_call = true
					turn_items[#turn_items + 1] = {
						type = "function_call",
						call_id = b.id,
						name = b.name,
						arguments = b.raw_arguments or mare.json.encode(b.arguments or {}),
					}
				end
			end
			if deepseek_r and not has_reasoning and (has_call or opts.has_tools) then
				input[#input + 1] = {
					type = "reasoning",
					summary = mare.json.array(),
					content = { { type = "reasoning_text", text = " " } },
				}
			end
			for _, it in ipairs(turn_items) do
				input[#input + 1] = it
			end
		elseif m.role == "tool_result" then
			local parts, items, has_image = {}, {}, false
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
					items[#items + 1] = { type = "input_text", text = b.text }
				elseif b.type == "image" then
					has_image = true
					items[#items + 1] = {
						type = "input_image",
						image_url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data),
						detail = b.detail or "auto",
					}
				end
			end
			local text_output = table.concat(parts, "\n")
			if not has_image and not text_output:match("%S") then
				text_output = "(no tool output)"
			end
			input[#input + 1] = {
				type = "function_call_output", -- retyped below for custom calls
				call_id = m.tool_call_id,
				-- images go back as content items (Codex FunctionCallOutputPayload, pi
				-- openai-responses-shared); text-only outputs stay a plain string
				output = has_image and items or text_output,
				text_output = text_output,
			}
		end
	end
	return M.normalize(input)
end

local CALL_TYPES = { function_call = "function_call_output", custom_tool_call = "custom_tool_call_output" }
local OUTPUT_TYPES = { function_call_output = true, custom_tool_call_output = true }
-- server-issued item id prefixes that may be sent back (Codex prepare_response_items_for_request
-- drops ids that aren't server-prefixed)
local SERVER_ID_PREFIXES = { "rs_", "msg_", "fc_", "ctc_", "ws_" }

--- Codex context_manager/normalize.rs: every call gets an output (missing → "aborted"),
--- outputs without a matching call are dropped, outputs take the call's kind, and non-server
--- item ids are stripped.
function M.normalize(items)
	local calls, outputs = {}, {}
	for _, it in ipairs(items) do
		if CALL_TYPES[it.type] then
			calls[it.call_id] = it.type
		elseif OUTPUT_TYPES[it.type] then
			outputs[it.call_id] = true
		end
	end
	local out = {}
	for _, it in ipairs(items) do
		if it.id then
			local keep = false
			for _, pre in ipairs(SERVER_ID_PREFIXES) do
				if string.sub(it.id, 1, #pre) == pre then
					keep = true
				end
			end
			if not keep then
				it.id = nil
			end
		end
		if OUTPUT_TYPES[it.type] then
			local kind = calls[it.call_id]
			if kind then
				it.type = CALL_TYPES[kind]
				-- custom (freeform) tool outputs are plain text
				if it.type == "custom_tool_call_output" and type(it.output) == "table" then
					it.output = it.text_output or ""
				end
				it.text_output = nil
				out[#out + 1] = it
			end -- orphan output: dropped
		else
			out[#out + 1] = it
			if CALL_TYPES[it.type] and not outputs[it.call_id] then
				out[#out + 1] = { type = CALL_TYPES[it.type], call_id = it.call_id, output = "aborted" }
			end
		end
	end
	return out
end

--- Build an OpenAI hosted `web_search` tool declaration from mode + optional policy config
--- (Codex core/src/tools/hosted_spec.rs, tools/src/tool_spec.rs). Returns nil when disabled.
function M.hosted_web_search_tool(mode, ws_cfg)
	if mode == nil or mode == "disabled" then
		return nil
	end
	local external_web_access, indexed_web_access
	if mode == "cached" then
		external_web_access = false
	elseif mode == "indexed" then
		external_web_access, indexed_web_access = true, true
	elseif mode == "live" then
		external_web_access = true
	else
		error("provider-openai: invalid web_search mode: " .. tostring(mode))
	end
	local tool = {
		type = "web_search",
		external_web_access = external_web_access,
	}
	if indexed_web_access ~= nil then
		tool.indexed_web_access = indexed_web_access
	end
	if type(ws_cfg) == "table" then
		if type(ws_cfg.filters) == "table" then
			tool.filters = table.copy(ws_cfg.filters)
		end
		if type(ws_cfg.user_location) == "table" then
			local loc = table.copy(ws_cfg.user_location)
			loc.type = loc.type or "approximate"
			tool.user_location = loc
		end
		if ws_cfg.search_context_size ~= nil then
			local scs = ws_cfg.search_context_size
			assert(
				scs == "low" or scs == "medium" or scs == "high",
				"provider-openai: search_context_size must be low, medium or high"
			)
			tool.search_context_size = scs
		end
		if type(ws_cfg.search_content_types) == "table" then
			tool.search_content_types = table.copy(ws_cfg.search_content_types)
		end
	end
	return tool
end

--- lookup(name) -> tool definition (for its `freeform` grammar, if any). Responses supports
--- custom tools, so grammar tools are declared as `type = "custom"` (Codex apply_patch_spec.rs).
--- opts.custom = false: the endpoint rejects custom tools (opencode Go: "custom tools are not
--- supported on this endpoint") — declare every tool as a function tool; freeform tools also
--- define JSON `parameters` (apply_patch: `{input}`), like Codex's function-type apply_patch.
function M.convert_tools(tools, lookup, opts)
	local custom_ok = not (opts and opts.custom == false)
	local dialect = opts and opts.dialect or nil
	local sanitize = dialect and require("mare_lib.schema_sanitize").sanitize or nil
	local out = {}
	for _, t in ipairs(tools or {}) do
		if t.type == "web_search" then
			out[#out + 1] = table.copy(t)
		else
			local def = lookup and lookup(t.name)
			local ff = custom_ok and def and def.freeform
			if ff then
				out[#out + 1] = {
					type = "custom",
					name = t.name,
					description = ff.description or t.description,
					format = { type = "grammar", syntax = ff.syntax or "lark", definition = ff.definition },
				}
			else
				local params = sanitize and sanitize(t.parameters, dialect) or t.parameters
				out[#out + 1] = {
					type = "function",
					name = t.name,
					description = t.description,
					parameters = params,
					strict = false,
				}
			end
		end
	end
	return out
end

--- Codex codex-api/src/rate_limits.rs: x-codex-{primary,secondary}-{used-percent,window-minutes,
--- reset-at}, credits, limit-name, rate-limit-reached-type.
function M.parse_rate_limits(h)
	local function num(k)
		return tonumber(h[k] or "")
	end
	local function window(which)
		local used = num(("x-codex-%s-used-percent"):format(which))
		if not used then
			return nil
		end
		return {
			used_percent = used,
			window_minutes = num(("x-codex-%s-window-minutes"):format(which)),
			reset_at = num(("x-codex-%s-reset-at"):format(which)),
		}
	end
	local snap = {
		primary = window("primary"),
		secondary = window("secondary"),
		credits = h["x-codex-credits-balance"] or h["x-codex-credits"],
		has_credits = h["x-codex-credits-has-credits"],
		unlimited = h["x-codex-credits-unlimited"],
		limit_name = h["x-codex-limit-name"],
		reached = h["x-codex-rate-limit-reached-type"],
	}
	if not snap.primary and not snap.secondary and not snap.reached and not snap.credits then
		return nil
	end
	return snap
end

-- errors that won't go away by retrying (Codex sse/responses.rs, api_bridge.rs)
local FATAL_HINTS = {
	insufficient_quota = "quota exceeded — check your plan and billing",
	usage_not_included = "this model is not included in your plan",
}
local FATAL = {
	insufficient_quota = true,
	usage_not_included = true,
	cyber_policy = true,
	invalid_prompt = true,
	bio_policy = true,
}

--- `try again in 1.5s` / `try again in 300ms` in a rate-limit message → ms (shared in mare_lib)
function M.retry_after_from_text(message)
	return require("mare_lib").retry_after_from_text(message)
end

--- Structured error from an API error message/code (overflow vs retryable vs fatal).
--- `err` is the decoded API error object when there is one ({type, code, plan_type, resets_at}).
function M.classify(message, code, status, err)
	local m = string.lower(tostring(message or ""))
	code = code and tostring(code) or ""
	local etype = err and err.type and tostring(err.type) or ""
	-- too many / too large images (SPEC §5.5.1): its own kind, so the agent offloads images to
	-- files and sends again; checked first — "too many" would otherwise read as a rate limit
	if
		code == "image_too_large"
		or m:find("too many images", 1, true)
		or m:find("image too large", 1, true)
		or m:find("image is too large", 1, true)
		or m:find("image size exceeds", 1, true)
		or m:find("number of images", 1, true)
	then
		return {
			message = message,
			retryable = false,
			kind = "image_limit",
			status = status,
			code = code ~= "" and code or nil,
		}
	end
	if
		code == "context_length_exceeded"
		or m:find("context window", 1, true)
		or m:find("maximum context", 1, true)
		or m:find("context_length_exceeded", 1, true)
		or m:find("prompt is too long", 1, true)
	then
		return { message = message, retryable = false, kind = "context_overflow", status = status }
	end
	if
		code == "subscription_sharing_usage_limit_exceeded"
		or code == "subscription_sharing_workplace_individual_usage_limit_exceeded"
	then
		return {
			message = message,
			retryable = false,
			kind = "quota",
			status = status,
			code = code,
		}
	end
	if etype == "usage_limit_reached" or code == "usage_limit_reached" then
		-- subscription limit: retrying can't help before the reset (Codex UsageLimitReached)
		local resets_at = err and tonumber(err.resets_at)
		local msg = "usage limit reached" .. (err and err.plan_type and (" (" .. err.plan_type .. " plan)") or "")
		if resets_at then
			msg = msg .. "; resets at " .. os.date("%Y-%m-%d %H:%M", resets_at)
		end
		return {
			message = msg,
			retryable = false,
			kind = "usage_limit",
			status = status,
			code = "usage_limit_reached",
			plan_type = err and err.plan_type,
			resets_at = resets_at,
		}
	end
	if code == "model_not_found" or etype == "model_not_found" then
		return {
			message = message,
			retryable = false,
			kind = "model_not_found",
			status = status,
			code = "model_not_found",
		}
	end
	local fatal = FATAL[code] or FATAL[etype]
	if fatal then
		local hint = FATAL_HINTS[code ~= "" and code or etype]
		return {
			message = hint and (tostring(message) .. " (" .. hint .. ")") or message,
			retryable = false,
			kind = "fatal",
			status = status,
			code = code ~= "" and code or etype,
		}
	end
	local retryable = (status ~= nil and (status == 429 or status >= 500))
		or code == "rate_limit_exceeded"
		or code == "server_error"
		or code == "internal_error"
		or code == "server_is_overloaded"
		or code == "slow_down"
		or m:find("rate limit", 1, true) ~= nil
		or m:find("overloaded", 1, true) ~= nil
		or m:find("try again", 1, true) ~= nil
		or m:find("server error", 1, true) ~= nil
	local e = { message = message, retryable = retryable, status = status, code = code ~= "" and code or nil }
	-- Codex sse/responses.rs is_server_overloaded_error → ServerOverloaded; slow_down & rate_limit_exceeded → rate_limit
	if code == "server_is_overloaded" then
		e.kind = "overloaded"
	elseif code == "rate_limit_exceeded" or code == "slow_down" then
		e.kind = "rate_limit"
	end
	if retryable then
		local hdrs = type(err) == "table" and type(err.headers) == "table" and err.headers or nil
		local from_headers = hdrs
				and mare.http
				and type(mare.http.retry_after) == "function"
				and mare.http.retry_after(hdrs)
			or nil
		e.retry_after_ms = from_headers or M.retry_after_from_text(message)
	end
	return e
end

local TEXT_PART_SEP = "\n\n"

local function count_leading_newlines(s)
	local i = 1
	while i <= #s and s:byte(i) == 10 do
		i = i + 1
	end
	return i - 1
end

local function count_trailing_newlines(s)
	local i = #s
	while i >= 1 and s:byte(i) == 10 do
		i = i - 1
	end
	return #s - i
end

local function append_non_empty_part(parts, text, trailing_nl)
	if type(text) ~= "string" or text == "" then
		return 0, trailing_nl
	end
	local sep_len = 0
	if #parts > 0 then
		local missing = math.max(0, #TEXT_PART_SEP - (trailing_nl + count_leading_newlines(text)))
		if missing > 0 then
			parts[#parts + 1] = string.rep("\n", missing)
			sep_len = missing
		end
	end
	parts[#parts + 1] = text
	local text_trailing = count_trailing_newlines(text)
	if text_trailing == #text then
		return sep_len, trailing_nl + sep_len + #text
	end
	return sep_len, text_trailing
end

--- Streaming state machine: feed SSE events, get the final assistant message.
function M.new_parser(sink, on_error)
	local stream = require("mare_lib")
	local P = {
		content = {},
		tools = {},
		tools_by_index = {},
		item_key_by_id = {},
		item_key_by_index = {},
		usage = nil,
		stop = "stop",
		text_idx = {},
		error = nil,
	}
	local has_text_part, need_part_sep, in_newline_only_boundary, last_text_key, trailing_nl =
		false, false, false, nil, 0

	local function canonical_item_key(item_id, output_index)
		local id = type(item_id) == "string" and item_id ~= "" and item_id or nil
		local canon = (output_index ~= nil and P.item_key_by_index[output_index])
			or (id and P.item_key_by_id[id])
			or (output_index ~= nil and ("idx:" .. tostring(output_index)))
			or ("id:" .. tostring(id or ""))
		if output_index ~= nil then
			P.item_key_by_index[output_index] = canon
		end
		if id then
			P.item_key_by_id[id] = canon
		end
		return canon
	end

	local function flush_boundary_sep()
		if in_newline_only_boundary and trailing_nl < #TEXT_PART_SEP then
			sink({ type = "text_delta", delta = string.rep("\n", #TEXT_PART_SEP - trailing_nl) })
			trailing_nl = #TEXT_PART_SEP
		end
		in_newline_only_boundary = false
	end

	local function emit_text_delta(d)
		local delta = d.delta
		if type(delta) ~= "string" or delta == "" then
			if delta ~= nil then
				sink({ type = "text_delta", delta = delta })
			end
			return
		end
		local item_key = canonical_item_key(d.item_id, d.output_index)
		local key = item_key .. ":" .. tostring(d.content_index or 0)
		if last_text_key ~= nil and last_text_key ~= key then
			flush_boundary_sep()
		end
		local at_boundary = has_text_part and (need_part_sep or (last_text_key ~= nil and last_text_key ~= key))
		if at_boundary then
			local leading_nl = count_leading_newlines(delta)
			if leading_nl == #delta then
				trailing_nl = trailing_nl + #delta
				need_part_sep = trailing_nl < #TEXT_PART_SEP
				in_newline_only_boundary = need_part_sep
			else
				local missing = math.max(0, #TEXT_PART_SEP - (trailing_nl + leading_nl))
				if missing > 0 then
					sink({ type = "text_delta", delta = string.rep("\n", missing) })
				end
				need_part_sep = false
				in_newline_only_boundary = false
				trailing_nl = count_trailing_newlines(delta)
			end
		else
			in_newline_only_boundary = false
			local delta_trailing = count_trailing_newlines(delta)
			if delta_trailing == #delta then
				trailing_nl = trailing_nl + #delta
			else
				trailing_nl = delta_trailing
			end
		end
		has_text_part = true
		last_text_key = key
		sink({ type = "text_delta", delta = delta })
	end

	function P.feed(ev)
		local data = ev.data or ""
		if data == "[DONE]" then
			return true
		end
		if not data:match("%S") then
			return false
		end
		local d = mare.json.decode(data)
		if type(d) ~= "table" then
			-- typed stream: an unparseable event is a protocol error, not retried (dsh sse.ts:14-17)
			error({ message = "OpenAI: malformed stream event", kind = "malformed_response" })
		end
		local t = d.type or ev.event
		if t == "response.output_item.added" then
			local item = d.item or {}
			canonical_item_key(item.id, d.output_index)
			if item.type == "message" then
				flush_boundary_sep()
				has_text_part, need_part_sep, in_newline_only_boundary, last_text_key, trailing_nl =
					false, false, false, nil, 0
			elseif item.type == "function_call" or item.type == "custom_tool_call" then
				local rec = stream.stream_record({ id = item.call_id, name = item.name, args = "" }, { "args" })
				if item.id or item.call_id then
					P.tools[item.id or item.call_id] = rec
				end
				if d.output_index ~= nil then
					P.tools_by_index[d.output_index] = rec
				end
				sink({ type = "tool_call_start", id = item.call_id, name = item.name })
			elseif item.type == "web_search_call" then
				sink({ type = "web_search_start", id = item.id, status = item.status, action = item.action })
			end
		elseif
			t == "response.web_search_call.in_progress"
			or t == "response.web_search_call.searching"
			or t == "response.web_search_call.completed"
		then
			sink({
				type = "web_search_update",
				id = d.item_id,
				status = string.sub(t, #"response.web_search_call." + 1),
			})
		elseif t == "response.output_text.annotation.added" then
			if type(d.annotation) == "table" then
				sink({
					type = "annotation",
					id = d.item_id,
					content_index = d.content_index,
					annotation_index = d.annotation_index,
					annotation = d.annotation,
				})
			end
		elseif t == "response.output_text.delta" then
			emit_text_delta(d)
		elseif t == "response.content_part.done" then
			local part_type = type(d.part) == "table" and d.part.type or nil
			if has_text_part and (part_type == nil or part_type == "output_text" or part_type == "refusal") then
				flush_boundary_sep()
				need_part_sep = true
			end
		elseif t == "response.reasoning_summary_text.delta" or t == "response.reasoning_text.delta" then
			sink({ type = "thinking_delta", delta = d.delta })
		elseif t == "response.reasoning_summary_part.done" then
			sink({ type = "thinking_delta", delta = "\n\n" })
		elseif t == "response.refusal.delta" then
			emit_text_delta(d)
		elseif t == "response.function_call_arguments.delta" or t == "response.custom_tool_call_input.delta" then
			local tc = P.tools[d.item_id] or (d.output_index ~= nil and P.tools_by_index[d.output_index])
			if tc then
				stream.stream_append(tc, "args", d.delta or "")
				sink({ type = "tool_call_delta", id = tc.id, delta = d.delta })
			end
		elseif t == "response.output_item.done" then
			local item = d.item or {}
			if item.type == "reasoning" then
				local parts = {}
				for _, s in ipairs(item.summary or {}) do
					parts[#parts + 1] = s.text
				end
				table.insert(
					P.content,
					{ type = "thinking", text = table.concat(parts, "\n\n"), signature = mare.json.encode(item) }
				)
			elseif item.type == "message" then
				flush_boundary_sep()
				has_text_part, need_part_sep, in_newline_only_boundary, last_text_key, trailing_nl =
					false, false, false, nil, 0
				local parts, citations, annotations, offset, part_trailing_nl = {}, {}, {}, 0, 0
				for _, c in ipairs(item.content or {}) do
					if c.type == "output_text" then
						local t = c.text or ""
						local sep_len, next_trailing_nl = append_non_empty_part(parts, t, part_trailing_nl)
						offset = offset + sep_len
						part_trailing_nl = next_trailing_nl
						if type(c.annotations) == "table" then
							for _, ann in ipairs(c.annotations) do
								if type(ann) == "table" then
									local copy = table.copy(ann)
									if type(copy.start_index) == "number" then
										copy.start_index = offset + copy.start_index
									end
									if type(copy.end_index) == "number" then
										copy.end_index = offset + copy.end_index
									end
									annotations[#annotations + 1] = copy
									if copy.type == "url_citation" or type(copy.url) == "string" then
										citations[#citations + 1] = {
											type = copy.type or "url_citation",
											url = copy.url,
											title = copy.title,
											start_index = copy.start_index,
											end_index = copy.end_index,
										}
									end
								end
							end
						end
						offset = offset + #t
					elseif c.type == "refusal" then
						local r = c.refusal or ""
						local sep_len, next_trailing_nl = append_non_empty_part(parts, r, part_trailing_nl)
						offset = offset + sep_len + #r
						part_trailing_nl = next_trailing_nl
					end
				end
				local block = { type = "text", text = table.concat(parts) }
				if #annotations > 0 then
					block.annotations = annotations
				end
				if #citations > 0 then
					block.citations = citations
				end
				table.insert(P.content, block)
			elseif item.type == "web_search_call" then
				table.insert(P.content, { type = "provider_raw", provider = "openai", raw = item })
				sink({ type = "web_search_done", id = item.id, status = item.status, action = item.action })
			elseif item.type == "function_call" then
				local args, perr = require("mare_lib").parse_args(item.arguments)
				table.insert(P.content, {
					type = "tool_call",
					id = item.call_id,
					name = item.name,
					arguments = args,
					parse_error = perr,
					raw_arguments = perr and item.arguments or nil,
				})
				P.stop = "tool_use"
			elseif item.type == "custom_tool_call" then
				-- freeform input arrives raw; tools see it as arguments.input
				table.insert(P.content, {
					type = "tool_call",
					id = item.call_id,
					name = item.name,
					arguments = type(item.input) == "string" and { input = item.input } or nil,
					parse_error = type(item.input) ~= "string" and "custom tool input must be a string" or nil,
					custom = true,
				})
				P.stop = "tool_use"
			end
		elseif t == "response.completed" or t == "response.incomplete" then
			P.completed = true
			local r = d.response or {}
			if type(r.usage) == "table" and next(r.usage) ~= nil then
				P.usage = M.usage(r.usage)
			end
			if t == "response.incomplete" then
				-- max_output_tokens → a normal "length" stop (the agent fails the truncated tool
				-- calls); any other reason (content filter, …) is an error naming it (Codex)
				local reason = r.incomplete_details and r.incomplete_details.reason or "unknown"
				P.incomplete_reason = reason
				if reason == "max_output_tokens" then
					P.stop = "length"
				else
					P.error = "Incomplete response returned, reason: " .. tostring(reason)
					P.error_code = "incomplete"
					P.error_obj = { code = "incomplete", reason = reason }
				end
			end
			return true
		elseif t == "response.failed" then
			local r = d.response or {}
			local code = r.error and r.error.code
			P.error = (r.error and r.error.message)
				or (code and ("response failed: " .. tostring(code)))
				or "response failed"
			P.error_code = code
			P.error_obj = r.error
			return true
		elseif t == "error" then
			P.error = d.message or (d.error and d.error.message) or ev.data
			P.error_code = d.code or (d.error and d.error.code)
			P.error_obj = d.error or d
			return true
		end
		return false
	end

	function P.finish()
		if P.error then
			local e = M.classify(P.error, P.error_code, nil, P.error_obj)
			if on_error then
				e = on_error(e, P.error) or e
			end
			error(e)
		end
		if not P.completed then
			-- Codex: a stream that ends without response.completed was cut off; retry it
			error({ message = "stream ended before response.completed", kind = "stream_closed" })
		end
		local has_tool = false
		for _, b in ipairs(P.content) do
			if b.type == "tool_call" then
				has_tool = true
			end
		end
		return {
			role = "assistant",
			content = P.content,
			usage = P.usage or {},
			-- an incomplete response stays "length" even with tool calls: they never run (SPEC §3.6)
			stop_reason = (P.stop ~= "length" and has_tool) and "tool_use" or P.stop,
		}
	end

	return P
end

-- binds the plugin definition's `M` to this very table: the functions are copied into it and the
-- upvalue every function above closes over becomes it, so replacing `def.M.fn` after apply
-- reaches wire's own internal calls, as before the split (SPEC §3.5: built-in internals stay
-- overridable)
return function(target)
	for k, v in pairs(M) do
		target[k] = v
	end
	M = target
	return M
end
