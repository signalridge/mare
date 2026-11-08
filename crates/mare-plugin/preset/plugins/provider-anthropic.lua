-- provider-anthropic: Messages API with API key (the Claude subscription stays in Claude Code).
-- Ref: pi-ai anthropic-messages.ts

--- Tool-call arguments as a table. A parse failure is never silently `{}` (SPEC §3.6): the
--- call keeps `parse_error` + `raw_arguments` and the agent returns the error to the model.
local function parse_args(raw)
	if raw == nil or raw == "" then
		return {}
	end
	local v, err = mare.json.decode(raw)
	if type(v) == "table" then
		return v
	end
	return {}, err and tostring(err) or "arguments are not a JSON object"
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

function M.new_parser(sink)
	local P =
		{ blocks = {}, usage = { input = 0, output = 0, cache_read = 0, cache_write = 0 }, stop = "stop", error = nil }

	function P.feed(ev)
		local d = mare.json.decode(ev.data)
		if not d then
			return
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
				b = { type = "tool_call", id = cb.id, name = cb.name, json = "" }
				sink({ type = "tool_call_start", id = cb.id, name = cb.name })
			end
			P.blocks[(d.index or 0) + 1] = b
		elseif t == "content_block_delta" then
			local b = P.blocks[(d.index or 0) + 1]
			local delta = d.delta or {}
			if not b then
				return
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
				b.json = b.json .. delta.partial_json
				sink({ type = "tool_call_delta", id = b.id, delta = delta.partial_json })
			end
		elseif t == "content_block_stop" then
			local b = P.blocks[(d.index or 0) + 1]
			if b and b.type == "tool_call" then
				local args, perr = parse_args(b.json)
				b.arguments, b.parse_error = args, perr
				b.raw_arguments = perr and b.json or nil
				b.json = nil
			end
		elseif t == "message_delta" then
			local sr = d.delta and d.delta.stop_reason
			if sr == "tool_use" then
				P.stop = "tool_use"
			elseif sr == "max_tokens" then
				P.stop = "length"
			elseif sr == "refusal" then
				P.stop = "stop"
			end
			if d.usage and d.usage.output_tokens then
				P.usage.output = d.usage.output_tokens
			end
		elseif t == "error" then
			P.error = d.error and d.error.message or ev.data
			P.error_type = d.error and d.error.type
		end
	end

	function P.finish()
		if P.error then
			error({
				message = "Anthropic: " .. P.error,
				retryable = P.error_type == "overloaded_error" or P.error_type == "api_error",
			})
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
		return { role = "assistant", content = content, usage = P.usage, stop_reason = P.stop }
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
			end
			if model.reasoning and req.effort and req.effort ~= "off" then
				if model.adaptive then
					body.thinking = { type = "adaptive" }
					body.output_config = { effort = ADAPTIVE[req.effort] or "high" }
				else
					local budgets = cfg.thinking_budgets or BUDGETS
					local budget = budgets[req.effort] or budgets.medium
					if max_tokens <= budget then
						body.max_tokens = budget + cfg.answer_headroom
					end
					body.thinking = { type = "enabled", budget_tokens = budget }
				end
			end
			local ok, resp = pcall(mare.http.request, {
				method = "POST",
				url = llm:base_url("anthropic", cfg.base_url) .. "/v1/messages",
				headers = {
					["x-api-key"] = key,
					["anthropic-version"] = VERSION,
					["accept"] = "text/event-stream",
				},
				json = body,
				cancel = req.cancel,
			})
			if not ok then
				error({ message = tostring(resp), retryable = true })
			end
			if not resp.ok then
				local text = resp:text()
				local j = mare.json.decode(text)
				local msg = (j and j.error and j.error.message) or text
				local retry_after = tonumber(resp.headers["retry-after"] or "")
				error({
					message = ("Anthropic %d: %s"):format(resp.status, msg),
					status = resp.status,
					retryable = resp.status == 429 or resp.status == 529 or resp.status >= 500,
					-- context overflow → agent compacts and retries (pi/dsh overflow recovery)
					kind = OVERFLOW(msg) and "context_overflow" or nil,
					retry_after_ms = retry_after and retry_after * 1000,
				})
			end
			local P = M.new_parser(sink)
			while true do
				local ev = resp:next_event()
				if not ev then
					break
				end
				P.feed(ev)
			end
			return P.finish()
		end

		local efforts = { "off", "low", "medium", "high", "xhigh" }
		llm:register_provider({
			warm_url = function()
				return (cfg.base_url or "https://api.anthropic.com")
			end,
			name = "anthropic",
			login = function()
				local key = ui.input({ title = "Anthropic API key", secret = true })
				if key and key ~= "" then
					llm:auth_set("anthropic", { type = "api_key", key = key })
				end
			end,
			login_label = "API key (console.anthropic.com)",
			default_model = "claude-sonnet-5-5",
			default_context = 200000,
			default_max_output = 32000,
			default_reasoning = true,
			is_configured = function()
				return llm:has_api_key("anthropic", { "ANTHROPIC_API_KEY" })
			end,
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
