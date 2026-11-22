-- provider-openai-compat: Chat Completions for DeepSeek, Kimi (Moonshot), OpenRouter, local
-- servers. One provider per endpoint, so model refs read `deepseek/deepseek-chat`.
--
--   [plugins.provider-openai-compat.endpoints.myserver]
--   base_url = "http://localhost:8080/v1"
--   api_key_env = "MY_KEY"             # optional; auth.json key "<endpoint>" also works
--   effort_param = "reasoning_effort"  # or "openrouter" / omit
--   models = [{ id = "qwen3", context_window = 131072, reasoning = true }]
-- Ref: pi-ai openai-completions.ts

-- too many / too large images in one request (Chat Completions servers: OpenRouter passes the
-- upstream wording through, Kimi / local servers use OpenAI's)
local function IMAGE_LIMIT(msg, code)
	local m = string.lower(tostring(msg or ""))
	return code == "image_too_large"
		or m:find("too many images", 1, true) ~= nil
		or m:find("image too large", 1, true) ~= nil
		or m:find("image is too large", 1, true) ~= nil
		or m:find("image exceeds", 1, true) ~= nil
		or m:find("number of images", 1, true) ~= nil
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

local COMPAT_CODES = {
	insufficient_quota = "quota",
	exceeded_current_quota_error = "quota",
	rate_limit_exceeded = "rate_limit",
	server_is_overloaded = "overloaded",
	slow_down = "overloaded",
}

local function cerebras_overflow_map(raw)
	local st = raw.status
	local body_str = tostring(raw.body or raw.raw_message or "")
	local m = string.lower(tostring(raw.raw_message or ""))
	if (st == 400 or st == 413) and body_str:match("^%s*$") then
		return { kind = "context_overflow", retryable = false }
	end
	if m:match("^4[01][03]%s*status code%s*%(no body%)") or m:match("^4[01][03]%s*%(no body%)") then
		return { kind = "context_overflow", retryable = false }
	end
end

local function ephemeral_cache_control(marker)
	if type(marker) == "table" then
		return { type = marker.type or "ephemeral", ttl = marker.ttl }
	end
	return { type = "ephemeral" }
end

local function add_cache_control_to_text_content(msg, marker)
	local content = msg.content
	if type(content) == "string" then
		if content == "" then
			return false
		end
		msg.content = { { type = "text", text = content, cache_control = ephemeral_cache_control(marker) } }
		return true
	end
	if type(content) ~= "table" then
		return false
	end
	for i = #content, 1, -1 do
		local part = content[i]
		if type(part) == "table" and part.type == "text" then
			part.cache_control = ephemeral_cache_control(marker)
			return true
		end
	end
	return false
end

--- Anthropic-style prompt-cache breakpoints on Chat Completions (pi `openai-completions.ts:1080-1182`):
--- system prompt, last tool definition, and last conversation message with non-empty text.
local function apply_anthropic_cache_control(messages, tools, marker)
	for _, msg in ipairs(messages or {}) do
		if msg.role == "system" or msg.role == "developer" then
			add_cache_control_to_text_content(msg, marker)
			break
		end
	end
	if type(tools) == "table" and #tools > 0 then
		tools[#tools].cache_control = ephemeral_cache_control(marker)
	end
	for i = #(messages or {}), 1, -1 do
		local msg = messages[i]
		if msg.role == "user" or msg.role == "assistant" or msg.role == "tool" then
			if add_cache_control_to_text_content(msg, marker) then
				break
			end
		end
	end
end

local function is_openai_host(url)
	if type(url) ~= "string" or url == "" then
		return false
	end
	local ok, normalized = pcall(mare.http.build_url, url)
	if not ok or type(normalized) ~= "string" then
		return false
	end
	local authority = normalized:match("^https?://([^/?#]+)")
	if not authority then
		return false
	end
	authority = authority:match("([^@]+)$") or authority
	local host = authority:match("^([^:]+):?%d*$")
	return host == "api.openai.com"
end

--- Clamp prompt_cache_key to 64 characters (pi `openai-prompt-cache.ts:1-8`).
local function clamp_prompt_cache_key(key)
	if type(key) ~= "string" or key == "" then
		return nil
	end
	local len = utf8.len(key)
	if not len then
		return #key <= 64 and key or key:sub(1, 64)
	end
	if len <= 64 then
		return key
	end
	local end_byte = utf8.offset(key, 65)
	return end_byte and key:sub(1, end_byte - 1) or key
end

local M = {}

--- The reasoning_details entries kept and sent back (OpenRouter reasoning-details format; opencode
--- openai-chat.ts / openai-chat.test.ts:1547): the fields kept for each recognised type, plus
--- `id` / `format` / `index`. One table for parsing, the thinking block and the replay, so no
--- field is dropped on the way. Unknown types are dropped:
--- echoing an undocumented payload is what breaks the follow-up request.
local DETAIL_FIELDS = {
	["reasoning.text"] = { "text", "signature" },
	["reasoning.summary"] = { "summary" },
	["reasoning.encrypted"] = { "data" },
}
local DETAIL_KEPT = { "id", "format", "index" }

--- A reasoning_details entry with exactly the fields its type keeps; nil for an unknown type.
local function copy_detail(d)
	local fields = type(d) == "table" and DETAIL_FIELDS[d.type]
	if not fields then
		return nil
	end
	local out = { type = d.type }
	for _, k in ipairs(fields) do
		out[k] = d[k]
	end
	for _, k in ipairs(DETAIL_KEPT) do
		out[k] = d[k]
	end
	return out
end

--- opencode/packages/ai/src/protocols/openai-chat.ts:1042-1104: only consecutive compatible text
--- or summary entries merge; encrypted entries are opaque and are always kept individually.
--- A kept field (`text`, `summary`, `signature`, `data`) that is not a string is skipped, as opencode
--- decodes the entry against its schema before merging (openai-chat.ts:152): what was already
--- received stays, and the response goes on.
local function append_detail(details, raw)
	local d = { type = raw.type }
	for _, k in ipairs(DETAIL_FIELDS[raw.type]) do
		if type(raw[k]) == "string" then
			d[k] = raw[k]
		end
	end
	for _, k in ipairs(DETAIL_KEPT) do
		d[k] = raw[k]
	end
	local previous = details[#details]
	local merge = previous and previous.type == d.type and (d.type == "reasoning.text" or d.type == "reasoning.summary")
	if merge then
		for _, k in ipairs(DETAIL_KEPT) do
			if previous[k] ~= nil and d[k] ~= nil and previous[k] ~= d[k] then
				merge = false
				break
			end
		end
		local old_sig, new_sig = previous.signature, d.signature
		if old_sig and old_sig ~= "" and new_sig and new_sig ~= "" and old_sig ~= new_sig then
			merge = false
		end
	end
	if not merge then
		details[#details + 1] = copy_detail(d)
		return
	end
	local text = d.type == "reasoning.text" and "text" or "summary"
	previous[text] = (previous[text] or "") .. (d[text] or "")
	for _, k in ipairs({ "id", "index" }) do
		if d[k] ~= nil then
			previous[k] = d[k]
		end
	end
	-- The first non-empty signature and format win, including when they arrive after the text.
	for _, k in ipairs({ "signature", "format" }) do
		if previous[k] == nil or previous[k] == "" then
			previous[k] = d[k] or previous[k]
		end
	end
end

--- One entry of GET /models, keeping what the endpoint says about the model (SPEC §3.3.2): the
--- context window, output limit, input modalities, reasoning and price (OpenRouter's
--- `architecture.input_modalities`, `supported_parameters`, `top_provider`, per-token `pricing`);
--- anything missing is filled from models.dev, then conservative defaults, by the llm plugin.
function M.listed_model(m)
	local arch = type(m.architecture) == "table" and m.architecture or {}
	local top = type(m.top_provider) == "table" and m.top_provider or {}
	local out = {
		id = m.id,
		name = type(m.name) == "string" and m.name or nil,
		context_window = tonumber(m.context_length or m.context_window or top.context_length),
		max_output = tonumber(m.max_output_tokens or m.max_completion_tokens or top.max_completion_tokens),
	}
	local mods = arch.input_modalities or m.input_modalities
	if type(mods) == "table" then
		local inp = {}
		for _, x in ipairs(mods) do
			if x == "text" or x == "image" then
				inp[#inp + 1] = x
			end
		end
		out.input = #inp > 0 and inp or nil
	end
	if type(m.supported_parameters) == "table" then
		out.reasoning = false
		for _, p in ipairs(m.supported_parameters) do
			if p == "reasoning" or p == "reasoning_effort" or p == "include_reasoning" then
				out.reasoning = true
			end
		end
	end
	local pr = type(m.pricing) == "table" and m.pricing or nil
	if pr and tonumber(pr.prompt) and tonumber(pr.completion) then
		-- per token → per million tokens
		out.cost = {
			input = tonumber(pr.prompt) * 1e6,
			output = tonumber(pr.completion) * 1e6,
			cache_read = tonumber(pr.input_cache_read) and tonumber(pr.input_cache_read) * 1e6 or nil,
			cache_write = tonumber(pr.input_cache_write) and tonumber(pr.input_cache_write) * 1e6 or nil,
		}
	end
	return out
end

local function is_deepseek_target(endpoint, url, model_id)
	return (type(endpoint) == "string" and endpoint:lower():find("deepseek", 1, true) ~= nil)
		or (type(url) == "string" and url:lower():find("deepseek", 1, true) ~= nil)
		or (type(model_id) == "string" and model_id:lower():find("deepseek", 1, true) ~= nil)
end

function M.convert_messages(system, messages, endpoint, opts)
	opts = opts or {}
	local is_deepseek = is_deepseek_target(endpoint, opts.url, opts.model_id)
	local after_tool = false
	local out = {}
	if system and system ~= "" then
		out[#out + 1] = { role = "system", content = system }
	end
	local pending_tool_images = {}
	local function flush_tool_images()
		if #pending_tool_images == 0 then
			return
		end
		local parts = { { type = "text", text = "Attached image(s) from tool result:" } }
		for _, img in ipairs(pending_tool_images) do
			parts[#parts + 1] = img
		end
		out[#out + 1] = { role = "user", content = mare.json.array(parts) }
		pending_tool_images = {}
	end
	for _, m in ipairs(messages) do
		if m.role == "user" then
			flush_tool_images()
			after_tool = false
			local parts, has_image = {}, false
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = { type = "text", text = b.text }
				elseif b.type == "mention" then
					local label = b.name and ("@" .. b.path .. " (" .. b.name .. ")") or ("@" .. b.path)
					parts[#parts + 1] = { type = "text", text = label }
				elseif b.type == "image" then
					has_image = true
					parts[#parts + 1] = {
						type = "image_url",
						image_url = { url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data) },
					}
				end
			end
			if has_image then
				out[#out + 1] = { role = "user", content = parts }
			else
				local texts = {}
				for _, p in ipairs(parts) do
					texts[#texts + 1] = p.text
				end
				out[#out + 1] = { role = "user", content = table.concat(texts, "\n") }
			end
		elseif m.role == "assistant" then
			flush_tool_images()
			local same = m.provider == endpoint
			local texts, calls, reasoning, thinking, thought_signature = {}, {}, {}, nil, nil
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					texts[#texts + 1] = b.text
				elseif b.type == "thinking" then
					reasoning[#reasoning + 1] = b.text
					thinking = thinking or b
				elseif b.type == "tool_call" then
					local call = {
						id = b.id,
						type = "function",
						["function"] = {
							name = b.name,
							arguments = b.raw_arguments or mare.json.encode(b.arguments or {}),
						},
					}
					-- a call's thought signature goes back where it came (Gemini needs it)
					if same and type(b.signature) == "string" and b.signature ~= "" then
						if b.signature_field == "thought_signature" then
							call.thought_signature = b.signature
						else
							call.extra_content = { google = { thought_signature = b.signature } }
						end
					end
					calls[#calls + 1] = call
				elseif b.type == "provider_raw" and same and b.provider == "openai-chat" and type(b.raw) == "table" then
					thought_signature = b.raw.thought_signature
				end
			end
			local msg = { role = "assistant", content = table.concat(texts) }
			if type(thought_signature) == "string" and thought_signature ~= "" then
				msg.thought_signature = thought_signature
			end
			if #calls > 0 then
				msg.tool_calls = calls
			end
			-- DeepSeek-style thinking with tools needs the reasoning passed back (same endpoint, or
			-- a single-space placeholder when missing/cross-provider so relays don't strip it)
			if #reasoning > 0 and same then
				local rc = table.concat(reasoning)
				local field = thinking and thinking.reasoning_field or "reasoning_content"
				if rc ~= "" and field ~= "reasoning_details" then
					msg[field == "reasoning" and "reasoning" or "reasoning_content"] = rc
				end
				-- the reasoning_details a gateway sent go back as received: every entry, in order
				local details = thinking and thinking.reasoning_details
				if type(details) == "table" and #details > 0 then
					local out = {}
					for _, d in ipairs(details) do
						out[#out + 1] = copy_detail(d)
					end
					msg.reasoning_details = out
				end
			end
			if is_deepseek and msg.reasoning_content == nil and (#calls > 0 or after_tool or opts.has_tools) then
				msg.reasoning_content = " "
			end
			out[#out + 1] = msg
		elseif m.role == "tool_result" then
			after_tool = true
			local parts, has_images = {}, false
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				elseif b.type == "image" then
					has_images = true
					pending_tool_images[#pending_tool_images + 1] = {
						type = "image_url",
						image_url = { url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data) },
					}
				end
			end
			local text_result = table.concat(parts, "\n")
			local has_text = text_result:match("%S") ~= nil
			local content = has_text and text_result or (has_images and "(see attached image)" or "(no tool output)")
			out[#out + 1] = { role = "tool", tool_call_id = m.tool_call_id, content = content }
		end
	end
	flush_tool_images()
	return out
end

function M.convert_tools(tools, dialect)
	local out = {}
	local sanitize = dialect and require("mare_lib.schema_sanitize").sanitize or nil
	for _, t in ipairs(tools or {}) do
		local params = sanitize and sanitize(t.parameters, dialect) or t.parameters
		out[#out + 1] = {
			type = "function",
			["function"] = { name = t.name, description = t.description, parameters = params },
		}
	end
	return out
end

--- Usage of a Chat Completions chunk (pi openai-completions.ts:1519-1551 parseChunkUsage, MIT —
--- translated): cache reads from prompt_tokens_details.cached_tokens (OpenAI, OpenRouter),
--- prompt_cache_hit_tokens (DeepSeek), top-level cached_tokens (Kimi) or Anthropic-style
--- cache_read_input_tokens (DigitalOcean); cache writes from prompt_tokens_details.cache_write_tokens
--- (OpenRouter) or Anthropic-style cache_created_input_tokens / cache_creation_input_tokens
--- (DigitalOcean), never subtracted from the reads; input clamped at 0; completion_tokens already
--- includes the reasoning tokens.
function M.parse_usage(u, opts)
	if type(u) ~= "table" or next(u) == nil then
		return nil
	end
	local details = type(u.prompt_tokens_details) == "table" and u.prompt_tokens_details or {}
	local cached = tonumber(details.cached_tokens)
		or tonumber(u.prompt_cache_hit_tokens)
		or tonumber(u.cached_tokens)
		or tonumber(u.cache_read_input_tokens)
		or 0
	local written = tonumber(details.cache_write_tokens)
		or tonumber(u.cache_created_input_tokens)
		or tonumber(u.cache_creation_input_tokens)
		or 0
	local cdetails = type(u.completion_tokens_details) == "table" and u.completion_tokens_details or {}
	local out = {
		input = math.max(0, (tonumber(u.prompt_tokens) or 0) - cached - written),
		output = tonumber(u.completion_tokens) or 0,
		cache_read = cached,
		cache_write = written,
		reasoning = tonumber(cdetails.reasoning_tokens) or tonumber(u.reasoning_tokens),
	}
	if opts and opts.is_openrouter then
		local reported = require("mare_lib").openrouter_cost(u)
		if reported ~= nil then
			out.cost = reported
		end
	end
	return out
end

--- new_parser(sink, on_error?, opts?) — `on_error(api_err)` turns a mid-stream `{"error": …}` into the
--- error raised at the end (the provider passes llm:stream_error so code / type / status count).
function M.new_parser(sink, on_error, opts)
	local stream = require("mare_lib")
	local P = stream.stream_record(
		{ text = "", thinking = "", calls = {}, by_index = {}, by_id = {}, usage = nil, finish = nil },
		{ "text", "thinking" }
	)
	P.order = P.calls -- calls in arrival order
	local missing_id_seq = 0

	local function append_thinking_part(text)
		if type(text) == "string" and text ~= "" then
			stream.stream_append(P, "thinking", text)
			sink({ type = "thinking_delta", delta = text })
		end
	end

	local function emit_content_array(parts)
		for _, part in ipairs(parts) do
			if type(part) == "table" then
				if part.type == "thinking" then
					if type(part.thinking) == "table" then
						for _, tp in ipairs(part.thinking) do
							if type(tp) == "table" and tp.type == "text" then
								append_thinking_part(tp.text)
							end
						end
					else
						append_thinking_part(type(part.thinking) == "string" and part.thinking or part.text)
					end
				elseif part.type == "text" and type(part.text) == "string" and part.text ~= "" then
					stream.stream_append(P, "text", part.text)
					sink({ type = "text_delta", delta = part.text })
				end
			end
		end
	end

	--- The call a tool_calls delta continues (pi openai-completions.ts:488-509): by index, then
	--- by id; a delta with neither continues the last call unless it names a new one.
	local function call_for(tc, fn)
		local id = type(tc.id) == "string" and tc.id ~= "" and tc.id or nil
		local cur = tc.index ~= nil and P.by_index[tc.index] or nil
		if not cur and id then
			cur = P.by_id[id]
		end
		if not cur and tc.index == nil and not id then
			local last = P.calls[#P.calls]
			local names_new = type(fn.name) == "string" and fn.name ~= "" and last and last.name ~= ""
			if last and not names_new then
				cur = last
			end
		end
		if not cur then
			cur = stream.stream_record({ name = "", args = "" }, { "args" })
			P.calls[#P.calls + 1] = cur
		end
		if tc.index ~= nil and not P.by_index[tc.index] then
			P.by_index[tc.index] = cur
		end
		if id and not cur.id then
			cur.id = id
		end
		if cur.id then
			P.by_id[cur.id] = cur
		end
		return cur
	end

	function P.feed(ev)
		-- skip keep-alive `data:` lines and the [DONE] sentinel before parsing; anything else that
		-- doesn't parse is a malformed stream (dsh sse.ts:14-17), not silently dropped
		local data = ev.data or ""
		if data == "[DONE]" then
			return true
		end
		if not data:match("%S") then
			return false
		end
		local d = mare.json.decode(data)
		if type(d) ~= "table" then
			error({ message = "malformed stream event: " .. data:sub(1, 120), kind = "malformed_response" })
		end
		if type(d.id) == "string" and d.id ~= "" and not P.record_id then
			P.record_id = d.id
		end
		if d.error then
			P.error = type(d.error) == "table" and d.error or { message = tostring(d.error) }
			return true
		end
		local c = d.choices and d.choices[1]
		local raw_usage = (type(d.usage) == "table" and next(d.usage) ~= nil and d.usage)
			or (c and type(c.usage) == "table" and next(c.usage) ~= nil and c.usage)
			or nil
		if raw_usage then
			local parsed = M.parse_usage(raw_usage, opts)
			if parsed then
				P.usage = parsed
			end
		end
		if not c then
			return
		end
		local delta = c.delta or {}
		-- the field the reasoning text comes in is the one it goes back in (OpenRouter, Groq and
		-- Cerebras use `reasoning`, DeepSeek-style servers `reasoning_content`)
		local r, rfield = delta.reasoning_content, "reasoning_content"
		if type(r) ~= "string" or r == "" then
			r, rfield = delta.reasoning, "reasoning"
		end
		local has_r = type(r) == "string" and r ~= ""
		if has_r then
			P.reasoning_field = P.reasoning_field or rfield
			stream.stream_append(P, "thinking", r)
			sink({ type = "thinking_delta", delta = r })
		end
		-- OpenRouter-format `reasoning_details` (OpenRouter; Venice in front of Claude, Gemini, GPT):
		-- Keep entries in arrival order for message-wide replay.
		-- Stream it until a scalar arrives; a later scalar may repeat earlier displayed details,
		-- but only the scalar is retained for replay when one arrives.
		if type(delta.reasoning_details) == "table" then
			P.details = P.details or {}
			for _, d in ipairs(delta.reasoning_details) do
				local fields = type(d) == "table" and DETAIL_FIELDS[d.type]
				if fields then
					append_detail(P.details, d)
					local shown = d.text or d.summary
					if type(shown) == "string" and shown ~= "" and not P.reasoning_field then
						sink({ type = "thinking_delta", delta = shown })
					end
				end
			end
		end
		-- The signature can arrive in a final delta without content (Venice Gemini).
		if not P.thought_signature and type(delta.thought_signature) == "string" and delta.thought_signature ~= "" then
			P.thought_signature = delta.thought_signature
		end
		local gextra = type(delta.extra_content) == "table"
				and type(delta.extra_content.google) == "table"
				and delta.extra_content.google
			or nil
		if type(delta.content) == "string" and delta.content ~= "" then
			if gextra and gextra.thought == true then
				append_thinking_part(delta.content)
			else
				stream.stream_append(P, "text", delta.content)
				sink({ type = "text_delta", delta = delta.content })
			end
		elseif type(delta.content) == "table" then
			emit_content_array(delta.content)
		end
		-- real servers send arguments before the name, or no id at all (Kimi
		-- chat-completions-stream.ts, MIT): buffer arguments until the name is known, synthesize an
		-- id, take the name the first time only (never concatenate repeats)
		local lossless_calls = delta.tool_calls and mare.json.decode_lossless(data).choices[1].delta.tool_calls
		for index, tc in ipairs(delta.tool_calls or {}) do
			local fn = tc["function"] or {}
			local raw_fn = lossless_calls[index]["function"] or {}
			local cur = call_for(tc, fn)
			-- a Gemini thought signature on the call: Google's own `extra_content.google`, or
			-- directly on the call (Venice); it goes back where it came from
			if not cur.signature then
				local g = type(tc.extra_content) == "table"
					and type(tc.extra_content.google) == "table"
					and tc.extra_content.google
				if type(tc.thought_signature) == "string" and tc.thought_signature ~= "" then
					cur.signature, cur.signature_field = tc.thought_signature, "thought_signature"
				elseif g and type(g.thought_signature) == "string" and g.thought_signature ~= "" then
					cur.signature, cur.signature_field = g.thought_signature, "extra_content"
				end
			end
			if type(fn.name) == "string" and fn.name ~= "" and cur.name == "" then
				cur.name = fn.name
				if not cur.id then
					missing_id_seq = missing_id_seq + 1
					if P.record_id then
						-- Deterministic across replays of the same response, <= 40 chars (Chat Completions limit)
						local seed = ("%s:%s:%s"):format(
							P.record_id,
							tostring(cur.name or ""),
							tostring(tc.index or "")
						)
						cur.id, missing_id_seq = stream.next_hashed_call_id(P.by_id, seed, 32, missing_id_seq)
					else
						local id
						repeat
							id = "call_" .. mare.crypto.random_hex(8)
						until not P.by_id[id]
						cur.id = id
					end
					P.by_id[cur.id] = cur
				end
				sink({ type = "tool_call_start", tool_call_id = cur.id, name = cur.name })
				if cur.args ~= "" then
					sink({ type = "tool_call_delta", tool_call_id = cur.id, delta = cur.args })
				end
			end
			if raw_fn.arguments ~= nil then
				cur.arguments_present = true
				if type(raw_fn.arguments) ~= "string" then
					cur.arguments_invalid = true
				end
			end
			if type(fn.arguments) == "string" and fn.arguments ~= "" then
				stream.stream_append(cur, "args", fn.arguments)
				if cur.name ~= "" then
					sink({ type = "tool_call_delta", tool_call_id = cur.id, delta = fn.arguments })
				end
			end
		end
		if type(c.finish_reason) == "string" and c.finish_reason ~= "" then
			P.finish = c.finish_reason
		end
	end

	function P.finish_message()
		if P.error then
			if on_error then
				error(on_error(P.error))
			end
			error({ message = P.error.message or mare.json.encode(P.error), code = P.error.code })
		end
		-- the end signal is a non-empty finish_reason, not [DONE] (pi openai-completions.ts:567,691)
		if not P.finish then
			error({ message = "stream closed before finish_reason", kind = "stream_closed" })
		end
		if P.finish == "network_error" then
			-- pi openai-completions.ts:1579: the upstream connection dropped mid-answer
			error({ message = "provider reported finish_reason network_error", kind = "transport" })
		elseif P.finish == "error" then
			-- magpie fallback.go:3984-4000: 200 stream ending with finish_reason="error" is a failure
			error({ message = "provider reported finish_reason error", kind = "server", usage = P.usage })
		end
		if not P.reasoning_field then
			for _, detail in ipairs(P.details or {}) do
				local shown = detail.text or detail.summary
				if type(shown) == "string" and shown ~= "" then
					P.reasoning_field = "reasoning_details"
					stream.stream_append(P, "thinking", shown)
				end
			end
		end
		local content = {}
		local details, sigs = nil, {}
		for _, d in ipairs(P.details or {}) do
			details = details or {}
			details[#details + 1] = copy_detail(d)
			sigs[#sigs + 1] = d.signature
		end
		if P.thinking ~= "" or details then
			content[#content + 1] = {
				type = "thinking",
				text = P.thinking,
				signature = #sigs > 0 and table.concat(sigs) or nil,
				reasoning_field = P.reasoning_field,
				reasoning_details = details,
			}
		end
		if P.text ~= "" then
			content[#content + 1] = { type = "text", text = P.text }
		end
		if P.thought_signature then
			content[#content + 1] = {
				type = "provider_raw",
				provider = "openai-chat",
				raw = { thought_signature = P.thought_signature },
			}
		end
		for _, c in ipairs(P.calls) do
			if c.name == "" then
				error({ message = "tool call without a name", kind = "malformed_response" })
			end
			local args, perr
			if c.arguments_invalid then
				args, perr = nil, "arguments are not a JSON string"
			elseif c.arguments_present and c.args == "" then
				args = {}
			else
				args, perr = require("mare_lib").parse_args(c.args)
			end
			content[#content + 1] = {
				type = "tool_call",
				id = c.id,
				name = c.name,
				arguments = args,
				parse_error = perr,
				raw_arguments = perr and c.args or nil,
				signature = c.signature,
				signature_field = c.signature_field,
			}
		end
		local FILTERED_REASONS = {
			content_filter = true,
			sensitive = true,
			data_inspection_failed = true,
			DataInspectionFailed = true,
			censorship_blocked = true,
		}
		local NORMAL_REASONS = {
			stop = true,
			["end"] = true,
			tool_calls = true,
			function_call = true,
		}
		-- truncation wins over tool calls: an incomplete response never runs tools (SPEC §3.6)
		local msg = { role = "assistant", content = content, usage = P.usage or {} }
		if P.finish == "length" then
			msg.stop_reason = "length"
		elseif FILTERED_REASONS[P.finish] then
			msg.stop_reason = "filtered"
			msg.raw_stop_reason = P.finish
			msg.error = ("the model output was filtered (%s)"):format(P.finish)
		elseif NORMAL_REASONS[P.finish] then
			msg.stop_reason = #P.calls > 0 and "tool_use" or "stop"
		else
			-- pi openai-completions.ts:1582: unknown finish_reason must not silently become "stop"
			msg.stop_reason = "error"
			msg.raw_stop_reason = P.finish
			msg.error = "Provider finish_reason: " .. tostring(P.finish)
		end
		return msg
	end

	return P
end

local EFFORTS = { "low", "medium", "high" }

return {
	name = "provider-openai-compat",
	-- its provider/* hooks go through ctx.bus (§14.12 ①)
	inject = { "llm", "bus" },
	-- a provider: the minimal profile keeps it (SPEC §3.5.1)
	tags = { "provider" },
	wires = { "openai-chat" },
	providers = { "deepseek", "kimi", "openrouter", "ollama" },
	config_schema = {
		headers = {
			type = "map",
			default = {},
			desc = "Extra request headers for every endpoint (SPEC §4); per-endpoint `headers` win.",
		},
		transport = {
			type = "string",
			default = "auto",
			desc = '"auto", "http" or a transport plugin\'s name (`provider/transport`).',
		},
		cache_retention = {
			type = "enum",
			choices = { "none", "short", "long" },
			desc = 'Prompt cache retention tier: "none" | "short" | "long" (nil = global/short).',
		},
		endpoints = {
			type = "map",
			desc = "Endpoints by name: base_url, api_key_env, default_model, models and more.",
			default = {
				deepseek = {
					base_url = "https://api.deepseek.com",
					api_key_env = "DEEPSEEK_API_KEY",
					default_model = "deepseek-chat",
					models = {
						{
							model_id = "deepseek-chat",
							name = "DeepSeek V3.2",
							context_window = 128000,
							max_output = 8192,
							cost = { input = 0.28, output = 0.42, cache_read = 0.028 },
						},
						{
							model_id = "deepseek-reasoner",
							-- DeepSeek API docs: deepseek-reasoner is always-on thinking mode and does
							-- not support disabling thinking (`efforts = { "high" }` omits `"off"`).
							name = "DeepSeek V3.2 (thinking; always on)",
							context_window = 128000,
							max_output = 64000,
							reasoning = true,
							efforts = { "high" },
							cost = { input = 0.28, output = 0.42, cache_read = 0.028 },
						},
					},
				},
				kimi = {
					base_url = "https://api.moonshot.ai/v1",
					api_key_env = "MOONSHOT_API_KEY",
					default_model = "kimi-k2-0905-preview",
					models = {
						{
							model_id = "kimi-k2-0905-preview",
							name = "Kimi K2",
							context_window = 256000,
							max_output = 32768,
							cost = { input = 0.6, output = 2.5, cache_read = 0.15 },
						},
						{
							model_id = "kimi-k2-thinking",
							name = "Kimi K2 Thinking",
							context_window = 256000,
							max_output = 32768,
							reasoning = true,
							efforts = { "high" },
							cost = { input = 0.6, output = 2.5, cache_read = 0.15 },
						},
					},
				},
				openrouter = {
					base_url = "https://openrouter.ai/api/v1",
					api_key_env = "OPENROUTER_API_KEY",
					effort_param = "openrouter",
					default_model = "anthropic/claude-sonnet-5-5",
					models = {
						{
							model_id = "anthropic/claude-sonnet-5-5",
							name = "Claude Sonnet 5.5 (OpenRouter)",
							context_window = 200000,
							max_output = 64000,
							reasoning = true,
							efforts = EFFORTS,
							cost = { input = 3, output = 15 },
						},
						{
							model_id = "google/gemini-2.5-pro",
							name = "Gemini 2.5 Pro (OpenRouter)",
							context_window = 1048576,
							max_output = 65536,
							reasoning = true,
							efforts = EFFORTS,
							cost = { input = 1.25, output = 10 },
						},
						{
							model_id = "deepseek/deepseek-chat",
							name = "DeepSeek (OpenRouter)",
							context_window = 128000,
							max_output = 8192,
							cost = { input = 0.28, output = 0.42 },
						},
					},
				},
				ollama = {
					base_url = "http://localhost:11434/v1",
					no_key = true,
					models = {},
				},
			},
		},
	},
	M = M,
	apply = function(ctx, cfg)
		require("mare_lib").validate_cache_retention(cfg.cache_retention, "provider-openai-compat")
		local llm = ctx.llm

		llm:register_wire({
			name = "openai-chat",
			config = cfg,
			route = "chat",
			path = "/chat/completions",
			auth = { "bearer" },
			errors = {
				codes = COMPAT_CODES,
				overflow = OVERFLOW,
				image_limit = IMAGE_LIMIT,
			},
			encode = function(req, ep)
				local prov_name = ep.provider or ep.name or "openai-compat"
				local model = req.model
				local schema_sanitize = require("mare_lib.schema_sanitize")
				local compat_base = ep.base_url
					or (type(ep.url) == "string" and ep.url:gsub("/chat/completions$", "") or "")
				local wire_url = ep.url
				local dialect = schema_sanitize.detect_dialect(prov_name, compat_base, model.id)
				local has_tools = type(req.tools) == "table" and #req.tools > 0
				local lib = require("mare_lib")
				local prov_cfg = ep.provider_config
				local ep_cfg = type(ep.endpoint_config) == "table" and ep.endpoint_config or ep
				local retention, read_only, supports_long =
					lib.resolve_cache_retention(req, model, prov_cfg, ep.wire_config or cfg, ep_cfg, ep.global_config)
				local body = {
					model = model.id,
					messages = M.convert_messages(
						req.system,
						req.messages,
						prov_name,
						{ url = wire_url, model_id = model.id, has_tools = has_tools }
					),
					stream = true,
					stream_options = { include_usage = true },
				}
				local is_openai_url = is_openai_host(wire_url)
				local explicit_long = lib.resolve_cache_cap(
					"supports_long_cache_retention",
					nil,
					model,
					prov_cfg,
					ep_cfg,
					ep.wire_config or cfg
				)
				local allow_long = supports_long and (is_openai_url or explicit_long == true)
				local explicit_key = lib.resolve_cache_cap(
					"supports_prompt_cache_key",
					nil,
					model,
					prov_cfg,
					ep_cfg,
					ep.wire_config or cfg
				)
				local allow_key
				if explicit_key ~= nil then
					allow_key = explicit_key == true
				else
					allow_key = is_openai_url or (retention == "long" and allow_long)
				end
				-- the one prompt_cache_key decision (pi openai-completions.ts:808-821): retention "none"
				-- (req.cache = false included) and an explicit supports_prompt_cache_key = false omit it
				if retention ~= "none" and allow_key then
					body.prompt_cache_key = clamp_prompt_cache_key(req.session_id)
				end
				if retention == "long" and not read_only and allow_long then
					body.prompt_cache_retention = "24h"
				end
				local cc_format =
					lib.resolve_cache_cap("cache_control_format", nil, model, prov_cfg, ep_cfg, ep.wire_config or cfg)
				local host = type(compat_base) == "string" and compat_base:match("^https?://([^/:]+)") or nil
				local host_lc = type(host) == "string" and host:lower() or nil
				local is_openrouter = prov_name == "openrouter"
					or ep_cfg.effort_param == "openrouter"
					or (type(prov_cfg) == "table" and prov_cfg.effort_param == "openrouter")
					or (
						type(host_lc) == "string"
						and (host_lc == "openrouter.ai" or host_lc:sub(-14) == ".openrouter.ai")
					)
				local use_anthropic_cc = cc_format == "anthropic"
					or (is_openrouter and type(model.id) == "string" and model.id:match("^anthropic/") ~= nil)
				local tools = M.convert_tools(req.tools, dialect)
				if #tools > 0 then
					body.tools = tools
					if req.tool_choice == "none" then
						body.tool_choice = "none" -- summary requests (SPEC §5.5.1)
					end
				end
				if use_anthropic_cc then
					local cc = lib.anthropic_cache_control(retention, supports_long, read_only)
					if cc ~= nil then
						apply_anthropic_cache_control(body.messages, body.tools, cc)
					end
				end
				if req.max_tokens then
					body.max_tokens = req.max_tokens
				end
				if req.output_schema ~= nil then
					local out_dialect = schema_sanitize.detect_dialect(
						prov_name,
						compat_base,
						model.id,
						{ output_schema = true, strict = (prov_name == "openai") }
					)
					body.response_format = {
						type = "json_schema",
						json_schema = {
							name = "mare_output_schema",
							strict = true,
							schema = schema_sanitize.sanitize(req.output_schema, out_dialect),
						},
					}
				end
				local headers = { accept = "text/event-stream" }
				-- OpenRouter session affinity for sticky routing (pi `openai-completions.ts:761-764,1683-1684`)
				if is_openrouter and type(req.session_id) == "string" and req.session_id ~= "" then
					headers["x-session-id"] = req.session_id
				end
				return {
					method = "POST",
					url = wire_url,
					headers = headers,
					body = body,
					model = model.id,
				}
			end,
			decoder = function(sink, context)
				local ep, wire = context.endpoint or {}, context.request or {}
				local prov_name = ep.provider or ep.name or ep.label
				local P = M.new_parser(sink, function(e)
					return { source = "stream", payload = e }
				end, { is_openrouter = require("mare_lib").is_openrouter(prov_name, wire.url) })
				return { event = P.feed, finish = P.finish_message }
			end,
		})
		M.stream = llm:wire("openai-chat")

		-- mare.provider(name, { base_url = ..., api_key = ... }) with a name no builtin provider
		-- has defines another Chat Completions endpoint (SPEC §3.3.2: two accounts of one service
		-- are two provider names); `wire_api = "responses"` belongs to provider-openai
		local endpoints = {}
		for name, ep in pairs(cfg.endpoints) do
			endpoints[name] = ep
		end
		local BUILTIN = { openai = true, ["opencode-go"] = true, anthropic = true, google = true, faux = true }
		local from_config = {}
		for name, pc in pairs(mare.config.providers or {}) do
			if
				type(pc) == "table"
				and not endpoints[name]
				and not BUILTIN[name]
				and type(pc.base_url) == "string"
				and (pc.wire_api == nil or pc.wire_api == "chat")
			then
				endpoints[name] = pc
				from_config[name] = true
			end
		end

		for name, ep in pairs(endpoints) do
			local envs = ep.api_key_env and { ep.api_key_env } or {}
			-- Config-defined credentials may be `{ cmd = ... }`, an uppercase environment variable
			-- name, or a literal string; resolve them through `llm:api_key` / `D.credential_scope`.
			local raw_key = not from_config[name] and type(ep.api_key) == "string" and ep.api_key ~= "" and ep.api_key
				or nil
			local function api_key()
				return raw_key or llm:api_key(name, envs)
			end

			local function endpoint(_req)
				local key = api_key()
				if not key and not ep.no_key then
					error({
						message = ("%s is not configured: run /login %s or set %s"):format(
							name,
							name,
							ep.api_key_env or "an API key"
						),
						retryable = false,
					})
				end
				-- plugin-wide headers first, the endpoint's own win
				local merged_headers = {}
				for k, v in pairs(cfg.headers or {}) do
					merged_headers[k] = v
				end
				for k, v in pairs(ep.headers or {}) do
					merged_headers[k] = v
				end
				local base = llm:base_url(name, ep.base_url)
				return {
					provider = name,
					label = name,
					base_url = base,
					url = base .. "/chat/completions",
					auth = "bearer",
					key = key,
					headers = merged_headers,
					drop_fields = ep.drop_fields,
					transport = ep.transport or cfg.transport,
					endpoint_config = ep,
				}
			end

			local function stream(req, sink)
				return M.stream(endpoint, req, sink)
			end

			-- endpoint thinking/effort mapping (llm/params, SPEC §3.3.2): explicit `thinking_format`
			-- or `effort_param` wins, else auto-detect from endpoint name / host.
			local function host_matches(url, domain)
				if type(url) ~= "string" then
					return false
				end
				local h = (url:match("^https?://([^/:?#]+)") or ""):lower()
				return h == domain or (#h > #domain and h:sub(-(#domain + 1)) == "." .. domain)
			end
			local function resolve_thinking_format()
				if ep.thinking_format then
					return ep.thinking_format
				end
				if ep.effort_param == "openrouter" then
					return "openrouter"
				elseif ep.effort_param == "reasoning_effort" then
					return "reasoning_effort"
				end
				if name == "openrouter" or host_matches(ep.base_url, "openrouter.ai") then
					return "openrouter"
				elseif name == "deepseek" or host_matches(ep.base_url, "deepseek.com") then
					return "deepseek"
				elseif
					name == "zai"
					or host_matches(ep.base_url, "z.ai")
					or host_matches(ep.base_url, "bigmodel.cn")
				then
					return "zai"
				elseif name == "together" or host_matches(ep.base_url, "together.xyz") then
					return "together"
				end
				return nil
			end
			local EFFORT_WIRE = {
				openrouter = {
					options = {
						{ value = "off", wire = { chat = {} } },
						{ value = "minimal", wire = { chat = { ["reasoning.effort"] = "low" } } },
						{ value = "xhigh", wire = { chat = { ["reasoning.effort"] = "high" } } },
					},
					wire = { chat = { ["reasoning.effort"] = "$value" } },
				},
				reasoning_effort = {
					options = { { value = "off", wire = { chat = {} } } },
					wire = { chat = { reasoning_effort = "$value" } },
				},
			}
			local DEFAULT_THINKING_BUDGETS = {
				minimal = 1024,
				low = 2048,
				medium = 8192,
				high = 16384,
				xhigh = 32768,
			}
			local tf = resolve_thinking_format()
			local budget_field = ep.thinking_budget_field
			local function apply_budget(req, effort_val)
				if type(budget_field) == "string" and budget_field ~= "" and effort_val ~= "off" then
					local budgets = ep.thinking_budgets or DEFAULT_THINKING_BUDGETS
					req.body[budget_field] = budgets[effort_val] or DEFAULT_THINKING_BUDGETS.medium
				end
			end
			if tf == "openrouter" or tf == "reasoning_effort" then
				local spec = EFFORT_WIRE[tf]
				if budget_field then
					local base_wire = spec.wire.chat
					spec = {
						options = spec.options,
						wire = {
							chat = function(req, c)
								for k, v in pairs(base_wire) do
									local resolved = v == "$value" and c.value or v
									if k == "reasoning.effort" then
										req.body.reasoning = req.body.reasoning or {}
										req.body.reasoning.effort = resolved
									else
										req.body[k] = resolved
									end
								end
								apply_budget(req, c.value)
							end,
						},
					}
				end
				llm:define_params({
					provider = name,
					route = "chat",
					define = { effort = spec },
				})
			elseif tf or budget_field then
				llm:define_params({
					provider = name,
					route = "chat",
					when = function(m)
						return m.reasoning == true
					end,
					define = {
						effort = {
							wire = {
								chat = function(req, c)
									local on = c.value ~= "off"
									if tf == "deepseek" then
										req.body.thinking = { type = on and "enabled" or "disabled" }
										if on and ep.supports_reasoning_effort then
											req.body.reasoning_effort = c.value
										end
									elseif tf == "zai" then
										req.body.thinking = on and { type = "enabled", clear_thinking = false }
											or { type = "disabled" }
									elseif tf == "qwen" then
										req.body.enable_thinking = on
									elseif tf == "qwen-chat-template" or tf == "chat-template" then
										req.body.chat_template_kwargs = {
											enable_thinking = on,
											preserve_thinking = true,
										}
									elseif tf == "together" then
										req.body.reasoning = { enabled = on }
									end
									apply_budget(req, c.value)
								end,
							},
						},
					},
				})
			end
			local decl, err = llm:provider_from_config(name, ep, {
				route = "chat",
				wire = "openai-chat",
				endpoint = endpoint,
				model_defaults = require("mare_lib").APPLY_PATCH_MODEL_DEFAULTS,
				-- a keyless endpoint (ollama) is no reason to skip the first-run guide
				no_key = ep.no_key or nil,
				login = not ep.no_key and function(lio)
					llm:login_api_key(name, nil, lio)
				end or nil,
				login_label = "API key",
				-- Chat Completions ids: [A-Za-z0-9_-], at most 40 characters (OpenAI's limit)
				tool_id_policy = { max = 40 },
				is_configured = function()
					return ep.no_key or raw_key ~= nil or llm:has_api_key(name, envs)
				end,
				errors = {
					codes = COMPAT_CODES,
					overflow = OVERFLOW,
					image_limit = IMAGE_LIMIT,
					map = string.lower(name) == "cerebras" and cerebras_overflow_map or nil,
				},
				stream = stream,
				catalog_target = ep.list_models ~= false and function()
					return {
						url = mare.http.build_url(llm:base_url(name, ep.base_url) .. "/models"),
						headers = { cfg = cfg.headers, ep = ep.headers },
					}
				end or nil,
				catalog_scope = (ep.list_models ~= false and raw_key ~= nil) and function()
					return "api_key:" .. mare.crypto.sha256(raw_key)
				end or nil,
				-- model catalogue (SPEC §4): declarative GET {base}/models fetched via llm catalog.fetch
				catalog = ep.list_models ~= false and function(for_fetch)
					local headers = {}
					for k, v in pairs(cfg.headers or {}) do
						headers[k] = v
					end
					for k, v in pairs(ep.headers or {}) do
						headers[k] = v
					end
					return {
						label = ("%s GET /models"):format(name),
						url = llm:base_url(name, ep.base_url) .. "/models",
						headers = headers,
						auth = "bearer",
						key = for_fetch and api_key() or nil,
						no_key = ep.no_key,
						decode = function(raw)
							local items = require("mare_lib").decode_models_envelope(
								raw,
								"data",
								"id",
								("%s GET /models"):format(name)
							)
							local out = {}
							for _, m in ipairs(items) do
								out[#out + 1] = M.listed_model(m)
							end
							return out
						end,
					}
				end or nil,
			})
			if decl then
				llm:register_provider(decl)
			else
				mare.log("warn", tostring(err))
			end
		end
	end,
}
