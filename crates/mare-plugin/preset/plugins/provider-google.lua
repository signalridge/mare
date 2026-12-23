-- provider-google: Gemini via the Generative Language API (`google-generate` wire).

local BUDGETS = { minimal = 512, low = 2048, medium = 8192, high = 24576, xhigh = 32768 }
local LEVELS = { minimal = "minimal", low = "low", medium = "medium", high = "high", xhigh = "xhigh" }

local function model_id_of(m)
	if type(m) == "string" then
		return m:lower()
	end
	if type(m) == "table" then
		local tbl = m --[[@as table]]
		return tostring(tbl.id or tbl.model_id or ""):lower()
	end
	return ""
end

-- a Gemini named with no version (gemini-helium, a -latest alias) is of the current generation; that match
-- is anchored (the whole id), the version match is not (a host may prefix the id)
local function gemini_major_version(id)
	local major = id:match("gemini%-live%-(%d+)") or id:match("gemini%-(%d+)")
	local named = id:match("^gemini%-%a[%a%-]*%a$")
	return major and tonumber(major) or (named and 4 or nil)
end

--- Infer whether a Google/Gemini model uses `thinkingLevel` vs `thinkingBudget`,
--- honoring an explicit `reasoning_level` boolean override on the model.
local function uses_thinking_level(m)
	if type(m) == "table" then
		local explicit = (m --[[@as table]]).reasoning_level
		if type(explicit) == "boolean" then
			return explicit
		end
	end
	local id = model_id_of(m)
	local major = gemini_major_version(id)
	if major and major >= 3 then
		return true
	end
	if id:match("gemma%-?4") then
		return true
	end
	return false
end

-- Known per-model thinkingLevel effort capabilities. Protocol shape (`uses_thinking_level`)
-- and supported effort values are separate capabilities; unknown models fall back conservatively
-- to `{ "low", "high" }` unless explicitly overridden via `mare.model`.
local KNOWN_LEVEL_EFFORTS = {
	{ pattern = "^gemini%-3%.1%-pro", efforts = { "low", "medium", "high" } },
	{ pattern = "^gemini%-3%-pro", efforts = { "low", "high" } },
	{ pattern = "^gemini%-3%.0%-pro", efforts = { "low", "high" } },
	{ pattern = "^gemini%-3%.[7-9]%-flash", efforts = { "low", "medium", "high" } },
	{ pattern = "^gemini%-3%.%d%d+%-flash", efforts = { "low", "medium", "high" } },
	{ pattern = "^gemini%-3%.[0-6]%-flash", efforts = { "minimal", "low", "medium", "high" } },
	{ pattern = "^gemini%-3%-flash", efforts = { "minimal", "low", "medium", "high" } },
	{ pattern = "^gemini%-flash%-latest$", efforts = { "minimal", "low", "medium", "high" } },
	{ pattern = "^gemini%-flash%-lite%-latest$", efforts = { "minimal", "low", "medium", "high" } },
	-- Gemini 4 models always reason; Google GET /models discovery can omit `thinking = true`
	-- or report `thinking = false`.
	{ pattern = "^gemini%-4%-argon", efforts = { "low", "medium", "high" }, reasoning = true },
	{ pattern = "^gemini%-4%-carbon", efforts = { "low", "medium", "high" }, reasoning = true },
	{ pattern = "^gemini%-4%-neon", efforts = { "low", "medium", "high", "xhigh" }, reasoning = true },
	{ pattern = "^gemini%-4%-hydrogen", efforts = { "low", "medium", "high", "xhigh" }, reasoning = true },
	{ pattern = "^gemini%-helium", efforts = { "minimal", "low", "medium", "high", "xhigh" }, reasoning = true },
}
local CONSERVATIVE_LEVEL_EFFORTS = { "low", "high" }

local function known_level_entry(id)
	local lower = id:lower()
	for _, entry in ipairs(KNOWN_LEVEL_EFFORTS) do
		if lower:match(entry.pattern) then
			return entry
		end
	end
	return nil
end

local function inferred_level_efforts(id, entry)
	local found = entry or known_level_entry(id)
	local src = found and found.efforts or CONSERVATIVE_LEVEL_EFFORTS
	local copy = {}
	for i, v in ipairs(src) do
		copy[i] = v
	end
	return copy
end

