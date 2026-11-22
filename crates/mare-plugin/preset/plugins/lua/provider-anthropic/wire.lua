-- provider-anthropic.wire: the Anthropic Messages wire format — history and tool conversion,
-- the SSE parser, stop reasons, error kinds and the overflow / image-limit wording; part of the
-- `provider-anthropic` plugin (plugins/provider-anthropic.lua), bound to the definition's `M`
-- at the start of its apply (SPEC §3.5: built-in internals stay overridable).

-- Anthropic's wording for too many / too large images in one request (Messages API limits)
local function IMAGE_LIMIT(msg)
	local m = string.lower(tostring(msg or ""))
	return m:find("too many images", 1, true) ~= nil
		or m:find("image exceeds", 1, true) ~= nil
		or m:find("image dimensions exceed", 1, true) ~= nil
		or m:find("many-image requests", 1, true) ~= nil
		or (m:find("maximum of", 1, true) ~= nil and m:find("images", 1, true) ~= nil)
end

local function OVERFLOW(msg)
	local m = string.lower(tostring(msg or ""))
	return m:find("prompt is too long", 1, true) ~= nil
		or m:find("context_length_exceeded", 1, true) ~= nil
		or m:find("maximum context length", 1, true) ~= nil
		or m:find("context window", 1, true) ~= nil
		or m:find("exceeds the maximum number of tokens", 1, true) ~= nil
		or m:find("input token count", 1, true) ~= nil
end

local VERSION = "2023-06-01"

local M = {}

local function clean_id(id)
	return (string.gsub(id or "", "[^%w_%-]", "_"))
end

local ERROR_TOOL_IMAGE_PLACEHOLDER = "(image attached after the tool results)"

