-- provider-openai.service_tiers: models.dev enrichment for the `openai-responses` wire
-- (placeholder reasoning flag, API-key Flex tier and sourced OpenAI tier cost multipliers).
-- Part of the `provider-openai` plugin (plugins/provider-openai.lua).
local M = {}

local FLEX_TIER = {
	id = "flex",
	name = "Flex",
	description = "Lower cost with slower, variable response times.",
	cost_scale = 0.5,
}

-- Closed list of OpenAI API models listed in the Flex pricing table (0.5x Standard).
-- Source: https://developers.openai.com/api/docs/pricing and
-- https://developers.openai.com/api/docs/guides/flex-processing (read 2026-12-30).
-- The Flex guide states: "Flex is unavailable on GPT-6.2 Astra and GPT-6.2 Sol, and we won't be
-- adding it to future models."
local FLEX_MODELS = {
	["gpt-6-astra"] = true,
	["gpt-6-sol"] = true,
	["gpt-6-luna"] = true,
	["gpt-6.1-sol"] = true,
	["gpt-6.1-terra"] = true,
	["gpt-5.6-sol"] = true,
	["gpt-5.6-terra"] = true,
	["gpt-5.6-luna"] = true,
	["gpt-5.5"] = true,
	["gpt-5.5-pro"] = true,
	["gpt-5.4"] = true,
	["gpt-5.4-pro"] = true,
	["gpt-5.4-mini"] = true,
	["gpt-5.2"] = true,
	["gpt-5.1"] = true,
}

--- Lowercase model id with an optional trailing dated snapshot (`-YYYY-MM-DD`) stripped.
local function base_model_id(model_id)
	if type(model_id) ~= "string" then
		return ""
	end
	local id = model_id:lower()
	return (id:gsub("%-%d%d%d%d%-%d%d%-%d%d$", ""))
end

local function supports_flex(model_id)
	return FLEX_MODELS[base_model_id(model_id)] == true
end

-- Sourced OpenAI API cost multipliers relative to Standard pricing.
-- Source: https://developers.openai.com/api/docs/guides/priority-processing and
-- https://developers.openai.com/api/docs/pricing (read 2026-12-30).
-- `gpt-4o-mini` is omitted because its ratio is not an exact factor (~1.67x).
local function known_scale(model_id, tier_id)
	local base = base_model_id(model_id)
	if tier_id == "flex" then
		return FLEX_MODELS[base] and 0.5 or nil
	end
	if tier_id == "priority" or tier_id == "fast" then
		if base == "gpt-5.5" then
			return 2.5
		end
		if base:match("^gpt%-[56][%.%-]") then
			return 2
		end
		if base == "gpt-4.1" or base == "gpt-4.1-mini" then
			return 1.75
		end
		if base == "gpt-4o" then
			return 1.7
		end
		return nil
	end
	return nil
end

--- Copy `existing` tiers, fill missing `cost_scale` entries for sourced OpenAI API tiers, and
--- append `flex` when the model is in `FLEX_MODELS` and it is absent. Does not add `priority`
--- unless already advertised, and does not mutate the input table.
local function api_key_tiers(model_id, existing)
	local out, has_flex, changed = {}, false, false
	if type(existing) == "table" then
		for _, tier in ipairs(existing) do
			if type(tier) == "table" and type(tier.id) == "string" and tier.id ~= "" then
				local copy = table.copy(tier)
				if copy.id == "flex" then
					has_flex = true
				end
				if copy.cost_scale == nil then
					local scale = known_scale(model_id, copy.id)
					if scale ~= nil then
						copy.cost_scale = scale
						changed = true
					end
				end
				out[#out + 1] = copy
			end
		end
	end
	if not has_flex and supports_flex(model_id) then
		out[#out + 1] = table.copy(FLEX_TIER)
		changed = true
	end
	return changed and out or nil
end

--- True when `url` targets `api.openai.com` or `chatgpt.com`.
function M.is_openai_host(url)
	local host = type(url) == "string" and url:match("^https?://([^/:]+)") or nil
	if type(host) ~= "string" then
		return false
	end
	host = host:lower()
	return host == "api.openai.com" or host == "chatgpt.com"
end

--- Enrich a model on the `openai-responses` wire from its models.dev entry.
--- `auth_mode` is `"api_key"`, `"chatgpt"`, or `nil` (unknown / unconfigured); only `"api_key"`
--- receives API-key Flex and sourced API cost scales.
function M.enrich(m, entry, mark, auth_mode)
	if m.needs_reasoning_placeholder == nil and type(entry) == "table" then
		local il = entry.interleaved
		if il == "reasoning_content" or (type(il) == "table" and il.field == "reasoning_content") then
			m.needs_reasoning_placeholder = true
			mark("needs_reasoning_placeholder")
		end
	end
	if m.provider == "openai" and auth_mode == "api_key" then
		local tiers = api_key_tiers(m.id, m.service_tiers)
		if tiers then
			m.service_tiers = tiers
			mark("service_tiers")
		end
	end
end

return M
