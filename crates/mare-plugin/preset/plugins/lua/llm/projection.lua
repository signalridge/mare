-- Content projection immediately before the provider boundary. Auth/model routing is untouched.
local M = {}

local MESSAGE_SCHEMA_KEYS = {
	role = true,
	content = true,
	type = true,
	id = true,
	tool_call_id = true,
	tool_use_id = true,
	tool_name = true,
	name = true,
	arguments = true,
	input = true,
	output = true,
	text = true,
	thinking = true,
	signature = true,
	summary = true,
	is_error = true,
	error = true,
	notification = true,
	meta = true,
	data = true,
	source = true,
	media_type = true,
	mime_type = true,
	url = true,
	cache_control = true,
	timestamp = true,
	created_at_ms = true,
	status = true,
	kind = true,
	provenance = true,
	path = true,
	detail = true,
	mime = true,
	provider_id = true,
	model_id = true,
	native = true,
	remote = true,
	items = true,
	compaction = true,
	turn_id = true,
	label = true,
	task = true,
	phase = true,
	input_context = true,
	image_markers = true,
}

local PROTOCOL_ROLES = {
	user = true,
	assistant = true,
	tool_result = true,
	system = true,
	developer = true,
	custom = true,
	tool = true,
}

local PROTOCOL_BLOCK_TYPES = {
	text = true,
	thinking = true,
	tool_call = true,
	tool_use = true,
	tool_result = true,
	image = true,
	document = true,
	redacted_thinking = true,
	custom = true,
	reasoning = true,
	mention = true,
	compaction = true,
	input_text = true,
	input_image = true,
	output_text = true,
	file = true,
	refusal = true,
}

local FREEFORM_MAP_KEYS = {
	arguments = true,
	input = true,
	meta = true,
	data = true,
	input_context = true,
	native = true,
}

local function is_projected_ref_key(k)
	if type(k) ~= "string" or not k:find("[[mare-value:", 1, true) then
		return false
	end
	local stripped =
		k:gsub("%[%[mare%-value:%x%x%x%x%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%x%x%x%x%x%x%x%x%]%]", "")
	if stripped:find("[[mare-value:", 1, true) then
		return false
	end
	return (mare.projection.project(k)) == k
end

