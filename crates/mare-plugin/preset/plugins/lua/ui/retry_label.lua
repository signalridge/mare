-- ui.retry_label: the wait and the reason in the "Retrying (n/m) in Xs · reason" working
-- label of a step that will be retried; part of the `ui` plugin, used by ui.transcript.
local T = mare.i18n.bind("ui")

local function retry_kind(ev)
	local err = type(ev.error) == "table" and ev.error or nil
	local kind = (type(ev.error_kind) == "string" and ev.error_kind ~= "" and ev.error_kind)
		or (err and type(err.data) == "table" and type(err.data.kind) == "string" and err.data.kind ~= "" and err.data.kind)
		or (err and type(err.code) == "string" and err.code ~= "" and err.code)
		or nil
	if not kind or kind == "error" or kind == "fatal" then
		return nil
	end
	return kind
end

local function retry_reason(kind)
	if not kind then
		return nil, nil
	end
	local reasons = {
		rate_limit = { "rate limited", T("rate limited") },
		overloaded = { "overloaded", T("overloaded") },
		server = { "server error", T("server error") },
		transport = { "network error", T("network error") },
		stream_closed = { "stream closed", T("stream closed") },
		malformed_response = { "malformed response", T("malformed response") },
		timeout = { "timed out", T("timed out") },
		context_overflow = { "context overflow", T("context overflow") },
		image_limit = { "image limit", T("image limit") },
		payload_too_large = { "payload too large", T("payload too large") },
		auth = { "auth error", T("auth error") },
	}
	local pair = reasons[kind]
	if pair then
		return pair[1], pair[2]
	end
	local fallback = (kind:gsub("_", " "))
	return fallback, fallback
end

local function format_retry_reason(ev)
	local _, label = retry_reason(retry_kind(ev))
	return label
end

local function format_retry_delay(delay_ms)
	local ms = tonumber(delay_ms)
	if not ms or ms <= 0 then
		return nil
	end
	if ms < 1000 then
		local tenths = math.max(1, math.floor(ms / 100 + 0.5))
		if tenths >= 10 then
			return "1s"
		end
		return ("%.1fs"):format(tenths / 10)
	end
	return ("%ds"):format(math.max(1, math.floor(ms / 1000 + 0.5)))
end

local function format_retry_labels(ev)
	local attempt = math.max(1, math.floor(tonumber(ev.attempt) or 1))
	local max_attempts = tonumber(ev.max_attempts)
	local count = (max_attempts and max_attempts >= attempt) and ("%d/%d"):format(attempt, math.floor(max_attempts))
		or tostring(attempt)
	local wait = format_retry_delay(ev.delay_ms)
	local kind = retry_kind(ev)
	local reason_en = retry_reason(kind)
	local log_label = wait and ("Retrying (%s) in %s"):format(count, wait) or ("Retrying (%s)"):format(count)
	if reason_en then
		log_label = ("%s · %s"):format(log_label, reason_en)
	end
	local function display_label()
		local label = wait and T("Retrying ({count}) in {wait}", { count = count, wait = wait })
			or T("Retrying ({count})", { count = count })
		local _, reason = retry_reason(kind)
		if reason then
			label = ("%s · %s"):format(label, reason)
		end
		return label
	end
	return log_label, display_label
end

return {
	format_retry_reason = format_retry_reason,
	format_retry_delay = format_retry_delay,
	format_retry_labels = format_retry_labels,
}
