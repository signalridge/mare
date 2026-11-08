-- llm: provider registry, model catalog, effort levels, request retry.
--
-- Message format (provider-agnostic, pi-style):
--   user:        {role="user", content={ {type="text", text=...}, {type="image", data=, mime=} }}
--   assistant:   {role="assistant", content={ {type="thinking", text=, signature=}, {type="text", text=},
--                  {type="tool_call", id=, name=, arguments={...}} }, usage={input,output,cache_read,cache_write},
--                  stop_reason="stop"|"tool_use"|"length"|"error"|"aborted", error=, model=, provider=}
--   tool_result: {role="tool_result", tool_call_id=, tool_name=, content={ {type="text", text=} }, is_error=}
--
-- Provider contract: provider.stream(req, sink) -> assistant message
--   req  = {model, system, messages, tools, effort, cancel, session_id, max_tokens}
--   sink = function(ev) with ev.type in text_delta | thinking_delta | tool_call_start | tool_call_delta
--   errors: error({message=, retryable=bool, status=}) (a plain string is non-retryable)

local EFFORTS = { "off", "minimal", "low", "medium", "high", "xhigh" }

-- ---- error classification (SPEC §8.1 part one) ------------------------------------------------
-- One classifier for every provider, decided in order (pi `ai/src/utils/retry.ts:6-35`, MIT —
-- translated): user cancel → non-retryable limits → retryable → context (compaction). Providers
-- map their own error codes onto `kind`; anything unclassified falls back to the status and the
-- message wording below.

