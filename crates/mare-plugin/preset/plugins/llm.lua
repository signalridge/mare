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

-- `max` is above xhigh (DeepSeek V4: low|high|max); a request is clamped to the model's own
-- `efforts`, so a model that declares max gets max, never high (pi had that collapse)
local EFFORTS = { "off", "minimal", "low", "medium", "high", "xhigh", "max" }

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
	-- too many / too large images (SPEC §5.5.1): not retried as is — the agent offloads images
	-- to files first (the compact plugin's offload stage), then sends again
	image_limit = true,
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
		--- `alias = "fast"` also names it: `/model fast`, `--model fast`, `fallback_models`
		--- (SPEC §3.3.2; Claude Code / Kimi `models.<alias>`)
		model = function(C, def)
			assert(type(def) == "table" and def.provider and def.id, "mare.model needs provider and id")
			C.models = C.models or {}
			local ref = def.provider .. "/" .. def.id
			C.models[ref] = C.models[ref] or {}
			for k, v in pairs(def) do
				if k ~= "provider" and k ~= "id" and k ~= "alias" then
					C.models[ref][k] = v
				end
			end
			if type(def.alias) == "string" and def.alias ~= "" then
				C.model_aliases = C.model_aliases or {}
				C.model_aliases[def.alias] = ref
			end
		end,
		--- mare.provider(name, { base_url = ..., api_key = "ENV_NAME" | { cmd = {...} } | "literal",
		---   headers = { name = value (same forms) }, query_params = {...}, retries = n,
		---   stream_idle_timeout_ms = n, connect_timeout_ms = n, wire_api = "responses" | "chat",
		---   login_hint = "...", proxy = "http://..." }) — SPEC §3.3.2. A name that isn't a builtin
		--- provider (with a base_url) defines a new one: two accounts of one service are two names.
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
		-- backoff 0.5s doubling to an 8s cap (pi provider-retry.ts:67); a server asking to wait
		-- longer than retry_after_max_ms fails at once (pi provider-retry.ts:41-50, dsh
		-- llm-retry:224-231: clamping only hits the 429 again)
		retry_base_ms = 500,
		retry_max_ms = 8000,
		retry_after_max_ms = 60000,
		-- 529 / overloaded: retried, but fewer times (Anthropic usually recovers quickly)
		overloaded_retries = 3,
		-- no bytes at all for this long (heartbeats count) → transport error; scaled by effort.
		-- The same budget bounds the wait for response headers (jcode transport.rs)
		stream_idle_timeout_ms = 300000,
		-- size caps on SSE streams: a line, or an event's lines together, longer than this is a
		-- malformed_response (not retried); the idle watchdog alone never ends an endless line
		sse_max_line_bytes = 16 * 1024 * 1024,
		sse_max_event_bytes = 16 * 1024 * 1024,
		-- a request that crashed mare this many times is not sent again (SPEC §3.6 part four)
		crash_limit = 3,
		-- model catalogue (SPEC §4): providers with `list_models` have their listed models cached
		-- in <state>/models-cache/<provider>.json; read at registration, refreshed in the
		-- background after ui/ready when older than this; the static table stays the fallback
		catalog_refresh_ms = 24 * 3600 * 1000,
		-- opening /model refreshes the configured providers' lists older than this (SPEC §3.3.2)
		catalog_open_refresh_ms = 10 * 60 * 1000,
		-- model metadata (price, input modalities, reasoning, limits) merged into listed models
		-- (SPEC §3.3.2): fetched with the catalogue, trimmed to the registered providers and cached
		-- in <state>/models-cache/models.dev.json; false turns it off
		models_dev = true,
		models_dev_url = "https://models.dev/api.json",
	},
	apply = function(ctx, cfg)
		local providers = {}
		local models = {}
		local overrides = (mare.config.models or {})
		local state = {
			model = mare.config.model,
			effort = mare.config.effort or "medium",
			-- models picked with set_model, most recent first (state.json `recent_models`)
			recent = type(mare.config.recent_models) == "table" and mare.config.recent_models or {},
		}

		-- shared built-in helpers; runtime choices (model, effort) persist to state.json through
		-- lib.save_state, never written back to init.lua (SPEC §9)
		local lib = require("mare_lib")

		local llm = {}
		llm.EFFORTS = EFFORTS

		local function apply_overrides(m)
			local o = overrides[m.ref]
			if o then
				for k, v in pairs(o) do
					m[k] = v
				end
			end
			return m
		end

		-- model catalogue: listed models only add to the static table (never replace an entry)
		local catalog_dir = mare.paths.state .. "/models-cache"
		local function catalog_path(name)
			return ("%s/%s.json"):format(catalog_dir, (name:gsub("[^%w_%-]", "_")))
		end
		local function read_catalog(name)
			local ok, j = pcall(function()
				return mare.json.decode(mare.fs.read(catalog_path(name)) or "")
			end)
			return ok and type(j) == "table" and type(j.models) == "table" and j or nil
		end
		--- a listed model keeps what the listing (merged with models.dev) says — reasoning, efforts,
		--- input modalities, price, limits; only what nobody knows gets the conservative defaults.
		--- A static entry is never replaced; an earlier listed one is (fresher metadata).
		local function add_listed(p, list)
			local added = 0
			for _, l in ipairs(list or {}) do
				local ref = type(l) == "table" and type(l.id) == "string" and (p.name .. "/" .. l.id)
				if ref and (not models[ref] or models[ref].listed) then
					if not models[ref] then
						added = added + 1
					end
					models[ref] = apply_overrides({
						id = l.id,
						name = l.name or l.id,
						provider = p.name,
						ref = ref,
						listed = true,
						context_window = tonumber(l.context_window) or p.default_context or 128000,
						max_output = tonumber(l.max_output) or p.default_max_output or 16384,
						reasoning = l.reasoning,
						efforts = type(l.efforts) == "table" and l.efforts or nil,
						input = type(l.input) == "table" and l.input or nil,
						cost = type(l.cost) == "table" and l.cost or nil,
					})
				end
			end
			return added
		end

		-- models.dev (SPEC §3.3.2; the source pi / opencode use for their catalogues): only read
		-- when a provider list is refreshed (background), never on the startup path
		local mdev_path = catalog_dir .. "/models.dev.json"
		local mdev_mem
		local function models_dev(force)
			if cfg.models_dev == false then
				return nil
			end
			local c = mdev_mem
			if not c then
				local ok, j = pcall(function()
					return mare.json.decode(mare.fs.read(mdev_path) or "")
				end)
				c = ok and type(j) == "table" and type(j.providers) == "table" and j or nil
			end
			local age = c and (os.time() - (tonumber(c.fetched_at) or 0)) * 1000 or math.huge
			-- development builds (tests) don't reach the real models.dev unless pointed elsewhere
			local default_url = cfg.models_dev_url == "https://models.dev/api.json"
			if (force or age >= (cfg.catalog_refresh_ms or 0)) and not (mare.debug_build and default_url) then
				local ok, r = pcall(mare.http.request, { method = "GET", url = cfg.models_dev_url, timeout_ms = 15000 })
				local j = ok and r.ok and r:json()
				if type(j) == "table" then
					local trimmed = {}
					for _, p in pairs(providers) do
						local pid = p.models_dev or p.name
						local pv = j[pid]
						if type(pv) == "table" and type(pv.models) == "table" then
							local ms = {}
							for id, e in pairs(pv.models) do
								if type(e) == "table" then
									ms[id] = {
										name = e.name,
										reasoning = e.reasoning,
										limit = e.limit,
										input = type(e.modalities) == "table" and e.modalities.input or nil,
										cost = e.cost,
									}
								end
							end
							trimmed[pid] = ms
						end
					end
					c = { fetched_at = os.time(), providers = trimmed }
					if mare.mode ~= "child" then
						pcall(mare.fs.write, mdev_path, mare.json.encode(c), { atomic = true })
					end
				elseif not ok or not (r and r.ok) then
					ctx:log("info", "models.dev: " .. tostring(ok and r.status or r))
				end
			end
			mdev_mem = c
			return c
		end
		--- fill what a listing didn't say from a models.dev entry (never overriding the listing)
		local function enrich(l, e)
			if type(e) ~= "table" then
				return
			end
			local lim = type(e.limit) == "table" and e.limit or {}
			l.name = l.name or (type(e.name) == "string" and e.name or nil)
			l.context_window = l.context_window or tonumber(lim.context)
			l.max_output = l.max_output or tonumber(lim.output)
			if l.reasoning == nil and e.reasoning ~= nil then
				l.reasoning = e.reasoning == true
			end
			if l.input == nil and type(e.input) == "table" then
				local inp = {}
				for _, x in ipairs(e.input) do
					if x == "text" or x == "image" then
						inp[#inp + 1] = x
					end
				end
				l.input = #inp > 0 and inp or nil
			end
			if l.cost == nil and type(e.cost) == "table" then
				l.cost = {
					input = tonumber(e.cost.input),
					output = tonumber(e.cost.output),
					cache_read = tonumber(e.cost.cache_read),
					cache_write = tonumber(e.cost.cache_write),
				}
			end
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
			if p.list_models then
				local c = read_catalog(p.name)
				add_listed(p, c and c.models)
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

		--- why provider `name` is missing when its plugin failed or is disabled (SPEC §3.3), else nil
		local function provider_failure(name)
			if providers[name] then
				return nil
			end
			local pf = require("llm.provider_failure")
			local failed = mare._plugin_failures and #mare._plugin_failures() > 0 and pf(name)
			return failed or pf.disabled(name)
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

		--- model aliases (SPEC §3.3.2): `mare.model{ alias = "fast", ... }` first, then the built-in
		--- family names, each pointing at the newest model of that family the catalogue knows
		--- (Claude Code `sonnet` / `opus` / `haiku`)
		local BUILTIN_ALIASES = {
			sonnet = { provider = "anthropic", family = "sonnet" },
			opus = { provider = "anthropic", family = "opus" },
			haiku = { provider = "anthropic", family = "haiku" },
		}
		local function version_key(id)
			local out = {}
			for n in id:gmatch("%d+") do
				-- a date suffix (20250514) is not a version number
				if #n < 8 then
					out[#out + 1] = tonumber(n)
				end
			end
			return out
		end
		local function newer_version(a, b)
			local x, y = version_key(a), version_key(b)
			for i = 1, math.max(#x, #y) do
				if (x[i] or -1) ~= (y[i] or -1) then
					return (x[i] or -1) > (y[i] or -1)
				end
			end
			return a < b
		end
		function llm.alias_target(_, _, name)
			local user = (mare.config.model_aliases or {})[name]
			if type(user) == "string" then
				return user
			end
			local b = BUILTIN_ALIASES[name]
			if not b then
				return nil
			end
			local best
			for _, m in pairs(models) do
				if
					m.provider == b.provider
					and not m.hidden
					and m.id:find("%f[%w]" .. b.family .. "%f[%W]")
					and (not best or newer_version(m.id, best.id))
				then
					best = m
				end
			end
			return best and best.ref or nil
		end
		function llm.aliases(_, caller)
			local out = {}
			for a in pairs(BUILTIN_ALIASES) do
				out[a] = llm.alias_target(llm, caller, a)
			end
			for a, ref in pairs(mare.config.model_aliases or {}) do
				out[a] = ref
			end
			return out
		end

		function llm.resolve(_, caller, ref)
			if not ref or ref == "" then
				return nil
			end
			if models[ref] then
				return models[ref]
			end
			local target = llm.alias_target(llm, caller, ref)
			if target and target ~= ref then
				return llm.resolve(llm, caller, target)
			end
			local prov, id = string.match(ref, "^([^/]+)/(.+)$")
			-- a model whose provider plugin failed at startup or is disabled stays selectable
			-- (config, /model, a resumed session) instead of silently falling back to another
			-- provider; requests with it are refused by the request/ready vote below (SPEC §3.3) —
			-- also before a bare id of another provider matches (openrouter lists
			-- `anthropic/claude-…`)
			local why = prov and provider_failure(prov)
			if why then
				return apply_overrides({
					id = id,
					name = id,
					provider = prov,
					ref = ref,
					context_window = 128000,
					max_output = 16384,
					unavailable = why,
				})
			end
			-- bare id: first match across providers
			for _, m in pairs(models) do
				if m.id == ref then
					return m
				end
			end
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
				lib.save_state(ctx, "model", m.ref, true)
				-- most recent first, at most 8 (the model-cycle key's list without favorites)
				local recent = { m.ref }
				for _, r in ipairs(state.recent) do
					if r ~= m.ref and #recent < 8 then
						recent[#recent + 1] = r
					end
				end
				state.recent = recent
				lib.save_state(ctx, "recent_models", recent, true)
			end
			ctx:emit("llm/model-changed", { model = m, effort = self:effort(caller) })
			-- user-facing event for per-model settings: mare.on("model/changed", fn) (SPEC §9.1)
			ctx:emit("model/changed", { model = m, ref = m.ref, provider = m.provider, id = m.id })
			return m
		end

		--- recent() -> refs of recently chosen models, most recent first
		function llm.recent(_, _)
			return { table.unpack(state.recent) }
		end

		function llm.clamp_effort(_, _, model, effort)
			effort = effort or state.effort
			if not model or not model.reasoning then
				return nil
			end
			-- a model's explicit mapping wins over the nearest-level rule (DeepSeek V4: its real
			-- levels are low|high|max and its own API reads xhigh as max — not "the lower on a tie")
			local mapped = model.effort_map and model.effort_map[effort]
			if mapped then
				return mapped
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
				lib.save_state(ctx, "effort", e, true)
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
			return lib.retry_after_from_text(message)
		end

		--- close_response(resp): release a provider response's connection now instead of at GC. A
		--- response without `close` (a transport plugin's, a reused WebSocket) is left alone.
		function llm.close_response(_, _, resp)
			if resp == nil then
				return
			end
			local okc, close = pcall(function()
				return resp.close
			end)
			if okc and type(close) == "function" then
				pcall(close, resp)
			end
		end
		--- with_response(resp, fn) -> fn(resp)'s results; the response is closed on every exit —
		--- normal end, error, cancel — and errors are re-raised unchanged (Codex
		--- codex-api/src/sse/responses.rs:505-523 drops the stream on each exit path).
		function llm.with_response(_, _, resp, fn)
			local r = table.pack(pcall(fn, resp))
			llm.close_response(nil, nil, resp)
			if not r[1] then
				error(r[2], 0)
			end
			return table.unpack(r, 2, r.n)
		end

		-- the provider-independent part of an API error's kind: too many / too large images,
		-- context overflow, 413, auth, the provider's own codes (`opts.map`), other 4xx → invalid
		local function api_kind(err, msg, code, status, api, j, opts)
			local m = string.lower(tostring(msg))
			-- the provider's image wording (`opts.image_limit`) is checked first: "too many images"
			-- is neither a context overflow nor a rate limit ("too many")
			if opts.image_limit and opts.image_limit(msg, code) then
				err.kind = "image_limit"
				return
			end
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
			if not err.kind and status and status >= 400 and status < 500 and not status_kind(status) then
				err.kind = "invalid"
			end
		end

		--- http_error(label, resp, opts?) -> error table for a non-2xx provider response (SPEC §8.1
		--- part one): the API's message / code / type, `Retry-After` (seconds, HTTP date,
		--- retry-after-ms — parsed by mare.http), `x-should-retry`, context overflow, 413 (token
		--- overflow vs request body too large, Kimi errors.ts:488-498), 401/403 → auth, other 4xx →
		--- invalid. `opts.overflow(msg, code)` adds provider wording; `opts.map(err, api_err)` lets
		--- the provider set `kind` from its own codes.
		function llm.http_error(_, _, label, resp, opts)
			opts = opts or {}
			-- a failed body read (reset, idle) raises a retryable `transport:` error
			local text = llm.with_response(nil, nil, resp, function()
				return resp:text()
			end)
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
			api_kind(err, msg, code, status, api, j, opts)
			return err
		end

		--- stream_error(label, e, opts?) -> error table for an error event inside a 200 stream
		--- (Anthropic `error`, Google / Chat Completions `{"error": …}`): its code / type / status
		--- go through the same mapping as http_error (Codex codex-api/src/sse/responses.rs:388-417
		--- classifies response.failed by code), so e.g. a mid-stream 429 stays a rate limit.
		function llm.stream_error(_, _, label, e, opts)
			opts = opts or {}
			e = type(e) == "table" and e or { message = tostring(e) }
			local msg = e.message or mare.json.encode(e)
			local code = e.code ~= nil and tostring(e.code) or nil
			-- an HTTP status, given as `status` or as a numeric `code` (Google: code 429)
			local sn = tonumber(e.status) or tonumber(e.code)
			local status = sn and math.tointeger(sn) or nil
			if status and (status < 100 or status > 599) then
				status = nil
			end
			local etype = e.type
			if etype == nil and type(e.status) == "string" and not tonumber(e.status) then
				etype = e.status -- Google: "RESOURCE_EXHAUSTED"
			end
			local err = {
				message = status and ("%s %d: %s"):format(label, status, tostring(msg))
					or ("%s: %s"):format(label, tostring(msg)),
				status = status,
				code = code,
				type = etype,
				retry_after_ms = lib.retry_after_from_text(msg),
			}
			api_kind(err, msg, code, status, e, nil, opts)
			return err
		end
		local function err_text(err)
			if type(err) == "table" then
				return err.message or mare.json.encode(err)
			end
			return tostring(err)
		end

		-- crash-guard marks this process holds (fingerprint -> requests in flight). A clean close
		-- (dispose: exit, /reload) ends them with `release`: the turn was cut off, mare didn't
		-- crash, so the next `begin` of the same request must not count one (SPEC §3.6 part four;
		-- the count of earlier real crashes is kept)
		local inflight = {}
		ctx:on_dispose(function()
			local fps = inflight
			inflight = {}
			for fp in pairs(fps) do
				local ok, err = pcall(mare.crash.release, fp)
				if not ok then
					ctx:log("warn", "crash guard: " .. tostring(err))
				end
			end
		end)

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
			local readiness = require("llm.readiness")
			if not model then
				error(readiness.no_model(), 0)
			end
			local p = providers[model.provider]
			if not p then
				error("provider not available: " .. tostring(model.provider))
			end
			-- per-provider retries and timeouts (mare.provider{ retries, stream_idle_timeout_ms })
			local pcfg = (mare.config.providers or {})[model.provider] or {}
			local retries = tonumber(pcfg.retries) or cfg.retries
			-- missing credentials: say how to provide them for this frontend (headless: `mare login`
			-- or the variable, not /login) or the provider's `login_hint` (SPEC §3.3.2); a key
			-- command is always tried. The agent's prompts are refused earlier, by request/ready.
			local missing = readiness.missing_credentials(p, pcfg, function(name)
				return llm.how_to_login(llm, caller, name)
			end)
			if missing then
				return {
					role = "assistant",
					content = {},
					stop_reason = "error",
					error = missing,
					error_kind = "auth",
					model = model.id,
					provider = model.provider,
				}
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
			local idle = (tonumber(pcfg.stream_idle_timeout_ms) or cfg.stream_idle_timeout_ms or 300000)
				* (IDLE_MULT[req.effort or ""] or 1)
			req.idle_timeout_ms = req.idle_timeout_ms or idle
			req.header_timeout_ms = req.header_timeout_ms or idle
			req.sse_max_line_bytes = req.sse_max_line_bytes or cfg.sse_max_line_bytes
			req.sse_max_event_bytes = req.sse_max_event_bytes or cfg.sse_max_event_bytes
			-- crash guard (core, SPEC §3.6 part four): durably mark this request in flight; a mark a
			-- dead process left behind is one crash. Refuse to resend after crash_limit crashes.
			local fp = llm.fingerprint(nil, nil, req)
			-- a state directory that can't be written degrades the guard, not every request
			local guarded, crashes = pcall(mare.crash.begin, fp)
			if not guarded then
				ctx:log("warn", "crash guard unavailable, request sent unguarded: " .. tostring(crashes))
				crashes = 0
			else
				inflight[fp] = (inflight[fp] or 0) + 1
			end
			local function ended()
				local n = (inflight[fp] or 1) - 1
				inflight[fp] = n > 0 and n or nil
			end
			if crashes >= (cfg.crash_limit or 3) then
				local res = failed({
					message = (
						"this request crashed mare %d times in a row; it is not sent again automatically — "
						.. "change the last message, /model or /compact, then retry"
					):format(crashes),
					kind = "crash_limit",
				}, "crash_limit")
				ctx:emit("llm/crash-limit", { crashes = crashes, fingerprint = fp })
				-- not sent: end the mark (evictable, no extra crash next time) but keep the count
				local okr, rerr = pcall(mare.crash.release, fp)
				if not okr then
					ctx:log("warn", "crash guard: " .. tostring(rerr))
				end
				if guarded then
					ended()
				end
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
						or attempt > retries
						or (kind == "overloaded" and overloaded > (cfg.overloaded_retries or 3))
					then
						return failed(res, kind)
					end
					local server_ms = type(res) == "table" and res.retry_after_ms or nil
					if not server_ms and kind == "rate_limit" then
						server_ms = lib.retry_after_from_text(type(res) == "table" and res.message)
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
						if not okr then
							ctx:log("warn", "on_attempt failed before a retry: " .. err_text(perr))
						end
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
			if guarded then
				-- the mark stays ours until `finish` is on disk: a close while it is still being
				-- written releases it (dispose above)
				local okf, ferr = pcall(mare.crash.finish, fp)
				if not okf then
					ctx:log("warn", "crash guard: " .. tostring(ferr))
				end
				ended()
			end
			if not ok then
				error(res, 0)
			end
			-- per-request token usage for usage / statusline plugins (each fallback attempt
			-- reports its own); the conversation's requests carry purpose "agent"
			if type(res) == "table" and type(res.usage) == "table" then
				ctx:emit("llm/usage", {
					usage = res.usage,
					model = model.ref,
					provider = model.provider,
					subscription = res.subscription,
					purpose = req.purpose or "other",
					request_id = req.request_id,
				})
			end
			return res
		end

		--- fallback_models (SPEC §3.3.2, Claude Code `fallbackModel`): when the request failed
		--- because the model is overloaded, doesn't exist or its quota is used up — after its own
		--- retries — the next of up to 3 fallbacks answers this request. The answer records the
		--- model that produced it (`model` / `provider`) and `fallback_from`; `llm/fallback` and a
		--- notification say what happened. The current model stays as it is.
		local function fallback_worthy(res)
			if type(res) ~= "table" or res.stop_reason ~= "error" then
				return false
			end
			local k = res.error_kind
			if k == "overloaded" or k == "quota" or k == "usage_limit" or k == "model_not_found" then
				return true
			end
			local e = string.lower(tostring(res.error or ""))
			return (k == "invalid" or k == "fatal" or k == nil)
				and (
					e:find("model_not_found", 1, true) ~= nil
					or e:find("model not found", 1, true) ~= nil
					or (e:find("model", 1, true) ~= nil and e:find("does not exist", 1, true) ~= nil)
					or e:find("unknown model", 1, true) ~= nil
					or e:find(" 404:", 1, true) ~= nil
				)
		end
		local stream_one = llm.stream
		function llm.stream(self, caller, req, sink)
			local res = stream_one(self, caller, req, sink)
			local fb = mare.config.fallback_models
			if type(fb) ~= "table" or #fb == 0 or req.no_fallback or not fallback_worthy(res) then
				return res
			end
			local first = req.model or llm.current(llm, caller)
			local tried = { [first and first.ref or ""] = true }
			for i = 1, math.min(#fb, 3) do
				local m = llm.resolve(llm, caller, fb[i])
				if m and not tried[m.ref] then
					tried[m.ref] = true
					local why = res.error_kind or "error"
					ctx:emit(
						"llm/fallback",
						{ from = first and first.ref, to = m.ref, reason = why, error = res.error }
					)
					local note = ("%s failed (%s) — answering with %s"):format(first and first.ref or "?", why, m.ref)
					ctx:log("warn", note)
					if mare.ui.connected() then
						mare.ui.notify(note, "warning")
					end
					local r2 = {}
					for k, v in pairs(req) do
						r2[k] = v
					end
					r2.model = m
					if r2.effort ~= nil then
						r2.effort = llm.clamp_effort(llm, caller, m, r2.effort)
					end
					local res2 = stream_one(self, caller, r2, sink)
					res2.fallback_from = first and first.ref
					res2.fallback_reason = why
					if not fallback_worthy(res2) then
						return res2
					end
					res = res2
				end
			end
			return res
		end

		--- supports_remote_compact(model?) → whether compact_remote can work for the model: its
		--- provider has a compaction endpoint and the model doesn't opt out (remote_compact = false).
		--- The compact plugin checks this before preparing a remote request (offloading images).
		function llm.supports_remote_compact(self, caller, model)
			model = model or self:current(caller)
			local p = model and providers[model.provider]
			return (p and p.compact and model.remote_compact ~= false) and true or false
		end

		--- Provider-side compaction (SPEC §5.5.1: OpenAI /responses/compact). Returns
		--- {items, model, provider} | nil, err ("unsupported" when the provider has none).
		function llm.compact_remote(self, caller, req)
			local model = req.model or self:current(caller)
			if not self:supports_remote_compact(caller, model) then
				return nil, "unsupported", "unsupported"
			end
			local p = providers[model.provider]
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
		--- read_auth() -> table (empty when the file is missing) | nil, err when it is corrupt: the
		--- file is copied to auth.json.bak and nothing is written over it (pi auth-storage.ts:
		--- a parse error keeps the file and refuses writes, instead of replacing every
		--- credential with an empty object)
		local warned_corrupt = false
		local function read_auth()
			local s = mare.fs.read(mare.paths.auth)
			if not s or s:match("^%s*$") then
				return {}
			end
			local ok, t = pcall(mare.json.decode, s)
			if ok and type(t) == "table" then
				return t
			end
			local bak = mare.paths.auth .. ".bak"
			if mare.fs.read(bak) ~= s then
				pcall(mare.fs.write, bak, s, { mode = 384, atomic = true })
			end
			local err = (
				"%s is corrupt (not valid JSON): saved credentials can't be read or changed "
				.. "until it's fixed — a copy is in %s; fix the file or delete it and log in again"
			):format(mare.paths.auth, bak)
			if not warned_corrupt then
				warned_corrupt = true
				ctx:log("warn", err)
				if mare.ui.connected() then
					mare.ui.notify(err, "error")
				end
			end
			return nil, err
		end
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
			local t = read_auth()
			return t and t[key]
		end
		--- set (value = nil removes) one entry. The read-modify-write holds the cross-process
		--- auth lock (pi auth-storage withLock) unless the caller already holds it (`opts.locked`,
		--- e.g. an OAuth refresh); a corrupt file is never overwritten.
		function llm.auth_set(_, _, key, value, opts)
			local guard = not (opts and opts.locked)
				and mare.lock.file(mare.paths.auth .. ".lock", { timeout_ms = 30000 })
			local ok, err = pcall(function()
				local t, rerr = read_auth()
				if not t then
					error(rerr, 0)
				end
				t[key] = value
				assert(
					mare.fs.write(
						mare.paths.auth,
						mare.json.encode(t, { pretty = true }),
						{ mode = 384, atomic = true }
					)
				)
			end)
			if guard then
				guard:release()
			end
			if not ok then
				error(err, 0)
			end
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
		--- order (SPEC §3.3.1): init.lua api_key (ENV_NAME | {cmd = {...}} | literal) → auth.json
		--- (/login) → the provider's default environment variables (lowest)
		local known_envs = {} -- provider -> its default env names (mare doctor's source listing)
		function llm.api_key(_, _, name, envs)
			known_envs[name] = known_envs[name] or envs or {}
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
			local a = llm.auth_get(llm, nil, name)
			if a and a.key then
				return a.key
			end
			for _, e in ipairs(envs or {}) do
				local v = mare.env(e)
				if v and v ~= "" then
					return v
				end
			end
			return nil
		end

		--- api_key_source(provider, default_env_names) -> description of where the key would come
		--- from ("init.lua command", "init.lua literal", "env NAME (init.lua)", "auth.json",
		--- "env NAME"), or nil; never the secret and never runs a command (mare doctor)
		function llm.api_key_source(_, _, name, envs)
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				return "init.lua command (" .. tostring(k.cmd[1] or "?") .. ")"
			elseif is_env_name(k) then
				if (mare.env(k) or "") ~= "" then
					return "env " .. k .. " (init.lua)"
				end
			elseif type(k) == "string" and k ~= "" then
				return "init.lua literal"
			end
			local a = llm.auth_get(llm, nil, name)
			if a and (a.key or a.access or a.refresh) then
				return a.key and "auth.json" or "auth.json (OAuth)"
			end
			for _, e in ipairs(envs or {}) do
				if (mare.env(e) or "") ~= "" then
					return "env " .. e
				end
			end
			return nil
		end
		-- mare doctor: where each provider's credential comes from (never the secret), and
		-- connectivity for the configured providers only (a credential, an init.lua
		-- `mare.provider` entry, or the current model's provider) — never a fixed list
		ctx:on("doctor", function(checks)
			local names, seen = {}, {}
			local function add(n)
				if n and not seen[n] then
					seen[n] = true
					names[#names + 1] = n
				end
			end
			for n in pairs(known_envs) do
				add(n)
			end
			table.sort(names)
			local parts, configured = {}, {}
			local corrupt
			for _, n in ipairs(names) do
				local okc, src = pcall(llm.api_key_source, llm, nil, n, known_envs[n])
				if not okc then
					corrupt = corrupt or tostring(src)
					src = nil
				end
				if src then
					configured[#configured + 1] = n
				end
				parts[#parts + 1] = n .. ": " .. (src or "none")
			end
			local _, rerr = read_auth()
			corrupt = corrupt or rerr
			local detail = #configured > 0 and table.concat(parts, "; ")
				or "none — run /login or set a provider's API key variable"
			if corrupt then
				detail = corrupt .. "; " .. detail
			end
			table.insert(checks, { name = "credential sources", ok = #configured > 0 and not corrupt, detail = detail })
			-- stored logins win over environment variables (SPEC §3.3.1); a source that is set but
			-- not used is easy to misread, so it is named with a warning (SPEC §3.3.2)
			local overridden = {}
			local okl, lines = pcall(llm.status_lines, llm, ctx)
			for _, l in ipairs(okl and lines or {}) do
				if l.warning then
					overridden[#overridden + 1] = (l.text:gsub("^%s*⚠%s*", ""))
				end
			end
			if #overridden > 0 then
				table.insert(checks, {
					name = "credential overrides",
					ok = true,
					warn = true,
					detail = table.concat(overridden, "; "),
				})
			end

			local cur = state.model and models[state.model]
			local probe = {}
			for _, n in ipairs(configured) do
				probe[n] = true
			end
			for n in pairs(mare.config.providers or {}) do
				probe[n] = true
			end
			if cur then
				probe[cur.provider] = true
			end
			local list = {}
			for n in pairs(probe) do
				list[#list + 1] = n
			end
			table.sort(list)
			for _, n in ipairs(list) do
				local p = providers[n]
				local url = provider_cfg(n).base_url or (p and p.warm_url and p.warm_url())
				if url then
					local ok, r = pcall(mare.http.request, { method = "GET", url = url, timeout_ms = 5000 })
					table.insert(checks, {
						name = "reach " .. n,
						ok = ok,
						detail = ok and ("%s reachable (HTTP %s)"):format(url, tostring(r.status)) or tostring(r),
					})
				end
			end
		end)

		--- like api_key but never runs a command (for cheap "is configured" checks)
		function llm.has_api_key(_, _, name, envs)
			known_envs[name] = known_envs[name] or envs or {}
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

		---------------------------------------------------------------------------
		-- login, logout and credential status (SPEC §3.3.2)
		---------------------------------------------------------------------------
		--- an account or key shown masked: "ab***@example.com", "sk-…1234"
		local function mask(s)
			s = tostring(s or "")
			local u, d = s:match("^([^@]*)@(.+)$")
			if u then
				return u:sub(1, 2) .. "***@" .. d
			end
			if #s <= 8 then
				return "****"
			end
			return s:sub(1, 3) .. "…" .. s:sub(-4)
		end
		--- auth.json keys a provider owns (`auth_keys`; default its own name): logging out of
		--- `openai` removes the API key and the ChatGPT login (`openai-codex`)
		local function auth_keys(name)
			local p = providers[name]
			return (p and p.auth_keys) or { name }
		end
		--- credential_sources(provider) -> every credential present for it, the one in use first:
		--- { source, kind = "oauth"|"api_key"|"command", account?, expires?, key?, active }.
		--- Never runs a key command. Stored logins beat environment variables (SPEC §3.3.1); the
		--- rest are listed as overridden so `/status` and `mare doctor` can say so.
		function llm.credential_sources(_, _, name)
			local p = providers[name]
			local auth = read_auth() or {}
			local out = {}
			local function add(e)
				e.active = #out == 0
				out[#out + 1] = e
			end
			-- an OAuth login the provider prefers over any key (ChatGPT for openai)
			local ok_key = p and p.oauth_key
			local o = ok_key and auth[ok_key]
			if type(o) == "table" and (o.access or o.refresh) then
				add({
					source = "auth.json (" .. ok_key .. ")",
					kind = "oauth",
					key = ok_key,
					account = (o.email and mask(o.email)) or (o.account_id and mask(o.account_id)) or nil,
					expires = tonumber(o.expires),
				})
			end
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				add({ source = "init.lua command (" .. tostring(k.cmd[1] or "?") .. ")", kind = "command" })
			elseif is_env_name(k) then
				local v = mare.env(k)
				if v and v ~= "" then
					add({ source = "env " .. k .. " (init.lua)", kind = "api_key", account = mask(v) })
				end
			elseif type(k) == "string" and k ~= "" then
				add({ source = "init.lua", kind = "api_key", account = mask(k) })
			end
			for _, key in ipairs(auth_keys(name)) do
				local a = auth[key]
				if key ~= ok_key and type(a) == "table" and (a.key or a.access or a.refresh) then
					add({
						source = key == name and "auth.json" or ("auth.json (" .. key .. ")"),
						kind = a.key and "api_key" or "oauth",
						key = key,
						account = (a.key and mask(a.key)) or (a.email and mask(a.email)) or nil,
						expires = tonumber(a.expires),
					})
				end
			end
			for _, e in ipairs(known_envs[name] or {}) do
				local v = mare.env(e)
				if v and v ~= "" then
					add({ source = "env " .. e, kind = "api_key", account = mask(v) })
				end
			end
			return out
		end

		local function how_to_login(name)
			local hint = provider_cfg(name).login_hint
			if type(hint) == "string" and hint ~= "" then
				return hint
			end
			local envs = known_envs[name] or {}
			local login = mare.mode == "tui" and ("/login " .. name) or ("`mare login " .. name .. "`")
			if #envs > 0 then
				return ("run %s or set %s"):format(login, table.concat(envs, " / "))
			end
			return "run " .. login
		end
		llm.how_to_login = function(_, _, name)
			return how_to_login(name)
		end

		--- login_status() -> one row per provider: { provider, label, logged_in, method, account,
		--- expires, source, overridden = { source, ... }, hint }
		function llm.login_status(_, caller)
			local rows = {}
			for _, p in ipairs(llm.providers(llm, caller)) do
				-- asking the provider first registers its default variable names
				local configured = p.is_configured and p.is_configured()
				local srcs = llm.credential_sources(llm, caller, p.name)
				local a = srcs[1]
				local row = {
					provider = p.name,
					label = p.label or p.name,
					logged_in = a ~= nil or (p.no_key == true),
					no_key = p.no_key == true or nil,
					overridden = {},
				}
				if a then
					row.method = a.kind == "oauth" and (p.oauth_label or "OAuth")
						or (a.kind == "command" and "key command" or "API key")
					row.account = a.account
					row.expires = a.expires
					row.source = a.source
					for i = 2, #srcs do
						row.overridden[#row.overridden + 1] = srcs[i].source
					end
				elseif not p.no_key and configured then
					-- configured some other way (the provider's own options): say so, don't guess
					row.logged_in, row.method = true, "configured"
				end
				if not row.logged_in then
					row.hint = how_to_login(p.name)
				end
				rows[#rows + 1] = row
			end
			return rows
		end
		--- status_lines() -> human-readable login status, one line per provider (/status, `mare
		--- login status`, doctor), plus a warning line for every overridden source
		function llm.status_lines(_, caller)
			local out = {}
			for _, r in ipairs(llm.login_status(llm, caller)) do
				local line
				if r.no_key then
					line = ("%s: no key needed"):format(r.provider)
				elseif r.logged_in then
					local bits = {}
					if r.account then
						bits[#bits + 1] = r.account
					end
					if r.source then
						bits[#bits + 1] = r.source
					end
					if r.expires then
						local left = r.expires - mare.task.now()
						bits[#bits + 1] = left > 0 and ("expires " .. os.date("%Y-%m-%d %H:%M", r.expires // 1000))
							or "expired (refreshed on the next request)"
					end
					line = ("%s: %s%s"):format(
						r.provider,
						r.method,
						#bits > 0 and (" (" .. table.concat(bits, ", ") .. ")") or ""
					)
				else
					line = ("%s: not logged in — %s"):format(r.provider, r.hint)
				end
				out[#out + 1] = { text = line, provider = r.provider, logged_in = r.logged_in }
				if #r.overridden > 0 then
					out[#out + 1] = {
						text = ("  ⚠ %s also has %s — not used while %s is set (stored logins win; /logout %s to use it)"):format(
							r.provider,
							table.concat(r.overridden, ", "),
							r.source or "the first",
							r.provider
						),
						provider = r.provider,
						warning = true,
					}
				end
			end
			return out
		end

		--- has_credentials() -> true when some provider can be used: a credential (key, login,
		--- key command), or the current model's provider is keyless or has no login of its own
		--- (onboarding trigger)
		function llm.has_credentials(_, caller)
			for _, p in ipairs(llm.providers(llm, caller)) do
				if not p.no_key and (not p.is_configured or p.is_configured()) then
					return true
				end
			end
			-- the current model's provider needs no key, or can't be logged into from mare
			-- (plugin-defined providers): the guide couldn't help
			local cur = state.model and llm.resolve(llm, caller, state.model)
			local p = cur and providers[cur.provider]
			return p ~= nil and (p.no_key == true or not p.login)
		end

		--- headless browsers can't open a login page: SSH sessions and Linux without a display
		--- (device-code login is offered first there; Codex cli/src/login.rs)
		function llm.no_browser(_, _)
			if (mare.env("SSH_CONNECTION") or mare.env("SSH_TTY") or "") ~= "" then
				return true
			end
			return mare.os == "linux"
				and (mare.env("DISPLAY") or "") == ""
				and (mare.env("WAYLAND_DISPLAY") or "") == ""
		end

		--- login_io(io?) -> the I/O a provider's login flow uses, filled with the TUI defaults:
		--- say(text), ask(title, {secret?, placeholder?}) -> string|nil, choose(title, items) ->
		--- index|nil; `key` (an API key given up front: `mare login --with-api-key`), `method`
		--- ("chatgpt" | "device" | "api_key"). `mare login` passes its own say / ask.
		function llm.login_io(_, _, lio)
			lio = lio or {}
			local out = {}
			for k, v in pairs(lio) do
				out[k] = v
			end
			out.say = out.say
				or function(text)
					local lines = {}
					for l in (tostring(text) .. "\n"):gmatch("(.-)\n") do
						lines[#lines + 1] = mare.ui.Line({ mare.ui.Span(l) })
					end
					mare.ui.print(mare.ui.Lines(lines))
				end
			out.ask = out.ask
				or function(title, o)
					o = o or {}
					return mare.ui.input({ title = title, secret = o.secret, placeholder = o.placeholder })
				end
			out.choose = out.choose
				or (lio.ask and function(title, items)
					local lines = { title .. ":" }
					for i, it in ipairs(items) do
						lines[#lines + 1] = ("  %d. %s%s"):format(
							i,
							it.label,
							it.detail and ("  — " .. it.detail) or ""
						)
					end
					out.say(table.concat(lines, "\n"))
					return tonumber(out.ask("Number", {}) or "")
				end)
				or function(title, items)
					return mare.ui.select({ title = title, items = items })
				end
			return out
		end
		--- the API-key half of every provider's login: masked prompt (or `io.key`), stored 0600
		function llm.login_api_key(_, caller, name, title, lio)
			lio = llm.login_io(llm, caller, lio)
			local key = lio.key or lio.ask(title or (name .. " API key"), { secret = true })
			key = key and key:match("^%s*(.-)%s*$")
			if not key or key == "" then
				error("no API key given", 0)
			end
			llm.auth_set(llm, caller, name, { type = "api_key", key = key })
			llm.invalidate_api_key(llm, caller, name)
		end

		--- login(provider, io?) — runs the provider's login, then refreshes its model list in the
		--- background (SPEC §3.3.2 refresh points)
		function llm.login(_, caller, name, lio)
			local p = providers[name]
			if not (p and p.login) then
				error(
					("%s has no login (known: %s)"):format(
						tostring(name),
						(function()
							local n = {}
							for _, x in ipairs(llm.providers(llm, caller)) do
								if x.login then
									n[#n + 1] = x.name
								end
							end
							return table.concat(n, ", ")
						end)()
					),
					0
				)
			end
			p.login(llm.login_io(llm, caller, lio))
			key_cache[name] = nil
			ctx:emit("llm/providers-changed")
			ctx:emit("llm/login", { provider = name })
			if p.list_models then
				ctx:spawn(function()
					llm.refresh_catalog(llm, caller, { name = name, force = true })
				end)
			end
		end

		--- logout(provider) -> removed auth.json keys, kept sources: every stored credential of the
		--- provider goes (`openai` = the API key and the ChatGPT login), each token revoked first
		--- where the provider can (best effort; Codex login/src/auth/revoke.rs:55). Environment
		--- variables and init.lua keys can't be removed here: they're returned so callers say so.
		function llm.logout(_, caller, name)
			local p = providers[name]
			local guard = mare.lock.file(mare.paths.auth .. ".lock", { timeout_ms = 30000 })
			local ok, res = pcall(function()
				local t, rerr = read_auth()
				if not t then
					error(rerr, 0)
				end
				local removed, warnings = {}, {}
				for _, key in ipairs(auth_keys(name)) do
					local v = t[key]
					if v ~= nil then
						if p and p.revoke and type(v) == "table" then
							local okr, rerr2 = pcall(p.revoke, key, v)
							if not okr then
								warnings[#warnings + 1] = ("could not revoke %s: %s"):format(key, tostring(rerr2))
								ctx:log("warn", warnings[#warnings])
							end
						end
						llm.auth_set(llm, caller, key, nil, { locked = true })
						removed[#removed + 1] = key
					end
				end
				return { removed = removed, warnings = warnings }
			end)
			guard:release()
			if not ok then
				error(res, 0)
			end
			key_cache[name] = nil
			res.kept = {}
			for _, s in ipairs(llm.credential_sources(llm, caller, name)) do
				res.kept[#res.kept + 1] = s.source
			end
			ctx:emit("llm/providers-changed")
			ctx:emit("llm/logout", { provider = name, removed = res.removed })
			return res
		end
		--- providers with something stored in auth.json (the /logout picker)
		function llm.logged_in(_, caller)
			local t = read_auth() or {}
			local out = {}
			for _, p in ipairs(llm.providers(llm, caller)) do
				for _, key in ipairs(auth_keys(p.name)) do
					if t[key] ~= nil then
						out[#out + 1] = p.name
						break
					end
				end
			end
			return out
		end

		--- a value from init.lua that may name an environment variable or a command (headers,
		--- SPEC §3.3.2: "值同样可以是环境变量或命令", pi models-configuration.md:20)
		local value_cache = {}
		local function resolve_value(v)
			if type(v) == "table" and v.cmd then
				local ck = mare.json.encode(v.cmd)
				if value_cache[ck] == nil then
					local cmd = v.cmd
					local r = mare.proc.run({ cmd = cmd[1], args = { table.unpack(cmd, 2) }, timeout_ms = 30000 })
					value_cache[ck] = r.success and string.match(r.stdout or "", "^%s*(.-)%s*$") or false
				end
				return value_cache[ck] or nil
			elseif type(v) == "table" and v.env then
				return mare.env(v.env)
			elseif is_env_name(v) then
				local e = mare.env(v)
				return (e and e ~= "") and e or nil
			end
			return v ~= nil and tostring(v) or nil
		end
		-- every provider's wire request passes through `provider/request`: add the provider's
		-- init.lua headers and query parameters, and its proxy / connect timeout for mare.http
		ctx:on("provider/request", function(wire)
			if type(wire) ~= "table" or type(wire.provider) ~= "string" then
				return wire
			end
			local pc = provider_cfg(wire.provider)
			if type(pc.headers) == "table" then
				wire.headers = wire.headers or {}
				for k, v in pairs(pc.headers) do
					wire.headers[k] = resolve_value(v)
				end
			end
			if type(pc.query_params) == "table" and type(wire.url) == "string" then
				local q = {}
				for k, v in pairs(pc.query_params) do
					q[k] = resolve_value(v)
				end
				local base, existing = wire.url:match("^([^?]*)%??(.*)$")
				local built = mare.http.build_url(base, q)
				if existing ~= "" then
					built = built .. (built:find("?", 1, true) and "&" or "?") .. existing
				end
				wire.url = built
			end
			wire.proxy = wire.proxy or pc.proxy
			wire.connect_timeout_ms = wire.connect_timeout_ms or pc.connect_timeout_ms
			return wire
		end)
		-- `mare login [provider] [--with-api-key] [--device-auth]`, `mare login status`,
		-- `mare logout [provider]`, `mare models refresh` (SPEC §3.3.2; Codex cli/src/login.rs):
		-- the CLI emits `login/cli` with its own say / ask and reads the exit code back
		ctx:on("login/cli", function(req)
			local lio = llm.login_io(llm, ctx, { say = req.say, ask = req.ask, key = req.key, method = req.method })
			local function fail(msg, code)
				lio.say("mare: " .. msg)
				req.code = code or 1
			end
			if req.action == "status" then
				for _, l in ipairs(llm.status_lines(llm, ctx)) do
					lio.say(l.text)
				end
				return
			elseif req.action == "models-refresh" then
				local res = llm.refresh_catalog(llm, ctx, { force = true, configured = true })
				local names = {}
				for n in pairs(res) do
					names[#names + 1] = n
				end
				table.sort(names)
				if #names == 0 then
					lio.say("no provider with credentials lists models — log in first (`mare login <provider>`)")
				end
				for _, n in ipairs(names) do
					local v = res[n]
					if type(v) == "number" then
						lio.say(("%s: refreshed (%d new)"):format(n, v))
					else
						fail(("%s: %s"):format(n, tostring(v)))
					end
				end
				return
			elseif req.action == "logout" then
				local name = req.provider
				if not name or name == "" then
					local list = llm.logged_in(llm, ctx)
					if #list == 0 then
						lio.say("nothing stored in " .. mare.paths.auth .. " — not logged in")
						return
					elseif #list == 1 then
						name = list[1]
					else
						return fail(
							"logged in to " .. table.concat(list, ", ") .. " — name one: mare logout <provider>",
							2
						)
					end
				end
				local ok, res = pcall(llm.logout, llm, ctx, name)
				if not ok then
					return fail(tostring(res))
				end
				for _, w in ipairs(res.warnings) do
					lio.say("warning: " .. w)
				end
				if #res.removed == 0 then
					lio.say(("%s: nothing stored to remove"):format(name))
				else
					lio.say(("logged out of %s (removed %s)"):format(name, table.concat(res.removed, ", ")))
				end
				if #res.kept > 0 then
					lio.say(
						("%s is still configured by %s — remove it there"):format(name, table.concat(res.kept, ", "))
					)
				end
				return
			end
			-- login
			local name = req.provider ~= nil and req.provider ~= "" and req.provider or "openai"
			if req.key ~= nil and req.key:match("^%s*$") then
				return fail("--with-api-key: no key on stdin", 2)
			end
			local p = providers[name]
			if p and p.login and not req.key and name ~= "openai" then
				-- API-key providers: the key comes from stdin, never typed visibly on a terminal
				return fail(("pass the key on stdin: printenv KEY | mare login %s --with-api-key"):format(name), 2)
			end
			local ok, err = pcall(llm.login, llm, ctx, name, lio)
			if not ok then
				return fail(
					"login failed: " .. tostring(type(err) == "table" and (err.message or mare.json.encode(err)) or err)
				)
			end
			lio.say("logged in to " .. name)
		end)

		--- provider_config(name) -> its mare.provider table (read-only use)
		function llm.provider_config(_, _, name)
			return provider_cfg(name)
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

		-- model catalogue refresh: in the background after ui/ready (never on the startup path),
		-- for providers whose cache is older than catalog_refresh_ms; a failure keeps what's there
		function llm.refresh_models(_, _, name, opts)
			local p = providers[name]
			if not (p and p.list_models) then
				return 0
			end
			local list = p.list_models()
			if type(list) ~= "table" then
				return 0
			end
			local md = models_dev(opts and opts.force)
			local pm = md and md.providers[p.models_dev or name]
			for _, l in ipairs(list) do
				if type(l) == "table" and type(l.id) == "string" then
					enrich(l, pm and pm[l.id])
				end
			end
			if mare.mode ~= "child" then
				mare.fs.write(
					catalog_path(name),
					mare.json.encode({ fetched_at = os.time(), models = list }),
					{ atomic = true }
				)
			end
			local added = add_listed(p, list)
			if added > 0 then
				ctx:emit("llm/providers-changed")
			end
			return added
		end
		--- refresh_catalog{ name?, min_age_ms?, force?, configured?, on_open? } -> { [provider] = added | err }:
		--- the lists older than min_age_ms (default catalog_refresh_ms); `configured` only the
		--- providers with credentials (a listing needs them). Refresh points (SPEC §3.3.2): after
		--- ui/ready, after /login, when /model opens, `mare models refresh`.
		function llm.refresh_catalog(_, caller, opts)
			opts = opts or {}
			local out = {}
			local min_age = opts.force and 0
				or opts.min_age_ms
				or (opts.on_open and cfg.catalog_open_refresh_ms)
				or cfg.catalog_refresh_ms
				or 0
			if opts.force then
				pcall(models_dev, true) -- once for all providers
			end
			for name, p in pairs(providers) do
				local wanted = p.list_models
					and (not opts.name or opts.name == name)
					and (not opts.configured or not p.is_configured or p.is_configured())
				local c = wanted and read_catalog(name)
				local age = c and (os.time() - (tonumber(c.fetched_at) or 0)) * 1000 or math.huge
				if wanted and age >= min_age then
					local ok, res = pcall(llm.refresh_models, llm, caller, name)
					out[name] = ok and res or tostring(res)
					if not ok then
						ctx:log("info", ("model catalogue %s: %s"):format(name, tostring(res)))
					end
				end
			end
			return out
		end
		ctx:on("ui/ready", function()
			ctx:spawn(function()
				llm.refresh_catalog(llm, ctx, {})
			end)
		end)

		-- the selected model's readiness (SPEC §3.6 part six; the checks and their order are in
		-- llm/readiness): request/prepare lets its provider refresh credentials, request/ready
		-- refuses a prompt the model can't take. Fixed priorities keep the contract's order
		-- across reloads (mare_lib.READY_PRIORITY).
		local ready_state
		local function readiness()
			ready_state = ready_state
				or require("llm.readiness").new({
					active = function()
						return ctx:service("llm") == llm
					end,
					current = function()
						return llm.current(llm, ctx)
					end,
					provider = function(name)
						return providers[name]
					end,
					provider_failure = provider_failure,
					how_to_login = function(name)
						return llm.how_to_login(llm, ctx, name)
					end,
				})
			return ready_state
		end
		local band = lib.READY_PRIORITY.llm
		-- a token refresh waits up to 30 s for the shared auth lock, then 15 s for the server
		ctx:on("request/prepare", function(event)
			readiness().prepare(event)
		end, { priority = band, timeout_ms = 60000 })
		ctx:on("request/ready", function(req)
			return readiness().ready(req)
		end, { priority = band })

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
