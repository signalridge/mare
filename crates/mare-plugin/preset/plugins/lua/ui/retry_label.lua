-- ui.retry_label: the wait and the reason in the "Retrying (n/m) in Xs · reason" working
-- label of a step that will be retried; part of the `ui` plugin, used by ui.transcript.
local RETRY_REASON_LABELS = {
	rate_limit = "rate limited",
	overloaded = "overloaded",
	server = "server error",
	transport = "network error",
	stream_closed = "stream closed",
	malformed_response = "malformed response",
	timeout = "timed out",
	context_overflow = "context overflow",
	image_limit = "image limit",
	payload_too_large = "payload too large",
	auth = "auth error",
}

local function format_retry_reason(ev)
	local err = type(ev.error) == "table" and ev.error or nil
	local kind = (type(ev.error_kind) == "string" and ev.error_kind ~= "" and ev.error_kind)
		or (err and type(err.data) == "table" and type(err.data.kind) == "string" and err.data.kind ~= "" and err.data.kind)
		or (err and type(err.code) == "string" and err.code ~= "" and err.code)
		or nil
	if not kind or kind == "error" or kind == "fatal" then
		return nil
	end
	if RETRY_REASON_LABELS[kind] then
		return RETRY_REASON_LABELS[kind]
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

return { format_retry_reason = format_retry_reason, format_retry_delay = format_retry_delay }
