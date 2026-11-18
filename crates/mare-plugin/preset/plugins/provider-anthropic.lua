-- provider-anthropic: Messages API with API key (the Claude subscription stays in Claude Code).
-- Ref: pi-ai anthropic-messages.ts

-- budget-based thinking (older models)
local BUDGETS = { minimal = 1024, low = 4096, medium = 10240, high = 24576, xhigh = 32768 }
-- adaptive thinking effort (newer models)
local ADAPTIVE = { minimal = "low", low = "low", medium = "medium", high = "high", xhigh = "max" }

local M = {}

return {
	name = "provider-anthropic",
	-- a native Cordis plugin (CK-3, §14); its provider/* hooks go through ctx.bus (§14.12 ①)
	cordis = true,
	inject = { "llm", "bus" },
	-- a provider: the minimal profile keeps it (SPEC §3.5.1)
	tags = { "provider" },
	-- the llm wire it registers (llm:register_wire), known even while this plugin is off
	wires = { "anthropic-messages" },
	config_schema = {
		base_url = { type = "string", default = "https://api.anthropic.com", desc = "API endpoint root." },
		-- thinking budget per effort (non-adaptive models) and the room kept for the answer
		thinking_budgets = {
			type = "map",
			default = BUDGETS,
			desc = "Thinking budget per effort for non-adaptive models.",
		},
		thinking_display = {
			type = "string",
			default = "summarized",
			desc = 'How thinking is returned: "summarized" or "omitted".',
		},
		answer_headroom = {
			type = "integer",
			default = 8192,
			desc = "Room kept for the answer next to the thinking budget.",
		},
		default_max_output = { type = "integer", default = 32000, desc = "Output cap when the model declares none." },
		headers = { type = "map", default = {}, desc = "Extra request headers (SPEC §4)." },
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
	},
	M = M,
	apply = function(ctx, cfg)
		require("mare_lib").validate_cache_retention(cfg.cache_retention, "provider-anthropic")
		local llm = ctx.llm

		local function api_key()
			return llm:api_key("anthropic", { "ANTHROPIC_API_KEY" })
		end

		-- the wire module (bound to the definition's `M`) and M.stream(endpoint, req, sink), the one
		-- Messages request every provider on the Anthropic wire shares
		require("provider-anthropic.wire")(M)
		M.stream = require("provider-anthropic.stream")({ ctx = ctx, cfg = cfg, llm = llm, M = M })
		-- Messages requests: {url}/v1/messages, the key as x-api-key (or Bearer: endpoint.auth)
		llm:register_wire("anthropic-messages", function(e, req, sink)
			return M.stream(e, req, sink)
		end, { route = "anthropic", path = "/v1/messages", auth = { "x-api-key", "bearer" } })

		local function stream(req, sink)
			local key = api_key()
			if not key then
				error({
					message = "Anthropic is not configured: run /login anthropic or set ANTHROPIC_API_KEY",
					retryable = false,
				})
			end
			return M.stream({
				provider = "anthropic",
				label = "Anthropic",
				url = llm:base_url("anthropic", cfg.base_url) .. "/v1/messages",
				key = key,
				headers = cfg.headers,
				transport = cfg.transport,
			}, req, sink)
		end

		-- the Anthropic route's effort mappings (llm/params, SPEC §3.3.2 模型参数), today's
		-- constants as data. Adaptive models: thinking.type adaptive + output_config.effort
		-- (minimal → low, xhigh → max, any other level → high); off sends no thinking.
		local display = (cfg.thinking_display == "summarized" or cfg.thinking_display == "omitted")
				and cfg.thinking_display
			or nil
		local adaptive = { { value = "off", wire = { anthropic = {} } } }
		for _, e in ipairs({ "minimal", "low", "medium", "high", "xhigh" }) do
			local wire = { ["thinking.type"] = "adaptive", ["output_config.effort"] = ADAPTIVE[e] }
			if display then
				wire["thinking.display"] = display
			end
			adaptive[#adaptive + 1] = {
				value = e,
				wire = { anthropic = wire },
			}
		end
		local default_adaptive = { ["thinking.type"] = "adaptive", ["output_config.effort"] = "high" }
		if display then
			default_adaptive["thinking.display"] = display
		end
		llm:define_params({
			route = "anthropic",
			when = function(m)
				return m.adaptive
			end,
			define = {
				effort = {
					options = adaptive,
					wire = { anthropic = default_adaptive },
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
							local th = { type = "enabled", budget_tokens = budget }
							if display then
								th.display = display
							end
							req.body.thinking = th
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
					headers = { ["x-api-key"] = key, ["anthropic-version"] = M.VERSION, accept = "application/json" },
					timeout_ms = 15000,
					redirect = "same-origin",
				})
				if not resp.ok then
					error(("Anthropic GET /v1/models: HTTP %s"):format(tostring(resp.status)))
				end
				local ok_decode, j = pcall(mare.json.decode_lossless, resp:text())
				local function is_array(t)
					return type(t) == "table" and mare.json.is_array(t)
				end
				local function has_error_field(t)
					local err = type(t) == "table" and t.error or nil
					return err ~= nil and err ~= mare.json.null and err ~= false
				end
				if
					not ok_decode
					or type(j) ~= "table"
					or is_array(j)
					or j.type == "error"
					or has_error_field(j)
					or not is_array(j.data)
				then
					error("Anthropic GET /v1/models: invalid response", 0)
				end
				local out = {}
				for _, m in ipairs(j.data) do
					if
						type(m) ~= "table"
						or is_array(m)
						or has_error_field(m)
						or type(m.id) ~= "string"
						or m.id == ""
					then
						error("Anthropic GET /v1/models: invalid response", 0)
					end
					out[#out + 1] = {
						id = m.id,
						name = type(m.display_name) == "string" and m.display_name or nil,
						context_window = tonumber(m.max_input_tokens),
						max_output = tonumber(m.max_tokens),
					}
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
			defer_loading = true,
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
