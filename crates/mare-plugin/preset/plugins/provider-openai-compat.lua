-- provider-openai-compat: Chat Completions wire (`openai-chat`) and shipped presets.
-- Custom providers are defined via `mare.provider(name, { base_url = ..., ... })` and materialized
-- through the `openai-chat` wire's `provider` factory (`lua/provider-openai-compat/endpoint.lua`).

local EFFORTS = { "low", "medium", "high" }

local PRESETS = {
	-- Offline fallback seeds keep only fields absent from the bundled models.dev snapshot
	-- (effort lists, default_effort, effort_map, tool_update); names, limits, modalities,
	-- reasoning flags and pricing are hydrated from preset/resources/models_dev.json.gz (MIT).
	deepseek = {
		label = "DeepSeek",
		wire = "openai-responses",
		dialect = "deepseek",
		models_dev = "deepseek",
		reasoning_toggle_off = true,
		base_url = "https://api.deepseek.com",
		api_key_env = "DEEPSEEK_API_KEY",
		needs_reasoning_placeholder = true,
		default_model = "deepseek-flash",
		-- Pricing, limits, modalities and names come from models.dev (off-peak base rates).
		-- Only deepseek-flash supports Responses API native deferred tool loading (`tool_update = "addition_only"`).
		models = {
			{
				model_id = "deepseek-flash",
				efforts = { "off", "low", "high", "max" },
				default_effort = "high",
				effort_map = { xhigh = "max" },
				tool_update = "addition_only",
			},
			{
				model_id = "deepseek-v4-pro",
				efforts = { "off", "low", "high", "max" },
				default_effort = "high",
				effort_map = { xhigh = "max" },
			},
		},
	},
	kimi = {
		label = "Kimi",
		wire = "openai-chat",
		dialect = "kimi",
		models_dev = "moonshotai",
		base_url = "https://api.moonshot.ai/v1",
		api_key_env = "MOONSHOT_API_KEY",
		max_tokens_key = "max_completion_tokens",
		default_model = "kimi-k3.1-pro",
		-- max_output kept at 131072 per Kimi K3 docs (models.dev mirrors full 1 MiB context,
		-- which would leave 0 message budget for compaction).
		models = {
			{
				model_id = "kimi-k3.1-pro",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				tool_update = "addition_only",
			},
			{
				model_id = "kimi-k3",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				tool_update = "addition_only",
			},
		},
	},
	["kimi-cn"] = {
		label = "Kimi (China)",
		wire = "openai-chat",
		dialect = "kimi",
		models_dev = "moonshotai-cn",
		base_url = "https://api.moonshot.cn/v1",
		api_key_env = "MOONSHOT_API_KEY",
		max_tokens_key = "max_completion_tokens",
		default_model = "kimi-k3.1-pro",
		models = {
			{
				model_id = "kimi-k3.1-pro",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				tool_update = "addition_only",
			},
			{
				model_id = "kimi-k3",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				tool_update = "addition_only",
			},
		},
	},
	["kimi-code"] = {
		label = "Kimi Code",
		wire = "openai-chat",
		dialect = "kimi",
		models_dev = "kimi-code-plan-cn",
		reasoning_toggle_off = true,
		base_url = "https://api.kimi.com/coding/v1",
		api_key_env = "KIMI_API_KEY",
		max_tokens_key = "max_completion_tokens",
		default_model = "kimi-for-coding",
		models = {
			{
				model_id = "kimi-for-coding",
				efforts = { "low", "high", "max" },
				default_effort = "max",
				tool_update = "addition_only",
			},
			{
				model_id = "k3.2-flash",
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
			{
				model_id = "k3.1-pro",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
			{
				model_id = "k3",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
		},
	},
	["kimi-code-global"] = {
		label = "Kimi Code (Global)",
		wire = "openai-chat",
		dialect = "kimi",
		models_dev = "kimi-code-plan-global",
		reasoning_toggle_off = true,
		base_url = "https://api.kimi.ai/coding/v1",
		api_key_env = "KIMI_API_KEY",
		max_tokens_key = "max_completion_tokens",
		default_model = "kimi-for-coding",
		models = {
			{
				model_id = "kimi-for-coding",
				efforts = { "low", "high", "max" },
				default_effort = "max",
				tool_update = "addition_only",
			},
			{
				model_id = "k3.2-flash",
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
			{
				model_id = "k3.1-pro",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
			{
				model_id = "k3",
				max_output = 131072,
				efforts = { "low", "high", "max" },
				default_effort = "high",
				tool_update = "addition_only",
			},
		},
	},
	minimax = {
		label = "MiniMax",
		wire = "openai-chat",
		models_dev = "minimax",
		base_url = "https://api.minimax.io/v1",
		api_key_env = "MINIMAX_API_KEY",
		default_model = "MiniMax-M4",
		models = {
			{ model_id = "MiniMax-M4" },
			{ model_id = "MiniMax-M3.1-Flash" },
			{ model_id = "MiniMax-M3" },
		},
	},
	["minimax-cn"] = {
		label = "MiniMax (China)",
		wire = "openai-chat",
		models_dev = "minimax-cn",
		base_url = "https://api.minimax.cn/v1",
		api_key_env = "MINIMAX_API_KEY",
		default_model = "MiniMax-M4",
		models = {
			{ model_id = "MiniMax-M4" },
			{ model_id = "MiniMax-M3.1-Flash" },
			{ model_id = "MiniMax-M3" },
		},
	},
	zai = {
		label = "Z.ai",
		wire = "openai-chat",
		dialect = "zai",
		models_dev = "zai",
		base_url = "https://api.z.ai/api/paas/v4",
		api_key_env = "ZAI_API_KEY",
		default_model = "glm-5.4",
		models = {
			{ model_id = "glm-5.4" },
			{ model_id = "glm-5.3" },
			{ model_id = "glm-5.3-flash" },
			{ model_id = "glm-5.2" },
		},
	},
	["zhipu-cn"] = {
		label = "Zhipu GLM (China)",
		wire = "openai-chat",
		dialect = "zai",
		models_dev = "zhipuai",
		base_url = "https://open.bigmodel.cn/api/paas/v4",
		api_key_env = "ZHIPU_API_KEY",
		default_model = "glm-5.4",
		models = {
			{ model_id = "glm-5.4" },
			{ model_id = "glm-5.3" },
			{ model_id = "glm-5.3-flash" },
			{ model_id = "glm-5.2" },
		},
	},
	xai = {
		label = "xAI",
		wire = "openai-responses",
		dialect = "xai",
		models_dev = "xai",
		base_url = "https://api.x.ai/v1",
		api_key_env = "XAI_API_KEY",
		supports_long_cache_retention = false,
		default_model = "grok-4.7",
		models = { { model_id = "grok-4.7" } },
	},
	openrouter = {
		label = "OpenRouter",
		wire = "openai-chat",
		dialect = "openrouter",
		models_dev = "openrouter",
		base_url = "https://openrouter.ai/api/v1",
		api_key_env = "OPENROUTER_API_KEY",
		key_prefixes = { "sk-or-" },
		effort_param = "openrouter",
		default_model = "anthropic/claude-sonnet-5.6",
		models = {
			{
				model_id = "anthropic/claude-sonnet-5.6",
				efforts = EFFORTS,
			},
			{
				model_id = "google/gemini-4-carbon",
				efforts = EFFORTS,
			},
			{
				model_id = "deepseek/deepseek-v4.1-flash",
				efforts = { "off", "low", "high", "max" },
				default_effort = "high",
				effort_map = { xhigh = "max" },
			},
		},
	},
	ollama = {
		label = "Ollama",
		wire = "openai-chat",
		base_url = "http://localhost:11434/v1",
		no_key = true,
		models = {},
	},
	lmstudio = {
		label = "LM Studio",
		wire = "openai-chat",
		base_url = "http://localhost:1234/v1",
		no_key = true,
		models = {},
	},
}

local PRESET_PROVIDERS = {}
for name in pairs(PRESETS) do
	PRESET_PROVIDERS[#PRESET_PROVIDERS + 1] = name
end
table.sort(PRESET_PROVIDERS)

local PROVIDER_FIELDS = {
	effort_param = "enum:openrouter|reasoning_effort",
	reasoning_format = "enum:openrouter|reasoning_effort|deepseek|kimi|zai|together|qwen|qwen-chat-template|chat-template",
	reasoning_budget_field = "string",
	reasoning_budgets = "table",
	supports_reasoning_effort = "boolean",
	max_tokens_key = "enum:max_tokens|max_completion_tokens",
	cache_control_format = "string",
	supports_long_cache_retention = "boolean",
	supports_prompt_cache_key = "boolean",
	needs_reasoning_placeholder = "boolean",
	markup_healing = "string",
}

local MODEL_FIELDS = {
	needs_reasoning_placeholder = "boolean",
	supports_long_cache_retention = "boolean",
	supports_prompt_cache_key = "boolean",
	cache_control_format = "string",
	markup_healing = "string",
	structured_output = "boolean",
}

return {
	name = "provider-openai-compat",
	-- its provider/* hooks go through ctx.bus
	inject = { "llm", "bus" },
	-- a provider: the minimal profile keeps it
	tags = { "provider" },
	wires = { "openai-chat" },
	providers = PRESET_PROVIDERS,
	config_schema = {
		headers = {
			type = "map",
			default = {},
			desc = "Extra request headers for every endpoint; per-endpoint `headers` win.",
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
	},
	apply = function(ctx, cfg)
		local lib = require("mare_lib")
		lib.validate_cache_retention(cfg.cache_retention, "provider-openai-compat")
		local llm = ctx.llm
		local ensure_wire = lib.lazy(function()
			return require("provider-openai-compat.wire")
		end)
		---@type table<string, string|{kind?: string, retryable?: boolean, hint?: string, generic?: boolean}>
		local wire_error_codes = {}
		---@type mare.WireErrors
		local wire_errors = {
			codes = setmetatable(wire_error_codes, {
				__index = function(_, k)
					return ensure_wire().COMPAT_CODES[k]
				end,
				__pairs = function(_)
					return pairs(ensure_wire().COMPAT_CODES)
				end,
			}),
			overflow = function(msg)
				return ensure_wire().OVERFLOW(msg)
			end,
			image_limit = function(msg, code)
				return ensure_wire().IMAGE_LIMIT(msg, code)
			end,
		}
		local endpoint_factory =
			require("provider-openai-compat.endpoint")({ llm = llm, cfg = cfg, wire = ensure_wire })

		llm:register_wire({
			name = "openai-chat",
			config = cfg,
			route = "chat",
			path = "/chat/completions",
			auth = { "bearer" },
			errors = wire_errors,
			provider = endpoint_factory,
			provider_fields = PROVIDER_FIELDS,
			model_fields = MODEL_FIELDS,
			enrich_model = function(m, entry, mark)
				if type(entry) ~= "table" then
					return
				end
				if m.needs_reasoning_placeholder == nil then
					local il = entry.interleaved
					if il == "reasoning_content" or (type(il) == "table" and il.field == "reasoning_content") then
						m.needs_reasoning_placeholder = true
						mark("needs_reasoning_placeholder")
					end
				end
				if m.tool_update == nil and entry.dynamically_loaded_tools == true then
					m.tool_update = "addition_only"
					mark("tool_update")
				end
			end,
			---@param req mare.LlmRequest
			encode = function(req, ep)
				local wire = ensure_wire()
				local prov_name = ep.provider or ep.name or "openai-compat"
				local model = req.model
				local schema_sanitize = require("mare_lib.schema_sanitize")
				local compat_base = ep.base_url
					or (type(ep.url) == "string" and ep.url:gsub("/chat/completions$", "") or "")
				local wire_url = ep.url
				local dialect = schema_sanitize.detect_dialect(ep.dialect, compat_base, model.id)
				local kimi_defer = dialect.kimi == true and model.tool_update == "addition_only"
				local tools, deferred_tools =
					wire.convert_tools(req.tools, dialect, kimi_defer and { defer_loading = true } or nil)
				local has_tools = type(req.tools) == "table" and #req.tools > 0
				local prov_cfg = ep.provider_config
				local ep_cfg = type(ep.endpoint_config) == "table" and ep.endpoint_config or ep
				local retention, read_only, supports_long =
					lib.resolve_cache_retention(req, model, prov_cfg, ep.wire_config or cfg, ep_cfg, ep.global_config)
				local placeholder_reasoning = lib.needs_reasoning_placeholder(
					model,
					ep,
					dialect.deepseek == true
						or (type(wire_url) == "string" and wire_url:lower():find("deepseek", 1, true) ~= nil),
					llm:model_sources(model.ref)
				)
				local healing_pattern = wire.resolve_markup_healing(ep, model, compat_base)
				local body = {
					model = model.id,
					messages = wire.convert_messages(req.system, req.messages, prov_name, {
						url = wire_url,
						model_id = model.id,
						has_tools = has_tools,
						placeholder_reasoning = placeholder_reasoning,
						deferred_tools = deferred_tools,
						markup_healing = healing_pattern,
					}),
					stream = true,
					stream_options = { include_usage = true },
				}
				local is_openai_url = wire.is_openai_host(wire_url)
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
				-- the one prompt_cache_key decision: retention "none"
				-- (req.cache = false included) and an explicit supports_prompt_cache_key = false omit it
				if retention ~= "none" and allow_key then
					body.prompt_cache_key = wire.clamp_prompt_cache_key(req.session_id)
				end
				if retention == "long" and not read_only and allow_long then
					body.prompt_cache_retention = "24h"
				end
				local cc_format =
					lib.resolve_cache_cap("cache_control_format", nil, model, prov_cfg, ep_cfg, ep.wire_config or cfg)
				local is_openrouter = ep.dialect == "openrouter"
					or ep_cfg.effort_param == "openrouter"
					or (type(prov_cfg) == "table" and prov_cfg.effort_param == "openrouter")
					or lib.is_openrouter(ep.dialect, compat_base)
				local use_anthropic_cc = cc_format == "anthropic"
					or (is_openrouter and type(model.id) == "string" and model.id:match("^anthropic/") ~= nil)
				if #tools > 0 then
					body.tools = tools
					if req.tool_choice == "none" then
						body.tool_choice = "none" -- summary requests
					end
				end
				if use_anthropic_cc then
					local cc = lib.anthropic_cache_control(retention, supports_long, read_only)
					if cc ~= nil then
						wire.apply_anthropic_cache_control(body.messages, body.tools, cc)
					end
				end
				if req.max_tokens then
					local max_key = ep_cfg.max_tokens_key
						or (type(prov_cfg) == "table" and prov_cfg.max_tokens_key)
						or "max_tokens"
					local body_map = body --[[@as table<string, any>]]
					body_map[max_key] = req.max_tokens
				end
				if req.output_schema ~= nil then
					if
						model and (model --[[@as table]]).structured_output == false
					then
						body.response_format = { type = "json_object" }
						if llm.note_param then
							llm:note_param(model, {
								param = "response_format",
								from = "json_schema",
								to = "json_object",
								kind = "downgrade",
							})
						end
					else
						local out_dialect =
							schema_sanitize.detect_dialect(ep.dialect, compat_base, model.id, { output_schema = true })
						body.response_format = {
							type = "json_schema",
							json_schema = {
								name = "mare_output_schema",
								strict = true,
								schema = schema_sanitize.sanitize(req.output_schema, out_dialect),
							},
						}
					end
				end
				local headers = { accept = "text/event-stream" }
				-- OpenRouter session affinity for sticky routing
				if is_openrouter and type(req.session_id) == "string" and req.session_id ~= "" then
					headers["x-session-id"] = req.session_id
				end
				local tool_names = nil
				local function collect_tool_names(list)
					if type(list) ~= "table" then
						return
					end
					for _, t in ipairs(list) do
						local fn_def = type(t) == "table" and t["function"] or nil
						if type(fn_def) == "table" and type(fn_def.name) == "string" and fn_def.name ~= "" then
							tool_names = tool_names or {}
							tool_names[fn_def.name] = true
						end
					end
				end
				collect_tool_names(tools)
				for _, m in ipairs(body.messages or {}) do
					if type(m) == "table" and m.role == "system" and type(m.tools) == "table" then
						collect_tool_names(m.tools)
					end
				end
				return {
					method = "POST",
					url = wire_url,
					headers = headers,
					body = body,
					model = model.id,
				}, { markup_healing = healing_pattern, tool_names = tool_names }
			end,
			decoder = function(sink, context)
				local wire = ensure_wire()
				local ep, wire_req = context.endpoint or {}, context.request or {}
				local st = type(context.state) == "table" and context.state or {}
				local healing_pattern = st.markup_healing
				if healing_pattern == nil then
					healing_pattern = wire.resolve_markup_healing(ep, wire_req.model, ep.base_url or wire_req.url)
				end
				local P = wire.new_parser(sink, function(e)
					return { source = "stream", payload = e }
				end, {
					is_openrouter = lib.is_openrouter(ep.dialect, wire_req.url),
					markup_healing = healing_pattern,
					tool_names = st.tool_names,
				})
				return { event = P.feed, body = P.feed_body, finish = P.finish_message }
			end,
		})

		local batch = {}
		for _, name in ipairs(PRESET_PROVIDERS) do
			local entry = table.copy(PRESETS[name])
			entry.provider = name
			batch[#batch + 1] = entry
		end
		llm:register_providers(batch)
	end,
}
