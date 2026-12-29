-- provider-openai.usage: a Responses `usage` object in mare's usage fields;
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded by provider-openai.wire.

--- Convert provider usage to mare's uncached input and separate cache counts.
return function(u)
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
	}
end
