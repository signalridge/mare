-- Reorder tool results next to their assistant calls and drop orphan or duplicate results.
local function repair_tool_order(messages, missing_result)
	local calls, results_by_id = {}, {}
	for _, message in ipairs(messages) do
		if message.role == "assistant" then
			for _, block in ipairs(message.content or {}) do
				if block.type == "tool_call" and not block.hosted and block.id then
					calls[block.id] = true
				end
			end
		end
	end
	for _, message in ipairs(messages) do
		if
			message.role == "tool_result"
			and message.tool_call_id
			and calls[message.tool_call_id]
			and not results_by_id[message.tool_call_id]
		then
			results_by_id[message.tool_call_id] = message
		end
	end
	local out, emitted = {}, {}
	for _, message in ipairs(messages) do
		if message.role ~= "tool_result" then
			out[#out + 1] = message
			if message.role == "assistant" then
				for _, block in ipairs(message.content or {}) do
					if block.type == "tool_call" and not block.hosted and block.id and not emitted[block.id] then
						emitted[block.id] = true
						local result = results_by_id[block.id]
						if result then
							out[#out + 1] = result
						elseif missing_result then
							out[#out + 1] = missing_result(block)
						end
					end
				end
			end
		end
	end
	if #out == #messages then
		for i = 1, #messages do
			if out[i] ~= messages[i] then
				return out
			end
		end
		return messages
	end
	return out
end

return repair_tool_order
