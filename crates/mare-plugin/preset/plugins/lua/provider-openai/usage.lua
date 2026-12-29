-- provider-openai.usage: a Responses `usage` object in mare's usage fields;
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded by provider-openai.wire.

--- the tier a response was served at, or nil. A server may name the `priority` tier "fast", and
--- ChatGPT answers "default" to a request for another tier it did serve: `requested` is the tier a
--- ChatGPT request asked for.
local function served_tier(reported, requested)
	local tier = type(reported) == "string" and reported or nil
	if requested and (tier == nil or tier == "default") then
		tier = requested
	end
	return tier == "fast" and "priority" or tier
end

--- Convert provider usage to mare's uncached input and separate cache counts, with the service
--- tier the response reports.
return function(u, reported_tier, chatgpt_tier)
	u = u or {}
	local cached = u.input_tokens_details and u.input_tokens_details.cached_tokens or 0
	local written = u.input_tokens_details and u.input_tokens_details.cache_write_tokens or 0
	return {
		input = math.max(0, (u.input_tokens or 0) - cached - written),
		output = u.output_tokens or 0,
		cache_read = cached,
		cache_write = written,
		reasoning = (u.output_tokens_details and tonumber(u.output_tokens_details.reasoning_tokens))
			or tonumber(u.reasoning_tokens),
		service_tier = served_tier(reported_tier, chatgpt_tier),
	}
end
