local SUMMARY_PREFIX =
	"The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
local SUMMARY_SUFFIX = "\n</summary>"

local function wrap(text)
	return SUMMARY_PREFIX .. text .. SUMMARY_SUFFIX
end

local function messages(preserved, summary, details, method, remote)
	local out = {}
	for _, message in ipairs(preserved or {}) do
		local copy = table.copy(message)
		copy.preserved = true
		out[#out + 1] = copy
	end
	out[#out + 1] = {
		role = "user",
		compaction = true,
		summary = summary,
		details = details,
		method = method,
		remote = remote,
		content = { { type = "text", text = wrap(summary) } },
	}
	return out
end

return { wrap = wrap, messages = messages }
