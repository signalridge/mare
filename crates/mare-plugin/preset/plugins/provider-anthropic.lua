-- provider-anthropic: Messages API with API key (the Claude subscription stays in Claude Code).
-- Ref: pi-ai anthropic-messages.ts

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
-- budget-based thinking (older models)
local BUDGETS = { minimal = 1024, low = 4096, medium = 10240, high = 24576, xhigh = 32768 }
-- adaptive thinking effort (newer models)
local ADAPTIVE = { minimal = "low", low = "low", medium = "medium", high = "high", xhigh = "max" }

local M = {}

local function clean_id(id)
	return (string.gsub(id or "", "[^%w_%-]", "_"))
end

function M.convert_messages(messages, no_cache)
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
	for _, m in ipairs(messages) do
		if m.role == "user" then
			local blocks = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" and b.text ~= "" then
					blocks[#blocks + 1] = { type = "text", text = b.text }
				elseif b.type == "image" then
					blocks[#blocks + 1] = {
						type = "image",
						source = { type = "base64", media_type = b.mime or "image/png", data = b.data },
					}
				end
			end
			push("user", blocks)
		elseif m.role == "assistant" then
			local same = m.provider == nil or m.provider == "anthropic"
			local blocks = {}
			for _, b in ipairs(m.content) do
				if b.type == "thinking" then
					if same and b.redacted then
						blocks[#blocks + 1] = { type = "redacted_thinking", data = b.signature }
					elseif same and b.signature and b.signature ~= "" then
						blocks[#blocks + 1] = { type = "thinking", thinking = b.text or "", signature = b.signature }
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
			local parts = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				end
			end
			push("user", {
				{
					type = "tool_result",
					tool_use_id = clean_id(m.tool_call_id),
					content = table.concat(parts, "\n"),
					is_error = m.is_error or false,
				},
			})
		end
	end
	-- prompt caching: breakpoint on the last block of the last user message
	for i = #out, 1, -1 do
		if no_cache then
			break
		end
		if out[i].role == "user" then
			local blocks = out[i].content
			blocks[#blocks].cache_control = { type = "ephemeral" }
			break
		end
	end
	return out
end

function M.convert_tools(tools)
	local out = {}
	for _, t in ipairs(tools or {}) do
		out[#out + 1] = { name = t.name, description = t.description, input_schema = t.parameters }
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

--- new_parser(sink, on_error?) — `on_error(api_err)` turns a mid-stream `error` event into the
--- error raised (the provider passes llm:stream_error, the same mapping as HTTP errors).
function M.new_parser(sink, on_error)
	local P = {
		blocks = {},
		usage = { input = 0, output = 0, cache_read = 0, cache_write = 0 },
		stop = nil,
		error = nil,
		done = false,
	}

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
			P.usage.cache_write = u.cache_creation_input_tokens or 0
			P.usage.output = u.output_tokens or 0
		elseif t == "content_block_start" then
			local cb = d.content_block or {}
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
				b = { type = "tool_call", id = cb.id, name = cb.name, json = "" }
				sink({ type = "tool_call_start", id = cb.id, name = cb.name })
			elseif cb.type then
				-- server-side tool blocks: kept raw for replay
				b = { type = "provider_raw", provider = "anthropic", raw = cb, json = "" }
			end
			P.blocks[(d.index or 0) + 1] = b
		elseif t == "content_block_delta" then
			local b = P.blocks[(d.index or 0) + 1]
			local delta = d.delta or {}
			if not b then
				malformed("delta before its content_block_start")
			end
			if delta.type == "text_delta" then
				b.text = b.text .. delta.text
				sink({ type = "text_delta", delta = delta.text })
			elseif delta.type == "thinking_delta" then
				b.text = b.text .. delta.thinking
				sink({ type = "thinking_delta", delta = delta.thinking })
			elseif delta.type == "signature_delta" then
				b.signature = (b.signature or "") .. delta.signature
			elseif delta.type == "input_json_delta" then
				b.json = (b.json or "") .. delta.partial_json
				if b.type == "tool_call" then
					sink({ type = "tool_call_delta", id = b.id, delta = delta.partial_json })
				end
			end
		elseif t == "content_block_stop" then
			local b = P.blocks[(d.index or 0) + 1]
			if b and b.type == "tool_call" then
				local args, perr = require("mare_lib").parse_args(b.json)
				b.arguments, b.parse_error = args, perr
				b.raw_arguments = perr and b.json or nil
				b.json = nil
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
			-- each field only when present: proxies omit input / cache counts here, and the
			-- values from message_start stand (pi anthropic-messages.ts:1096-1125, MIT)
			local u = type(d.usage) == "table" and d.usage or {}
			local function num(v)
				return type(v) == "number" and v or nil
			end
			P.usage.input = num(u.input_tokens) or P.usage.input
			P.usage.output = num(u.output_tokens) or P.usage.output
			P.usage.cache_read = num(u.cache_read_input_tokens) or P.usage.cache_read
			P.usage.cache_write = num(u.cache_creation_input_tokens) or P.usage.cache_write
			local details = type(u.output_tokens_details) == "table" and u.output_tokens_details or {}
			P.usage.reasoning = num(details.thinking_tokens) or P.usage.reasoning
		elseif t == "message_stop" then
			P.done = true -- Anthropic's end signal
		elseif t == "error" then
			P.error = type(d.error) == "table" and d.error or { message = ev.data }
		end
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
			content[#content + 1] = P.blocks[k]
		end
		local msg = { role = "assistant", content = content, usage = P.usage, stop_reason = P.stop or "stop" }
		if P.stop == "filtered" then
			-- show the refusal (pi anthropic-messages.ts:1946-1949); there may be no text at all
			msg.error = "the model declined to answer (refusal)"
		elseif P.stop == "other" then
			msg.raw_stop_reason = P.raw_stop
		end
		return msg
	end

	return P
end

return {
	name = "provider-anthropic",
	inject = { "llm" },
	config = {
		base_url = "https://api.anthropic.com",
		-- thinking budget per effort (non-adaptive models) and the room kept for the answer
		thinking_budgets = BUDGETS,
		answer_headroom = 8192,
		default_max_output = 32000,
		headers = {}, -- extra request headers (SPEC §4 "能增补")
		transport = "auto", -- "auto" | "http" | a transport plugin's name (`provider/transport`)
	},
	M = M,
	apply = function(ctx, cfg)
		local llm = ctx.llm

		local function api_key()
			return llm:api_key("anthropic", { "ANTHROPIC_API_KEY" })
		end

		local function stream(req, sink)
			local key = api_key()
			if not key then
				error({
					message = "Anthropic is not configured: run /login anthropic or set ANTHROPIC_API_KEY",
					retryable = false,
				})
			end
			local model = req.model
			local max_tokens = req.max_tokens or model.max_output or cfg.default_max_output
			local body = {
				model = model.id,
				max_tokens = max_tokens,
				stream = true,
				messages = M.convert_messages(req.messages, req.cache == false or req.cache == "read"),
			}
			if req.system and req.system ~= "" then
				-- req.cache == false (compaction summaries): don't write the prompt cache
				body.system = {
					{
						type = "text",
						text = req.system,
						cache_control = (req.cache ~= false and req.cache ~= "read") and { type = "ephemeral" } or nil,
					},
				}
			end
			local tools = M.convert_tools(req.tools)
			if #tools > 0 then
				body.tools = tools
				if req.tool_choice == "none" then
					body.tool_choice = { type = "none" } -- summary requests (SPEC §5.5.1)
				end
			end
			local headers = {
				["x-api-key"] = key,
				["anthropic-version"] = VERSION,
				["accept"] = "text/event-stream",
			}
			-- the model's parameters (effort → adaptive thinking or a thinking budget; the
			-- mappings are registered below)
			llm:apply_params(req, { body = body, headers = headers }, "anthropic")
			-- extension points (SPEC §4 "能接入", like provider-openai): rewrite the wire request,
			-- let a transport plugin take it (bail → a response with :next_event()), else HTTP SSE
			for k, v in pairs(cfg.headers or {}) do
				headers[k] = v
			end
			local wire = {
				provider = "anthropic",
				url = llm:base_url("anthropic", cfg.base_url) .. "/v1/messages",
				headers = headers,
				body = body,
				model = model.id,
			}
			wire = ctx:waterfall("provider/request", wire) or wire
			local custom = ctx:bail(
				"provider/transport",
				{ provider = "anthropic", transport = cfg.transport, request = wire, cancel = req.cancel }
			)
			local ok, resp
			if custom ~= nil then
				ok, resp = true, custom
			else
				ok, resp = pcall(mare.http.request, {
					method = "POST",
					url = wire.url,
					headers = wire.headers,
					json = wire.body,
					cancel = req.cancel,
					fresh = req.fresh_connection,
					-- mare.provider{ proxy, connect_timeout_ms } (set by llm on provider/request)
					proxy = wire.proxy,
					connect_timeout_ms = wire.connect_timeout_ms,
					idle_timeout_ms = req.idle_timeout_ms,
					header_timeout_ms = req.header_timeout_ms,
					sse_max_line_bytes = req.sse_max_line_bytes,
					sse_max_event_bytes = req.sse_max_event_bytes,
				})
			end
			if not ok then
				error({ message = tostring(resp) })
			end
			local err_opts = {
				overflow = OVERFLOW,
				image_limit = IMAGE_LIMIT,
				map = function(err, api)
					-- the API's error type wins, except over a context overflow already detected
					local kind = ERROR_KINDS[api.type]
					if kind and not (kind == "invalid" and err.kind) then
						err.kind = kind
					end
				end,
			}
			if not resp.ok then
				error(llm:http_error("Anthropic", resp, err_opts))
			end
			local P = M.new_parser(sink, function(e)
				return llm:stream_error("Anthropic", e, err_opts)
			end)
			-- raw stream events for observers, only dispatched when someone listens (per chunk)
			local hook_events = ctx:has_listeners("provider/event")
			-- closed on every exit (end, error, cancel): the connection is released now, not at GC
			return llm:with_response(resp, function()
				while true do
					local ev = resp:next_event()
					if not ev then
						break
					end
					if hook_events then
						ev = ctx:waterfall("provider/event", ev, { provider = "anthropic" }) or ev
					end
					P.feed(ev)
				end
				return P.finish()
			end)
		end

		-- the Anthropic route's effort mappings (llm/params, SPEC §3.3.2 模型参数), today's
		-- constants as data. Adaptive models: thinking.type adaptive + output_config.effort
		-- (minimal → low, xhigh → max, any other level → high); off sends no thinking.
		local adaptive = { { value = "off", wire = { anthropic = {} } } }
		for _, e in ipairs({ "minimal", "low", "medium", "high", "xhigh" }) do
			adaptive[#adaptive + 1] = {
				value = e,
				wire = { anthropic = { ["thinking.type"] = "adaptive", ["output_config.effort"] = ADAPTIVE[e] } },
			}
		end
		llm:define_params({
			route = "anthropic",
			when = function(m)
				return m.adaptive
			end,
			define = {
				effort = {
					options = adaptive,
					wire = { anthropic = { ["thinking.type"] = "adaptive", ["output_config.effort"] = "high" } },
				},
			},
		})
		-- budget models: thinking.type enabled + budget_tokens from `thinking_budgets` (unknown
		-- level → medium's), max_tokens raised to budget + answer_headroom when it doesn't exceed
		-- the budget
		llm:define_params({
			route = "anthropic",
			when = function(m)
				return not m.adaptive
			end,
			define = {
				effort = {
					options = { { value = "off", wire = { anthropic = {} } } },
					wire = {
						anthropic = function(req, c)
							local budgets = cfg.thinking_budgets or BUDGETS
							local budget = budgets[c.value] or budgets.medium
							if req.body.max_tokens <= budget then
								req.body.max_tokens = budget + cfg.answer_headroom
							end
							req.body.thinking = { type = "enabled", budget_tokens = budget }
						end,
					},
				},
			},
		})

		local efforts = { "off", "low", "medium", "high", "xhigh" }
		llm:register_provider({
			warm_url = function()
				return (cfg.base_url or "https://api.anthropic.com")
			end,
			name = "anthropic",
			label = "Anthropic",
			login = function(lio)
				llm:login_api_key("anthropic", "Anthropic API key", lio)
			end,
			-- GET /v1/models (SPEC §3.3.2 model catalogue); limits and prices come from models.dev
			list_models = function()
				local key = api_key()
				if not key then
					return nil
				end
				local resp = mare.http.request({
					method = "GET",
					url = llm:base_url("anthropic", cfg.base_url) .. "/v1/models?limit=1000",
					headers = { ["x-api-key"] = key, ["anthropic-version"] = VERSION, accept = "application/json" },
					timeout_ms = 15000,
				})
				if not resp.ok then
					error(("Anthropic GET /v1/models: HTTP %s"):format(tostring(resp.status)))
				end
				local j = resp:json() or {}
				local out = {}
				for _, m in ipairs(type(j.data) == "table" and j.data or {}) do
					if type(m) == "table" and type(m.id) == "string" then
						out[#out + 1] = {
							id = m.id,
							name = type(m.display_name) == "string" and m.display_name or nil,
							context_window = tonumber(m.max_input_tokens),
							max_output = tonumber(m.max_tokens),
						}
					end
				end
				return out
			end,
			login_label = "API key (console.anthropic.com)",
			default_model = "claude-sonnet-5-5",
			default_context = 200000,
			default_max_output = 32000,
			default_reasoning = true,
			-- Anthropic: ^[a-zA-Z0-9_-]+$, at most 64 characters
			tool_id_policy = { max = 64 },
			is_configured = function()
				return llm:has_api_key("anthropic", { "ANTHROPIC_API_KEY" })
			end,
			route = "anthropic",
			stream = stream,
			models = {
				{
					id = "claude-opus-5-5",
					name = "Claude Opus 5.5",
					context_window = 200000,
					max_output = 64000,
					reasoning = true,
					adaptive = true,
					efforts = efforts,
					cost = { input = 5, output = 25, cache_read = 0.5, cache_write = 6.25 },
				},
				{
					id = "claude-sonnet-5-5",
					name = "Claude Sonnet 5.5",
					context_window = 200000,
					max_output = 64000,
					reasoning = true,
					adaptive = true,
					efforts = efforts,
					cost = { input = 3, output = 15, cache_read = 0.3, cache_write = 3.75 },
				},
				{
					id = "claude-haiku-5-5",
					name = "Claude Haiku 5.5",
					context_window = 200000,
					max_output = 64000,
					reasoning = true,
					adaptive = true,
					efforts = efforts,
					cost = { input = 1, output = 5, cache_read = 0.1, cache_write = 1.25 },
				},
				{
					id = "claude-fable-5-1",
					name = "Claude Fable 5.1",
					context_window = 200000,
					max_output = 64000,
					reasoning = true,
					adaptive = true,
					efforts = efforts,
					cost = { input = 3, output = 15, cache_read = 0.3, cache_write = 3.75 },
				},
				{
					id = "claude-sonnet-4-5",
					name = "Claude Sonnet 4.5",
					context_window = 200000,
					max_output = 64000,
					reasoning = true,
					efforts = { "off", "minimal", "low", "medium", "high", "xhigh" },
					cost = { input = 3, output = 15, cache_read = 0.3, cache_write = 3.75 },
				},
			},
		})
	end,
}