-- non-retryable account limits: structured codes or billing wording, never the bare word "quota"
-- (a per-minute token quota is a rate limit; Kimi `kimi-errors.ts`, jcode `failover.rs:96-104` gets
-- this wrong)
local LIMIT_WORDS = {
	"insufficient_quota",
	"exceeded_current_quota_error",
	"out of budget",
	"quota exceeded",
	"billing",
	"credit balance",
	"available balance",
	"monthly usage limit reached",
	"subscription_sharing_usage_limit_exceeded",
	"subscription_sharing_workplace_individual_usage_limit_exceeded",
	"goUsageLimitError",
	"freeusagelimiterror",
}
local RETRY_WORDS = {
	"overloaded",
	"server_busy",
	"servers are currently busy",
	"currently experiencing high demand",
	"model is at capacity",
	"rate limit",
	"rate_limit",
	"ratelimit",
	"too many requests",
	"temporarily unavailable",
	"service unavailable",
	"server error",
	"server_error",
	"internal error",
	"internal_error",
	"provider returned error",
	"upstream request failed",
	"upstream_stream_read_error",
	"stream was interrupted",
	"http2 stream failed",
	"http/2 stream failed",
	"network error",
	"network_error",
	"connection error",
	"connection refused",
	"connection reset",
	"connection lost",
	"other side closed",
	"fetch failed",
}
-- status codes as whole words only (pi #11057: not inside a request id or byte count)
local RETRY_STATUS_WORDS = { "408", "409", "429", "500", "502", "503", "504", "520", "524", "529" }

local FATAL_KINDS = {
	quota = true,
	usage_limit = true,
	invalid = true,
	refusal = true,
	fatal = true,
	auth = true,
	malformed_response = true,
	payload_too_large = true,
	retry_delay_too_long = true,
}
local RETRY_KINDS = {
	rate_limit = true,
	overloaded = true,
	server = true,
	transport = true,
	stream_closed = true,
}

local function has_word(m, w)
	return m:find("%f[%w]" .. w .. "%f[%W]") ~= nil
end

local function status_kind(status)
	if status == 429 then
		return "rate_limit"
	elseif status == 529 then
		return "overloaded"
	elseif status == 408 or status == 409 then
		return "transport"
	elseif status and status >= 500 then
		return "server"
	end
end

--- classify(err, cancelled) -> kind, retryable. `err` is a provider error table
--- ({message, status, kind, code, should_retry}) or any other error value.
local function classify(err, cancelled)
	if cancelled then
		return "aborted", false
	end
	local t = type(err) == "table" and err or { message = tostring(err) }
	local m = string.lower(tostring(t.message or ""))
	if t.kind == "context_overflow" then
		return "context_overflow", false
	end
	-- the server says so (pi provider-retry.ts:20-23: `x-should-retry` overrides the status)
	if t.should_retry == false then
		return t.kind or "fatal", false
	end
	if t.should_retry == true then
		return status_kind(t.status) or "server", true
	end
	if FATAL_KINDS[t.kind or ""] then
		return t.kind, false
	end
	-- a per-minute / per-second quota is a rate limit, not an exhausted account (SPEC §8.1)
	for _, w in ipairs({ "per minute", "per_minute", "perminute", "per second", "per_second" }) do
		if m:find(w, 1, true) then
			return "rate_limit", true
		end
	end
	for _, w in ipairs(LIMIT_WORDS) do
		if m:find(string.lower(w), 1, true) then
			return "quota", false
		end
	end
	if RETRY_KINDS[t.kind or ""] then
		return t.kind, true
	end
	-- core primitives prefix their errors (mare.http): sending / reading / unparseable streams
	if m:find("malformed_response:", 1, true) then
		return "malformed_response", false
	end
	if m:find("transport:", 1, true) then
		return "transport", true
	end
	local sk = status_kind(t.status)
	if sk then
		return sk, true
	end
	if t.status then
		return t.kind or "invalid", false
	end
	if t.retryable == true then
		return t.kind or "server", true
	end
	for _, w in ipairs(RETRY_WORDS) do
		if m:find(w, 1, true) then
			return (w:find("overload", 1, true) or w:find("capacity", 1, true) or w:find("busy", 1, true))
					and "overloaded"
				or ((w:find("rate", 1, true) or w:find("many", 1, true)) and "rate_limit" or "transport"),
				true
		end
	end
	for _, code in ipairs(RETRY_STATUS_WORDS) do
		if has_word(m, code) then
			return status_kind(tonumber(code)) or "server", true
		end
	end
	return t.kind or "fatal", false
end

--- "try again in 1.5s" / "in 20ms" — only meaningful for rate limits (Codex `responses.rs:598`)
local function retry_after_from_text(message)
	local m = string.lower(tostring(message or ""))
	local v, unit = m:match("try again in%s+([%d%.]+)%s*(m?s)")
	v = tonumber(v)
	if not v then
		return nil
	end
	return unit == "ms" and math.floor(v) or math.floor(v * 1000)
end

-- ---- history conversion on a mid-session model / provider switch (SPEC §5.3.1) ---------------
-- After pi `ai/src/api/transform-messages.ts` (MIT, translated) and Kimi `tool-call-id.ts` (MIT):
-- runs on a copy of the history for every request; the session keeps the original.

local function sanitize_id(id, max)
	local s = string.gsub(tostring(id or ""), "[^%w_%-]", "_")
	if max and #s > max then
		s = s:sub(1, max)
	end
	return s
end

--- ids valid as-is keep their value; the rest are sanitized and made unique (`_2`, `_3`, …)
local function id_map(messages, policy)
	local raw, seen = {}, {}
	local function add(id)
		if id and not seen[id] then
			seen[id] = true
			raw[#raw + 1] = id
		end
	end
	for _, m in ipairs(messages) do
		if m.role == "assistant" then
			for _, b in ipairs(m.content or {}) do
				if b.type == "tool_call" then
					add(b.id)
				end
			end
		elseif m.role == "tool_result" then
			add(m.tool_call_id)
		end
	end
	local map, used = {}, {}
	for _, id in ipairs(raw) do
		local n = sanitize_id(id, policy.max)
		if n == id and n ~= "" then
			map[id], used[n] = n, true
		end
	end
	for _, id in ipairs(raw) do
		if not map[id] then
			local base = sanitize_id(id, policy.max)
			if base == "" then
				base = "tool_call"
			end
			local cand, i = base, 1
			while used[cand] do
				i = i + 1
				local suffix = "_" .. i
				cand = (policy.max and base:sub(1, policy.max - #suffix) or base) .. suffix
			end
			map[id], used[cand] = cand, true
		end
	end
	return map
end

local function args_text(a)
	if type(a) ~= "table" then
		return tostring(a or "")
	end
	local ok, s = pcall(mare.json.encode, a)
	return ok and s or ""
end

--- transform_messages(messages, model, tools, id_policy) -> converted copy
---   - thinking from another model → plain text, never its signature (OpenAI reasoning likewise);
---     server-side raw blocks of another provider are dropped
---   - tool call ids normalized for the target provider (calls and results together)
---   - calls to tools that are no longer offered → "called X(args)" text, and their results → text
---   - images → "Attachment: <path>" text when the model takes no images
local function transform_messages(messages, model, tools, id_policy)
	local offered
	if tools then
		offered = {}
		for _, t in ipairs(tools) do
			offered[t.name] = true
		end
	end
	local no_images = model.images == false
	local map = id_map(messages, id_policy or {})
	local textified = {} -- tool call ids turned into text
	local function image_text(b)
		return {
			type = "text",
			text = b.path and ("Attachment: " .. b.path) or "(image omitted: model does not support images)",
		}
	end
	local out = {}
	for _, m in ipairs(messages) do
		if m.role == "assistant" then
			local same = (m.provider == nil or m.provider == model.provider) and (m.model == nil or m.model == model.id)
			local content = {}
			for _, b in ipairs(m.content or {}) do
				if b.type == "thinking" then
					if same then
						content[#content + 1] = b
					elseif b.text and b.text:match("%S") then
						content[#content + 1] = { type = "text", text = b.text }
					end
				elseif b.type == "tool_call" then
					if offered and not offered[b.name] then
						textified[b.id] = b.name
						content[#content + 1] = {
							type = "text",
							text = ("[called tool %s(%s) — no longer available]"):format(
								b.name,
								args_text(b.arguments)
							),
						}
					else
						local c = {}
						for k, v in pairs(b) do
							c[k] = v
						end
						c.id = map[b.id] or b.id
						if not same then
							c.signature = nil
						end
						content[#content + 1] = c
					end
				elseif b.type == "provider_raw" then
					if same then
						content[#content + 1] = b
					end
				else
					content[#content + 1] = b
				end
			end
			local c = {}
			for k, v in pairs(m) do
				c[k] = v
			end
			c.content = content
			out[#out + 1] = c
		elseif m.role == "tool_result" then
			local name = textified[m.tool_call_id]
			if name then
				local parts = {}
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" then
						parts[#parts + 1] = b.text
					elseif b.type == "image" then
						parts[#parts + 1] = image_text(b).text
					end
				end
				out[#out + 1] = {
					role = "user",
					content = {
						{ type = "text", text = ("[result of %s]\n%s"):format(name, table.concat(parts, "\n")) },
					},
				}
			else
				local c = {}
				for k, v in pairs(m) do
					c[k] = v
				end
				c.tool_call_id = map[m.tool_call_id] or m.tool_call_id
				if no_images then
					local content = {}
					for _, b in ipairs(m.content or {}) do
						content[#content + 1] = b.type == "image" and image_text(b) or b
					end
					c.content = content
				end
				out[#out + 1] = c
			end
		elseif m.role == "user" and no_images then
			local content = {}
			for _, b in ipairs(m.content or {}) do
				content[#content + 1] = b.type == "image" and image_text(b) or b
			end
			local c = {}
			for k, v in pairs(m) do
				c[k] = v
			end
			c.content = content
			out[#out + 1] = c
		else
			out[#out + 1] = m
		end
	end
	return out
end

-- idle budget multiplier per effort (jcode `provider/stream_timeout.rs:11-53`, MIT): high-effort
-- turns think silently for minutes
local IDLE_MULT = { high = 2, xhigh = 3, max = 4 }
local EFFORT_INDEX = {}
for i, e in ipairs(EFFORTS) do
	EFFORT_INDEX[e] = i
end

return {
	name = "llm",
	config_api = {
		--- mare.model { provider = "openai", id = "my-model", context_window = ..., cost = {...} }
		model = function(C, def)
			assert(type(def) == "table" and def.provider and def.id, "mare.model needs provider and id")
			C.models = C.models or {}
			local ref = def.provider .. "/" .. def.id
			C.models[ref] = C.models[ref] or {}
			for k, v in pairs(def) do
				if k ~= "provider" and k ~= "id" then
					C.models[ref][k] = v
				end
			end
		end,
		--- mare.provider(name, { base_url = ..., api_key = "ENV_NAME" | { cmd = {...} } | "literal" })
		provider = function(C, name, opts)
			C.providers = C.providers or {}
			C.providers[name] = C.providers[name] or {}
			for k, v in pairs(opts or {}) do
				C.providers[name][k] = v
			end
		end,
	},
	provide = { "llm" },
	config = {
		retries = 5,
		retry_base_ms = 1000,
		-- backoff cap; a server asking to wait longer than retry_after_max_ms fails at once
		-- (pi provider-retry.ts:41-50, dsh llm-retry:224-231: clamping only hits the 429 again)
		retry_max_ms = 60000,
		retry_after_max_ms = 60000,
		-- 529 / overloaded: retried, but fewer times (Anthropic usually recovers quickly)
		overloaded_retries = 3,
		-- no bytes at all for this long (heartbeats count) → transport error; scaled by effort.
		-- The same budget bounds the wait for response headers (jcode transport.rs)
		stream_idle_timeout_ms = 300000,
		-- a request that crashed mare this many times is not sent again (SPEC §3.6 part four)
		crash_limit = 3,
	},
	apply = function(ctx, cfg)
		local providers = {}
		local models = {}
		local overrides = (mare.config.models or {})
		local state = {
			model = mare.config.model,
			effort = mare.config.effort or "medium",
		}

		local llm = {}
		llm.EFFORTS = EFFORTS

		--- runtime choices persist to state.json (never written back to init.lua; SPEC §9)
		local state_path = mare.paths.state .. "/state.json"
		local function save_state(key, value)
			if mare.mode == "child" then
				return
			end
			local cur = mare.json.decode(mare.fs.read(state_path) or "") or {}
			cur[key] = value
			mare.fs.write(state_path, mare.json.encode(cur, { pretty = true }))
		end

		local function apply_overrides(m)
			local o = overrides[m.ref]
			if o then
				for k, v in pairs(o) do
					m[k] = v
				end
			end
			return m
		end

		function llm.register_provider(_, caller, p)
			providers[p.name] = p
			for _, m in ipairs(p.models or {}) do
				m.provider = p.name
				m.ref = p.name .. "/" .. m.id
				models[m.ref] = apply_overrides(m)
			end
			-- user-defined models for this provider: [models."provider/id"]
			for ref, o in pairs(overrides) do
				local prov, id = string.match(ref, "^([^/]+)/(.+)$")
				if prov == p.name and not models[ref] then
					local m = {
						id = id,
						name = o.name or id,
						provider = prov,
						ref = ref,
						context_window = 128000,
						max_output = 16384,
					}
					models[ref] = apply_overrides(m)
				end
			end
			caller:on_dispose(function()
				providers[p.name] = nil
				for ref, m in pairs(models) do
					if m.provider == p.name then
						models[ref] = nil
					end
				end
			end)
			ctx:emit("llm/providers-changed")
		end

		function llm.provider(_, _, name)
			return providers[name]
		end
		function llm.providers(_, _)
			local out = {}
			for _, p in pairs(providers) do
				out[#out + 1] = p
			end
			table.sort(out, function(a, b)
				return a.name < b.name
			end)
			return out
		end

		function llm.models(_, _)
			local out = {}
			for _, m in pairs(models) do
				if not m.hidden then
					out[#out + 1] = m
				end
			end
			table.sort(out, function(a, b)
				return a.ref < b.ref
			end)
			return out
		end

		function llm.resolve(_, _, ref)
			if not ref or ref == "" then
				return nil
			end
			if models[ref] then
				return models[ref]
			end
			-- bare id: first match across providers
			for _, m in pairs(models) do
				if m.id == ref then
					return m
				end
			end
			local prov, id = string.match(ref, "^([^/]+)/(.+)$")
			if prov and providers[prov] then
				local p = providers[prov]
				local m = {
					id = id,
					name = id,
					provider = prov,
					ref = ref,
					context_window = p.default_context or 128000,
					max_output = p.default_max_output or 16384,
					reasoning = p.default_reasoning,
				}
				return apply_overrides(m)
			end
			return nil
		end

		function llm.current(self, caller)
			local m = self:resolve(caller, state.model)
			if not m then
				-- fall back to the first provider that reports being configured
				for _, p in ipairs(self:providers(caller)) do
					if p.default_model and (not p.is_configured or p.is_configured()) then
						m = self:resolve(caller, p.name .. "/" .. p.default_model)
						if m then
							break
						end
					end
				end
			end
			return m
		end

		--- set_model(ref, opts?) — opts.save = false: this session only (restored on resume), the
		--- default in state.json stays as it is
		function llm.set_model(self, caller, ref, opts)
			local m = self:resolve(caller, ref)
			if not m then
				error("unknown model: " .. tostring(ref))
			end
			state.model = m.ref
			if not (opts and opts.save == false) then
				save_state("model", m.ref)
			end
			ctx:emit("llm/model-changed", { model = m, effort = self:effort(caller) })
			-- user-facing event for per-model settings: mare.on("model/changed", fn) (SPEC §9.1)
			ctx:emit("model/changed", { model = m, ref = m.ref, provider = m.provider, id = m.id })
			return m
		end

		function llm.clamp_effort(_, _, model, effort)
			effort = effort or state.effort
			if not model or not model.reasoning then
				return nil
			end
			local avail = model.efforts or { "low", "medium", "high" }
			local want = EFFORT_INDEX[effort] or EFFORT_INDEX.medium
			local best, bestd = nil, math.huge
			for _, e in ipairs(avail) do
				local d = math.abs((EFFORT_INDEX[e] or 4) - want)
				-- prefer the lower level on ties
				if d < bestd or (d == bestd and (EFFORT_INDEX[e] or 0) < (EFFORT_INDEX[best] or 0)) then
					best, bestd = e, d
				end
			end
			return best
		end

		function llm.effort(self, caller)
			return self:clamp_effort(caller, self:current(caller), state.effort) or state.effort
		end
		function llm.raw_effort(_, _)
			return state.effort
		end
		function llm.set_effort(self, caller, e, opts)
			if not EFFORT_INDEX[e] then
				error("unknown effort: " .. tostring(e))
			end
			state.effort = e
			if not (opts and opts.save == false) then
				save_state("effort", e)
			end
			ctx:emit("llm/model-changed", { model = self:current(caller), effort = self:effort(caller) })
		end

		llm.classify = function(_, _, err, cancelled)
			return classify(err, cancelled)
		end
		llm.transform_messages = function(_, _, messages, model, tools, policy)
			return transform_messages(messages, model, tools, policy)
		end
		llm.retry_after_from_text = function(_, _, message)
			return retry_after_from_text(message)
		end

		--- http_error(label, resp, opts?) -> error table for a non-2xx provider response (SPEC §8.1
		--- part one): the API's message / code / type, `Retry-After` (seconds, HTTP date,
		--- retry-after-ms — parsed by mare.http), `x-should-retry`, context overflow, 413 (token
		--- overflow vs request body too large, Kimi errors.ts:488-498), 401/403 → auth, other 4xx →
		--- invalid. `opts.overflow(msg, code)` adds provider wording; `opts.map(err, api_err)` lets
		--- the provider set `kind` from its own codes.
		function llm.http_error(_, _, label, resp, opts)
			opts = opts or {}
			local text = resp:text()
			local j = mare.json.decode(text)
			local api = {}
			if type(j) == "table" then
				if type(j.error) == "table" then
					api = j.error
				elseif type(j[1]) == "table" and type(j[1].error) == "table" then
					api = j[1].error -- Google returns an array
				end
			end
			local msg = api.message
				or (type(j) == "table" and type(j.error) == "string" and j.error)
				or (type(j) == "table" and j.detail and tostring(j.detail))
				or text
			local code = api.code ~= nil and tostring(api.code) or nil
			local status = resp.status
			local err = {
				message = ("%s %d: %s"):format(label, status, tostring(msg)),
				status = status,
				code = code,
				type = api.type or api.status,
				retry_after_ms = mare.http.retry_after(resp.headers or {}),
			}
			local xs = resp.headers and resp.headers["x-should-retry"]
			if xs == "true" then
				err.should_retry = true
			elseif xs == "false" then
				err.should_retry = false
			end
			local m = string.lower(tostring(msg))
			local overflow = code == "context_length_exceeded"
				or m:find("context window", 1, true)
				or m:find("context_length_exceeded", 1, true)
				or m:find("maximum context", 1, true)
				or m:find("prompt is too long", 1, true)
				or m:find("too many tokens", 1, true)
				or (opts.overflow and opts.overflow(msg, code))
			if overflow then
				err.kind = "context_overflow"
			elseif status == 413 then
				-- a body that is too large (images, attachments) is not a context overflow:
				-- compaction wouldn't help, dropping the attachments would
				err.kind = "payload_too_large"
				err.message = err.message
					.. " (the request body is too large — remove large images or attachments and retry)"
			elseif status == 401 or status == 403 then
				err.kind = "auth"
			end
			if opts.map then
				opts.map(err, api, j)
			end
			if not err.kind and status >= 400 and status < 500 and not status_kind(status) then
				err.kind = "invalid"
			end
			return err
		end
		local function err_text(err)
			if type(err) == "table" then
				return err.message or mare.json.encode(err)
			end
			return tostring(err)
		end

		--- fingerprint(req) -> the crash-guard key of a request (SPEC §3.6 part four): the stable
		--- request id when the caller has one (the agent generates it on the first submission and
		--- reuses it across network and crash retries, so the count accumulates across a resume);
		--- otherwise (one-off requests, e.g. summaries) session, model and the tail of the history.
		function llm.fingerprint(_, _, req)
			if type(req.request_id) == "string" and req.request_id ~= "" then
				return "req:" .. req.request_id
			end
			local msgs = req.messages or {}
			local tail = {}
			for i = math.max(1, #msgs - 3), #msgs do
				tail[#tail + 1] = msgs[i]
			end
			local ok, enc = pcall(mare.json.encode, tail)
			local model = req.model or {}
			return mare.crypto.sha256(table.concat({
				tostring(req.session_id or ""),
				tostring(model.ref or model.id or ""),
				tostring(#msgs),
				ok and enc or "",
			}, "\0"))
		end

		--- Stream a completion with retries (only before any content arrived).
		function llm.stream(self, caller, req, sink)
			local model = req.model or self:current(caller)
			if not model then
				error("no model configured — use /login and /model")
			end
			local p = providers[model.provider]
			if not p then
				error("provider not available: " .. tostring(model.provider))
			end
			-- the provider sees a converted copy; the caller's (session's) history is untouched
			do
				local copy = {}
				for k, v in pairs(req) do
					copy[k] = v
				end
				copy.messages = transform_messages(req.messages or {}, model, req.tools, p.tool_id_policy)
				-- every request of a session carries its id, auxiliary ones (summaries, titles)
				-- included: providers key per-session headers on it (opencode Go `x-opencode-session`)
				if copy.session_id == nil then
					local S = ctx:inject("session")
					local info = S and S.info and S:info()
					copy.session_id = info and info.id or nil
				end
				req = copy
			end
			req.model = model
			if req.effort == nil then
				req.effort = self:clamp_effort(caller, model, state.effort)
			end
			-- text streamed so far in the current attempt: an aborted / failed response keeps it,
			-- marked interrupted (dsh interruptedBlocks). Thinking and partial tool calls are not
			-- kept (unsigned thinking / cut-off arguments can't be replayed).
			local partial = {}
			local function partial_content()
				local out = {}
				for _, b in ipairs(partial) do
					if b.text ~= "" then
						out[#out + 1] = { type = "text", text = b.text }
					end
				end
				return out
			end
			local function failed(res, kind)
				local content = partial_content()
				return {
					role = "assistant",
					content = content,
					interrupted = #content > 0 or nil,
					stop_reason = "error",
					error = err_text(res),
					error_kind = kind or (type(res) == "table" and res.kind) or nil,
					model = model.id,
					provider = model.provider,
				}
			end
			local function aborted()
				local content = partial_content()
				return {
					role = "assistant",
					content = content,
					interrupted = #content > 0 or nil,
					stop_reason = "aborted",
					model = model.id,
					provider = model.provider,
				}
			end
			-- idle watchdog and header timeout for every provider (SPEC §8.1 part one)
			local idle = (cfg.stream_idle_timeout_ms or 300000) * (IDLE_MULT[req.effort or ""] or 1)
			req.idle_timeout_ms = req.idle_timeout_ms or idle
			req.header_timeout_ms = req.header_timeout_ms or idle
			-- crash guard (core, SPEC §3.6 part four): durably mark this request in flight; a mark a
			-- dead process left behind is one crash. Refuse to resend after crash_limit crashes.
			local fp = llm.fingerprint(nil, nil, req)
			local crashes = mare.crash.begin(fp)
			if crashes >= (cfg.crash_limit or 3) then
				local res = failed({
					message = (
						"this request crashed mare %d times in a row; it is not sent again automatically — "
						.. "change the last message, /model or /compact, then retry"
					):format(crashes),
					kind = "crash_limit",
				}, "crash_limit")
				ctx:emit("llm/crash-limit", { crashes = crashes, fingerprint = fp })
				return res
			end
			-- network retries and crash retries share one attempt count (SPEC §3.6 part four, pi
			-- durable): a resumed request starts from the attempts it already used
			local attempt, overloaded = math.max(0, math.floor(tonumber(req.attempt) or 0)), 0
			local auth_refreshed = false
			local function attempts()
				while true do
					-- nothing is committed before the provider's end signal: a failed attempt's partial
					-- text and tool-call deltas are discarded and the UI is reset (jcode RetryRollback,
					-- dsh transport-recovery.spec.ts:192-215)
					local emitted = false
					partial = {}
					local function wrapped(ev)
						emitted = true
						if ev.type == "text_delta" then
							local last = partial[#partial]
							if not last or last.id ~= ev.id then
								last = { id = ev.id, text = "" }
								partial[#partial + 1] = last
							end
							last.text = last.text .. (ev.delta or "")
						end
						if sink then
							sink(ev)
						end
					end
					local ok, res = pcall(p.stream, req, wrapped)
					if
						ok
						and res
						and #(res.content or {}) == 0
						and res.stop_reason ~= "aborted"
						and res.stop_reason ~= "filtered"
						and res.stop_reason ~= "paused"
					then
						-- a clean end with no content is transient (dsh error.ts:42, Kimi errors.ts:152);
						-- an empty answer the content filter produced is not (Kimi :217-221)
						ok, res = false, { message = "empty response from model", kind = "server" }
					end
					if ok then
						if res.stop_reason == "aborted" and #(res.content or {}) == 0 then
							res.content = partial_content()
							res.interrupted = #res.content > 0 or nil
						end
						res.model = res.model or model.id
						res.provider = res.provider or model.provider
						return res
					end
					local cancelled = req.cancel and req.cancel:is_cancelled()
					local kind, retryable = classify(res, cancelled)
					if kind == "aborted" then
						return aborted()
					end
					-- a key helper's key was rejected: run the helper again once (Codex
					-- external_bearer: a 401 forces a refresh)
					local kc = ((mare.config.providers or {})[model.provider] or {}).api_key
					if kind == "auth" and not auth_refreshed and type(kc) == "table" and kc.cmd then
						auth_refreshed = true
						llm.invalidate_api_key(llm, nil, model.provider)
						goto next_attempt
					end
					attempt = attempt + 1
					if kind == "overloaded" then
						overloaded = overloaded + 1
					end
					if
						not retryable
						or attempt > cfg.retries
						or (kind == "overloaded" and overloaded > (cfg.overloaded_retries or 3))
					then
						return failed(res, kind)
					end
					local server_ms = type(res) == "table" and res.retry_after_ms or nil
					if not server_ms and kind == "rate_limit" then
						server_ms = retry_after_from_text(type(res) == "table" and res.message)
					end
					local delay
					if server_ms then
						if server_ms > (cfg.retry_after_max_ms or 60000) then
							return failed({
								message = ("the server asked to wait %ds before retrying (limit %ds): %s"):format(
									math.ceil(server_ms / 1000),
									math.ceil((cfg.retry_after_max_ms or 60000) / 1000),
									err_text(res)
								),
								kind = "retry_delay_too_long",
							}, "retry_delay_too_long")
						end
						delay = server_ms
					else
						-- exponential backoff with symmetric ±10% jitter, clamped at the cap (dsh
						-- llm-retry:59-64, Codex codex-client/src/retry.rs)
						local cap = cfg.retry_max_ms
						local base = math.min(cfg.retry_base_ms * 2 ^ (attempt - 1), cap)
						delay = math.min(base * (0.9 + math.random() * 0.2), cap)
					end
					-- a transport failure retries on a new connection, not a pooled one (jcode)
					if kind == "transport" or kind == "stream_closed" then
						req.fresh_connection = true
					end
					-- the caller records the new attempt (request marker) before it is sent
					if req.on_attempt then
						local okr, perr = pcall(req.on_attempt, attempt)
						if not okr or perr == false then
							return failed(
								{ message = "session write failed before a retry", kind = "persist" },
								"persist"
							)
						end
					end
					ctx:emit("llm/retry", {
						attempt = attempt,
						delay_ms = delay,
						error = err_text(res),
						kind = kind,
						reset = emitted,
					})
					if not mare.task.sleep(delay, req.cancel) then
						return aborted()
					end
					::next_attempt::
				end
			end
			local ok, res = pcall(attempts)
			pcall(mare.crash.finish, fp)
			if not ok then
				error(res, 0)
			end
			return res
		end

		--- Provider-side compaction (SPEC §5.5.1: OpenAI /responses/compact). Returns
		--- {items, model, provider} | nil, err ("unsupported" when the provider has none).
		function llm.compact_remote(self, caller, req)
			local model = req.model or self:current(caller)
			local p = model and providers[model.provider]
			if not (p and p.compact) or model.remote_compact == false then
				return nil, "unsupported", "unsupported"
			end
			req.model = model
			if req.effort == nil then
				req.effort = self:clamp_effort(caller, model, state.effort)
			end
			local ok, res, err, kind = pcall(p.compact, req)
			if not ok then
				return nil, type(res) == "table" and (res.message or mare.json.encode(res)) or tostring(res), "server"
			end
			if not res then
				-- kind: "cancelled" / "policy" stop compaction; anything else falls back to local
				return nil, err or "remote compaction failed", kind or "server"
			end
			res.provider = model.provider
			res.model = res.model or model.id
			return res
		end

		--- Non-streaming convenience: returns assistant message.
		function llm.complete(self, caller, req)
			return self:stream(caller, req, nil)
		end

		--- Plain text of an assistant message.
		function llm.text_of(_, _, msg)
			local out = {}
			for _, b in ipairs(msg and msg.content or {}) do
				if b.type == "text" then
					out[#out + 1] = b.text
				end
			end
			return table.concat(out)
		end

		--- auth.json helpers shared by providers (pi-style, mode 0600).
		function llm.auth_get(_, _, key)
			-- a credential file other users can read is refused, not used (dsh credentials-local)
			local st = mare.fs.stat(mare.paths.auth)
			if st and st.mode and st.mode & 63 ~= 0 then -- 63 = 0o077
				error(
					("%s is readable by other users (mode %o): refusing to use it — run `mare doctor --fix` (or chmod 600)"):format(
						mare.paths.auth,
						st.mode
					),
					0
				)
			end
			local s = mare.fs.read(mare.paths.auth)
			if not s then
				return nil
			end
			local t = mare.json.decode(s) or {}
			return t[key]
		end
		function llm.auth_set(_, _, key, value)
			local s = mare.fs.read(mare.paths.auth)
			local t = s and mare.json.decode(s) or {}
			t[key] = value
			assert(
				mare.fs.write(mare.paths.auth, mare.json.encode(t, { pretty = true }), { mode = 384, atomic = true })
			)
		end

		--- provider settings from init.lua: mare.provider(name, { base_url =, api_key = })
		local function provider_cfg(name)
			return (mare.config.providers or {})[name] or {}
		end
		function llm.base_url(_, _, name, default)
			return provider_cfg(name).base_url or default
		end

		local key_cache = {}
		local key_locks = {}
		--- invalidate_api_key(provider): the next api_key() runs the key helper again (after a 401)
		function llm.invalidate_api_key(_, _, name)
			key_cache[name] = nil
		end
		local function is_env_name(s)
			return type(s) == "string" and string.match(s, "^[A-Z][A-Z0-9_]*$") ~= nil
		end

		--- api_key(provider, default_env_names) -> key | nil
		--- order: init.lua api_key (ENV_NAME | {cmd = {...}} | literal) → env defaults → auth.json
		function llm.api_key(_, _, name, envs)
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				-- key helper (apiKeyHelper; Codex login/src/auth/external_bearer.rs:28-70): one run at
				-- a time (later callers wait for it), cached until `refresh_interval_ms` passes or the
				-- helper's own `expires_at` (JSON output {key|token, expires_at}); a 401 drops the cache
				-- (invalidate_api_key) so the next call runs it again
				local l = key_locks[name]
				if not l then
					local tx, rx = mare.task.channel()
					tx:send(true)
					l = { tx = tx, rx = rx }
					key_locks[name] = l
				end
				l.rx:recv()
				local ok, res = pcall(function()
					local c = key_cache[name]
					local now = mare.task.now()
					if c and c.expires and now >= c.expires then
						c = nil
					end
					if c == nil then
						local cmd = k.cmd
						local r = mare.proc.run({ cmd = cmd[1], args = { table.unpack(cmd, 2) }, timeout_ms = 30000 })
						local out = r.success and string.match(r.stdout or "", "^%s*(.-)%s*$") or ""
						local key, expires = out, nil
						local j = out:sub(1, 1) == "{" and mare.json.decode(out) or nil
						if type(j) == "table" then
							key = j.key or j.token or j.access_token or ""
							expires = tonumber(j.expires_at) and tonumber(j.expires_at) * 1000 or nil
						end
						if k.refresh_interval_ms then
							local by = now + k.refresh_interval_ms
							expires = expires and math.min(expires, by) or by
						end
						if key == "" then
							ctx:log("warn", ("api_key command for %s failed: %s"):format(name, r.stderr or ""))
							c = { key = false, expires = now + 5000 } -- don't hammer a broken helper
						else
							c = { key = key, expires = expires }
						end
						key_cache[name] = c
					end
					return c.key
				end)
				l.tx:send(true)
				if not ok then
					error(res, 0)
				end
				if res then
					return res
				end
			elseif is_env_name(k) then
				local v = mare.env(k)
				if v and v ~= "" then
					return v
				end
			elseif type(k) == "string" and k ~= "" then
				return k
			end
			for _, e in ipairs(envs or {}) do
				local v = mare.env(e)
				if v and v ~= "" then
					return v
				end
			end
			local a = llm.auth_get(llm, nil, name)
			return a and a.key or nil
		end

		--- like api_key but never runs a command (for cheap "is configured" checks)
		function llm.has_api_key(_, _, name, envs)
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				return not (key_cache[name] and key_cache[name].key == false)
			end
			if is_env_name(k) then
				if mare.env(k) then
					return true
				end
			elseif type(k) == "string" and k ~= "" then
				return true
			end
			for _, e in ipairs(envs or {}) do
				if mare.env(e) then
					return true
				end
			end
			return llm.auth_get(llm, nil, name) ~= nil
		end

		-- ui/ready: warm the current provider's connection (DNS + TLS into the shared pool) so the
		-- first request saves a round trip; never on the startup path (SPEC §3.2.1, §6.7)
		ctx:on("ui/ready", function()
			local m = llm.current(llm, ctx)
			local p = m and providers[m.provider]
			local url = p and p.warm_url and p.warm_url()
			if url then
				pcall(mare.http.request, { method = "HEAD", url = url, timeout_ms = 5000 })
			end
		end)

		-- mare.o.model / mare.o.effort = ... take effect immediately (SPEC §9.1)
		ctx:on("option/changed", function(ev)
			if ev.name == "model" and type(ev.value) == "string" and ev.value ~= state.model then
				local ok, err = pcall(llm.set_model, llm, ctx, ev.value)
				if not ok then
					ctx:log("warn", "mare.o.model: " .. tostring(err))
				end
			elseif ev.name == "effort" and type(ev.value) == "string" and ev.value ~= state.effort then
				local ok, err = pcall(llm.set_effort, llm, ctx, ev.value)
				if not ok then
					ctx:log("warn", "mare.o.effort: " .. tostring(err))
				end
			end
		end)

		ctx:provide("llm", llm)
	end,
}
