-- provider-google: Gemini via the Generative Language API (`google-generate` wire).
-- Ref: pi-ai google-generative-ai.ts / google-shared.ts

local BUDGETS = { minimal = 512, low = 2048, medium = 8192, high = 24576, xhigh = 32768 }
local LEVELS = { minimal = "low", low = "low", medium = "high", high = "high", xhigh = "high" }

local M = {}

return {
	name = "provider-google",
	-- its provider/* hooks go through ctx.bus (§14.12 ①)
	inject = { "llm", "bus" },
	-- a provider: the minimal profile keeps it (SPEC §3.5.1)
	tags = { "provider" },
	providers = { "google" },
	-- the llm wire it registers (llm:register_wire), known even while this plugin is off
	wires = { "google-generate" },
	config_schema = {
		base_url = {
			type = "string",
			default = "https://generativelanguage.googleapis.com/v1beta",
			desc = "API endpoint root.",
		},
		headers = { type = "map", default = {}, desc = "Extra request headers (SPEC §4)." },
		transport = {
			type = "string",
			default = "auto",
			desc = '"auto", "http" or a transport plugin\'s name (`provider/transport`).',
		},
	},
	M = M,
	apply = function(ctx, cfg)
		local llm = ctx.llm

		local function api_key()
			return llm:api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
		end

		-- The wire spec owns model-URL encoding and SSE / plain-JSON decoding; llm.send owns sending.
		require("provider-google.wire")(M)
		local spec = require("provider-google.stream")({ M = M })
		llm:register_wire(spec)
		M.stream = llm:wire(spec.name)

		local function endpoint(_req)
			local key = api_key()
			if not key then
				error({
					message = "Google is not configured: run /login google or set GEMINI_API_KEY",
					retryable = false,
				})
			end
			return {
				provider = "google",
				label = "Google",
				base_url = llm:base_url("google", cfg.base_url),
				key = key,
				headers = cfg.headers,
				transport = cfg.transport,
			}
		end

		local function stream(req, sink)
			return M.stream(endpoint, req, sink)
		end

		-- the Google route's effort mappings (llm/params, SPEC §3.3.2 模型参数), today's constants
		-- as data: thinkingLevel models (unknown level → high; off sends nothing) and budget
		-- models (thinkingBudget, unknown level → 8192; off = budget 0)
		local TC = "generationConfig.thinkingConfig."
		local leveled = { { value = "off", wire = { google = {} } } }
		local budgeted = { { value = "off", wire = { google = { [TC .. "thinkingBudget"] = 0 } } } }
		for _, e in ipairs({ "minimal", "low", "medium", "high", "xhigh" }) do
			leveled[#leveled + 1] = {
				value = e,
				wire = { google = { [TC .. "includeThoughts"] = true, [TC .. "thinkingLevel"] = LEVELS[e] } },
			}
			budgeted[#budgeted + 1] = {
				value = e,
				wire = { google = { [TC .. "includeThoughts"] = true, [TC .. "thinkingBudget"] = BUDGETS[e] } },
			}
		end
		llm:define_params({
			route = "google",
			when = function(m)
				return m.thinking_level
			end,
			define = {
				effort = {
					options = leveled,
					wire = { google = { [TC .. "includeThoughts"] = true, [TC .. "thinkingLevel"] = "high" } },
				},
			},
		})
		llm:define_params({
			route = "google",
			when = function(m)
				return not m.thinking_level
			end,
			define = {
				effort = {
					options = budgeted,
					wire = { google = { [TC .. "includeThoughts"] = true, [TC .. "thinkingBudget"] = 8192 } },
				},
			},
		})

		local efforts = { "off", "minimal", "low", "medium", "high", "xhigh" }
		llm:register_provider({
			warm_url = function()
				return (cfg.base_url or "https://generativelanguage.googleapis.com")
			end,
			name = "google",
			label = "Google",
			wire = "google-generate",
			endpoint = endpoint,
			login = function(lio)
				llm:login_api_key("google", "Gemini API key", lio)
			end,
			catalog_target = function()
				return {
					url = mare.http.build_url(llm:base_url("google", cfg.base_url) .. "/models", { pageSize = "1000" }),
				}
			end,
			-- GET {base}/models (SPEC §3.3.2 model catalogue): the generateContent models, with
			-- their token limits and thinking support
			list_models = function()
				local key = api_key()
				if not key then
					return nil
				end
				local resp = mare.http.request({
					method = "GET",
					url = llm:base_url("google", cfg.base_url) .. "/models?pageSize=1000",
					headers = { ["x-goog-api-key"] = key, accept = "application/json" },
					timeout_ms = 15000,
					redirect = "same-origin",
				})
				if not resp.ok then
					error(("Google GET /models: HTTP %s"):format(tostring(resp.status)))
				end
				local items, lossless_items =
					require("mare_lib").decode_models_envelope(resp:text(), "models", "name", "Google GET /models")
				local out = {}
				for i, m in ipairs(items) do
					local id = m.name:gsub("^models/", "")
					if id == "" then
						error("Google GET /models: invalid response", 0)
					end
					local gen = false
					local lossless_m = lossless_items and lossless_items[i]
					local lossless_methods = lossless_m and lossless_m.supportedGenerationMethods
					if lossless_methods ~= nil then
						if type(lossless_methods) ~= "table" or not mare.json.is_array(lossless_methods) then
							error("Google GET /models: invalid response", 0)
						end
						for j = 1, #lossless_methods do
							local meth = lossless_methods[j]
							if type(meth) ~= "string" or meth == "" then
								error("Google GET /models: invalid response", 0)
							end
							gen = gen or meth == "generateContent"
						end
					end
					if gen then
						out[#out + 1] = {
							id = id,
							name = type(m.displayName) == "string" and m.displayName or nil,
							context_window = tonumber(m.inputTokenLimit),
							max_output = tonumber(m.outputTokenLimit),
							reasoning = m.thinking == true or nil,
						}
					end
				end
				return out
			end,
			login_label = "API key (aistudio.google.com)",
			default_model = "gemini-2.5-pro",
			default_context = 1048576,
			default_max_output = 65536,
			default_reasoning = true,
			is_configured = function()
				return llm:has_api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
			end,
			route = "google",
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
