-- llm.errors: provider error classification (limits / retryable / fatal kinds, status codes);
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
-- ---- error classification (SPEC §8.1 part one) ------------------------------------------------
-- One classifier for every provider, decided in order (pi `ai/src/utils/retry.ts:6-35`, MIT —
-- translated): user cancel → non-retryable limits → retryable → context (compaction). Providers
-- map their own error codes onto `kind`; anything unclassified falls back to the status and the
-- message wording below.

-- non-retryable account limits: structured codes or billing wording, never the bare word "quota"
-- (a per-minute token quota is a rate limit; Kimi `kimi-errors.ts`, jcode `failover.rs:96-104` gets
-- this wrong)
local LIMIT_WORDS = {
	"insufficient_quota",
	"exceeded_current_quota_error",
	"exceeded your current quota",
	"out of budget",
	"quota exceeded",
	"credit balance",
	"available balance",
	"monthly usage limit reached",
	"subscription_sharing_usage_limit_exceeded",
	"subscription_sharing_workplace_individual_usage_limit_exceeded",
	"goUsageLimitError",
	"freeusagelimiterror",
	-- Chinese account balance / quota exhaustion (magpie fallback.go:1667)
	"余额不足",
	"欠费",
	"账户余额",
	"额度已用完",
	"额度不足",
	"配额不足",
	"配额已用完",
	"套餐额度",
	"资源包已用完",
}
local RETRY_WORDS = {
	"overloaded",
	"server_busy",
	"servers are currently busy",
	"currently experiencing high demand",
	"model is at capacity",
	"rate limit",
	"rate_limit",
	"ratelimit",
	"too many requests",
	"allocated quota exceeded",
	"temporarily unavailable",
	"service unavailable",
	"server error",
	"server_error",
	"internal error",
	"internal_error",
	"provider returned error",
	"upstream request failed",
	"upstream_stream_read_error",
	"stream was interrupted",
	"http2 stream failed",
	"http/2 stream failed",
	"network error",
	"network_error",
	"connection error",
	"connection refused",
	"connection reset",
	"connection lost",
	"connection closed",
	"other side closed",
	"try your request again",
	"fetch failed",
	-- Chinese transient rate limits (magpie fallback.go:1667)
	"限流",
	"请求过于频繁",
	"访问过于频繁",
	"频率限制",
	"速率限制",
	"并发超限",
	"并发数超限",
	"超出tpm",
	"超出tps",
	"超出rpm",
	"超出qps",
}
-- status codes as whole words only (pi #11057: not inside a request id or byte count)
local RETRY_STATUS_WORDS = { "408", "409", "429", "500", "502", "503", "504", "520", "524", "529" }

local FATAL_KINDS = {
	quota = true,
	usage_limit = true,
	invalid = true,
	refusal = true,
	fatal = true,
	model_not_found = true,
	auth = true,
	malformed_response = true,
	payload_too_large = true,
	retry_delay_too_long = true,
	-- too many / too large images (SPEC §5.5.1): not retried as is — the agent offloads images
	-- to files first (the compact plugin's offload stage), then sends again
	image_limit = true,
}
local RETRY_KINDS = {
	rate_limit = true,
	overloaded = true,
	server = true,
	transport = true,
	stream_closed = true,
}

local function has_word(m, w)
	return m:find("%f[%w]" .. w .. "%f[%W]") ~= nil
end

local function status_kind(status)
	if status == 429 then
		return "rate_limit"
	elseif status == 529 then
		return "overloaded"
	elseif status == 408 or status == 409 then
		return "transport"
	elseif status and status >= 500 then
		return "server"
	end
end

local LONG_WINDOW_WORDS = {
	"per hour",
	"per_hour",
	"per day",
	"per_day",
	"per week",
	"per_week",
	"per month",
	"per_month",
	"hourly",
	"daily",
	"weekly",
	"monthly",
	"每小时",
	"每天",
	"每日",
	"每周",
	"每月",
	"本月",
}
local BROKE_WORDS = {
	"balance",
	"credit",
	"欠费",
	"余额",
	"充值",
}

local function has_long_window(m)
	for _, w in ipairs(LONG_WINDOW_WORDS) do
		if m:find(w, 1, true) then
			return true
		end
	end
	return m:find("in %d+%s*hours?") ~= nil or m:find("in %d+%s*days?") ~= nil
end

local function is_minute_rate(m)
	if has_long_window(m) then
		return false
	end
	for _, w in ipairs(BROKE_WORDS) do
		if m:find(w, 1, true) then
			return false
		end
	end
	for _, w in ipairs({
		"per minute",
		"per_minute",
		"perminute",
		"per second",
		"per_second",
		"每分钟",
		"每秒",
		"allocated quota exceeded",
	}) do
		if m:find(w, 1, true) then
			return true
		end
	end
	for _, w in ipairs({ "tpm", "rpm", "tps", "rps" }) do
		if has_word(m, w) then
			return true
		end
	end
	return m:find("in %d+%s*minutes?") ~= nil or m:find("in %d+%s*seconds?") ~= nil
end

local NON_OVERFLOW_PATTERNS = {
	"^throttling error:",
	"^service unavailable:",
	"rate limit",
	"rate_limit",
	"ratelimit",
	"too many requests",
	"max[_ ]tokens must be less than",
	"too many tokens.*please wait",
}

local OVERFLOW_PATTERNS = {
	"prompt is too long",
	"prompt too long",
	"prompt exceeds max length",
	"prompt 超长",
	"input is too long for",
	"too large for the model'?s configured input limit",
	"exceeded this model context window limit",
	"exceeds the context window",
	"context window",
	"maximum context",
	"input token count",
	"number of input tokens exceeds maximum length",
	"tokens in request more than max tokens allowed",
	"maximum prompt length is %d+",
	"reduce the length of the messages",
	"requested input length %d+ exceeds maximum input length",
	"exceeds .*maximum allowed input length",
	"is longer than the model'?s context length",
	"exceeds the limit of %d+",
	"exceeds the available context size",
	"greater than the context length",
	"`inputs` tokens %+ `max_new_tokens` must be <= %d+",
	"exceeded model token limit",
	"too large for model with %d+ maximum context length",
	"prompt has [%d,]+ tokens?, but the configured context size is [%d,]+ tokens?",
	"model_context_window_exceeded",
	"range of input length should be",
	"context length is only %d+ tokens",
	"input length.*exceeds.*context length",
	"context[_ ]length[_ ]exceeded",
	"too many tokens",
	"token limit exceeded",
	"exceeds the maximum number of tokens",
	"exceed context limit",
	-- Chinese overflow messages
	"输入过长",
	"输入太长",
	"输入超长",
	"输入长度超过",
	"上下文过长",
	"上下文超长",
	"上下文长度超过",
	"上下文长度超出",
	"超出最大上下文",
	"超过最大上下文",
	"超出上下文长度",
	"超过上下文长度",
	"超过模型最大",
}

local NON_OVERFLOW_CODES = {
	rate_limit_exceeded = true,
	rate_limit = true,
	insufficient_quota = true,
	exceeded_current_quota_error = true,
	usage_limit_reached = true,
}

local QUOTA_CODES = {
	insufficient_quota = true,
	exceeded_current_quota_error = true,
}

local function is_overflow(msg, opts)
	opts = opts or {}
	if opts.code == "context_length_exceeded" then
		return true
	end
	if opts.status == 429 or NON_OVERFLOW_CODES[opts.code or ""] or NON_OVERFLOW_CODES[opts.type or ""] then
		return false
	end
	local raw = tostring(msg or "")
	local m = string.lower(raw)
	for _, pat in ipairs(NON_OVERFLOW_PATTERNS) do
		if m:find(pat) then
			return false
		end
	end
	if is_minute_rate(m) then
		return false
	end
	for _, pat in ipairs(OVERFLOW_PATTERNS) do
		if m:find(pat) then
			return true
		end
	end
	if opts.extra and opts.extra(msg, opts.code) then
		return true
	end
	local prov = string.lower(tostring(opts.provider or ""))
	if prov == "cerebras" then
		local st = opts.status
		if (st == 400 or st == 413) and raw:match("^%s*$") then
			return true
		end
		if m:match("^4[01][03]%s*status code%s*%(no body%)") or m:match("^4[01][03]%s*%(no body%)") then
			return true
		end
	end
	return false
end

--- classify(err, cancelled) -> kind, retryable. `err` is a provider error table
--- ({message, status, kind, code, should_retry}) or any other error value.
local function classify(err, cancelled)
	if cancelled then
		return "aborted", false
	end
	local t = type(err) == "table" and err or { message = tostring(err) }
	local m = string.lower(tostring(t.message or ""))
	if t.kind == "context_overflow" then
		return "context_overflow", false
	end
	-- the server says so (pi provider-retry.ts:20-23: `x-should-retry` overrides the status)
	if t.should_retry == false then
		return t.kind or "fatal", false
	end
	if t.should_retry == true then
		return status_kind(t.status) or "server", true
	end
	if FATAL_KINDS[t.kind or ""] then
		return t.kind, false
	end
	if QUOTA_CODES[t.code or ""] or QUOTA_CODES[t.type or ""] then
		return "quota", false
	end
	-- a per-minute / per-second quota is a rate limit, not an exhausted account (SPEC §8.1),
	-- unless a longer window (hours/days) or account balance wording is also present (magpie routing.go:650)
	if is_minute_rate(m) then
		return "rate_limit", true
	end
	-- a 429 naming a longer window (hours/days/weekly/monthly) with quota/limit/reset is
	-- an exhausted window, not a per-minute rate limit (magpie routing.go:610-615)
	if
		t.status == 429
		and has_long_window(m)
		and (
			m:find("quota", 1, true)
			or m:find("limit", 1, true)
			or m:find("reset", 1, true)
			or m:find("额度", 1, true)
			or m:find("配额", 1, true)
			or m:find("用量", 1, true)
		)
	then
		return "quota", false
	end
	local code_l = string.lower(tostring(t.code or ""))
	local type_l = string.lower(tostring(t.type or ""))
	for _, w in ipairs(LIMIT_WORDS) do
		local lw = string.lower(w)
		if m:find(lw, 1, true) or code_l:find(lw, 1, true) or type_l:find(lw, 1, true) then
			return "quota", false
		end
	end
	if RETRY_KINDS[t.kind or ""] then
		return t.kind, true
	end
	-- core primitives prefix their errors (mare.http): sending / reading / unparseable streams
	if m:find("malformed_response:", 1, true) then
		return "malformed_response", false
	end
	if m:find("transport:", 1, true) then
		return "transport", true
	end
	local sk = status_kind(t.status)
	if sk then
		return sk, true
	end
	if t.status then
		return t.kind or "invalid", false
	end
	if t.retryable == true then
		return t.kind or "server", true
	end
	for _, w in ipairs(RETRY_WORDS) do
		if m:find(w, 1, true) then
			return (w:find("overload", 1, true) or w:find("capacity", 1, true) or w:find("busy", 1, true))
					and "overloaded"
				or (
					(
							w:find("rate", 1, true)
							or w:find("many", 1, true)
							or w:find("allocated quota", 1, true)
							or w:find("限流", 1, true)
							or w:find("频繁", 1, true)
							or w:find("频率", 1, true)
							or w:find("速率", 1, true)
							or w:find("并发", 1, true)
							or w:find("超出tp", 1, true)
							or w:find("超出rp", 1, true)
							or w:find("超出qp", 1, true)
						)
						and "rate_limit"
					or "transport"
				),
				true
		end
	end
	for _, code in ipairs(RETRY_STATUS_WORDS) do
		if has_word(m, code) then
			return status_kind(tonumber(code)) or "server", true
		end
	end
	return t.kind or "fatal", false
end

return { classify = classify, status_kind = status_kind, is_overflow = is_overflow }