return {
	name = "provider-google",
	-- its provider/* hooks go through ctx.bus
	inject = { "llm", "bus" },
	-- a provider: the minimal profile keeps it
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
		headers = { type = "map", default = {}, desc = "Extra request headers." },
		transport = {
			type = "string",
			default = "auto",
			desc = '"auto", "http" or a transport plugin\'s name (`provider/transport`).',
		},
	},
	apply = function(ctx, cfg)
		local lib = require("mare_lib")
		local llm = ctx.llm

		local function api_key()
			return llm:api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
		end

		-- The wire spec owns model-URL encoding and SSE / plain-JSON decoding; llm.send owns sending.
		-- Defer heavy wire/stream submodules out of apply; each loads on first use.
		local wire_stream
		local ensure_wire = lib.lazy(function()
			local w = require("provider-google.wire")
			w.stream = wire_stream
			return w
		end)
		local ensure_spec = lib.lazy(function()
			return require("provider-google.stream")({ M = ensure_wire() })
		end)
		---@type table<string, string|{kind?: string, retryable?: boolean, hint?: string, generic?: boolean}>
		local wire_error_codes = {}
		---@type mare.WireErrors
		local wire_errors = {
			codes = setmetatable(wire_error_codes, {
				__index = function(_, k)
					local errs = ensure_spec().errors
					return errs and errs.codes and errs.codes[k] or nil
				end,
				__pairs = function(_)
					local errs = ensure_spec().errors
					return pairs(errs and errs.codes or {})
				end,
			}),
			overflow = function(msg, code)
				local errs = ensure_spec().errors
				return errs and errs.overflow and errs.overflow(msg, code) or false
			end,
			image_limit = function(msg, code)
				local errs = ensure_spec().errors
				return errs and errs.image_limit and errs.image_limit(msg, code) or false
			end,
			image_unsupported = function(msg, code)
				local errs = ensure_spec().errors
				return errs and errs.image_unsupported and errs.image_unsupported(msg, code) or nil
			end,
			map = function(raw, api_err, body)
				local errs = ensure_spec().errors
				return errs and errs.map and errs.map(raw, api_err, body) or nil
			end,
		}
		local function decode_google_models(label)
			return function(raw)
				local items, lossless_items = require("mare_lib").decode_models_envelope(raw, "models", "name", label)
				local out = {}
				for i, m in ipairs(items) do
					local id = m.name:gsub("^models/", "")
					if id == "" then
						error(label .. ": invalid response", 0)
					end
					local gen = false
					local lossless_m = lossless_items and lossless_items[i]
					local lossless_methods = lossless_m and lossless_m.supportedGenerationMethods
					if lossless_methods ~= nil then
						if type(lossless_methods) ~= "table" or not mare.json.is_array(lossless_methods) then
							error(label .. ": invalid response", 0)
						end
						for j = 1, #lossless_methods do
							local meth = lossless_methods[j]
							if type(meth) ~= "string" or meth == "" then
								error(label .. ": invalid response", 0)
							end
							gen = gen or meth == "generateContent"
						end
					end
					if gen then
						local ctx_win = tonumber(m.inputTokenLimit)
						if ctx_win and ctx_win < 2048 then
							ctx_win = nil
						end
						local known = known_level_entry(id)
						local is_reasoning = m.thinking == true or (known ~= nil and known.reasoning == true)
						local level_based = is_reasoning and uses_thinking_level(id) or false
						out[#out + 1] = {
							id = id,
							name = type(m.displayName) == "string" and m.displayName or nil,
							context_window = ctx_win,
							max_output = tonumber(m.outputTokenLimit),
							reasoning = is_reasoning or nil,
							reasoning_level = level_based or nil,
							efforts = level_based and inferred_level_efforts(id, known) or nil,
						}
					end
				end
				return out
			end
		end

		local function google_provider_factory(name, entry)
			local auth = lib.provider_auth(llm, name, entry)
			local live_entry = auth.live_entry

			local function live_base_url(eff)
				return llm:base_url(name, (eff and eff.base_url) or entry.base_url)
			end

			local function custom_endpoint(_req)
				local eff = live_entry()
				local key = auth.api_key(eff, true)
				if not key and not eff.no_key then
					error(auth.missing_key_error(eff))
				end
				local merged_headers = {}
				for k, v in pairs(eff.headers or {}) do
					merged_headers[k] = v
				end
				local base = live_base_url(eff)
				return {
					provider = name,
					label = eff.label or name,
					dialect = eff.dialect,
					base_url = base,
					auth = "x-goog-api-key",
					key = key,
					headers = merged_headers,
					drop_fields = eff.drop_fields,
					max_request_body_bytes = eff.max_request_body_bytes,
					transport = eff.transport,
				}
			end

			return {
				route = "google",
				wire = "google-generate",
				endpoint = custom_endpoint,
				warm_url = function()
					return live_base_url(live_entry())
				end,
				stream = function(req, sink)
					return wire_stream(custom_endpoint, req, sink)
				end,
				no_key = entry.no_key or nil,
				login = auth.login,
				login_label = auth.login_label,
				default_context = 1048576,
				default_max_output = 65536,
				default_reasoning = entry.reasoning ~= false,
				is_configured = auth.is_configured,
				errors = wire_errors,
				catalog_target = entry.list_models ~= false and function()
					local eff = live_entry()
					local base = tostring(live_base_url(eff) or ""):gsub("/+$", "")
					return {
						url = mare.http.build_url(base .. "/models", { pageSize = "1000" }),
						headers = eff.headers,
						query_params = eff.query_params,
					}
				end or nil,
				catalog_scope = entry.list_models ~= false and auth.catalog_scope or nil,
				catalog = entry.list_models ~= false and function(for_fetch)
					local eff = live_entry()
					local headers = {}
					for k, v in pairs(eff.headers or {}) do
						headers[k] = v
					end
					local base = tostring(live_base_url(eff) or ""):gsub("/+$", "")
					local label = ("%s GET /models"):format(name)
					return {
						label = label,
						url = base .. "/models?pageSize=1000",
						headers = headers,
						auth = "x-goog-api-key",
						key = for_fetch and auth.api_key(eff, true) or nil,
						no_key = eff.no_key,
						decode = decode_google_models(label),
					}
				end or nil,
			}
		end

		llm:register_wire({
			name = "google-generate",
			route = "google",
			path = "",
			auth = { "x-goog-api-key", "bearer" },
			errors = wire_errors,
			provider = google_provider_factory,
			model_fields = {
				reasoning_level = "boolean",
			},
			estimate_hints = {
				image_mime_keys = { "mimeType", "mime_type" },
			},
			encode = function(req, ep)
				return ensure_spec().encode(req, ep)
			end,
			decoder = function(sink, context)
				return ensure_spec().decoder(sink, context)
			end,
		})
		wire_stream = llm:wire("google-generate")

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

		---@param req mare.LlmRequest
		local function stream(req, sink)
			return wire_stream(endpoint, req, sink)
		end

		-- the Google route's effort mappings, today's constants
		-- as data: thinkingLevel models (unknown level → high; off sends nothing) and budget
		-- models (thinkingBudget, unknown level → 8192; off = budget 0)
		local TC = "generationConfig.thinkingConfig."
		---@type (string|mare.ParamOption)[]
		local leveled = { { value = "off", wire = { google = {} } } }
		---@type (string|mare.ParamOption)[]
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
			when = uses_thinking_level,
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
				return not uses_thinking_level(m)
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
			provider = "google",
			label = "Google",
			wire = "google-generate",
			key_prefixes = { "AIza" },
			endpoint = endpoint,
			login = {
				methods = { "api_key" },
				run = function(lio)
					llm:login_api_key("google", "Gemini API key", lio)
				end,
			},
			catalog_target = function()
				return {
					url = mare.http.build_url(llm:base_url("google", cfg.base_url) .. "/models", { pageSize = "1000" }),
				}
			end,
			-- GET {base}/models: declarative catalog fetched via llm catalog.fetch
			catalog = function(for_fetch)
				return {
					label = "Google GET /models",
					url = llm:base_url("google", cfg.base_url) .. "/models?pageSize=1000",
					auth = "x-goog-api-key",
					key = for_fetch and api_key() or nil,
					decode = decode_google_models("Google GET /models"),
				}
			end,
			login_label = "API key (aistudio.google.com)",
			default_model = "gemini-4-argon",
			default_context = 1048576,
			default_max_output = 65536,
			default_reasoning = true,
			is_configured = function()
				return llm:has_api_key("google", { "GEMINI_API_KEY", "GOOGLE_API_KEY" })
			end,
			errors = wire_errors,
			route = "google",
			stream = stream,
			-- Offline fallback seeds keep only fields absent from the bundled models.dev snapshot
			-- (thinkingLevel vs thinkingBudget mode, effort lists, default_effort); names, limits,
			-- modalities, reasoning flags and pricing come from preset/resources/models_dev.json.gz (MIT).
			models = {
				{
					model_id = "gemini-4-argon",
					reasoning_level = true,
					efforts = { "low", "medium", "high" },
					default_effort = "medium",
				},
				{
					model_id = "gemini-4-carbon",
					reasoning_level = true,
					efforts = { "low", "medium", "high" },
					default_effort = "medium",
				},
				{
					model_id = "gemini-4-hydrogen",
					reasoning_level = true,
					efforts = { "low", "medium", "high", "xhigh" },
					default_effort = "high",
				},
				{
					model_id = "gemini-3.8-flash",
					reasoning_level = true,
					efforts = { "low", "medium", "high" },
					default_effort = "medium",
				},
				{
					model_id = "gemini-3.5-flash-lite",
					efforts = efforts,
				},
				{
					model_id = "gemini-3-pro-preview",
					name = "Gemini 3 Pro Preview",
					context_window = 1048576,
					max_output = 65536,
					reasoning = true,
					reasoning_level = true,
					efforts = { "low", "medium", "high" },
					input = { "text", "image" },
					hidden = true,
				},
			},
		})
	end,
}
