-- commands.transcript_md: render session messages as Markdown; shared by /export and /report session.
local M = {}

local function cut_block(s, max_bytes)
	if not max_bytes or type(s) ~= "string" or #s <= max_bytes then
		return s
	end
	local cut = mare.text.cut(s, max_bytes)
	return ("%s… (%d bytes cut)"):format(cut, #s - #cut)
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
		local text = {}
		for _, b in ipairs(m.content or {}) do
			if b.type == "text" then
				text[#text + 1] = cut_block(b.text, max_bytes)
			elseif b.type == "tool_call" then
				local args_json = cut_block(mare.json.encode(b.arguments or {}), max_bytes)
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
