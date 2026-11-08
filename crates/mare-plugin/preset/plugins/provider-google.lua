-- provider-google: Gemini via the Generative Language API (streamGenerateContent?alt=sse).
-- Ref: pi-ai google-generative-ai.ts / google-shared.ts

local function OVERFLOW(msg)
	local m = string.lower(tostring(msg or ""))
	return m:find("prompt is too long", 1, true) ~= nil
		or m:find("context_length_exceeded", 1, true) ~= nil
		or m:find("maximum context length", 1, true) ~= nil
		or m:find("context window", 1, true) ~= nil
		or m:find("exceeds the maximum number of tokens", 1, true) ~= nil
		or m:find("input token count", 1, true) ~= nil
end

local BUDGETS = { minimal = 512, low = 2048, medium = 8192, high = 24576, xhigh = 32768 }
local LEVELS = { minimal = "low", low = "low", medium = "high", high = "high", xhigh = "high" }

local M = {}

function M.convert_messages(messages)
	local contents = {}
	local names = {} -- tool_call_id -> function name
	local function push(role, parts)
		if #parts == 0 then
			return
		end
		local last = contents[#contents]
		if last and last.role == role then
			for _, p in ipairs(parts) do
				table.insert(last.parts, p)
			end
		else
			contents[#contents + 1] = { role = role, parts = parts }
		end
	end
	for _, m in ipairs(messages) do
		if m.role == "user" then
			local parts = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" and b.text ~= "" then
					parts[#parts + 1] = { text = b.text }
				elseif b.type == "image" then
					parts[#parts + 1] = { inlineData = { mimeType = b.mime or "image/png", data = b.data } }
				end
			end
			push("user", parts)
		elseif m.role == "assistant" then
			local same = m.provider == nil or m.provider == "google"
			local parts = {}
			for _, b in ipairs(m.content) do
				if b.type == "thinking" then
					if same and b.signature then
						parts[#parts + 1] = { text = b.text or "", thought = true, thoughtSignature = b.signature }
					end
				elseif b.type == "text" and b.text ~= "" then
					parts[#parts + 1] = { text = b.text, thoughtSignature = same and b.signature or nil }
				elseif b.type == "tool_call" then
					names[b.id] = b.name
					local args = b.arguments
					if type(args) ~= "table" then
						args = {}
					end
					parts[#parts + 1] = {
						functionCall = { name = b.name, args = args },
						thoughtSignature = same and b.signature or nil,
					}
				end
			end
			push("model", parts)
		elseif m.role == "tool_result" then
			local texts = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					texts[#texts + 1] = b.text
				end
			end
			local response = m.is_error and { error = table.concat(texts, "\n") }
				or { output = table.concat(texts, "\n") }
			push("user", {
				{
					functionResponse = {
						name = m.tool_name or names[m.tool_call_id] or "tool",
						response = response,
					},
				},
			})
		end
	end
	return contents
end

function M.convert_tools(tools)
	if not tools or #tools == 0 then
		return nil
	end
	local decls = {}
	for _, t in ipairs(tools) do
		decls[#decls + 1] = { name = t.name, description = t.description, parametersJsonSchema = t.parameters }
	end
	return { { functionDeclarations = decls } }
end

function M.new_parser(sink)
	local P = { content = {}, usage = nil, finish = nil, n = 0 }

	local function last_of(kind)
		local b = P.content[#P.content]
		if b and b.type == kind then
			return b
		end
		b = kind == "thinking" and { type = "thinking", text = "" } or { type = "text", text = "" }
		P.content[#P.content + 1] = b
		return b
	end

	function P.feed(ev)
		local data = ev.data or ""
		if not data:match("%S") then
			return
		end
		local d = mare.json.decode(data)
		if type(d) ~= "table" then
			error({ message = "Google: malformed stream event", kind = "malformed_response" })
		end
		if d.error then
			P.error = d.error.message or mare.json.encode(d.error)
			return
		end
		local c = d.candidates and d.candidates[1]
		if c then
			for _, part in ipairs(c.content and c.content.parts or {}) do
				if part.functionCall then
					P.n = P.n + 1
					local fc = part.functionCall
					local id = fc.id or ("call_" .. P.n .. "_" .. mare.crypto.random_hex(3))
					sink({ type = "tool_call_start", id = id, name = fc.name })
					P.content[#P.content + 1] = {
						type = "tool_call",
						id = id,
						name = fc.name,
						arguments = fc.args or {},
						signature = part.thoughtSignature,
					}
				elseif part.text ~= nil then
					local kind = part.thought and "thinking" or "text"
					local b = last_of(kind)
					b.text = b.text .. part.text
					if part.thoughtSignature then
						b.signature = part.thoughtSignature
					end
					if part.text ~= "" then
						sink({ type = kind == "thinking" and "thinking_delta" or "text_delta", delta = part.text })
					end
				end
			end
			if type(c.finishReason) == "string" and c.finishReason ~= "" then
				P.finish = c.finishReason -- Google's end signal (pi google-generative-ai.ts:277)
			end
		end
		local u = d.usageMetadata
		if u then
			local cached = u.cachedContentTokenCount or 0
			P.usage = {
				input = (u.promptTokenCount or 0) - cached,
				output = (u.candidatesTokenCount or 0) + (u.thoughtsTokenCount or 0),
				cache_read = cached,
				cache_write = 0,
				reasoning = u.thoughtsTokenCount or 0,
			}
		end
	end

	function P.finish_message()
		if P.error then
			error({ message = "Google: " .. P.error })
		end
		if not P.finish then
			error({ message = "Google: stream closed before finishReason", kind = "stream_closed" })
		end
		local has_tool = false
		for _, b in ipairs(P.content) do
			if b.type == "tool_call" then
				has_tool = true
			end
		end
		-- truncation wins over tool calls: an incomplete response never runs tools (SPEC §3.6)
		local FILTERED = { SAFETY = true, RECITATION = true, PROHIBITED_CONTENT = true, BLOCKLIST = true, SPII = true }
		local stop = P.finish == "MAX_TOKENS" and "length"
			or (FILTERED[P.finish] and "filtered")
			or (has_tool and "tool_use" or "stop")
		return { role = "assistant", content = P.content, usage = P.usage or {}, stop_reason = stop }
	end

	return P
end

return {
	name = "provider-google",
	inject = { "llm" },
	config = { base_url = "https://generativelanguage.googleapis.com/v1beta" },
	M = M,
	apply = function(ctx, cfg)
		local llm = ctx.llm

		local function api_key()
			return llm:api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
		end

		local function stream(req, sink)
			local key = api_key()
			if not key then
				error({
					message = "Google is not configured: run /login google or set GEMINI_API_KEY",
					retryable = false,
				})
			end
			local model = req.model
			local body = {
				contents = M.convert_messages(req.messages),
				generationConfig = { maxOutputTokens = req.max_tokens or model.max_output },
			}
			if req.system and req.system ~= "" then
				body.systemInstruction = { parts = { { text = req.system } } }
			end
			body.tools = M.convert_tools(req.tools)
			if model.reasoning and req.effort then
				if req.effort == "off" then
					if not model.thinking_level then
						body.generationConfig.thinkingConfig = { thinkingBudget = 0 }
					end
				elseif model.thinking_level then
					body.generationConfig.thinkingConfig =
						{ includeThoughts = true, thinkingLevel = LEVELS[req.effort] or "high" }
				else
					body.generationConfig.thinkingConfig =
						{ includeThoughts = true, thinkingBudget = BUDGETS[req.effort] or 8192 }
				end
			end
			local url = ("%s/models/%s:streamGenerateContent?alt=sse"):format(
				llm:base_url("google", cfg.base_url),
				model.id
			)
			local ok, resp = pcall(mare.http.request, {
				method = "POST",
				url = url,
				json = body,
				cancel = req.cancel,
				headers = { ["x-goog-api-key"] = key, accept = "text/event-stream" },
				fresh = req.fresh_connection,
				idle_timeout_ms = req.idle_timeout_ms,
				header_timeout_ms = req.header_timeout_ms,
			})
			if not ok then
				error({ message = tostring(resp) })
			end
			if not resp.ok then
				error(llm:http_error("Google", resp, {
					overflow = OVERFLOW,
					map = function(err, api)
						-- RESOURCE_EXHAUSTED is a rate limit unless the wording says billing / account
						-- (decided by the shared classifier's limit words)
						if api.status == "RESOURCE_EXHAUSTED" then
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

		local efforts = { "off", "minimal", "low", "medium", "high", "xhigh" }
		llm:register_provider({
			warm_url = function()
				return (cfg.base_url or "https://generativelanguage.googleapis.com")
			end,
			name = "google",
			login = function()
				local key = ui.input({ title = "Gemini API key", secret = true })
				if key and key ~= "" then
					llm:auth_set("google", { type = "api_key", key = key })
				end
			end,
			login_label = "API key (aistudio.google.com)",
			default_model = "gemini-2.5-pro",
			default_context = 1048576,
			default_max_output = 65536,
			default_reasoning = true,
			is_configured = function()
				return llm:has_api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
			end,
			stream = stream,
			models = {
				{
					id = "gemini-3-pro-preview",
					name = "Gemini 3 Pro",
					context_window = 1048576,
					max_output = 65536,
					reasoning = true,
					thinking_level = true,
					efforts = { "low", "high" },
					cost = { input = 2, output = 12, cache_read = 0.2 },
				},
				{
					id = "gemini-2.5-pro",
					name = "Gemini 2.5 Pro",
					context_window = 1048576,
					max_output = 65536,
					reasoning = true,
					efforts = { "minimal", "low", "medium", "high", "xhigh" },
					cost = { input = 1.25, output = 10, cache_read = 0.125 },
				},
				{
					id = "gemini-2.5-flash",
					name = "Gemini 2.5 Flash",
					context_window = 1048576,
					max_output = 65536,
					reasoning = true,
					efforts = efforts,
					cost = { input = 0.3, output = 2.5, cache_read = 0.03 },
				},
			},
		})
	end,
}
