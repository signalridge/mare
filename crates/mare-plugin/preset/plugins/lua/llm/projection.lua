-- Content projection immediately before the provider boundary. Auth/model routing is untouched.
local M = {}

local function project_message(msg, opts)
	local proj_opts = { schema = "message" }
	if type(opts) == "table" then
		if opts.lossy ~= nil then
			proj_opts.lossy = opts.lossy
		end
		if opts.preserve_invalid ~= nil then
			proj_opts.preserve_invalid = opts.preserve_invalid
		end
	end
	return (mare.projection.project(msg, proj_opts))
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
		if type(result[2]) == "table" then
			local projected = project_message(result[2])
			if getmetatable(result[2]) ~= nil and getmetatable(projected) == nil then
				local ok_s, s = pcall(tostring, result[2])
				error((mare.projection.project(ok_s and type(s) == "string" and s or "provider error")), 0)
			end
			error(projected, 0)
		end
		error((mare.projection.project(tostring(result[2]))), 0)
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
		if ev.delta == "" then
			return nil
		end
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
			entry = {
				key = key,
				ev_type = ev.type,
				stream = mare.projection.stream(),
				event = project_message(metadata),
			}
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
	function filter:flush_before(ev)
		if mare.projection.revision() ~= revision then
			error("PROJECTION_CHANGED: registrations changed during streaming", 0)
		end
		if not active or type(ev) ~= "table" or #order == 0 then
			return {}
		end
		local ev_type = ev.type
		if (ev_type == "text_delta" or ev_type == "reasoning_delta") and (ev.delta == nil or ev.delta == "") then
			return {}
		end
		local flush_reasoning = ev_type ~= "reasoning_delta"
		local flush_text = ev_type ~= "text_delta" and ev_type ~= "reasoning_delta"
		if not flush_reasoning and not flush_text then
			return {}
		end
		local out, kept = {}, {}
		for _, entry in ipairs(order) do
			local should_flush = (entry.ev_type == "reasoning_delta" and flush_reasoning)
				or (entry.ev_type == "text_delta" and flush_text)
			if should_flush then
				streams[entry.key] = nil
				local text = entry.stream:finish()
				if text ~= "" then
					local safe = table.copy(entry.event)
					safe.delta = text
					out[#out + 1] = safe
				end
			else
				kept[#kept + 1] = entry
			end
		end
		order = kept
		return out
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
