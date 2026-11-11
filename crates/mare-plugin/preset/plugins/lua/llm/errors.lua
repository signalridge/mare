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
	"out of budget",
	"quota exceeded",
	"billing",
	"credit balance",
	"available balance",
	"monthly usage limit reached",
	"subscription_sharing_usage_limit_exceeded",
	"subscription_sharing_workplace_individual_usage_limit_exceeded",
	"goUsageLimitError",
	"freeusagelimiterror",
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
	"other side closed",
	"fetch failed",
}
-- status codes as whole words only (pi #11057: not inside a request id or byte count)
local RETRY_STATUS_WORDS = { "408", "409", "429", "500", "502", "503", "504", "520", "524", "529" }

local FATAL_KINDS = {
	quota = true,
	usage_limit = true,
	invalid = true,
	refusal = true,
	fatal = true,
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
	-- a per-minute / per-second quota is a rate limit, not an exhausted account (SPEC §8.1)
	for _, w in ipairs({ "per minute", "per_minute", "perminute", "per second", "per_second" }) do
		if m:find(w, 1, true) then
			return "rate_limit", true
		end
	end
	for _, w in ipairs(LIMIT_WORDS) do
		if m:find(string.lower(w), 1, true) then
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
				or ((w:find("rate", 1, true) or w:find("many", 1, true)) and "rate_limit" or "transport"),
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

return { classify = classify, status_kind = status_kind }
