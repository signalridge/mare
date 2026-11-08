-- provider-openai-compat: Chat Completions for DeepSeek, Kimi (Moonshot), OpenRouter, local
-- servers. One provider per endpoint, so model refs read `deepseek/deepseek-chat`.
--
--   [plugins.provider-openai-compat.endpoints.myserver]
--   base_url = "http://localhost:8080/v1"
--   api_key_env = "MY_KEY"             # optional; auth.json key "<endpoint>" also works
--   effort_param = "reasoning_effort"  # or "openrouter" / omit
--   models = [{ id = "qwen3", context_window = 131072, reasoning = true }]
-- Ref: pi-ai openai-completions.ts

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

local M = {}

function M.convert_messages(system, messages, endpoint)
	local out = {}
	if system and system ~= "" then
		out[#out + 1] = { role = "system", content = system }
	end
	for _, m in ipairs(messages) do
		if m.role == "user" then
			local parts, has_image = {}, false
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = { type = "text", text = b.text }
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
			local texts, calls, reasoning = {}, {}, {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					texts[#texts + 1] = b.text
				elseif b.type == "thinking" then
					reasoning[#reasoning + 1] = b.text
				elseif b.type == "tool_call" then
					calls[#calls + 1] = {
						id = b.id,
						type = "function",
						["function"] = {
							name = b.name,
							arguments = b.raw_arguments or mare.json.encode(b.arguments or {}),
						},
					}
				end
			end
			local msg = { role = "assistant", content = table.concat(texts) }
			if #calls > 0 then
				msg.tool_calls = calls
			end
			-- DeepSeek-style thinking with tools needs the reasoning passed back (same endpoint only)
			if #reasoning > 0 and m.provider == endpoint then
				msg.reasoning_content = table.concat(reasoning)
			end
			out[#out + 1] = msg
		elseif m.role == "tool_result" then
			local parts = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				end
			end
			out[#out + 1] = { role = "tool", tool_call_id = m.tool_call_id, content = table.concat(parts, "\n") }
		end
	end
	return out
end

function M.convert_tools(tools)
	local out = {}
	for _, t in ipairs(tools or {}) do
		out[#out + 1] = {
			type = "function",
			["function"] = { name = t.name, description = t.description, parameters = t.parameters },
		}
	end
	return out
end

function M.new_parser(sink)
	local P = { text = "", thinking = "", calls = {}, order = {}, usage = nil, finish = nil, error = nil }

	function P.feed(ev)
		-- skip keep-alive `data:` lines and the [DONE] sentinel before parsing; anything else that
		-- doesn't parse is a malformed stream (dsh sse.ts:14-17), not silently dropped
		local data = ev.data or ""
		if data == "[DONE]" or not data:match("%S") then
			return
		end
		local d = mare.json.decode(data)
		if type(d) ~= "table" then
			error({ message = "malformed stream event: " .. data:sub(1, 120), kind = "malformed_response" })
		end
		if d.error then
			P.error = d.error.message or mare.json.encode(d.error)
			return
		end
		local u = d.usage
		if u then
			local cached = (u.prompt_tokens_details and u.prompt_tokens_details.cached_tokens)
				or u.prompt_cache_hit_tokens
				or 0
			P.usage = {
				input = (u.prompt_tokens or 0) - cached,
				output = u.completion_tokens or 0,
				cache_read = cached,
				cache_write = 0,
			}
		end
		local c = d.choices and d.choices[1]
		if not c then
			return
		end
		local delta = c.delta or {}
		local r = delta.reasoning_content or delta.reasoning
		if type(r) == "string" and r ~= "" then
			P.thinking = P.thinking .. r
			sink({ type = "thinking_delta", delta = r })
		end
		if type(delta.content) == "string" and delta.content ~= "" then
			P.text = P.text .. delta.content
			sink({ type = "text_delta", delta = delta.content })
		end
		-- real servers send arguments before the name, or no id at all (Kimi
		-- chat-completions-stream.ts, MIT): buffer arguments until the name is known, synthesize an
		-- id, take the name the first time only (never concatenate repeats)
		for _, tc in ipairs(delta.tool_calls or {}) do
			local idx = tc.index or #P.order
			local cur = P.calls[idx]
			if not cur then
				cur = { name = "", args = "" }
				P.calls[idx] = cur
				P.order[#P.order + 1] = idx
			end
			if type(tc.id) == "string" and tc.id ~= "" and not cur.id then
				cur.id = tc.id
			end
			local fn = tc["function"] or {}
			if type(fn.name) == "string" and fn.name ~= "" and cur.name == "" then
				cur.name = fn.name
				cur.id = cur.id or ("call_" .. mare.crypto.random_hex(8))
				sink({ type = "tool_call_start", id = cur.id, name = cur.name })
				if cur.args ~= "" then
					sink({ type = "tool_call_delta", id = cur.id, delta = cur.args })
				end
			end
			if type(fn.arguments) == "string" and fn.arguments ~= "" then
				cur.args = cur.args .. fn.arguments
				if cur.name ~= "" then
					sink({ type = "tool_call_delta", id = cur.id, delta = fn.arguments })
				end
			end
		end
		if type(c.finish_reason) == "string" and c.finish_reason ~= "" then
			P.finish = c.finish_reason
		end
	end

	function P.finish_message()
		if P.error then
			error({ message = P.error })
		end
		-- the end signal is a non-empty finish_reason, not [DONE] (pi openai-completions.ts:567,691)
		if not P.finish then
			error({ message = "stream closed before finish_reason", kind = "stream_closed" })
		end
		if P.finish == "network_error" then
			-- pi openai-completions.ts:1579: the upstream connection dropped mid-answer
			error({ message = "provider reported finish_reason network_error", kind = "transport" })
		end
		local content = {}
		if P.thinking ~= "" then
			content[#content + 1] = { type = "thinking", text = P.thinking }
		end
		if P.text ~= "" then
			content[#content + 1] = { type = "text", text = P.text }
		end
		for _, idx in ipairs(P.order) do
			local c = P.calls[idx]
			if c.name == "" then
				error({ message = "tool call without a name", kind = "malformed_response" })
			end
			local args, perr = parse_args(c.args)
			content[#content + 1] = {
				type = "tool_call",
				id = c.id,
				name = c.name,
				arguments = args,
				parse_error = perr,
				raw_arguments = perr and c.args or nil,
			}
		end
		-- truncation wins over tool calls: an incomplete response never runs tools (SPEC §3.6)
		local stop = "stop"
		if P.finish == "length" then
			stop = "length"
		elseif P.finish == "content_filter" then
			stop = "filtered"
		elseif #P.order > 0 then
			stop = "tool_use"
		end
		return { role = "assistant", content = content, usage = P.usage or {}, stop_reason = stop }
	end

	return P
end

local EFFORTS = { "low", "medium", "high" }

return {
	name = "provider-openai-compat",
	inject = { "llm" },
	config = {
		endpoints = {
			deepseek = {
				base_url = "https://api.deepseek.com",
				api_key_env = "DEEPSEEK_API_KEY",
				default_model = "deepseek-chat",
				models = {
					{
						id = "deepseek-chat",
						name = "DeepSeek V3.2",
						context_window = 128000,
						max_output = 8192,
						cost = { input = 0.28, output = 0.42, cache_read = 0.028 },
					},
					{
						id = "deepseek-reasoner",
						name = "DeepSeek V3.2 (thinking)",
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
						id = "kimi-k2-0905-preview",
						name = "Kimi K2",
						context_window = 256000,
						max_output = 32768,
						cost = { input = 0.6, output = 2.5, cache_read = 0.15 },
					},
					{
						id = "kimi-k2-thinking",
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
						id = "anthropic/claude-sonnet-5-5",
						name = "Claude Sonnet 5.5 (OpenRouter)",
						context_window = 200000,
						max_output = 64000,
						reasoning = true,
						efforts = EFFORTS,
						cost = { input = 3, output = 15 },
					},
					{
						id = "google/gemini-2.5-pro",
						name = "Gemini 2.5 Pro (OpenRouter)",
						context_window = 1048576,
						max_output = 65536,
						reasoning = true,
						efforts = EFFORTS,
						cost = { input = 1.25, output = 10 },
					},
					{
						id = "deepseek/deepseek-chat",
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
	M = M,
	apply = function(ctx, cfg)
		local llm = ctx.llm

		for name, ep in pairs(cfg.endpoints) do
			local envs = ep.api_key_env and { ep.api_key_env } or {}
			local function api_key()
				return ep.api_key or llm:api_key(name, envs)
			end

			local function stream(req, sink)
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
				local model = req.model
				local body = {
					model = model.id,
					messages = M.convert_messages(req.system, req.messages, name),
					stream = true,
					stream_options = { include_usage = true },
				}
				local tools = M.convert_tools(req.tools)
				if #tools > 0 then
					body.tools = tools
					if req.tool_choice == "none" then
						body.tool_choice = "none" -- summary requests (SPEC §5.5.1)
					end
				end
				if req.max_tokens then
					body.max_tokens = req.max_tokens
				end
				if model.reasoning and req.effort and req.effort ~= "off" then
					if ep.effort_param == "openrouter" then
						body.reasoning = {
							effort = (req.effort == "xhigh" and "high")
								or (req.effort == "minimal" and "low")
								or req.effort,
						}
					elseif ep.effort_param == "reasoning_effort" then
						body.reasoning_effort = req.effort
					end
				end
				local headers = { accept = "text/event-stream" }
				if key then
					headers.authorization = "Bearer " .. key
				end
				for k, v in pairs(ep.headers or {}) do
					headers[k] = v
				end
				local ok, resp = pcall(mare.http.request, {
					method = "POST",
					url = llm:base_url(name, ep.base_url) .. "/chat/completions",
					headers = headers,
					json = body,
					cancel = req.cancel,
					fresh = req.fresh_connection,
					idle_timeout_ms = req.idle_timeout_ms,
					header_timeout_ms = req.header_timeout_ms,
				})
				if not ok then
					error({ message = tostring(resp) })
				end
				if not resp.ok then
					error(llm:http_error(name, resp, {
						overflow = OVERFLOW,
						map = function(err, api)
							local code = err.code or ""
							if code == "insufficient_quota" or code == "exceeded_current_quota_error" then
								err.kind = "quota"
							elseif code == "rate_limit_exceeded" then
								err.kind = "rate_limit"
							end
						end,
					}))
				end
				local P = M.new_parser(sink)
				while true do
					local ev = resp:next_event()
					if not ev then
						break
					end
					P.feed(ev)
				end
				return P.finish_message()
			end

			llm:register_provider({
				name = name,
				login = not ep.no_key and function()
					local key = ui.input({ title = name .. " API key", secret = true })
					if key and key ~= "" then
						llm:auth_set(name, { type = "api_key", key = key })
					end
				end or nil,
				login_label = "API key",
				default_model = ep.default_model,
				default_context = ep.default_context or 128000,
				default_max_output = ep.default_max_output or 16384,
				-- Chat Completions ids: [A-Za-z0-9_-], at most 40 characters (OpenAI's limit)
				tool_id_policy = { max = 40 },
				is_configured = function()
					return ep.no_key or ep.api_key ~= nil or llm:has_api_key(name, envs)
				end,
				stream = stream,
				models = (function()
					local t = {}
					for i, m in ipairs(ep.models or {}) do
						t[i] = m
					end
					return t
				end)(),
			})
		end
	end,
}
