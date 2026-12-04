-- mare_lib.transcript_projector: shared message, tool-call, notification, and session projection
-- helpers used across the main transcript (`ui.transcript`), live child session views (`tasks.view`),
-- and sub-session file previews (`session.children`).
local M = {}

function M.user_text(m)
	if type(m) ~= "table" then
		return ""
	end
	if type(m.content) == "string" then
		return m.content
	end
	local parts = {}
	for _, b in ipairs(m.content or {}) do
		if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
			parts[#parts + 1] = b.text
		end
	end
	return table.concat(parts, "\n")
end

--- Notification text visible to the user (nil when hidden via display == false).
function M.notification_visible_text(m)
	if type(m) ~= "table" or m.display == false or m.context_disclosure then
		return nil
	end
	if type(m.display_text) == "string" then
		return m.display_text
	end
	return M.user_text(m)
end

--- Unwrap `call_tool` into the inner tool call for presentation and transcript-policy lookup.
function M.unwrap_call_tool(call)
	if
		type(call) == "table"
		and call.name == "call_tool"
		and type(call.arguments) == "table"
		and type(call.arguments.name) == "string"
		and call.arguments.name ~= ""
	then
		local inner_args = call.arguments.arguments
		if type(inner_args) == "string" then
			local ok, decoded = pcall(mare.json.decode, inner_args)
			inner_args = (ok and type(decoded) == "table") and decoded or {}
		elseif type(inner_args) ~= "table" then
			inner_args = {}
		end
		return { id = call.id, name = call.arguments.name, arguments = inner_args }, "call_tool"
	end
	return call, nil
end

function M.tool_transcript_policy(tools_svc, call)
	if not (tools_svc and tools_svc.get) then
		return nil
	end
	local inner = M.unwrap_call_tool(call)
	local name = inner and inner.name
	if type(name) ~= "string" or name == "" then
		return nil
	end
	local ok, def = pcall(tools_svc.get, tools_svc, name)
	if ok and type(def) == "table" and type(def.transcript) == "table" then
		return def.transcript
	end
	return nil
end

function M.should_suppress_result(policy, call, res, extra)
	if type(policy) ~= "table" or policy.suppress_result == nil then
		return false
	end
	local inner = M.unwrap_call_tool(call)
	if type(policy.suppress_result) == "function" then
		local ok, v = pcall(policy.suppress_result, inner, res, extra)
		return ok and v == true
	end
	return policy.suppress_result == true
end

local function make_tool_nodes(opts)
	if opts and type(opts.tool_nodes) == "table" then
		return opts.tool_nodes
	end
	return nil
end

local function render_assistant_node(txt)
	if ui.AssistantMessage and type(ui.AssistantMessage.render) == "function" then
		return ui.AssistantMessage:render(txt)
	end
	return ui.Markdown(txt)
end

local function first_arg_preview(call)
	local args = type(call) == "table" and type(call.arguments) == "table" and call.arguments or nil
	if not args then
		return ""
	end
	for _, k in ipairs({ "path", "file_path", "command", "pattern", "query", "description", "name" }) do
		if type(args[k]) == "string" and args[k] ~= "" then
			return args[k]:gsub("\n.*", "…")
		end
	end
	for _, v in pairs(args) do
		if type(v) == "string" and v ~= "" then
			return v:gsub("\n.*", "…")
		end
	end
	return ""
end

local function project_message_list(messages, opts)
	local U = ui
	local msg_list = messages or {}
	local expanded = opts == nil or opts.expanded ~= false
	local ctx_ref = opts and opts.ctx or false
	local cache = type(opts) == "table" and type(opts.cache) == "table" and opts.cache or nil

	local nodes = {}
	local pending_calls = {}
	local interrupted_shown = false
	local start_idx = 1
	local seen_input_ids, seen_client_ids

	if cache and cache.count and cache.count <= #msg_list and cache.expanded == expanded and cache.ctx == ctx_ref then
		local valid = true
		for i = 1, cache.count do
			if cache.msgs[i] ~= msg_list[i] then
				valid = false
				break
			end
		end
		if valid then
			start_idx = cache.count + 1
			for i = 1, #cache.nodes do
				nodes[i] = cache.nodes[i]
			end
			for k, v in pairs(cache.pending_calls) do
				pending_calls[k] = v
			end
			interrupted_shown = cache.interrupted_shown
			if cache.seen_input_ids then
				seen_input_ids = {}
				for k, v in pairs(cache.seen_input_ids) do
					seen_input_ids[k] = v
				end
			end
			if cache.seen_client_ids then
				seen_client_ids = {}
				for k, v in pairs(cache.seen_client_ids) do
					seen_client_ids[k] = v
				end
			end
		end
	end

	local tn = (start_idx <= #msg_list or (opts and opts.need_tn)) and make_tool_nodes(opts) or nil

	local function push_gap()
		if #nodes > 0 then
			nodes[#nodes + 1] = ui.Gap(1)
		end
	end

	local function push_tool_result(call, res)
		if not tn then
			tn = make_tool_nodes(opts)
		end
		if tn then
			if call.name == "bash" and tn.bash_node then
				nodes[#nodes + 1] = tn.bash_node(call, res, expanded)
			elseif tn.tool_node then
				nodes[#nodes + 1] = tn.tool_node(call, res, expanded, res == nil)
			end
		else
			local state = res == nil and "running" or (res.is_error and "error" or "ok")
			local arg = first_arg_preview(call)
			nodes[#nodes + 1] =
				U.ToolCall:header(tostring(call.name or "tool") .. (arg ~= "" and (" " .. arg) or ""), state)
			if res then
				local mare_lib = require("mare_lib")
				local txt = mare_lib.tool_result_text(res)
				if
					res.is_error
					and txt ~= ""
					and not (call.name == "bash" and type(res.details) == "table" and res.details.code ~= nil)
				then
					txt = mare_lib.clean_error(txt)
				end
				if txt ~= "" then
					local body = ui.Paragraph(txt)
					nodes[#nodes + 1] = U.ToolCall:body(expanded and body or ui.Clip(body, 6, true))
				end
			end
		end
	end

	if cache and not seen_input_ids then
		seen_input_ids, seen_client_ids = {}, {}
	end

	for idx = start_idx, #msg_list do
		local m = msg_list[idx]
		if type(m) ~= "table" then
			goto continue
		end
		if seen_input_ids then
			local iid = m.input_id
			if type(iid) == "string" and iid ~= "" then
				seen_input_ids[iid] = true
			end
			if type(m.client_id) == "string" and m.client_id ~= "" then
				seen_client_ids[m.client_id] = true
			end
		end
		if m.role == "user" then
			if m.compaction then
				push_gap()
				nodes[#nodes + 1] = U.Notice:render("Conversation compacted", "info")
			elseif m.turn_aborted then
				if not interrupted_shown then
					interrupted_shown = true
					nodes[#nodes + 1] = ui.Line({
						ui.Span("  ⎿  "):hl("MareToolGutter"),
						ui.Span("Interrupted"):hl("MareWarning"),
					})
				end
			elseif m.notification or m.context_disclosure then
				local visible = M.notification_visible_text(m)
				if visible and visible ~= "" then
					local first = visible:match("^[^\n]*") or visible
					if first ~= "" then
						push_gap()
						nodes[#nodes + 1] = U.Notice:render(first, "info")
					end
				end
			else
				interrupted_shown = false
				local txt = M.user_text(m)
				if txt ~= "" then
					push_gap()
					nodes[#nodes + 1] = U.UserMessage:render(txt)
				end
			end
		elseif m.role == "custom" and m.display ~= false then
			local txt = M.user_text(m)
			if txt ~= "" then
				push_gap()
				nodes[#nodes + 1] = ui.Lines({
					ui.Line({ ui.Span("[" .. tostring(m.custom_type or "custom") .. "]"):hl("MareAccent") }),
					ui.Indent("  ", ui.Markdown(txt)),
				})
			end
		elseif m.role == "assistant" then
			local reasoning_parts, text_parts = {}, {}
			for _, b in ipairs(type(m.content) == "table" and m.content or {}) do
				if type(b) == "table" then
					if b.type == "reasoning" and type(b.text) == "string" and b.text ~= "" then
						reasoning_parts[#reasoning_parts + 1] = b.text
					elseif b.type == "text" and type(b.text) == "string" and b.text ~= "" then
						text_parts[#text_parts + 1] = b.text
					elseif b.type == "tool_call" and not b.hosted then
						pending_calls[b.id or ""] = b
					end
				end
			end
			local rtxt = table.concat(reasoning_parts, "\n")
			if rtxt ~= "" then
				push_gap()
				nodes[#nodes + 1] = U.Reasoning:expanded(rtxt, 0)
			end
			local txt = table.concat(text_parts, "\n")
			if txt ~= "" then
				push_gap()
				nodes[#nodes + 1] = render_assistant_node(txt)
			end
			if m.stop_reason == "error" then
				nodes[#nodes + 1] = U.Notice:render(require("mare_lib").clean_error(m.error or "error"), "error")
			elseif m.stop_reason == "aborted" then
				interrupted_shown = true
				nodes[#nodes + 1] = ui.Line({
					ui.Span("  ⎿  "):hl("MareToolGutter"),
					ui.Span("Interrupted"):hl("MareWarning"),
				})
			end
		elseif m.role == "tool_result" then
			local call = pending_calls[m.tool_call_id or ""] or { name = m.tool_name or "tool", arguments = {} }
			local res = { content = m.content, is_error = m.is_error, details = m.details }
			push_tool_result(call, res)
		end
		::continue::
	end

	if cache and (start_idx == 1 or start_idx <= #msg_list) then
		local c_msgs, c_nodes, c_calls = {}, {}, {}
		for i = 1, #msg_list do
			c_msgs[i] = msg_list[i]
		end
		for i = 1, #nodes do
			c_nodes[i] = nodes[i]
		end
		for k, v in pairs(pending_calls) do
			c_calls[k] = v
		end
		cache.msgs = c_msgs
		cache.nodes = c_nodes
		cache.pending_calls = c_calls
		cache.interrupted_shown = interrupted_shown
		cache.count = #msg_list
		cache.expanded = expanded
		cache.ctx = ctx_ref
		if seen_input_ids then
			local s_in, s_cl = {}, {}
			for k, v in pairs(seen_input_ids) do
				s_in[k] = v
			end
			for k, v in pairs(seen_client_ids) do
				s_cl[k] = v
			end
			cache.seen_input_ids = s_in
			cache.seen_client_ids = s_cl
		end
	end

	return nodes, push_gap, push_tool_result, seen_input_ids, seen_client_ids
end

function M.project_entries(entries, opts)
	local U = ui
	local msgs = {}
	local custom_nodes = {}
	for _, e in ipairs(entries or {}) do
		if type(e) == "table" then
			if e.type == "message" and type(e.message) == "table" then
				msgs[#msgs + 1] = e.message
			elseif e.type == "compaction" then
				msgs[#msgs + 1] = { role = "user", compaction = true, summary = e.summary }
			elseif e.type == "custom" and type(e.kind) == "string" then
				local r = U.get_entry_renderer(e.kind)
				local renderer = r and (r.expanded or r.compact) or nil
				if renderer then
					local ok, node = pcall(renderer, e, { expanded = true })
					if ok and node ~= nil then
						custom_nodes[#custom_nodes + 1] = node
					end
				end
			end
		end
	end
	local nodes = project_message_list(msgs, opts)
	for _, cn in ipairs(custom_nodes) do
		nodes[#nodes + 1] = cn
	end
	if #nodes == 0 then
		nodes[1] = ui.Line({ ui.Span("(empty)"):hl("MareDim") })
	end
	return ui.Lines(nodes)
end

function M.project_snapshot(snap)
	local U = ui
	local nodes, push_gap, push_tool_result, seen_input_ids, seen_client_ids = project_message_list(
		snap and snap.messages or {},
		{ expanded = true, ctx = snap and snap.ctx, cache = snap and snap.cache }
	)

	-- Live active items (streaming assistant text, reasoning, or in-flight tools)
	for _, item in ipairs(snap and snap.active_items or {}) do
		if type(item) == "table" then
			if item.type == "tool_call" then
				push_tool_result({
					id = item.tool_call_id or item.item_id,
					name = item.name or "tool",
					arguments = item.arguments or {},
				}, nil)
				if type(item.output) == "string" and item.output ~= "" then
					nodes[#nodes + 1] = U.ToolCall:body(ui.Clip(ui.Paragraph(item.output), 6, true))
				end
			else
				if type(item.reasoning) == "string" and item.reasoning ~= "" then
					push_gap()
					nodes[#nodes + 1] = U.Reasoning:render(item.reasoning, 0)
				end
				if type(item.text) == "string" and item.text ~= "" then
					push_gap()
					nodes[#nodes + 1] = render_assistant_node(item.text)
				end
			end
		end
	end

	-- Queued steer/follow-up inputs already accepted into child queues
	local q = snap and snap.queue or {}
	if not seen_input_ids then
		seen_input_ids, seen_client_ids = {}, {}
		for _, m in ipairs(snap and snap.messages or {}) do
			if type(m) == "table" then
				local iid = m.input_id
				if type(iid) == "string" and iid ~= "" then
					seen_input_ids[iid] = true
				end
				if type(m.client_id) == "string" and m.client_id ~= "" then
					seen_client_ids[m.client_id] = true
				end
			end
		end
	end
	for _, lane in ipairs({ { name = "steer", items = q.steer }, { name = "follow-up", items = q.follow_up } }) do
		for _, item in ipairs(lane.items or {}) do
			if type(item) == "table" then
				if type(item.input_id) == "string" and item.input_id ~= "" then
					seen_input_ids[item.input_id] = true
				end
				if type(item.client_id) == "string" and item.client_id ~= "" then
					seen_client_ids[item.client_id] = true
				end
				local txt = item.text or ""
				if txt ~= "" then
					push_gap()
					nodes[#nodes + 1] = ui.Lines({
						ui.Line({ ui.Span("[queued " .. lane.name .. "]"):hl("MareDim") }),
						U.UserMessage:render(txt),
					})
				end
			end
		end
	end

	-- Pending steers awaiting reconciliation against child queue / messages
	for _, p in ipairs(snap and snap.pending_steers or {}) do
		local dup = type(p) == "table"
			and (
				(type(p.input_id) == "string" and p.input_id ~= "" and seen_input_ids[p.input_id])
				or (type(p.client_id) == "string" and p.client_id ~= "" and seen_client_ids[p.client_id])
			)
		if not dup and type(p) == "table" and type(p.text) == "string" and p.text ~= "" then
			push_gap()
			nodes[#nodes + 1] = ui.Lines({
				ui.Line({ ui.Span("[sending…]"):hl("MareAccent") }),
				U.UserMessage:render(p.text),
			})
		end
	end

	if #nodes == 0 then
		nodes[1] = ui.Line({ ui.Span((snap and snap.empty_label) or "(starting…)"):hl("MareDim") })
	end
	return ui.Lines(nodes)
end

return M
