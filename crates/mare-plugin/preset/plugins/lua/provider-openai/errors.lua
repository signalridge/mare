-- provider-openai.errors: Responses API error classification metadata shared by provider-openai
-- registration and provider-openai.wire without eagerly loading the full wire module at startup.
return {
	codes = {
		subscription_sharing_usage_limit_exceeded = "quota",
		subscription_sharing_workplace_individual_usage_limit_exceeded = "quota",
		model_not_found = "model_not_found",
		server_is_overloaded = "overloaded",
		rate_limit_exceeded = "rate_limit",
		slow_down = "rate_limit",
		server_error = { kind = "server", generic = true },
		internal_error = { kind = "server", generic = true },
		websocket_connection_limit_reached = "transport",
		previous_response_not_found = "transport",
		cyber_policy = "refusal",
	},
	image_limit = function(msg, code)
		local m = string.lower(tostring(msg or ""))
		return code == "image_too_large"
			or m:find("too many images", 1, true) ~= nil
			or m:find("image too large", 1, true) ~= nil
			or m:find("image is too large", 1, true) ~= nil
			or m:find("image size exceeds", 1, true) ~= nil
			or m:find("number of images", 1, true) ~= nil
	end,
	provider_codes = {
		usage_limit_reached = "usage_limit",
		insufficient_quota = {
			kind = "quota",
			retryable = false,
			hint = "quota exceeded — check your plan and billing",
		},
		usage_not_included = {
			kind = "fatal",
			retryable = false,
			hint = "this model is not included in your plan",
		},
		cyber_policy = "refusal",
		invalid_prompt = "fatal",
		bio_policy = "fatal",
	},
	provider_map = function(raw)
		if raw.api_type == "usage_limit_reached" or raw.api_code == "usage_limit_reached" then
			local resets_at = tonumber(raw.resets_at)
			local msg = "usage limit reached" .. (raw.plan_type and (" (" .. raw.plan_type .. " plan)") or "")
			if resets_at then
				msg = msg .. "; resets at " .. os.date("%Y-%m-%d %H:%M", resets_at)
			end
			return { kind = "usage_limit", retryable = false, message = msg }
		end
	end,
}
