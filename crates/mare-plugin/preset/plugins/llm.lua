-- llm: provider registry, model catalog, model parameters (effort …), request retry.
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

-- idle budget multiplier per effort (jcode `provider/stream_timeout.rs:11-53`, MIT): high-effort
-- turns think silently for minutes
local IDLE_MULT = { high = 2, xhigh = 3, max = 4 }
local EFFORT_INDEX = {}
for i, e in ipairs(EFFORTS) do
	EFFORT_INDEX[e] = i
end

return {
	name = "llm",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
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
				-- an alias with plain parameter values pins them: `/model glm-deep` = the model with
				-- effort deep (Cursor makes such variants separate model ids)
				local pinned
				for k, v in pairs(type(def.params) == "table" and def.params or {}) do
					if type(v) ~= "table" then
						pinned = pinned or {}
						pinned[k] = v
					end
				end
				if pinned then
					C.model_alias_params = C.model_alias_params or {}
					C.model_alias_params[def.alias] = pinned
					local defs = {}
					for k, v in pairs(def.params) do
						if type(v) == "table" then
							defs[k] = v
						end
					end
					C.models[ref].params = next(defs) and defs or nil
				end
			end
		end,
		--- mare.params { match = "provider/glob" | provider = | family = | route =, define = {...},
		---   remove = {...}, on_unsupported = "clamp" | "error" | "as_is" } — model parameters and
		--- their wire mappings (SPEC §3.3.2 模型参数; the shape is in plugins/lua/llm/params.lua).
		--- A trusted project's .mare/init.lua rules are the project layer.
		params = function(C, rule)
			assert(type(rule) == "table", "mare.params needs a table")
			local r = {}
			for k, v in pairs(rule) do
				r[k] = v
			end
			r._layer = mare.config_origin().layer == "project" and "project" or "user"
			r._where = mare.caller_site and mare.caller_site(1) or nil
			C.param_rules = C.param_rules or {}
			C.param_rules[#C.param_rules + 1] = r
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
	-- `task` gives ctx:spawn, `bus` the mare events (§14.12 ①),
	-- `policy` its request/ready voter; session is read when present (mare_lib.follow)
	inject = { "task", "bus", "policy" },
	config_schema = {
		retries = { type = "integer", default = 5, desc = "Retries of a failed request." },
		-- backoff 0.5s doubling to an 8s cap (pi provider-retry.ts:67); a server asking to wait
		-- longer than retry_after_max_ms fails at once (pi provider-retry.ts:41-50, dsh
		-- llm-retry:224-231: clamping only hits the 429 again)
		retry_base_ms = { type = "integer", default = 500, desc = "First retry backoff." },
		retry_max_ms = { type = "integer", default = 8000, desc = "Largest retry backoff." },
		retry_after_max_ms = {
			type = "integer",
			default = 60000,
			desc = "A server asking to wait longer than this fails at once.",
		},
		-- 529 / overloaded: retried, but fewer times (Anthropic usually recovers quickly)
		overloaded_retries = { type = "integer", default = 3, desc = "Retries of a 529 / overloaded response." },
		-- no bytes at all for this long (heartbeats count) → transport error; scaled by effort.
		-- The same budget bounds the wait for response headers (jcode transport.rs)
		stream_idle_timeout_ms = {
			type = "integer",
			default = 300000,
			desc = "No bytes at all for this long (heartbeats count) is a transport error.",
		},
		-- size caps on SSE streams: a line, or an event's lines together, longer than this is a
		-- malformed_response (not retried); the idle watchdog alone never ends an endless line
		sse_max_line_bytes = {
			type = "integer",
			default = 16 * 1024 * 1024,
			desc = "Longest SSE line; longer is a malformed_response.",
		},
		sse_max_event_bytes = {
			type = "integer",
			default = 16 * 1024 * 1024,
			desc = "Longest SSE event (its lines together); longer is a malformed_response.",
		},
		crash_limit = {
			type = "integer",
			default = 3,
			desc = "A request that crashed mare this many times is not sent again (SPEC §3.6 part four).",
		},
		-- model catalogue (SPEC §4): providers with `list_models` have their listed models cached
		-- in <state>/models-cache/<provider>.json; read at registration, refreshed in the
		-- background after ui/ready when older than this; the static table stays the fallback
		catalog_refresh_ms = {
			type = "integer",
			default = 24 * 3600 * 1000,
			desc = "Age after which a provider's cached model list is refreshed in the background.",
		},
		catalog_open_refresh_ms = {
			type = "integer",
			default = 10 * 60 * 1000,
			desc = "Opening /model refreshes the configured providers' lists older than this (SPEC §3.3.2).",
		},
		-- model metadata (price, input modalities, reasoning, limits) merged into listed models
		-- (SPEC §3.3.2): fetched with the catalogue, trimmed to the registered providers and cached
		-- in <state>/models-cache/models.dev.json; false turns it off
		models_dev = {
			type = "boolean",
			default = true,
			desc = "Merge models.dev metadata (price, modalities, reasoning, limits) into listed models.",
		},
		models_dev_url = {
			type = "string",
			default = "https://models.dev/api.json",
			desc = "Where the models.dev metadata is fetched from.",
		},
	},
	apply = function(ctx, cfg)
		local providers = {}
		local models = {}
		local overrides = (mare.config.models or {})
		local state = {
			model = mare.config.model,
			default_model = mare.config.model,
			-- parameters chosen in this session, per model ref (`llm:set_param`)
			params = {},
			-- state.json `model_params` (remembered per model, below init.lua's values)
			remembered = type(mare.config.model_params) == "table" and mare.config.model_params or nil,
			-- named parameter override scopes (e.g. mode-specific reasoning effort)
			active_scope = nil,
			scoped_params = {},
			scoped_cleared = {},
			scoped_remembered = type(mare.config.scoped_model_params) == "table" and mare.config.scoped_model_params
				or nil,
			-- models picked with set_model, most recent first (state.json `recent_models`)
			recent = type(mare.config.recent_models) == "table" and mare.config.recent_models or {},
		}

		-- shared built-in helpers; runtime choices (model, effort) persist to state.json through
		-- lib.save_state, never written back to init.lua (SPEC §9)
		local lib = require("mare_lib")

		local llm = {}
		function llm.efforts(_, _)
			return table.copy(EFFORTS)
		end

		-- structural submodules (plugins/lua/llm/), loaded here in dependency order (llm.prepare,
		-- llm.provider_failure and llm.readiness stay lazy)
		local D = {
			ctx = ctx,
			cfg = cfg,
			providers = providers,
			models = models,
			overrides = overrides,
			state = state,
			lib = lib,
			llm = llm,
			EFFORT_INDEX = EFFORT_INDEX,
			EFFORTS = EFFORTS,
			IDLE_MULT = IDLE_MULT,
		}
		-- optional services read on each call (SPEC 3.2, ck2-interface §14.4)
		D.follow = { session = require("mare_lib").follow(ctx, "session") }
		D.errors = require("llm.errors")
		D.history = require("llm.history")
		--- Compile a simple `*`/`?` glob pattern into an anchored Lua pattern.
		local function compile_glob(p)
			return "^" .. p:gsub("[%^%$%(%)%%%.%[%]%+%-]", "%%%0"):gsub("%*", ".*"):gsub("%?", ".") .. "$"
		end
		--- Matching `{ pat, value }` entries in `map` for `model`, ordered from shortest to longest
		--- pattern (lexicographical tie-break so equal lengths choose deterministically).
		function D.matching_model_globs(map, model, case_insensitive)
			if type(map) ~= "table" or type(model) ~= "table" then
				return {}
			end
			local ref = model.ref or (model.provider and model.id and (model.provider .. "/" .. model.id)) or ""
			local id = model.id or ""
			local out = {}
			for pat, v in pairs(map) do
				if type(pat) == "string" then
					local target = tostring(pat:find("/", 1, true) and ref or id)
					local pat_cmp = case_insensitive and string.lower(pat) or pat
					local tgt_cmp = case_insensitive and string.lower(target) or target
					if tgt_cmp:match(compile_glob(pat_cmp)) then
						out[#out + 1] = { pat = pat, value = v }
					end
				end
			end
			table.sort(out, function(a, b)
				if #a.pat ~= #b.pat then
					return #a.pat < #b.pat
				end
				return a.pat > b.pat
			end)
			return out
		end
		D.catalog = require("llm.catalog")(D)
		D.send = require("llm.send")(D)
		D.routes = require("llm.routes")(D)
		D.params = require("llm.params")(D)
		D.models = require("llm.models")(D)
		require("llm.params_api")(D)
		require("llm.api_errors")(D)
		D.constrain_tools = require("llm.tool_constraints")(D)
		function llm.constrain_request(_, _, req)
			return D.constrain_tools(req)
		end
		require("llm.stream")(D)
		D.auth_store = require("llm.auth_store")(D)
		D.api_keys = require("llm.api_keys")(D)
		D.credentials = require("llm.credentials")(D)
		require("llm.login")(D)
		local provider_failure = D.models.provider_failure

		-- Keep the warm request on the provider's route and out of the awaited ready event.
		-- The task belongs to this plugin and is cancelled when it is disposed.
		ctx:on("ui/ready", function()
			if mare.mode == "child" then
				return
			end
			ctx:spawn(function()
				pcall(function()
					local m = llm.current(llm, ctx)
					local p = m and providers[m.provider]
					local pc = m and D.api_keys.provider_cfg(m.provider) or {}
					local url = p and p.warm_url and p.warm_url()
					if url then
						-- Only the origin determines the pool route; userinfo, paths and queries
						-- may contain credentials and do not belong in a warmup request.
						local base_url = type(pc.base_url) == "string" and pc.base_url ~= "" and pc.base_url or url
						local scheme, authority = mare.http.build_url(base_url):match("^(https?)://([^/?#]+)")
						local host = authority and authority:match("([^@]+)$")
						if not scheme or not host then
							return
						end
						local response = mare.http.request({
							method = "HEAD",
							url = scheme .. "://" .. host,
							timeout_ms = 5000,
							proxy = pc.proxy,
							connect_timeout_ms = pc.connect_timeout_ms,
							redirect = "same-origin",
						})
						if response and response.close then
							response:close()
						end
					end
				end)
			end)
		end)

		ctx:on("ui/ready", function()
			if mare.mode == "child" then
				return
			end
			ctx:spawn(function()
				llm.refresh_catalog(llm, ctx, {})
			end)
		end)

		-- the selected model's readiness (SPEC §3.6 part six; the checks and their order are in
		-- llm/readiness): request/prepare lets its provider refresh credentials, request/ready
		-- refuses a prompt the model can't take. The steps' order is the readiness chain's
		-- (mare_lib.READY_ORDER).
		local ready_state
		local function readiness()
			ready_state = ready_state
				or require("llm.readiness").new({
					-- single slot (SPEC 3.2): while this plugin runs, the llm service is its own
					active = function()
						return true
					end,
					current = function()
						return llm.current(llm, ctx)
					end,
					provider = function(name)
						return providers[name]
					end,
					provider_failure = provider_failure,
					how_to_login = function(name)
						return D.how_to_login(name)
					end,
				})
			return ready_state
		end
		function llm.ready(_, _, model)
			local refusal = readiness().ready({ model = model })
			return refusal == nil, refusal and refusal.reason
		end
		-- The same provider preparation owner serves primary requests and side-model admission.
		-- This method owns its callback scope; a provider ignoring cancel cannot outlive it.
		function llm.prepare(_, _, model, opts)
			opts = opts or {}
			local timeout = opts.timeout_ms or 60000
			assert(
				math.type(timeout) == "integer" and timeout > 0 and timeout <= 3600000,
				"prepare timeout_ms must be a positive integer at most one hour"
			)
			local cancel = opts.cancel and opts.cancel:child() or mare.task.token()
			if cancel:is_cancelled() then
				return false, "model preparation cancelled"
			end
			local _, ready, reason = mare.task.select(function()
				readiness().prepare({ model = model, cancel = cancel })
				if cancel:is_cancelled() then
					return false, "model preparation cancelled"
				end
				return llm.ready(llm, ctx, model)
			end, function()
				local elapsed = mare.task.sleep(timeout, cancel)
				cancel:cancel()
				return false, elapsed and "model preparation timed out" or "model preparation cancelled"
			end)
			return ready, reason
		end
		-- the ordered readiness steps (handoff cke-interface "Ordered chains"): llm owns the list;
		-- agent's preflight runs prepare_request, the one request/ready voter below runs the
		-- ready steps. llm's own step is the first (a token refresh waits up to 30 s for the shared
		-- auth lock, then 15 s for the server).
		local chain = require("llm.readiness_chain").new()
		function llm.readiness(_, caller, name, def)
			return chain.register(caller, name, def)
		end
		function llm.prepare_request(_, _, args)
			chain.prepare(args)
		end
		function llm.request_ready(_, _, args)
			return chain.ready(args)
		end
		chain.register(ctx, "llm", {
			order = lib.READY_ORDER.llm,
			timeout_ms = 60000,
			prepare = function(args)
				readiness().prepare(args)
			end,
			ready = function(args)
				return readiness().ready(args)
			end,
		})
		-- the one voter for the whole chain: first among the voters without a band, after the
		-- host's vote, ahead of every other plugin's and across reloads (prepend, §14.6)
		-- (on mare.Ctx `policy` is still typed as the transition layer's method)
		local policy = ctx.policy --[[@as mare.PolicyService]]
		policy:voter("request/ready", function(req)
			return chain.ready(req)
		end, { prepend = true })

		-- mare.o.model = ... takes effect immediately (SPEC §9.1)
		ctx:on("option/changed", function(ev)
			if ev.name == "model" and type(ev.value) == "string" and ev.value ~= state.model then
				local ok, err = pcall(llm.set_model, llm, ctx, ev.value)
				if not ok then
					mare.log("warn", "mare.o.model: " .. tostring(err))
				end
			end
		end)

		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "llm", llm)
	end,
}
