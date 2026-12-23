-- provider-openai.continuation: incremental `response.create` frames on a reused Responses
-- WebSocket (`previous_response_id` plus only the input items the server does not hold yet);
-- part of the `provider-openai` plugin, loaded by provider-openai.websocket.
--
-- With `store = false` the server keeps only the latest response of a connection, in memory,
-- so the state lives on the pooled connection entry and dies with it (reconnect, fresh
-- connection, scope close). A request continues that response only when its non-input fields
-- are unchanged and its input is exactly the previous request's input, then that response's
-- output items, then new items; anything else sends the full input
-- (Codex: core/src/client.rs get_incremental_items / responses_request_properties_mismatch).
local C = {}

local function enc(v)
	return mare.json.encode(v)
end

local function sha(v)
	return mare.crypto.sha256(enc(v))
end

-- What a server output item and mare's re-sent copy of it both reduce to: the parts mare could
-- change (text, arguments, call and reasoning identity), not the ones it only rebuilds (`msg_` /
-- `fc_` ids, annotations, status, phase). In a continuation the server uses its own copy.
local function key(it)
	if type(it) ~= "table" then
		return ""
	end
	local t = it.type or (it.role and "message")
	if t == "reasoning" then
		return enc({ t, it.id or "", it.encrypted_content or "" })
	elseif t == "message" then
		local texts = {}
		for _, part in ipairs(type(it.content) == "table" and it.content or {}) do
			if type(part) == "table" and part.type == "output_text" then
				texts[#texts + 1] = part.text or ""
			else
				texts[#texts + 1] = { part }
			end
		end
		return enc({ t, it.role or "", texts })
	elseif t == "function_call" then
		local args = type(it.arguments) == "string" and mare.json.decode(it.arguments) or nil
		return enc({ t, it.call_id or "", it.name or "", args ~= nil and args or it.arguments or "" })
	elseif t == "custom_tool_call" then
		return enc({ t, it.call_id or "", it.name or "", it.input or "" })
	elseif type(it.id) == "string" and it.id ~= "" then
		return enc({ t, it.id })
	end
	return enc(it)
end

--- The frame to send for one request: `{ frame, props, digests }` when it may continue a
--- previous response, else `{ frame, full }`. `own` is the provider's `incremental` field and
--- wins when set; else only the built-in OpenAI provider continues, unless the plugin `option`
--- is false (a server that ignored `previous_response_id` would silently drop the history).
function C.plan(ev, frame, own, option)
	local ep = type(ev) == "table" and ev.endpoint or nil
	local on = own
	if on == nil then
		on = type(ep) == "table" and ep.official_openai == true and option ~= false
	end
	if not (on == true and type(frame.input) == "table") then
		return { frame = frame, full = enc(frame) }
	end
	local rest = {}
	for k, v in pairs(frame) do
		rest[k] = v
	end
	-- per-frame values outside the referenced context: the turn-state token and the output cap
	-- recomputed from the input size
	rest.input, rest.client_metadata, rest.max_output_tokens = nil, nil, nil
	local digests = {}
	for i, item in ipairs(frame.input) do
		digests[i] = sha(item)
	end
	return { frame = frame, props = sha(rest), digests = digests }
end

-- index of the first new input item when `plan` continues `c`, else nil + reason
local function start_of_delta(c, plan)
	if not c then
		return nil, "no_previous_response"
	end
	if c.props ~= plan.props then
		return nil, "properties_changed"
	end
	local n_in, n_out, cur = #c.digests, #c.out, plan.digests
	if #cur < n_in + n_out then
		return nil, "input_shortened"
	end
	for i = 1, n_in do
		if cur[i] ~= c.digests[i] then
			return nil, "input_mismatch"
		end
	end
	for k = 1, n_out do
		if key(plan.frame.input[n_in + k]) ~= c.out[k] then
			return nil, "output_mismatch"
		end
	end
	return n_in + n_out + 1
end

--- The text to send on `entry`. Every request consumes the entry's previous response (the
--- server keeps only the latest one per connection, and drops it when a continuation fails).
function C.text(plan, entry)
	local c = entry.cont
	entry.cont = nil
	if not plan.digests then
		entry.inflight = nil
		return plan.full
	end
	entry.inflight = { props = plan.props, digests = plan.digests, out = {} }
	local from, why = start_of_delta(c, plan)
	if from then
		local f = {}
		for k, v in pairs(plan.frame) do
			f[k] = v
		end
		local input = {}
		for i = from, #plan.frame.input do
			input[#input + 1] = plan.frame.input[i]
		end
		f.input = mare.json.array(input)
		f.previous_response_id = c.id
		mare.log("debug", ("openai websocket: incremental request (%d of %d items)"):format(#input, #plan.frame.input))
		return enc(f)
	end
	mare.log("debug", "openai websocket: full request (" .. why .. ")")
	plan.full = plan.full or enc(plan.frame)
	return plan.full
end

--- Record a decoded server frame of the request in flight on `entry`; a completed response arms
--- the next request's continuation, any other end clears it.
function C.observe(entry, j)
	local fl = entry.inflight
	if not fl then
		return
	end
	local t = j.type
	local r = type(j.response) == "table" and j.response or nil
	if t == "response.output_item.done" then
		fl.out[#fl.out + 1] = key(j.item)
	elseif t == "response.completed" or (t == "response.done" and r and r.status == "completed") then
		entry.inflight = nil
		local id = r and r.id
		if type(id) == "string" and id ~= "" then
			entry.cont = { id = id, props = fl.props, digests = fl.digests, out = fl.out }
		end
	elseif t == "error" or t == "response.failed" or t == "response.incomplete" or t == "response.done" then
		entry.inflight = nil
	end
end

return C
