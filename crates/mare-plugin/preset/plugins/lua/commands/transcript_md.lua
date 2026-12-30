-- commands.transcript_md: render session messages as Markdown; shared by /export and /report session.
local M = {}

local function cut_block(s, max_bytes)
	if not max_bytes or type(s) ~= "string" then
		return s
	end
	local safe = mare.text.redact(s)
	if #safe <= max_bytes then
		return safe
	end
	local cut = mare.text.cut(safe, max_bytes)
	return ("%s… (%d bytes cut)"):format(cut, #safe - #cut)
end

---@param messages table[]
---@param opts? {last?: integer, max_block_bytes?: integer}
---@return string
function M.render(messages, opts)
	local last = opts and opts.last
	local max_bytes = opts and opts.max_block_bytes
	local filtered = {}
	for _, m in ipairs(messages or {}) do
		if not m.context_disclosure then
			filtered[#filtered + 1] = m
		end
	end
	local start = 1
	if last and #filtered > last then
		start = #filtered - last + 1
	end
	local out = {}
	for i = start, #filtered do
		local m = filtered[i]
		local is_tool_result = m.role ~= "user" and m.role ~= "assistant" and m.role ~= "custom"
		local text = {}
		for _, b in ipairs(m.content or {}) do
			if b.type == "text" then
				text[#text + 1] = is_tool_result and b.text or cut_block(b.text, max_bytes)
			elseif b.type == "tool_call" then
				local encoded = mare.json.encode(b.arguments or {})
				local args_json = is_tool_result and encoded or cut_block(encoded, max_bytes)
				text[#text + 1] = ("`%s(%s)`"):format(b.name, args_json)
			end
		end
		local body = table.concat(text, "\n\n")
		if m.role == "user" then
			out[#out + 1] = "## User\n\n" .. body
		elseif m.role == "assistant" then
			out[#out + 1] = "## Assistant\n\n" .. body
		elseif m.role == "custom" then
			out[#out + 1] = ("## Custom (%s)\n\n%s"):format(tostring(m.custom_type or "custom"), body)
		else
			out[#out + 1] = "<details><summary>"
				.. (m.tool_name or "tool")
				.. " result</summary>\n\n```\n"
				.. cut_block(body, max_bytes)
				.. "\n```\n</details>"
		end
		out[#out + 1] = ""
	end
	return table.concat(out, "\n")
end

return M