--- Replace contiguous image runs with a single placeholder (pi `transform-messages.ts`, MIT).
local function replace_images_with_placeholder(content, placeholder)
	local result = {}
	local prev_was_placeholder = false
	for _, b in ipairs(content or {}) do
		if b.type == "image" then
			if not prev_was_placeholder then
				result[#result + 1] = { type = "text", text = placeholder }
			end
			prev_was_placeholder = true
		else
			result[#result + 1] = b
			prev_was_placeholder = (b.type == "text" and b.text == placeholder)
		end
	end
	return result
end

--- Split images out of an error tool result (pi `transform-messages.ts:14-40`, MIT).
local function split_error_tool_result_images(msg, tool_call_id)
	if not msg.is_error then
		return nil
	end
	local images = {}
	for _, b in ipairs(msg.content or {}) do
		if b.type == "image" then
			images[#images + 1] = b
		end
	end
	if #images == 0 then
		return nil
	end
	local id = tool_call_id or msg.tool_call_id or ""
	local caption = msg.tool_name and ("Images from the error result of tool call %s (%s):"):format(id, msg.tool_name)
		or ("Images from the error result of tool call %s:"):format(id)
	return {
		content = replace_images_with_placeholder(msg.content, ERROR_TOOL_IMAGE_PLACEHOLDER),
		caption = caption,
		images = images,
	}
end

--- convert_messages(messages, no_cache, opts?) — opts.provider: the request's provider (thinking
--- and server blocks are replayed only to the provider that produced them; "anthropic" when
--- omitted); opts.replay_unsigned: thinking without a signature (opencode Go's gateway returns it
--- so) goes back as it came, but only within the current tool loop — the assistant messages after
--- the last user message (Anthropic keeps thinking only for the turn's tool use; an earlier
--- turn's is dropped, like CLIProxyAPI's `is-compat` keeps empty-signature blocks)
function M.convert_messages(messages, no_cache, opts)
	opts = opts or {}
	local provider = opts.provider or "anthropic"
	local turn_start = 0
	if opts.replay_unsigned then
		for i, m in ipairs(messages) do
			if m.role == "user" then
				turn_start = i
			end
		end
	end
	local unreferenced
	if type(opts.deferred_tools) == "table" then
		unreferenced = {}
		for k, v in pairs(opts.deferred_tools) do
			if v then
				unreferenced[k] = true
			end
		end
	end
	local out = {}
	local function push(role, blocks)
		if #blocks == 0 then
			return
		end
		local last = out[#out]
		-- merge consecutive same-role messages (e.g. several tool results)
		if last and last.role == role then
			for _, b in ipairs(blocks) do
				table.insert(last.content, b)
			end
		else
			out[#out + 1] = { role = role, content = blocks }
		end
	end
	local pending_displaced = {}
	local function flush_displaced()
		if #pending_displaced > 0 then
			push("user", pending_displaced)
			pending_displaced = {}
		end
	end
	local function has_more_tool_results(idx)
		for j = idx + 1, #messages do
			local r = messages[j].role
			if r == "tool_result" then
				return true
			elseif r == "assistant" then
				return false
			end
		end
		return false
	end
	for i, m in ipairs(messages) do
		if m.role == "user" then
			local blocks = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" and b.text ~= "" then
					blocks[#blocks + 1] = { type = "text", text = b.text }
				elseif b.type == "mention" then
					local label = b.name and ("@" .. b.path .. " (" .. b.name .. ")") or ("@" .. b.path)
					blocks[#blocks + 1] = { type = "text", text = label }
				elseif b.type == "image" then
					blocks[#blocks + 1] = {
						type = "image",
						source = { type = "base64", media_type = b.mime or "image/png", data = b.data },
					}
				end
			end
			if has_more_tool_results(i) then
				-- Textified tool result inside a tool_result group: defer alongside displaced
				-- error images so every tool_result block precedes non-tool_result blocks.
				for _, b in ipairs(blocks) do
					pending_displaced[#pending_displaced + 1] = b
				end
			else
				flush_displaced()
				push("user", blocks)
			end
		elseif m.role == "assistant" then
			flush_displaced()
			local same = m.provider == nil or m.provider == provider
			local unsigned_ok = same and opts.replay_unsigned and i > turn_start
			local blocks = {}
			for _, b in ipairs(m.content) do
				if b.type == "thinking" then
					if same and b.redacted then
						blocks[#blocks + 1] = { type = "redacted_thinking", data = b.signature }
					elseif same and b.signature and b.signature ~= "" then
						blocks[#blocks + 1] = { type = "thinking", thinking = b.text or "", signature = b.signature }
					elseif unsigned_ok and b.text and b.text ~= "" then
						blocks[#blocks + 1] = { type = "thinking", thinking = b.text, signature = "" }
					end
				elseif b.type == "text" and b.text ~= "" then
					blocks[#blocks + 1] = { type = "text", text = b.text }
				elseif b.type == "tool_call" then
					local input = b.arguments
					if type(input) ~= "table" or next(input) == nil then
						input = setmetatable({}, nil)
					end
					blocks[#blocks + 1] = { type = "tool_use", id = clean_id(b.id), name = b.name, input = input }
				elseif b.type == "provider_raw" and same and b.provider == "anthropic" then
					-- server-side tool blocks (server_tool_use, web_search_tool_result, …) go back
					-- verbatim, e.g. when continuing a `pause_turn` (jcode provider-anthropic:238-243)
					blocks[#blocks + 1] = b.raw
				end
			end
			push("assistant", blocks)
		elseif m.role == "tool_result" then
			local tool_use_id = clean_id(m.tool_call_id)
			local split = split_error_tool_result_images(m, tool_use_id)
			local parts, has_image = {}, false
			for _, b in ipairs(split and split.content or m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				elseif b.type == "image" then
					has_image = true
				end
			end
			local text = table.concat(parts, "\n")
			if not text:match("%S") then
				text = has_image and "(see attached image)" or "(no tool output)"
			end
			local refs = {}
			local loaded = not m.is_error
				and unreferenced
				and type(m.details) == "table"
				and type(m.details.loaded_tools) == "table"
				and m.details.loaded_tools
			if loaded then
				for _, name in ipairs(loaded) do
					if unreferenced[name] then
						unreferenced[name] = nil
						refs[#refs + 1] = { type = "tool_reference", tool_name = name }
					end
				end
			end
			if #refs > 0 then
				push("user", {
					{
						type = "tool_result",
						tool_use_id = tool_use_id,
						content = mare.json.array(refs),
						is_error = false,
					},
				})
				if text ~= "" then
					pending_displaced[#pending_displaced + 1] = { type = "text", text = text }
				end
			else
				local content_val = text
				if not split then
					local content_blocks, has_image, has_text = {}, false, false
					for _, b in ipairs(m.content) do
						if b.type == "text" and b.text ~= "" then
							has_text = true
							content_blocks[#content_blocks + 1] = { type = "text", text = b.text }
						elseif b.type == "image" then
							has_image = true
							content_blocks[#content_blocks + 1] = {
								type = "image",
								source = { type = "base64", media_type = b.mime or "image/png", data = b.data },
							}
						end
					end
					if has_image then
						if not has_text then
							table.insert(content_blocks, 1, { type = "text", text = "(see attached image)" })
						end
						content_val = mare.json.array(content_blocks)
					end
				end
				push("user", {
					{
						type = "tool_result",
						tool_use_id = tool_use_id,
						content = content_val,
						is_error = m.is_error or false,
					},
				})
				if split then
					pending_displaced[#pending_displaced + 1] = { type = "text", text = split.caption }
					for _, img in ipairs(split.images) do
						pending_displaced[#pending_displaced + 1] = {
							type = "image",
							source = { type = "base64", media_type = img.mime or "image/png", data = img.data },
						}
					end
				end
			end
		end
	end
	flush_displaced()
	-- prompt caching: breakpoint on the last block of the last user message
	for i = #out, 1, -1 do
		if no_cache then
			break
		end
		if out[i].role == "user" then
			local blocks = out[i].content
			local cc = opts.cache_control
			blocks[#blocks].cache_control = cc and { type = cc.type, ttl = cc.ttl } or { type = "ephemeral" }
			break
		end
	end
	return out
end

function M.convert_tools(tools, dialect)
	local out = {}
	local sanitize = dialect and require("mare_lib.schema_sanitize").sanitize or nil
	for _, t in ipairs(tools or {}) do
		local params = sanitize and sanitize(t.parameters, dialect) or t.parameters
		local entry = { name = t.name, description = t.description, input_schema = params }
		if t.defer_loading then
			entry.defer_loading = true
		end
		out[#out + 1] = entry
	end
	return out
end

-- stop reasons (Kimi `anthropic.ts:62-91`, MIT): `pause_turn` → the turn continues as-is;
-- `refusal` → filtered, not retried; anything unknown is "other" (never drop the whole reply)
local STOPS = {
	end_turn = "stop",
	stop_sequence = "stop",
	tool_use = "tool_use",
	max_tokens = "length",
	model_context_window_exceeded = "length",
	pause_turn = "paused",
	refusal = "filtered",
	sensitive = "filtered",
}

local function malformed(what)
	-- typed stream: a malformed event is a protocol error, not retried (dsh sse.ts:14-17)
	error({ message = "Anthropic: malformed stream: " .. what, kind = "malformed_response" })
end

-- Anthropic error types → the shared kinds (HTTP errors and mid-stream `error` events alike)
local ERROR_KINDS = {
	overloaded_error = "overloaded",
	rate_limit_error = "rate_limit",
	api_error = "server",
	authentication_error = "auth",
	permission_error = "auth",
	invalid_request_error = "invalid",
}

--- new_parser(sink, on_error?, opts?) — `on_error(api_err)` turns a mid-stream `error` event into the
--- error raised (the provider passes llm:stream_error, the same mapping as HTTP errors).
function M.new_parser(sink, on_error, opts)
	local stream = require("mare_lib")
	local P = {
		blocks = {},
		usage = { input = 0, output = 0, cache_read = 0, cache_write = 0 },
		usage_seq = 0,
		stop = nil,
		error = nil,
		done = false,
	}

	-- Cache-write usage. Every usage field an event carries is the cumulative value so far
	-- (Anthropic streaming docs: message_delta counts are cumulative); an absent field keeps
	-- its value. The total (`cache_creation_input_tokens`) and the 5m/1h breakdown
	-- (`cache_creation`) are tracked separately with the event that last set them:
	--   total and both buckets: equal sum -> exact; otherwise the parts disagree -> cost unknown;
	--   total and one bucket from the same event -> the other is the remainder (exact); from
	--   different events nobody can tell whether the total is still current -> cost unknown;
	--   total only -> all 5m (no breakdown reported); buckets only -> their sum.
	-- An unknown cost keeps the larger token count, so tokens are never under-reported.
	local function resolve_cache_write()
		local total, b5, b1 = P.cw_total, P.cw_5m, P.cw_1h
		local cw, long, unknown
		if total and b5 and b1 then
			local sum = b5.value + b1.value
			cw, long, unknown = math.max(total.value, sum), b1.value, sum ~= total.value
		elseif total and (b5 or b1) then
			local bucket = b5 or b1
			local exact = bucket.seq == total.seq and bucket.value <= total.value
			cw, unknown = math.max(total.value, bucket.value), not exact
			if b1 then
				long = b1.value
			elseif exact then
				long = total.value - b5.value
			end
		elseif total then
			cw = total.value
		elseif b5 or b1 then
			cw, long = (b5 and b5.value or 0) + (b1 and b1.value or 0), b1 and b1.value or nil
		else
			cw = 0
		end
		P.usage.cache_write, P.usage.cache_write_1h = cw, long
		P.usage.cost_unknown = unknown or nil
	end
	local function apply_cache_write(u)
		P.usage_seq = P.usage_seq + 1
		local seq = P.usage_seq
		if type(u.cache_creation_input_tokens) == "number" then
			P.cw_total = { value = u.cache_creation_input_tokens, seq = seq }
		end
		local cc = type(u.cache_creation) == "table" and u.cache_creation or nil
		if cc and type(cc.ephemeral_5m_input_tokens) == "number" then
			P.cw_5m = { value = cc.ephemeral_5m_input_tokens, seq = seq }
		end
		if cc and type(cc.ephemeral_1h_input_tokens) == "number" then
			P.cw_1h = { value = cc.ephemeral_1h_input_tokens, seq = seq }
		end
		resolve_cache_write()
	end

	function P.feed(ev)
		local d = mare.json.decode(ev.data)
		if type(d) ~= "table" then
			malformed("unparseable event data")
		end
		local t = d.type or ev.event
		if t == "message_start" then
			local u = d.message and d.message.usage or {}
			P.usage.input = u.input_tokens or 0
			P.usage.cache_read = u.cache_read_input_tokens or 0
			P.cw_total, P.cw_5m, P.cw_1h = nil, nil, nil
			apply_cache_write(u)
			P.usage.output = u.output_tokens or 0
		elseif t == "content_block_start" then
			local cb = d.content_block
			if type(cb) ~= "table" or type(cb.type) ~= "string" or cb.type == "" then
				malformed("content_block_start without content_block.type")
			end
			local b
			if cb.type == "text" then
				b = { type = "text", text = cb.text or "" }
			elseif cb.type == "thinking" then
				b = { type = "thinking", text = cb.thinking or "", signature = cb.signature or "" }
			elseif cb.type == "redacted_thinking" then
				b = { type = "thinking", text = "", redacted = true, signature = cb.data }
			elseif cb.type == "tool_use" then
				-- blocks are typed here: a tool call without id or name is a protocol error
				-- (dsh translate.ts:57-60,123-134), never guessed
				if type(cb.id) ~= "string" or cb.id == "" or type(cb.name) ~= "string" or cb.name == "" then
					malformed("tool_use block without id or name")
				end
				-- The pinned Anthropic Python SDK copies the initial content block and only
				-- overwrites its input when the accumulated JSON buffer is nonempty. This
				-- reference supports Anthropic behavior only.
				-- https://github.com/anthropics/anthropic-sdk-python/blob/5139cf2e7d07aa618a6c30b7e0c712f10ccb5ad9/src/anthropic/lib/streaming/_messages.py#L451-L475
				local original = mare.json.decode_lossless(ev.data).content_block.input
				b = { type = "tool_call", id = cb.id, name = cb.name, json = "", initial_input = original }
				sink({ type = "tool_call_start", tool_call_id = cb.id, name = cb.name })
			elseif cb.type then
				-- server-side tool blocks: kept raw for replay
				b = { type = "provider_raw", provider = "anthropic", raw = cb, json = "" }
			end
			P.blocks[(d.index or 0) + 1] = b and stream.stream_record(b, { "text", "signature", "json" })
		elseif t == "content_block_delta" then
			local b = P.blocks[(d.index or 0) + 1]
			local delta = d.delta or {}
			if not b then
				malformed("delta before its content_block_start")
			end
			if delta.type == "text_delta" then
				stream.stream_append(b, "text", delta.text)
				sink({ type = "text_delta", delta = delta.text })
			elseif delta.type == "thinking_delta" then
				stream.stream_append(b, "text", delta.thinking)
				sink({ type = "thinking_delta", delta = delta.thinking })
			elseif delta.type == "signature_delta" then
				stream.stream_append(b, "signature", delta.signature, true)
			elseif delta.type == "input_json_delta" then
				b.input_delta = true
				stream.stream_append(b, "json", delta.partial_json, true)
				if b.type == "tool_call" then
					sink({ type = "tool_call_delta", tool_call_id = b.id, delta = delta.partial_json })
				end
			end
		elseif t == "content_block_stop" then
			local b = P.blocks[(d.index or 0) + 1]
			if b and b.type == "tool_call" then
				local args, perr
				if b.json ~= "" then
					args, perr = require("mare_lib").parse_args(b.json)
				else
					args = b.initial_input
					if type(args) ~= "table" then
						perr = "arguments are not a JSON object"
					end
				end
				b.arguments, b.parse_error = args, perr
				b.raw_arguments = perr and b.input_delta and b.json or nil
				b.json, b.initial_input, b.input_delta = nil, nil, nil
			elseif b and b.type == "provider_raw" then
				if b.json ~= "" then
					b.raw.input = mare.json.decode(b.json) or b.raw.input
				end
				b.json = nil
			end
		elseif t == "message_delta" then
			local sr = d.delta and d.delta.stop_reason
			if sr then
				P.stop = STOPS[sr] or "other"
				P.raw_stop = sr
			end
			local sd = d.delta and d.delta.stop_details
			if type(sd) == "table" and type(sd.explanation) == "string" and sd.explanation ~= "" then
				P.stop_explanation = sd.explanation
			end
			-- each field only when present: proxies omit input / cache counts here, and the
			-- values from message_start stand (pi anthropic-messages.ts:1096-1125, MIT)
			local u = type(d.usage) == "table" and d.usage or {}
			local function num(v)
				return type(v) == "number" and v or nil
			end
			local iter_input, iter_cache_read, iter_cache_write
			if type(u.iterations) == "table" and #u.iterations > 0 then
				local sum_in, sum_cr, sum_cw = 0, 0, 0
				local has_in, has_cr, has_cw = false, false, false
				for _, it in ipairs(u.iterations) do
					if type(it) == "table" then
						if num(it.input_tokens) then
							sum_in = sum_in + it.input_tokens
							has_in = true
						end
						if num(it.cache_read_input_tokens) then
							sum_cr = sum_cr + it.cache_read_input_tokens
							has_cr = true
						end
						if num(it.cache_creation_input_tokens) then
							sum_cw = sum_cw + it.cache_creation_input_tokens
							has_cw = true
						end
					end
				end
				if has_in then
					iter_input = sum_in
				end
				if has_cr then
					iter_cache_read = sum_cr
				end
				if has_cw then
					iter_cache_write = sum_cw
				end
			end
			P.usage.input = num(u.input_tokens) or iter_input or P.usage.input
			P.usage.output = num(u.output_tokens) or P.usage.output
			P.usage.cache_read = num(u.cache_read_input_tokens) or iter_cache_read or P.usage.cache_read
			if iter_cache_write and u.cache_creation_input_tokens == nil and type(u.cache_creation) ~= "table" then
				apply_cache_write({ cache_creation_input_tokens = iter_cache_write })
			else
				apply_cache_write(u)
			end
			local details = type(u.output_tokens_details) == "table" and u.output_tokens_details or {}
			P.usage.reasoning = num(details.thinking_tokens) or P.usage.reasoning
			if opts and opts.is_openrouter then
				local reported = stream.openrouter_cost(u)
				if reported ~= nil then
					P.usage.cost = reported
				end
			end
		elseif t == "message_stop" then
			P.done = true -- Anthropic's end signal
			return true
		elseif t == "error" then
			P.error = type(d.error) == "table" and d.error or { message = ev.data }
			return true
		end
		return false
	end

	function P.finish()
		if P.error then
			if on_error then
				error(on_error(P.error))
			end
			local et = P.error.type
			error({
				message = "Anthropic: " .. tostring(P.error.message or mare.json.encode(P.error)),
				kind = ERROR_KINDS[et],
				type = et,
			})
		end
		if not P.done then
			-- no message_stop: the stream was cut, a half answer is never a success (Codex
			-- protocol/src/error.rs:376, pi utils/retry.ts) — retryable
			error({ message = "Anthropic: stream closed before message_stop", kind = "stream_closed" })
		end
		local keys = {}
		for k in pairs(P.blocks) do
			keys[#keys + 1] = k
		end
		table.sort(keys)
		local content = {}
		for _, k in ipairs(keys) do
			content[#content + 1] = stream.stream_materialize(P.blocks[k])
		end
		local msg = { role = "assistant", content = content, usage = P.usage, stop_reason = P.stop or "stop" }
		if P.stop == "filtered" then
			-- show the refusal (pi anthropic-messages.ts:1946-1949); there may be no text at all
			msg.error = P.stop_explanation or ("the model declined to answer (%s)"):format(P.raw_stop or "refusal")
			msg.raw_stop_reason = P.raw_stop
		elseif P.stop == "other" then
			msg.raw_stop_reason = P.raw_stop
		end
		return msg
	end

	return P
end

M.VERSION = VERSION
M.OVERFLOW = OVERFLOW
M.IMAGE_LIMIT = IMAGE_LIMIT
M.ERROR_KINDS = ERROR_KINDS

-- binds the plugin definition's `M` to this very table (as provider-openai.wire does): the
-- functions are copied into it and the upvalue every function above closes over becomes it, so
-- replacing `def.M.fn` after apply reaches the wire's own internal calls
return function(target)
	for k, v in pairs(M) do
		target[k] = v
	end
	M = target
	return M
end
