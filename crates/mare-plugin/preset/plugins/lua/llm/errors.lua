-- llm.errors: provider error classification (limits / retryable / fatal kinds, status codes);
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply.
-- ---- error classification ------------------------------------------------
-- One classifier for every provider, decided in order: user cancel → non-retryable limits →
-- retryable → context (compaction). Providers map their own error codes onto `kind`; anything
-- unclassified falls back to the status and the message wording below.

-- non-retryable account limits: structured codes or billing wording, never the bare word "quota"
-- (a per-minute token quota is a rate limit)
local LIMIT_WORDS = {
	"insufficient_quota",
	"exceeded_current_quota_error",
	"exceeded your current quota",
	"out of budget",
	"quota exceeded",
	"credit balance",
	"available balance",
	"monthly usage limit reached",
	-- Chinese account balance / quota exhaustion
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
	"rate increased too quickly",
	"slow_down",
	"too many requests",
	"request rate increased too quickly",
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
	"socket hang up",
	"socket connection was closed",
	"reset before headers",
	"upstream connect",
	"stream disconnected before completion",
	"ended the response before it was complete",
	"connection to the provider was reset",
	"reported a failure while generating the response",
	"try your request again",
	"fetch failed",
	-- Chinese transient rate limits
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
-- bare POSIX/Node socket error codes as whole words only (never inside longer identifiers)
local RETRY_SOCKET_CODES = {
	"econnreset",
	"econnaborted",
	"econnrefused",
	"etimedout",
	"epipe",
	"enotfound",
	"eai_again",
}
-- status codes as whole words only (never inside hyphenated/underscored identifiers)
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
	-- too many / too large images: not retried as is — the agent offloads images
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

local MODEL_TEXT_ONLY_PHRASES = {
	"not a vision model",
	"text-only model",
	"text only model",
	"only supports text",
}

local IMAGE_UNSUPPORTED_PHRASES = {
	"does not support image",
	"doesn't support image",
	"don't support image",
	"not support image",
	"does not support vision",
	"doesn't support vision",
	"not support vision",
	"does not accept image",
	"images are not supported",
	"image is not supported",
	"image inputs are not supported",
	"image input is not supported",
	"image not supported",
	"vision is not supported",
	"vision not supported",
	"image_url is not supported",
	"input_image is not supported",
	"unsupported image input",
}

local function is_non_input_image_error(m)
	return m:find("image%s+generation") ~= nil
		or m:find("image%s+output") ~= nil
		or m:find("image%s+editing") ~= nil
		or m:find("image%s+creation") ~= nil
		or m:find("image%s+synthesis") ~= nil
		or m:find("generating%s+images?") ~= nil
		or m:find("generate%s+images?") ~= nil
		or m:find("image/[%w%+%.%-]+") ~= nil
end

local function is_image_unsupported(msg, code)
	local m = string.lower(tostring(msg or ""))
	local c = string.lower(tostring(code or ""))
	if c == "image_not_supported" or c == "unsupported_image_input" then
		return true
	end
	for _, phrase in ipairs(MODEL_TEXT_ONLY_PHRASES) do
		if m:find(phrase, 1, true) then
			return true
		end
	end
	if is_non_input_image_error(m) then
		return false
	end
	for _, phrase in ipairs(IMAGE_UNSUPPORTED_PHRASES) do
		if m:find(phrase, 1, true) then
			return true
		end
	end
	if
		(m:find("image_url", 1, true) or m:find("input_image", 1, true) or m:find("image input", 1, true))
		and (m:find("not supported", 1, true) or m:find("unsupported", 1, true) or m:find("not allowed", 1, true))
	then
		return true
	end
	if
		(
			m:find("unsupported content type", 1, true)
			or m:find("unsupported modality", 1, true)
			or m:find("modality not supported", 1, true)
		) and (m:find("image", 1, true) or m:find("vision", 1, true))
	then
		return true
	end
	return false
end

local function has_word(m, w)
	return m:find("%f[%w]" .. w .. "%f[%W]") ~= nil
end

local function has_ident_word(m, w)
	return m:find("%f[%w_]" .. w .. "%f[^%w_]") ~= nil
end

local function has_status_word(m, code)
	return m:find("%f[%w_%-]" .. code .. "%f[^%w_%-]") ~= nil
end

local function is_stream_stalled(m)
	return m:find("%f[%w]stream stall%f[%W]") ~= nil
		or m:find("%f[%w]stream stalled%f[%W]") ~= nil
		or m:find("%f[%w]stream stalls%f[%W]") ~= nil
		or m:find("%f[%w]stream stalling%f[%W]") ~= nil
end

-- OpenRouter 402 in-flight credit reservation: transient concurrency reservation rather than
-- permanent billing exhaustion, so wait out the window and retry instead of failing as quota.
local function is_in_flight_credit_reservation(m)
	return m:find("%f[%w]in%-flight requests%f[%W]") ~= nil
end

local function is_billing_error_code(s)
	return s == "billing_error" or s == "billing_not_configured"
end

local function is_402_billing_cap(msg, code_str, type_str)
	local m = string.lower(tostring(msg or ""))
	if is_in_flight_credit_reservation(m) then
		return false
	end
	local trimmed = m:match("^%s*(.-)%s*$") or ""
	if trimmed == "" or trimmed == "402" or trimmed:match("^http%s+402$") then
		return true
	end
	local code_l = string.lower(tostring(code_str or ""))
	local type_l = string.lower(tostring(type_str or ""))
	if is_billing_error_code(code_l) or is_billing_error_code(type_l) then
		return true
	end
	if has_word(m, "billing_error") or has_word(m, "billing_not_configured") then
		return true
	end
	if
		m:find("payment required", 1, true)
		or m:find("payment_required", 1, true)
		or m:find("payment is required", 1, true)
		or m:find("deactivated_workspace", 1, true)
		or m:find("can only afford", 1, true)
		or m:find("out of credit", 1, true)
		or m:find("add more credit", 1, true)
		or m:find("add credit", 1, true)
		or m:find("top up", 1, true)
		or m:find("topup", 1, true)
		or m:find("requires?%s+more%s+credits")
		or m:find("billing[%s_%-%.]+verification")
		or m:find("billing[%s_%-%.]+error")
		or m:find("billing[%s_%-%.]+issue")
		or m:find("insufficient.?balance")
		or m:find("insufficient.?credits?")
		or m:find("insufficient.?account.?funds")
	then
		return true
	end
	return false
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
	"rate increased too quickly",
	"slow_down",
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
	"input is too long.*model limit",
	"input too long.*model limit",
	"input is too long.*tokens?",
	"input too long.*tokens?",
	"input too long.*context",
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

local function matches_limit_word(msg, code_str, type_str)
	local m = string.lower(tostring(msg or ""))
	if is_minute_rate(m) then
		return false
	end
	local code_l = string.lower(tostring(code_str or ""))
	local type_l = string.lower(tostring(type_str or ""))
	for _, w in ipairs(LIMIT_WORDS) do
		local lw = string.lower(w)
		if m:find(lw, 1, true) or code_l:find(lw, 1, true) or type_l:find(lw, 1, true) then
			return true
		end
	end
	return false
end

local CLAUSE_PREFIX_GUARD_PATS = {
	"%f[%w]not%f[%W]",
	"n't%f[%W]",
	"%f[%w]never%f[%W]",
	"%f[%w]if%f[%W]",
	"%f[%w]unless%f[%W]",
	"%f[%w]whether%f[%W]",
	"%f[%w]until%f[%W]",
	"%f[%w]will%f[%W]",
	"%f[%w]would%f[%W]",
	"%f[%w]may%f[%W]",
	"%f[%w]might%f[%W]",
	"%f[%w]could%f[%W]",
	"%f[%w]almost%f[%W]",
	"%f[%w]nearly%f[%W]",
	"%f[%w]expected%f[%W]",
	"%f[%w]possibly%f[%W]",
	"%f[%w]probably%f[%W]",
	"%f[%w]perhaps%f[%W]",
	"%f[%w]maybe%f[%W]",
}

local CLAUSE_SUFFIX_GUARD_PATS = {
	"%?",
	"%f[%w]if%f[%W]",
	"%f[%w]only%s+if%f[%W]",
	"%f[%w]unless%f[%W]",
	"%f[%w]whether%f[%W]",
}

local SUBSCRIPTION_403_PATS = {
	"you'?ve%s+reached%s+your%s+[%w_%-%s]*usage%s+limit%f[%W]",
	"you%s+have%s+reached%s+your%s+[%w_%-%s]*usage%s+limit%f[%W]",
	"reached%s+your%s+%d+[%s%-]*hours?%s+usage%s+limit%f[%W]",
	"reached%s+your%s+usage%s+limit%s+for%s+this%s+billing%s+cycle%f[%W]",
}
for _, v in ipairs({ "", "is%s+", "has%s+been%s+", "was%s+" }) do
	for _, st in ipairs({ "reached", "exceeded", "exhausted", "depleted" }) do
		SUBSCRIPTION_403_PATS[#SUBSCRIPTION_403_PATS + 1] = "usage%s+limit%s+for%s+this%s+billing%s+cycle%s+"
			.. v
			.. st
			.. "%f[%W]"
		SUBSCRIPTION_403_PATS[#SUBSCRIPTION_403_PATS + 1] = "usage%s+limit%s+"
			.. v
			.. st
			.. "%s+for%s+this%s+billing%s+cycle%f[%W]"
		for _, w in ipairs({ "%d+[%s%-]*hours?", "hourly", "daily", "weekly", "monthly", "billing[%s_%-]+cycle" }) do
			SUBSCRIPTION_403_PATS[#SUBSCRIPTION_403_PATS + 1] = "%f[%w]"
				.. w
				.. "%s+usage%s+limit%s+"
				.. v
				.. st
				.. "%f[%W]"
		end
	end
end

local STRUCTURED_LIMIT_SUBJECT_WORDS = {
	"usage",
	"limit",
	"limits",
	"quota",
	"allowance",
	"cap",
	"cycle",
	"reached",
	"exceeded",
	"exhausted",
	"depleted",
}

local function has_structured_limit_subject(text)
	for _, w in ipairs(STRUCTURED_LIMIT_SUBJECT_WORDS) do
		if text:find("%f[%w]" .. w .. "%f[%W]") ~= nil then
			return true
		end
	end
	return false
end

local function matches_any_pat(text, pats)
	for _, pat in ipairs(pats) do
		if text:find(pat) ~= nil then
			return true
		end
	end
	return false
end

local function strip_advisory_if_tail(text)
	for _, pat in ipairs({
		",%s*please%s+[%a%s]*%f[%w]if%f[%W].*$",
		"^%s*please%s+[%a%s]*%f[%w]if%f[%W].*$",
		",%s*check%s+if%f[%W].*$",
		"^%s*check%s+if%f[%W].*$",
		",%s*see%s+if%f[%W].*$",
		"^%s*see%s+if%f[%W].*$",
		",%s*verify%s+if%f[%W].*$",
		"^%s*verify%s+if%f[%W].*$",
		",%s*confirm%s+if%f[%W].*$",
		"^%s*confirm%s+if%f[%W].*$",
		",%s*let%s+us%s+know%s+if%f[%W].*$",
		"^%s*let%s+us%s+know%s+if%f[%W].*$",
		",%s*contact%s+.-%f[%w]if%f[%W].*$",
		",%s*reach%s+out%s+.-%f[%w]if%f[%W].*$",
	}) do
		local s = text:find(pat)
		if s and text:sub(s):find("%f[%w]only%s+if%f[%W]") == nil then
			return text:sub(1, s - 1)
		end
	end
	return text
end

local function narrow_causal_clause(text)
	local cut_start, cut_end = 0, 0
	for _, conj in ipairs({ "because", "since" }) do
		local pat = "%f[%w]" .. conj .. "%f[%W]"
		local pos = 1
		while true do
			local cs, ce = text:find(pat, pos)
			if not cs then
				break
			end
			if ce > cut_end then
				cut_start, cut_end = cs, ce
			end
			pos = ce + 1
		end
	end
	if cut_end == 0 then
		return text
	end
	local before_causal = text:sub(1, cut_start - 1)
	if
		before_causal:find("%?") ~= nil
		or before_causal:find("%f[%w]if%f[%W]") ~= nil
		or before_causal:find("%f[%w]unless%f[%W]") ~= nil
		or before_causal:find("%f[%w]whether%f[%W]") ~= nil
		or (has_structured_limit_subject(before_causal) and matches_any_pat(before_causal, CLAUSE_PREFIX_GUARD_PATS))
	then
		return text
	end
	return text:sub(cut_end + 1)
end

local function has_clause_guard(outer, s, e)
	local c_start = 1
	for i = s - 1, 1, -1 do
		if outer:sub(i, i):match("[.;!\n]") then
			c_start = i + 1
			break
		end
	end
	local c_end = #outer
	for i = e + 1, #outer do
		if outer:sub(i, i):match("[.;!\n]") then
			c_end = i - 1
			break
		end
	end
	local prefix = narrow_causal_clause(outer:sub(c_start, s - 1)) .. outer:sub(s, e)
	local suffix = strip_advisory_if_tail(outer:sub(e + 1, c_end))
	return matches_any_pat(prefix, CLAUSE_PREFIX_GUARD_PATS) or matches_any_pat(suffix, CLAUSE_SUFFIX_GUARD_PATS)
end

local function split_causal_parts(clause)
	local parts = {}
	local start_pos = 1
	local pos = 1
	while pos <= #clause do
		local best_s, best_e
		for _, conj in ipairs({ "because", "since" }) do
			local cs, ce = clause:find("%f[%w]" .. conj .. "%f[%W]", pos)
			if cs and (not best_s or cs < best_s) then
				best_s, best_e = cs, ce
			end
		end
		if not best_s then
			break
		end
		parts[#parts + 1] = clause:sub(start_pos, best_s - 1)
		start_pos = best_e + 1
		pos = best_e + 1
	end
	parts[#parts + 1] = clause:sub(start_pos)
	return parts
end

local function has_structured_403_guard(outer)
	for clause in outer:gmatch("[^.;!\n]+") do
		local clean = strip_advisory_if_tail(clause)
		if
			clean:find("%?") ~= nil
			or clean:find("%f[%w]if%f[%W]") ~= nil
			or clean:find("%f[%w]unless%f[%W]") ~= nil
			or clean:find("%f[%w]whether%f[%W]") ~= nil
		then
			return true
		end
		for _, sub in ipairs(split_causal_parts(clean)) do
			if has_structured_limit_subject(sub) and matches_any_pat(sub, CLAUSE_PREFIX_GUARD_PATS) then
				return true
			end
		end
	end
	return false
end

local function is_403_short_window(m)
	local s = m:gsub("resets?%s+in%s+%d+[%s%-]*%a+", " ")
		:gsub("resets?%s+after%s+%d+[%s%-]*%a+", " ")
		:gsub("try%s+again%s+in%s+%d+[%s%-]*%a+", " ")
		:gsub("try%s+again%s+after%s+%d+[%s%-]*%a+", " ")
		:gsub("retry%s+in%s+%d+[%s%-]*%a+", " ")
		:gsub("retry%s+after%s+%d+[%s%-]*%a+", " ")
		:gsub("wait%s+for%s+%d+[%s%-]*%a+", " ")
		:gsub("wait%s+%d+[%s%-]*%a+", " ")
	if
		s:find("per[%s_%-]*minute") ~= nil
		or s:find("per[%s_%-]*second") ~= nil
		or s:find("每分钟", 1, true) ~= nil
		or s:find("每秒", 1, true) ~= nil
		or s:find("allocated quota exceeded", 1, true) ~= nil
		or s:find("%f[%w]%d+%-?minute%f[%W]") ~= nil
		or s:find("%f[%w]%d+%-?second%f[%W]") ~= nil
	then
		return true
	end
	for _, unit in ipairs({ "minutes?", "seconds?", "mins?", "secs?" }) do
		for _, noun in ipairs({ "limit", "quota", "cap", "window" }) do
			if s:find("%f[%w]%d+[%s%-]*" .. unit .. "%s+[%w_%-%s]*" .. noun .. "s?%f[%W]") ~= nil then
				return true
			end
			for _, prep in ipairs({ "for", "of", "every", "per" }) do
				if s:find("%f[%w]" .. noun .. "s?%s+" .. prep .. "%s+%d*[%s%-]*" .. unit .. "%f[%W]") ~= nil then
					return true
				end
			end
		end
	end
	for _, w in ipairs({ "rpm", "tpm", "rps", "tps" }) do
		if has_word(s, w) then
			return true
		end
	end
	return false
end

local PAREN_PRESERVE_PATS = {
	"%?",
	"%f[%w]not%f[%W]",
	"n't%f[%W]",
	"%f[%w]never%f[%W]",
	"%f[%w]if%f[%W]",
	"%f[%w]unless%f[%W]",
	"%f[%w]whether%f[%W]",
	"%f[%w]only%f[%W]",
	"%f[%w]until%f[%W]",
	"%f[%w]possibly%f[%W]",
	"%f[%w]probably%f[%W]",
	"%f[%w]perhaps%f[%W]",
	"%f[%w]maybe%f[%W]",
	"%f[%w]might%f[%W]",
	"%f[%w]could%f[%W]",
	"%f[%w]almost%f[%W]",
	"%f[%w]nearly%f[%W]",
	"%f[%w]expected%f[%W]",
}

local function sanitize_403_parens(m)
	return (
		m:gsub("（", "(")
			:gsub("）", ")")
			:gsub("%b()", function(p)
				if
					is_403_short_window(p)
					or matches_any_pat(p, PAREN_PRESERVE_PATS)
					or (p:find("%f[%w]may%f[%W]") ~= nil and p:find("may%s+include%f[%W]") == nil)
				then
					return " " .. p:sub(2, -2) .. " "
				end
				return " "
			end)
			:gsub("%s+", " ")
	)
end

local function is_403_subscription_quota(msg, code_str, type_str)
	local m = string.lower(tostring(msg or ""))
	local outer = sanitize_403_parens(m)
	if is_403_short_window(outer) then
		return false
	end
	local code_l = string.lower(tostring(code_str or ""))
	local type_l = string.lower(tostring(type_str or ""))
	if (code_l == "usage_limit_reached" or type_l == "usage_limit_reached") and not has_structured_403_guard(outer) then
		return true
	end
	for _, pat in ipairs(SUBSCRIPTION_403_PATS) do
		local pos = 1
		while true do
			local s, e = outer:find(pat, pos)
			if not s then
				break
			end
			if not has_clause_guard(outer, s, e) then
				return true
			end
			pos = e + 1
		end
	end
	return false
end

local NON_OVERFLOW_CODES = {
	rate_limit_exceeded = true,
	rate_limit = true,
	insufficient_quota = true,
	exceeded_current_quota_error = true,
	usage_limit_reached = true,
}

-- Generic local-server overflow phrasing: `context (window|length|size).*(exceeded|overflow|too small)`
local CONTEXT_SUBJECTS = { "context window", "context length", "context size" }
local CONTEXT_OVERFLOW_STATES = { "exceeded", "overflow", "too small" }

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
	for _, subj in ipairs(CONTEXT_SUBJECTS) do
		local _, subj_end = m:find(subj, 1, true)
		if subj_end then
			for _, state in ipairs(CONTEXT_OVERFLOW_STATES) do
				if m:find(state, subj_end + 1, true) then
					return true
				end
			end
		end
	end
	if opts.extra and opts.extra(msg, opts.code) then
		return true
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
	if t.aborted or t.kind == "aborted" then
		return "aborted", false
	end
	local raw_msg = tostring(t.message or ""):gsub("%s*%[request%-id:%s*[^%]]+%]", "")
	local m = string.lower(raw_msg)
	if t.kind == "context_overflow" then
		return "context_overflow", false
	end
	-- the server says so
	if t.should_retry == false then
		return t.kind or status_kind(t.status) or "fatal", false
	end
	if t.should_retry == true then
		return t.kind or status_kind(t.status) or "server", true
	end
	if FATAL_KINDS[t.kind or ""] then
		return t.kind, false
	end
	if QUOTA_CODES[t.code or ""] or QUOTA_CODES[t.type or ""] then
		return "quota", false
	end
	-- a per-minute / per-second quota is a rate limit, not an exhausted account,
	-- unless a longer window (hours/days) or account balance wording is also present
	if is_minute_rate(m) then
		return "rate_limit", true
	end
	if t.status == 402 then
		if is_in_flight_credit_reservation(m) then
			return "rate_limit", true
		end
		if is_402_billing_cap(m, t.code, t.type) then
			return "quota", false
		end
	end
	if is_in_flight_credit_reservation(m) then
		return "rate_limit", true
	end
	-- a 429 naming a longer window (hours/days/weekly/monthly) with quota/limit/reset is
	-- an exhausted window, not a per-minute rate limit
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
	if t.status == 403 and is_403_subscription_quota(raw_msg, t.code, t.type) then
		return "quota", false
	end
	if RETRY_KINDS[t.kind or ""] then
		return t.kind, true
	end
	-- core primitives prefix their errors (mare.http): sending / reading / unparseable streams
	if m:find("malformed_response:", 1, true) then
		return "malformed_response", false
	end
	if t.json_truncated and not (type(t.status) == "number" and t.status >= 400 and t.status <= 599) then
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
	if is_stream_stalled(m) then
		return "transport", true
	end
	for _, w in ipairs(RETRY_WORDS) do
		if m:find(w, 1, true) then
			return (
				w:find("overload", 1, true)
				or w:find("capacity", 1, true)
				or w:find("busy", 1, true)
				or w == "slow_down"
			)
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
	for _, sock in ipairs(RETRY_SOCKET_CODES) do
		if has_ident_word(m, sock) then
			return "transport", true
		end
	end
	if m:match("^%s*terminated%s*$") or m:match("^[^:\n]+:%s*terminated%s*$") then
		return "transport", true
	end
	for _, code in ipairs(RETRY_STATUS_WORDS) do
		if has_status_word(m, code) then
			return status_kind(tonumber(code)) or "server", true
		end
	end
	return t.kind or "fatal", false
end

local function append_hint(msg, hint)
	local s = tostring(msg or "")
	if type(hint) == "string" and hint ~= "" and not s:find(hint, 1, true) then
		return s .. " (" .. hint .. ")"
	end
	return s
end

-- Wire/provider `errors.codes` entries marked `{ kind = ..., generic = true }` only restate
-- an HTTP status class. Beside an HTTP error status (4xx/5xx), the status decides instead of
-- these entries; without an HTTP error status (e.g. mid-stream errors on HTTP 200), they still decide.
local function is_generic_code_entry(entry)
	return type(entry) == "table" and entry.generic == true
end

local function lookup_code_in(codes, code_val, code_str, type_str)
	if type(codes) ~= "table" then
		return nil, false
	end
	local keys = { [1] = code_val, [2] = code_str, [3] = type_str }
	local generic_entry
	for i = 1, 3 do
		local key = keys[i]
		if key ~= nil and codes[key] ~= nil then
			local entry = codes[key]
			if not is_generic_code_entry(entry) then
				return entry, false
			elseif generic_entry == nil then
				generic_entry = entry
			end
		end
	end
	if generic_entry ~= nil then
		return generic_entry, true
	end
	return nil, false
end

local function find_code_entry(prov_codes, wire_codes, opt_codes, code_val, code_str, type_str)
	local tables = { [1] = prov_codes, [2] = wire_codes, [3] = opt_codes }
	local generic_entry
	for i = 1, 3 do
		local entry, is_generic = lookup_code_in(tables[i], code_val, code_str, type_str)
		if entry ~= nil then
			if not is_generic then
				return entry, false
			elseif generic_entry == nil then
				generic_entry = entry
			end
		end
	end
	if generic_entry ~= nil then
		return generic_entry, true
	end
	return nil, false
end

local function apply_code_entry(entry, err, allow_weak_invalid)
	if type(entry) == "string" then
		local k = entry:gsub("^llm%.", "")
		if allow_weak_invalid or k ~= "invalid" then
			err.kind = k
		end
		return k
	elseif type(entry) == "table" then
		local k = entry.kind or entry.code
		if type(k) == "string" then
			k = k:gsub("^llm%.", "")
		end
		if k and (allow_weak_invalid or k ~= "invalid") then
			err.kind = k
		end
		if entry.retryable ~= nil then
			err.should_retry = entry.retryable
		end
		if entry.hint then
			err.message = append_hint(err.message, entry.hint)
		end
		return k or (entry.retryable ~= nil and "__retryable" or nil)
	end
	return nil
end

-- Detect vendor 400 effort refusals and extract the vendor's "Supported values are …" clause
-- (MIT License, Copyright (c) 2026 yetone). No automatic learning.
local EFFORT_DENIED_PATTERNS = {
	"not supported",
	"unsupported",
	"not available",
	"isn't available",
	"isnt available",
	"not allowed",
	"invalid value",
	"upgrade",
	"your plan",
}

local EFFORT_LEVEL_WORDS = {
	none = true,
	off = true,
	minimal = true,
	low = true,
	medium = true,
	high = true,
	xhigh = true,
	max = true,
}

local function matches_effort_refusal(text, param)
	local param_is_effort = false
	if type(param) == "string" and param ~= "" then
		if not param:lower():match("reasoning[._ ]?effort") then
			return false
		end
		param_is_effort = true
	end
	if type(text) ~= "string" or text == "" then
		return false
	end
	local low = text:lower()
	local text_is_effort = low:match("reasoning[._ ]?effort") ~= nil
		or low:match("reasoning%s+effort") ~= nil
		or low:match("thinking[._ ]?effort") ~= nil
		or low:match("effort%s+level") ~= nil
	if not param_is_effort and not text_is_effort then
		return false
	end
	local unsupported_val = low:match("unsupported value:?%s*['\"`]?([a-z_]+)['\"`]?%s+is not supported")
	if unsupported_val and (param_is_effort or EFFORT_LEVEL_WORDS[unsupported_val]) then
		return true
	end
	if low:find("invalid", 1, true) or low:find("supported values are", 1, true) then
		return true
	end
	for _, pat in ipairs(EFFORT_DENIED_PATTERNS) do
		if low:find(pat, 1, true) then
			return true
		end
	end
	return false
end

local function extract_supported_values_clause(text)
	if type(text) ~= "string" or text == "" then
		return nil
	end
	local low = text:lower()
	local s, e = low:find("supported values are:?%s*")
	if not s then
		return nil
	end
	local tail = text:sub(e + 1)
	local clause = tail:match("^([^.\r\n}]+)")
	if not clause then
		return nil
	end
	clause = clause:gsub('["\\]+$', ""):match("^%s*(.-)%s*$")
	if not clause or clause == "" then
		return nil
	end
	return "Supported values are: " .. clause
end

local function effort_refusal_hint(err)
	if err.status ~= 400 then
		return nil
	end
	local raw_msg = type(err.raw_message) == "string" and err.raw_message or ""
	local body = type(err.body) == "string" and err.body or ""
	local matched = matches_effort_refusal(raw_msg, err.param) or matches_effort_refusal(body, err.param)
	if not matched then
		return nil
	end
	local supported = extract_supported_values_clause(raw_msg) or extract_supported_values_clause(body)
	local cur = tostring(err.message or "")
	if supported and not cur:lower():find("supported values are", 1, true) then
		return supported .. " — change reasoning effort with /effort"
	end
	return "change reasoning effort with /effort"
end

local function header_ci(headers, target)
	if type(headers) ~= "table" then
		return nil
	end
	if headers[target] ~= nil then
		return headers[target]
	end
	for k, v in pairs(headers) do
		if type(k) == "string" and string.lower(k) == target then
			return v
		end
	end
	return nil
end

local CODE_OVERRIDES = {
	overloaded = "llm.provider_overloaded",
}

local KIND_ALIASES = {
	provider_overloaded = "overloaded",
}

local function canonical_kind(kind)
	if type(kind) ~= "string" then
		return nil
	end
	local canonical = kind:gsub("^llm%.", "")
	if canonical == "" then
		return nil
	end
	return KIND_ALIASES[canonical] or canonical
end

local SUMMARY_FIELDS = {
	"kind",
	"error_code",
	"status",
	"raw_code",
	"code",
	"raw_type",
	"type",
	"provider",
	"request_id",
	"source",
}

local function summarize_error(err)
	if type(err) == "table" then
		if type(err.message) == "string" and err.message ~= "" then
			return err.message
		end
		local parts = {}
		for _, field in ipairs(SUMMARY_FIELDS) do
			local v = err[field]
			if type(v) == "string" or type(v) == "number" or type(v) == "boolean" then
				parts[#parts + 1] = field .. "=" .. tostring(v)
			end
		end
		if #parts > 0 then
			return table.concat(parts, " ")
		end
		return "provider error"
	end
	return tostring(err)
end

local function mare_code(kind)
	local canonical = canonical_kind(kind)
	if canonical then
		if CODE_OVERRIDES[canonical] then
			return CODE_OVERRIDES[canonical]
		end
		return "llm." .. canonical
	end
	return "llm.fatal"
end

--- classify_raw(raw, opts?, providers?) -> err table (with `kind` and `retryable` populated).
--- Single classifier across all providers:
---   cancel -> provider.errors.map -> provider.errors.codes -> wire.errors.codes ->
---   image_limit / context_overflow -> status -> generic wording.
local function classify_raw(raw, opts, providers)
	opts = opts or {}
	local lib = require("mare_lib")
	local err = type(raw) == "table" and raw or { message = tostring(raw) }
	if err.code == nil and err.api_code ~= nil then
		err.code = tostring(err.api_code)
	end
	if err.type == nil and err.api_type ~= nil then
		err.type = err.api_type
	end
	if err._classified then
		local k, r
		if opts.cancelled then
			k, r = "aborted", false
		else
			k = canonical_kind(err.kind) or "fatal"
			r = err.retryable == true
		end
		local code = mare_code(k)
		err.kind, err.retryable, err.error_code = k, r, code
		if type(err.data) == "table" then
			err.data.kind = k
			err.data.error_code = code
		end
		return err, k, r
	end

	local prov_name = err.provider or opts.provider
	local prov = providers and prov_name and providers[prov_name] or nil
	local prov_errors = opts.provider_errors or (prov and prov.errors) or nil
	local wire_errors = opts.wire_errors or nil

	-- 1. User cancellation wins above everything.
	if opts.cancelled then
		err.kind, err.retryable, err._classified = "aborted", false, true
		return err, "aborted", false
	end

	-- 2. Provider or wire `errors.map(raw, api_err, body)`: structured classification, retry override, delay, hints.
	local mapped_kind, mapped_retryable
	local map_fn = (prov_errors and type(prov_errors.map) == "function" and prov_errors.map)
		or (wire_errors and type(wire_errors.map) == "function" and wire_errors.map)
		or nil
	if map_fn then
		local prev_kind, prev_sr = err.kind, err.should_retry
		local mapped = map_fn(err, opts.api_err, opts.body)
		if type(mapped) == "table" then
			if mapped.message ~= nil then
				err.message = mapped.message
			end
			if mapped.hint then
				err.message = append_hint(err.message, mapped.hint)
			end
			local k = mapped.kind or mapped.code
			if type(k) == "string" then
				k = canonical_kind(k)
			end
			if k ~= nil then
				mapped_kind = k
				err.kind = k
			end
			if mapped.retryable ~= nil then
				mapped_retryable = mapped.retryable
				err.should_retry = mapped.retryable
			end
			if type(mapped.retry_after_ms) == "number" and mapped.retry_after_ms >= 0 then
				if err.retry_after_ms == nil or mapped.retry_after_ms > err.retry_after_ms then
					err.retry_after_ms = mapped.retry_after_ms
				end
			end
			if mapped.reply_left ~= nil then
				err.reply_left = mapped.reply_left
			end
			if mapped.plan_type ~= nil then
				err.plan_type = mapped.plan_type
			end
			if mapped.resets_at ~= nil then
				err.resets_at = mapped.resets_at
			end
		end
		if not mapped_kind and err.kind ~= prev_kind then
			mapped_kind = err.kind
		end
		if mapped_retryable == nil and err.should_retry ~= prev_sr then
			mapped_retryable = err.should_retry
		end
	end

	-- 3. Provider `errors.codes` -> Wire `errors.codes`.
	-- Specific condition codes decide at any status; generic HTTP class labels never override an
	-- HTTP 4xx/5xx error status and only decide when no HTTP error status is present (HTTP 200 SSE).
	local has_http_error_status = type(err.status) == "number" and err.status >= 400 and err.status <= 599
	local code_val = err.api_code ~= nil and err.api_code or err.code
	local code_str = code_val ~= nil and tostring(code_val) or nil
	local type_str = err.api_type ~= nil and tostring(err.api_type) or (err.type ~= nil and tostring(err.type) or nil)
	local matched_code
	if not mapped_kind then
		local entry, is_generic = find_code_entry(
			prov_errors and prov_errors.codes,
			wire_errors and wire_errors.codes,
			opts.codes,
			code_val,
			code_str,
			type_str
		)
		if entry ~= nil and not (is_generic and has_http_error_status) then
			matched_code = apply_code_entry(entry, err, false)
		end
	end

	-- 4. Image limits / unsupported image modality and context overflow (beat a generic `"invalid"` code or 4xx status).
	local msg_text = err.raw_message ~= nil and err.raw_message or err.message
	local img_fn = (prov_errors and prov_errors.image_limit)
		or (wire_errors and wire_errors.image_limit)
		or opts.image_limit
	local img_unsupported_fn = (prov_errors and prov_errors.image_unsupported)
		or (wire_errors and wire_errors.image_unsupported)
		or opts.image_unsupported
	local hook_img_unsupported = img_unsupported_fn and img_unsupported_fn(msg_text, code_str)
	local unsupported_img
	if hook_img_unsupported ~= nil then
		unsupported_img = hook_img_unsupported == true
	else
		unsupported_img = is_image_unsupported(msg_text, code_str)
	end
	if
		not mapped_kind
		and (not matched_code or matched_code == "invalid")
		and ((img_fn and img_fn(msg_text, code_str)) or unsupported_img)
	then
		err.kind = "image_limit"
		if unsupported_img then
			err.image_unsupported = true
		end
	else
		local status = err.status
		if not opts.no_reply_left and (status == 400 or status == 422 or status == nil) and err.reply_left == nil then
			local left = lib.parse_reply_left(msg_text)
			if left then
				err.reply_left = left
			end
		end
		local extra_ov = (prov_errors and prov_errors.overflow)
			or (wire_errors and wire_errors.overflow)
			or opts.overflow
		if
			not mapped_kind
			and (not matched_code or matched_code == "invalid")
			and err.kind == nil
			and is_overflow(msg_text, {
				code = code_str,
				type = type_str,
				status = status,
				provider = prov_name or err.label,
				extra = extra_ov,
			})
		then
			err.kind = "context_overflow"
		elseif
			not mapped_kind
			and err.kind == nil
			and status == 402
			and is_in_flight_credit_reservation(string.lower(tostring(msg_text or "")))
		then
			err.kind = "rate_limit"
		elseif
			not mapped_kind
			and err.kind == nil
			and status == 402
			and (matched_code == nil or matched_code == "invalid")
			and is_402_billing_cap(msg_text, code_str, type_str)
		then
			err.kind = "quota"
		elseif
			not mapped_kind
			and err.kind == nil
			and (matched_code == nil or matched_code == "invalid")
			and (
				matches_limit_word(msg_text, code_str, type_str)
				or (status == 403 and is_403_subscription_quota(msg_text, code_str, type_str))
			)
		then
			err.kind = "quota"
		elseif not mapped_kind and err.kind == nil and matched_code == "invalid" then
			err.kind = "invalid"
		elseif not mapped_kind and err.kind == nil and status == 413 then
			err.kind = "payload_too_large"
			err.message = tostring(err.message or "")
				.. " (the request body is too large — remove large images or attachments and retry)"
		elseif not mapped_kind and err.kind == nil and (status == 401 or status == 403) then
			err.kind = "auth"
		end
	end

	if opts.map then
		opts.map(err, opts.api_err or {}, opts.body)
	end

	-- 5. Per-request `x-should-retry` header unless provider.errors.map already forced retryable.
	if mapped_retryable == nil and err.should_retry == nil then
		local xs = header_ci(err.headers, "x-should-retry")
		if xs == "true" then
			err.should_retry = true
		elseif xs == "false" then
			err.should_retry = false
		end
	end

	if not err.kind and err.status and err.status >= 400 and err.status < 500 and not status_kind(err.status) then
		err.kind = "invalid"
	end
	if not err.kind and err.json_truncated and not status_kind(err.status) and not has_http_error_status then
		err.kind = "malformed_response"
	end

	local kind, retryable
	if mapped_retryable ~= nil then
		kind = mapped_kind or err.kind or status_kind(err.status) or "fatal"
		retryable = mapped_retryable
	else
		kind, retryable = classify(err, opts.cancelled)
	end

	-- Display formatting runs after classification so diagnostic decorations (effort hints,
	-- request IDs whose digits can look like HTTP status codes) never affect retry decisions.
	local effort_hint = effort_refusal_hint(err)
	if effort_hint then
		err.message = append_hint(err.message, effort_hint)
	end

	if err.request_id and not tostring(err.message or ""):find(err.request_id, 1, true) then
		err.message = ("%s [request-id: %s]"):format(tostring(err.message or ""), err.request_id)
	end
	local raw_code = err.raw_code
	if raw_code == nil then
		local vc = err.api_code ~= nil and err.api_code or err.code
		if vc ~= nil and not (type(vc) == "string" and vc:match("^llm%.")) then
			raw_code = tostring(vc)
		end
	end
	local raw_type = err.raw_type
	if raw_type == nil then
		local vt = err.api_type ~= nil and err.api_type or err.type
		if vt ~= nil then
			raw_type = tostring(vt)
		end
	end
	local error_code = mare_code(kind)
	local data = {
		kind = kind,
		error_code = error_code,
		raw_code = raw_code,
		raw_type = raw_type,
		status = err.status,
		provider = err.provider,
		request_id = err.request_id,
		source = err.source,
		image_unsupported = err.image_unsupported or nil,
		body_truncated = err.body_truncated or nil,
		json_truncated = err.json_truncated or nil,
	}
	err.raw_code = raw_code
	err.raw_type = raw_type
	err.error_code = error_code
	err.data = data
	err.kind, err.retryable, err._classified = kind, retryable, true
	return err, kind, retryable
end

return {
	classify = classify,
	classify_raw = classify_raw,
	status_kind = status_kind,
	is_image_unsupported = is_image_unsupported,
	is_overflow = is_overflow,
	mare_code = mare_code,
	canonical_kind = canonical_kind,
	summarize_error = summarize_error,
}
