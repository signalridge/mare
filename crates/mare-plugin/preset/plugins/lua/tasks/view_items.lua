-- tasks.view_items: live transcript item normalization helpers for `tasks.view`.
local M = {}

function M.partial_output_text(partial)
	if type(partial) ~= "table" then
		return nil, false
	end
	local raw = partial.content ~= nil and partial.content or partial.output
	if raw ~= nil then
		if type(raw) == "string" then
			return raw, true
		end
		if type(raw) == "table" then
			local parts = {}
			for _, b in ipairs(raw) do
				if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
					parts[#parts + 1] = b.text
				end
			end
			return table.concat(parts, "\n"), true
		end
	end
	if type(partial.delta) == "string" then
		return partial.delta, false
	end
	return nil, false
end

function M.normalize_active_item(raw, envelope_id)
	if type(raw) ~= "table" then
		return nil
	end
	local inner = type(raw.item) == "table" and raw.item or raw
	local iid = envelope_id or raw.item_id or raw.id or inner.item_id
	local itype = inner.type or raw.type
	if not itype and (inner.role == "assistant" or type(inner.message) == "table") then
		itype = "assistant_message"
	end
	local tcid = inner.tool_call_id or raw.tool_call_id
	local norm = {
		item_id = iid,
		id = raw.id,
		type = itype,
		tool_call_id = tcid,
		name = inner.name or raw.name,
		arguments = inner.arguments or raw.arguments,
		text = type(raw.text) == "string" and raw.text or "",
		reasoning = type(raw.reasoning) == "string" and raw.reasoning or "",
		output = type(raw.output) == "string" and raw.output or "",
	}
	if type(raw.content) == "table" then
		for _, blk in ipairs(raw.content) do
			if type(blk) == "table" and type(blk.text) == "string" then
				if blk.kind == "reasoning" then
					norm.reasoning = norm.reasoning .. blk.text
				elseif
					blk.kind == "tool_output" or (itype == "tool_call" and blk.kind == nil and blk.type == "text")
				then
					norm.output = (norm.output ~= "" and blk.kind == nil) and (norm.output .. "\n" .. blk.text)
						or blk.text
				elseif blk.kind == "text" then
					norm.text = norm.text .. blk.text
				end
			end
		end
	end
	return norm
end

return M
