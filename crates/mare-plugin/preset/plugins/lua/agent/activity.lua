-- Synchronous detached activity queries; no queue, hooks or persistence.
return function(D)
	local ctx, A = D.ctx, D.A
	---@type {tools: table[], system: string, source_message_count: integer, messages: table[], model: any, params: table}|nil
	local request = nil
	local streaming, running = {}, {}
	local function copy(value, seen)
		if type(value) ~= "table" then
			return value
		end
		seen = seen or {}
		if seen[value] then
			return seen[value]
		end
		local out = mare.json.is_array(value) and mare.json.array({}) or {}
		seen[value] = out
		for k, v in pairs(value) do
			out[k] = copy(v, seen)
		end
		return out
	end
	local function clear()
		request, streaming, running = nil, {}, {}
	end
	local function settle_run()
		streaming, running = {}, {}
	end
	ctx:on("agent/start", settle_run)
	ctx:on("agent/end", settle_run)
	ctx:on("agent/messages-replaced", clear)
	local providers = {}
	local M = {}
	function M.register(caller, name, provider)
		mare.exec.check_mutation("activity provider registration")
		assert(
			type(name) == "string" and name:match("^[%w][%w_.:/-]*$") and #name <= 128,
			"invalid activity provider name"
		)
		assert(type(provider) == "function", "activity provider must be a function")
		if providers[name] then
			error("activity provider already registered: " .. name, 0)
		end
		local row = { provider = provider }
		providers[name] = row
		local function remove()
			if providers[name] == row then
				mare.exec.check_mutation("activity provider removal")
				providers[name] = nil
				ctx.bus:emit("agent/activity-changed", { namespace = name, kind = "removed" })
			end
		end
		caller:effect(function()
			return remove
		end, "agent activity " .. name)
		ctx.bus:emit("agent/activity-changed", { namespace = name, kind = "registered" })
		return remove
	end
	function M.request(req)
		request = copy({
			system = req.system or "",
			source_message_count = #A.messages,
			messages = mare.json.array(copy(req.messages)),
			tools = mare.json.array(copy(req.tools or {})),
			model = req.model and req.model.ref,
			params = ctx.llm:resolve_params(req.model, { request = req.params }).params,
		})
		for index, tool in ipairs(request.tools) do
			tool.parameters = mare.activity.capture(function()
				return req.tools[index].parameters
			end)
		end
		streaming = {}
	end
	function M.delta(ev)
		if ev.type == "text_delta" or ev.type == "thinking_delta" then
			local field = ev.type == "text_delta" and "text" or "thinking"
			local last = streaming[#streaming]
			if not last or last.type ~= field then
				last = { type = field, text = "" }
				streaming[#streaming + 1] = last
			end
			last.text = last.text .. (ev.delta or "")
		elseif ev.type == "tool_call_start" then
			streaming[#streaming + 1] = { type = "tool_call", id = ev.id, name = ev.name, raw_arguments = "" }
		elseif ev.type == "tool_call_delta" then
			for _, b in ipairs(streaming) do
				if b.type == "tool_call" and b.id == ev.id then
					b.raw_arguments = b.raw_arguments .. (ev.delta or "")
					break
				end
			end
		end
	end
	function M.settled()
		streaming = {}
	end
	ctx:on("agent/tool-start", function(ev)
		running[ev.call.id] = { call = copy(ev.call), output_tail = "" }
	end)
	ctx:on("agent/tool-update", function(ev)
		local row = running[ev.call.id]
		if row then
			local text = ev.partial and (ev.partial.content or ev.partial.output)
			if type(text) == "table" then
				local parts = {}
				for _, b in ipairs(text) do
					if b.type == "text" then
						parts[#parts + 1] = b.text
					end
				end
				text = table.concat(parts, "\n")
			end
			if type(text) == "string" then
				local tail = mare.text.cut(text, 16384, { keep = "tail", unit = "bytes" })
				tail = mare.text.truncate(tail, { max_lines = 199, max_bytes = 1e9, keep = "tail" })
				row.output_tail = mare.text.cut(tail, 16384, { keep = "tail", unit = "bytes" })
			end
		end
	end)
	ctx:on("agent/tool-end", function(ev)
		running[ev.call.id] = nil
	end)
	function M.snapshot()
		local tools = mare.json.array({})
		for _, row in pairs(running) do
			tools[#tools + 1] = copy(row)
		end
		table.sort(tools, function(a, b)
			return a.call.id < b.call.id
		end)
		local s = {
			version = 1,
			busy = A.busy,
			session_id = A.session_id,
			turn_id = A.busy and A.turn_id or nil,
			messages = mare.json.array(copy(A.messages)),
			request = copy(request),
			streaming = mare.json.array(copy(streaming)),
			running_tools = tools,

			extra = {},
			extra_errors = {},
		}
		if s.request then
			for index, tool in ipairs(s.request.tools) do
				tool.parameters = mare.activity.capture(function()
					return request.tools[index].parameters
				end)
			end
		end
		for name, row in pairs(providers) do
			local ok, value = pcall(mare.activity.capture, row.provider)
			if ok then
				s.extra[name] = value
			else
				s.extra_errors[name] = tostring(value)
			end
		end
		return s
	end
	return M
end