local function project_message(msg, opts)
	local seen = {}

	local function project_raw(value)
		return (mare.projection.project(value, opts))
	end

	local function project_freeform(value, depth)
		if type(value) ~= "table" then
			return project_raw(value)
		end
		if depth > 64 then
			error("PROJECTION_LIMIT: value exceeds depth limit", 0)
		end
		if seen[value] then
			error("PROJECTION_INVALID: cyclic table", 0)
		end
		local has_ref_key = false
		for k in pairs(value) do
			if is_projected_ref_key(k) then
				has_ref_key = true
				break
			end
		end
		if not has_ref_key then
			return project_raw(value)
		end
		seen[value] = true
		local out = {}
		for k, v in pairs(value) do
			if type(k) == "string" and not is_projected_ref_key(k) then
				project_raw({ [k] = true })
			end
			out[k] = project_freeform(v, depth + 1)
		end
		seen[value] = nil
		if mare.json.is_array(value) then
			mare.json.array(out)
		end
		return out
	end

	local project_envelope

	local function project_block_list(list, depth)
		local out = mare.json.array()
		for i, item in ipairs(list) do
			if type(item) == "table" then
				out[i] = project_envelope(item, depth + 1)
			else
				out[i] = project_raw(item)
			end
		end
		return out
	end

	project_envelope = function(tbl, depth)
		if depth > 64 then
			error("PROJECTION_LIMIT: value exceeds depth limit", 0)
		end
		if seen[tbl] then
			error("PROJECTION_INVALID: cyclic table", 0)
		end
		seen[tbl] = true
		if mare.json.is_array(tbl) then
			local arr = project_block_list(tbl, depth)
			seen[tbl] = nil
			return arr
		end
		local out = {}
		for k, v in pairs(tbl) do
			if type(k) ~= "string" then
				out[k] = type(v) == "table" and project_envelope(v, depth + 1) or project_raw(v)
			elseif not MESSAGE_SCHEMA_KEYS[k] then
				if not is_projected_ref_key(k) then
					project_raw({ [k] = true })
				end
				out[k] = project_freeform(v, depth + 1)
			elseif k == "role" then
				if type(v) == "string" and PROTOCOL_ROLES[v] then
					out[k] = v
				else
					out[k] = project_freeform(v, depth + 1)
				end
			elseif k == "type" then
				if type(v) == "string" and PROTOCOL_BLOCK_TYPES[v] then
					out[k] = v
				else
					out[k] = project_freeform(v, depth + 1)
				end
			elseif k == "content" or k == "items" or k == "summary" then
				if type(v) == "table" and (mare.json.is_array(v) or #v > 0 or next(v) == nil) then
					out[k] = project_block_list(v, depth)
				else
					out[k] = project_freeform(v, depth + 1)
				end
			elseif (k == "remote" or k == "source" or k == "cache_control") and type(v) == "table" then
				out[k] = project_envelope(v, depth + 1)
			elseif FREEFORM_MAP_KEYS[k] then
				out[k] = project_freeform(v, depth + 1)
			else
				out[k] = project_freeform(v, depth + 1)
			end
		end
		seen[tbl] = nil
		return out
	end

	if type(msg) ~= "table" then
		return project_raw(msg)
	end
	return project_envelope(msg, 0)
end

local function project_messages(messages, opts)
	local out = mare.json.array()
	for i, m in ipairs(messages) do
		out[i] = project_message(m, opts)
	end
	return out
end

function M.request(req)
	local copy = table.copy(req)
	for _, key in ipairs({ "system", "messages", "tools", "params", "params_overlay", "native" }) do
		if req[key] ~= nil then
			if key == "messages" and type(req.messages) == "table" then
				local cleaned = {}
				for i, m in ipairs(req.messages) do
					if type(m) == "table" and (m.turn_id ~= nil or m.image_markers ~= nil) then
						local mc = table.copy(m)
						mc.turn_id = nil
						mc.image_markers = nil
						cleaned[i] = mc
					else
						cleaned[i] = m
					end
				end
				copy.messages = project_messages(cleaned, { lossy = true })
			else
				copy[key] = (mare.projection.project(req[key], { lossy = true }))
			end
		end
	end
	return copy
end
function M.message(msg, opts)
	return project_message(msg, opts)
end
function M.call(fn, ...)
	local result = table.pack(pcall(fn, ...))
	if not result[1] then
		local err = type(result[2]) == "table" and result[2] or tostring(result[2])
		error(project_message(err), 0)
	end
	for i = 2, result.n do
		result[i] = project_message(result[i])
	end
	return table.unpack(result, 2, result.n)
end
-- One independent native buffer for each decoded text channel/id. JSON tool argument
-- fragments are withheld while registered values exist; the final structured call is projected.
function M.sink()
	local revision, streams, order = mare.projection.revision(), {}, {}
	local active = mare.projection.active()
	local filter = {}
	function filter:push(ev)
		if mare.projection.revision() ~= revision then
			error("PROJECTION_CHANGED: registrations changed during streaming", 0)
		end
		if not active then
			return ev
		end
		if ev.type == "tool_call_delta" then
			return nil
		end
		if ev.type ~= "text_delta" and ev.type ~= "reasoning_delta" then
			return project_message(ev)
		end
		assert(type(ev.delta) == "string", "stream delta must be UTF-8 text")
		local key = ev.type
			.. "\0"
			.. type(ev.id)
			.. ":"
			.. tostring(ev.id)
			.. "\0"
			.. type(ev.tool_call_id)
			.. ":"
			.. tostring(ev.tool_call_id)
		local entry = streams[key]
		if not entry then
			local metadata = table.copy(ev)
			metadata.delta = nil
			entry = { stream = mare.projection.stream(), event = project_message(metadata) }
			streams[key] = entry
			order[#order + 1] = entry
		end
		local text = entry.stream:push(ev.delta)
		if text == "" then
			return nil
		end
		local safe = table.copy(entry.event)
		safe.delta = text
		return safe
	end
	function filter:finish()
		if mare.projection.revision() ~= revision then
			error("PROJECTION_CHANGED: registrations changed during streaming", 0)
		end
		local out = {}
		for _, entry in ipairs(order) do
			local text = entry.stream:finish()
			if text ~= "" then
				local ev = table.copy(entry.event)
				ev.delta = text
				out[#out + 1] = ev
			end
		end
		return out
	end
	function filter:close()
		for _, entry in ipairs(order) do
			entry.stream:close()
		end
	end
	return filter
end
return M
