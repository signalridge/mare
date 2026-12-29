-- provider-openai-compat.usage: token usage of a Chat Completions chunk.

local M = {}

--- Cache reads come from prompt_tokens_details.cached_tokens (OpenAI, OpenRouter),
--- prompt_cache_hit_tokens (DeepSeek), top-level cached_tokens or Anthropic-style
--- cache_read_input_tokens (DigitalOcean); cache writes from
--- prompt_tokens_details.cache_write_tokens (OpenRouter),
--- prompt_tokens_details.cache_creation_input_tokens (Alibaba), or Anthropic-style
--- cache_created_input_tokens / cache_creation_input_tokens (DigitalOcean), never subtracted from
--- the reads; input clamped at 0. completion_tokens normally includes the reasoning tokens
--- (OpenAI, DeepSeek). xAI-style usage reports them outside it; that case is taken only when
--- total_tokens confirms it (total = prompt + completion + reasoning, the rule dim uses), so
--- OpenAI and DeepSeek shapes are never counted twice.
function M.parse(u, opts)
	if type(u) ~= "table" or next(u) == nil then
		return nil
	end
	local details = type(u.prompt_tokens_details) == "table" and u.prompt_tokens_details or {}
	local cached = tonumber(details.cached_tokens)
		or tonumber(u.prompt_cache_hit_tokens)
		or tonumber(u.cached_tokens)
		or tonumber(u.cache_read_input_tokens)
		or 0
	local written = tonumber(details.cache_write_tokens)
		or tonumber(details.cache_creation_input_tokens)
		or tonumber(u.cache_created_input_tokens)
		or tonumber(u.cache_creation_input_tokens)
		or 0
	local cdetails = type(u.completion_tokens_details) == "table" and u.completion_tokens_details or {}
	local prompt = tonumber(u.prompt_tokens)
	local completion = tonumber(u.completion_tokens) or 0
	local reasoning = tonumber(cdetails.reasoning_tokens) or tonumber(u.reasoning_tokens)
	local output = completion
	if reasoning and reasoning > 0 and prompt and tonumber(u.total_tokens) == prompt + completion + reasoning then
		output = completion + reasoning
	end
	local out = {
		input = math.max(0, (prompt or 0) - cached - written),
		output = output,
		cache_read = cached,
		cache_write = written,
		reasoning = reasoning,
	}
	if opts and opts.is_openrouter then
		local reported = require("mare_lib").openrouter_cost(u)
		if reported ~= nil then
			out.cost = reported
		end
	end
	return out
end

return M
