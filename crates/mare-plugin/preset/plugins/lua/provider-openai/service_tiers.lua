-- provider-openai.service_tiers: models.dev enrichment for the `openai-responses` wire
-- (placeholder reasoning flag, API-key Flex tier and known OpenAI tier cost multipliers).
-- Part of the `provider-openai` plugin (plugins/provider-openai.lua).
local M = {}

local FLEX_TIER = {
	id = "flex",
	name = "Flex",
	description = "Lower cost with slower, variable response times.",
	cost_scale = 0.5,
}

--- True when an OpenAI API model may accept `service_tier = "flex"`.
--- OpenAI's Flex processing guide states Flex is unavailable on GPT-6.2 Astra/Sol and will not be
--- added to future models.
local function supports_flex(model_id)
	local id = type(model_id) == "string" and model_id:lower() or ""
	if id:match("^gpt%-6%.[2-9]") or id:match("^gpt%-[7-9]") then
		return false
	end
	return true
end

--- Cost multiplier for a known OpenAI API service tier, or nil when not known.
--- Flex is 0.5x Standard (Batch rates); Fast/Priority is 2x Standard (2.5x for gpt-5.5).
local function known_scale(model_id, tier_id)
	if tier_id == "flex" then
		return 0.5
	end
	if tier_id == "priority" or tier_id == "fast" then
		return model_id == "gpt-5.5" and 2.5 or 2
	end
	return nil
end

--- Copy `existing` tiers, fill missing `cost_scale` entries for known OpenAI API tiers, and
--- append `flex` when supported and absent. Does not add `priority` unless already advertised, and
--- does not mutate the input table.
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
--- `known_oauth` is true when ChatGPT OAuth is known to be active (nil before auth is read).
function M.enrich(m, entry, mark, known_oauth)
	if m.needs_reasoning_placeholder == nil and type(entry) == "table" then
		local il = entry.interleaved
		if il == "reasoning_content" or (type(il) == "table" and il.field == "reasoning_content") then
			m.needs_reasoning_placeholder = true
			mark("needs_reasoning_placeholder")
		end
	end
	if m.provider == "openai" and known_oauth ~= true then
		local tiers = api_key_tiers(m.id, m.service_tiers)
		if tiers then
			m.service_tiers = tiers
			mark("service_tiers")
		end
	end
end

return M
