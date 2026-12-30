-- ui.retry_label: the wait and the reason in the "Retrying (n/m) in Xs · reason" working
-- label of a step that will be retried; part of the `ui` plugin, used by ui.transcript.
local T = mare.i18n.bind("ui")

local function retry_reason_label(kind)
	local labels = {
		rate_limit = T("rate limited"),
		overloaded = T("overloaded"),
		server = T("server error"),
		transport = T("network error"),
		stream_closed = T("stream closed"),
		malformed_response = T("malformed response"),
		timeout = T("timed out"),
		context_overflow = T("context overflow"),
		image_limit = T("image limit"),
		payload_too_large = T("payload too large"),
		auth = T("auth error"),
	}
	return labels[kind]
end

local function format_retry_reason(ev)
	local err = type(ev.error) == "table" and ev.error or nil
	local kind = (type(ev.error_kind) == "string" and ev.error_kind ~= "" and ev.error_kind)
		or (err and type(err.data) == "table" and type(err.data.kind) == "string" and err.data.kind ~= "" and err.data.kind)
		or (err and type(err.code) == "string" and err.code ~= "" and err.code)
		or nil
	if not kind or kind == "error" or kind == "fatal" then
		return nil
	end
	local label = retry_reason_label(kind)
	if label then
		return label
	end
	return (kind:gsub("_", " "))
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
	local reason_en = (type(ev.error_kind) == "string" and ev.error_kind ~= "" and ev.error_kind)
		or (type(ev.error) == "table" and type(ev.error.data) == "table" and type(ev.error.data.kind) == "string" and ev.error.data.kind)
		or (type(ev.error) == "table" and type(ev.error.code) == "string" and ev.error.code)
		or nil
	local log_label = wait and ("Retrying (%s) in %s"):format(count, wait) or ("Retrying (%s)"):format(count)
	if reason_en and reason_en ~= "error" and reason_en ~= "fatal" then
		log_label = ("%s · %s"):format(log_label, (reason_en:gsub("_", " ")))
	end
	local function display_label()
		local label = wait and T("Retrying ({count}) in {wait}", { count = count, wait = wait })
			or T("Retrying ({count})", { count = count })
		local reason = format_retry_reason(ev)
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
