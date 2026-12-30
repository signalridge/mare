-- ui.transcript: agent events -> transcript blocks (streaming, tools, turn end);
-- part of the `ui` plugin (plugins/ui.lua), loaded at the start of its apply.
local T = mare.i18n.bind("ui")

return function(D)
	local ctx, cfg, U = D.ctx, D.cfg, D.U
	local classify = D.classify.classify
	local W = require("ui.working")
	local projector = require("mare_lib.transcript_projector")
	local group_node, bash_node, tool_node, unwrap_call_tool, should_bypass_group =
		D.tool_nodes.group_node,
		D.tool_nodes.bash_node,
		D.tool_nodes.tool_node,
		D.tool_nodes.unwrap_call_tool,
		D.tool_nodes.should_bypass_group

	local handlers = {}
	local function on(ev_name, fn)
		if D.lazy_dispatch then
			local list = handlers[ev_name]
			if not list then
				list = {}
				handlers[ev_name] = list
			end
			list[#list + 1] = fn
		else
			ctx:on(ev_name, fn)
		end
	end
	local function dispatch(ev_name, ev)
		local list = handlers[ev_name]
		if not list then
			return
		end
		for i = 1, #list do
			list[i](ev)
		end
	end

	---------------------------------------------------------------------------
	-- transcript rendering
	---------------------------------------------------------------------------
	local cur = {
		text = nil,
		reasoning = nil,
		reasoning_start = 0,
		step_started = 0,
		step_had_output = false,
		last_reasoning = nil,
		tools = {},
		out_chars = 0,
		last_working = 0,
		last_working_label = nil,
		base_working = nil,
	}

	local tool_output = require("ui.tool_output")({ cfg = cfg, U = U, bash_node = bash_node, tool_node = tool_node })
	local cancel_tool_flush, flush_tool_output = tool_output.cancel_tool_flush, tool_output.flush_tool_output
	local denied = require("ui.tool_denied")({ ctx = ctx, U = U, unwrap_call_tool = unwrap_call_tool })
	local is_denied_result, denied_node = denied.is_denied_result, denied.denied_node
	local presentation_service = D.service.service
	-- S: transcript view state, shared with ui.message_blocks and ui.replay
	local S = {
		presentation_views = {},
		turn_documents = {},
		group = nil, -- { id, items = { {call, res, kind, label} } }
		-- "⎿ Interrupted" already shown for the turn the next `<turn_aborted>` marker ends
		interrupted_shown = false,
	}
	local attempt_blocks, attempt_presentations = {}, {}
	local function present_text(id, source, base_node, replay)
		local key = tostring(id)
		local view = S.presentation_views[key]
		if not view then
			local ok, marker = pcall(U.AssistantMessage.marker, U.AssistantMessage)
			if not ok or type(marker) ~= "string" or utf8.len(marker) == nil then
				marker = "● "
			end
			view = {
				projected = base_node ~= nil or marker ~= "● ",
				marker = marker,
				rest = string.rep(" ", mare.text.width(marker)),
			}
			S.presentation_views[key] = view
			if not replay then
				S.turn_documents[key] = true
				attempt_presentations[key] = true
			end
		end
		if base_node then
			local ok, accepted = pcall(U.validate_node, base_node)
			local copied = pcall(U.snapshot_node, base_node)
			if not ok or not accepted or not copied then
				base_node = nil
			end
		end
		local function source_node(text)
			return base_node or U.Indent({ U.Span(view.marker):hl("MareAssistantMarker") }, U.Markdown(text), view.rest)
		end
		local function update(node, _, snapshot)
			if view.projected or snapshot.enhanced then
				U.update(id, { node = node, expanded = snapshot.expanded_node or source_node(snapshot.source) })
				view.projected = true
			end
		end
		local ok, snapshot = pcall(D.native_markdown_document, ctx, key, source, {
			replay = replay == true,
			base_node = source_node(source),
			on_update = update,
		})
		if not ok then
			if not view.warned then
				ctx.logger:warn("Markdown presentation unavailable: " .. tostring(snapshot))
				view.warned = true
			end
			if view.projected then
				U.update(id, { node = source_node(source), expanded = source_node(source) })
			end
			return
		end
		if base_node then
			view.projected = true
		end
		update(snapshot.node, snapshot.revision, snapshot)
	end

	local function close_group()
		if S.group then
			U.finish(S.group.id)
			S.group = nil
		end
	end

	local function push_done(kind, t)
		close_group()
		U.finish(U.push(kind, t))
	end

	local status = require("ui.working_status")({ ctx = ctx, U = U, cur = cur, on = on })
	local working, refresh_working = status.working, status.refresh_working
	local trim_non_empty, resolve_subagent_name = status.trim_non_empty, status.resolve_subagent_name

	local clean_error = require("mare_lib").clean_error
	local messages = require("ui.message_blocks")({
		ctx = ctx,
		cfg = cfg,
		U = U,
		S = S,
		push_done = push_done,
		clean_error = clean_error,
		trim_non_empty = trim_non_empty,
		resolve_subagent_name = resolve_subagent_name,
	})
	local user_text, push_user, push_interrupted = messages.user_text, messages.push_user, messages.push_interrupted
	local parse_shell, push_notification = messages.parse_shell, messages.push_notification
	local render_assistant, append_citations = messages.render_assistant, messages.append_citations
	local render_custom_message, render_custom_entry = messages.render_custom_message, messages.render_custom_entry

	local function render_reasoning_block(id, raw_text, secs)
		local text = U.transform_markdown(raw_text, {
			message_type = "assistant-reasoning",
			is_streaming = false,
			available_width = U.width(),
			message_id = tostring(id),
		})
		if not string.match(text, "%S") then
			return false
		end
		U.update(id, {
			node = U.Reasoning:render(text, secs),
			expanded = U.Reasoning:expanded(text, secs),
		})
		return true
	end

	local function finish_reasoning()
		if not cur.reasoning then
			return
		end
		local r = cur.reasoning
		cur.reasoning = nil
		local secs = (mare.task.clock() - cur.reasoning_start) / 1000
		if secs < 0.05 and not cur.step_had_output and cur.step_started > 0 then
			secs = math.max(secs, (mare.task.clock() - cur.step_started) / 1000)
		end
		if not render_reasoning_block(r.id, r.buffer:snapshot(), secs) then
			pcall(U.remove, r.id)
			return
		end
		U.finish(r.id)
		cur.last_reasoning = {
			id = r.id,
			buffer = r.buffer,
			secs = secs,
			item_id = r.item_id,
		}
	end

	local function finish_text()
		if not cur.text then
			return
		end
		local raw = cur.text.citations_text or cur.text.buffer:snapshot()
		local text = U.transform_markdown(raw, {
			message_type = "assistant",
			is_streaming = false,
			available_width = U.width(),
			message_id = tostring(cur.text.id),
		})
		local node = render_assistant(text)
		if node then
			U.update(cur.text.id, { node = node })
		elseif text ~= raw or cur.text.dirty then
			U.update(cur.text.id, { markdown = text })
		end
		present_text(cur.text.id, text, node, false)
		U.finish(cur.text.id)
		cur.text = nil
	end

	on("turn/started", function(ev)
		S.turn_documents = {}
		attempt_blocks, attempt_presentations = {}, {}
		S.interrupted_shown = false
		cur.last_reasoning = nil
		-- the user's prompt, given back to the input box if it isn't sent
		cur.prompt = type(ev) == "table" and not ev.source and ev.text or nil
		cur.prompt_images = cur.prompt and ev.images or nil
		cur.prompt_image_markers = cur.prompt and ev.image_markers or nil
		cur.out_chars = 0
		cur.started = mare.task.clock()
		cur.step_started = cur.started
		cur.step_had_output = false
		cur.last_working_label = nil
		working(function()
			return W.verb("reasoning", T("Thinking"))
		end)
	end)

	on("step/started", function()
		attempt_blocks, attempt_presentations = {}, {}
		cur.last_reasoning = nil
		cur.step_started = mare.task.clock()
		cur.step_had_output = false
	end)

	on("session/recorded", function(ev)
		if type(ev) == "table" and type(ev.entry) == "table" then
			render_custom_entry(ev.entry)
		end
	end)

	on("item/completed", function(ev)
		local item = type(ev) == "table" and ev.item
		if not item then
			return
		end
		if item.type == "tool_call" then
			local cid = item.tool_call_id
			local t = cid and cur.tools[cid]
			local msg = item.message
			local res = msg and { content = msg.content, is_error = msg.is_error, details = msg.details } or nil
			local denied = item.result_status == "denied" or is_denied_result(res)
			if not t then
				local tools_svc = ctx:get("tools")
				local policy = projector.tool_transcript_policy(tools_svc, item)
				local suppressed = policy
					and projector.should_suppress_result(policy, item, res, { ctx = ctx, mode = "live" })
				if not suppressed then
					if denied then
						close_group()
						push_done(
							"tool",
							{ node = denied_node(item, res, false), expanded = denied_node(item, res, true) }
						)
						working(function()
							return W.verb("reasoning", T("Thinking"))
						end)
					elseif res then
						close_group()
						local inner = unwrap_call_tool(item)
						local node_fn = (inner and inner.name == "bash") and bash_node or tool_node
						push_done("tool", { node = node_fn(item, res, false), expanded = node_fn(item, res, true) })
						working(function()
							return W.verb("reasoning", T("Thinking"))
						end)
					end
				end
				return
			end
			cancel_tool_flush(t)
			cur.tools[cid] = nil
			local call = t.call or item
			if denied then
				if t.item then
					-- Refused exploration call must not stay or merge in the group block.
					if S.group and S.group.id == t.id and S.group.items then
						for gi, gitem in ipairs(S.group.items) do
							if gitem == t.item then
								table.remove(S.group.items, gi)
								break
							end
						end
						if #S.group.items == 0 then
							U.remove(S.group.id)
							S.group = nil
						else
							U.update(
								S.group.id,
								{ node = group_node(S.group, false), expanded = group_node(S.group, true) }
							)
						end
					end
					close_group()
					push_done("tool", { node = denied_node(call, res, false), expanded = denied_node(call, res, true) })
				elseif t.id then
					U.update(t.id, { node = denied_node(call, res, false), expanded = denied_node(call, res, true) })
					U.finish(t.id)
				else
					close_group()
					push_done("tool", { node = denied_node(call, res, false), expanded = denied_node(call, res, true) })
				end
				working(function()
					return W.verb("reasoning", T("Thinking"))
				end)
				return
			end
			if t.deferred then
				local suppress = projector.should_suppress_result(t.policy, call, res, { ctx = ctx, mode = "live" })
				if not suppress then
					close_group()
					local inner = unwrap_call_tool(call)
					local node_fn = (inner and inner.name == "bash") and bash_node or tool_node
					push_done("tool", { node = node_fn(call, res, false), expanded = node_fn(call, res, true) })
				end
				working(function()
					return W.verb("reasoning", T("Thinking"))
				end)
				return
			end
			if t.item then
				t.item.res = res
				if S.group and S.group.id == t.id then
					U.update(S.group.id, { node = group_node(S.group, false), expanded = group_node(S.group, true) })
				end
			elseif call.name == "bash" then
				U.update(t.id, { node = bash_node(call, res, false), expanded = bash_node(call, res, true) })
				U.finish(t.id)
			else
				U.update(t.id, { node = tool_node(call, res, false), expanded = tool_node(call, res, true) })
				U.finish(t.id)
			end
			working(function()
				return W.verb("reasoning", T("Thinking"))
			end)
			return
		end
		local m = item.message
		if not m then
			return
		end
		if m.role == "user" and (m.shell or parse_shell(user_text(m))) then
			-- `!cmd` output (appended, or steered into a running turn): shell-mode showed it
		elseif m.role == "user" and (m.notification or m.turn_aborted or m.context_disclosure) then
			push_notification(m)
		elseif m.role == "user" then
			push_user(user_text(m), m)
		elseif m.role == "custom" then
			render_custom_message(m)
		elseif m.role == "assistant" then
			local citations = {}
			for _, b in ipairs(m.content or {}) do
				if b.type == "text" and type(b.citations) == "table" then
					for _, c in ipairs(b.citations) do
						citations[#citations + 1] = c
					end
				end
			end
			if cur.text and #citations > 0 then
				local raw = cur.text.buffer:snapshot()
				local updated = append_citations(raw, citations)
				if updated ~= raw then
					cur.text.citations_text = updated
					cur.text.dirty = true
				end
			end
			finish_reasoning()
			cur.last_reasoning = nil
			finish_text()
			if m.stop_reason == "error" then
				cur.error_shown = true
				push_done("error", { node = U.Notice:render(clean_error(m.error or "error"), "error") })
			elseif m.stop_reason == "aborted" then
				push_interrupted()
			end
		end
	end)

	-- item/delta arrives in coalesced chunks (the agent coalesces deltas), not per token
	on("item/delta", function(ev)
		if type(ev) ~= "table" then
			return
		end
		if ev.kind == "tool_output" then
			local cid = ev.tool_call_id or ev.item_id
			local t = cid and cur.tools[cid]
			if not t or t.done or t.deferred then
				return
			end
			if ev.partial and ev.partial.output then
				if t.item then
					return -- exploration calls show no live output
				end
				t.pending_partial = ev.partial.output
			elseif type(ev.delta) == "string" and ev.delta ~= "" then
				if t.item then
					return -- exploration calls show no live output
				end
				if not t.output_buf then
					t.output_buf = mare.stream.buffer()
				end
				t.output_buf:append(ev.delta)
				t.pending_partial = nil
			else
				return
			end
			local now = mare.task.clock()
			local interval = cfg.tool_update_interval_ms or 100
			local elapsed = now - t.last
			if elapsed >= interval then
				t.pending_flush = false
				flush_tool_output(t)
				return
			end
			-- Leading + trailing edge throttle: a burst followed by silence still displays the
			-- final lines once the remaining throttle window elapses.
			t.pending_flush = true
			if not t.flush_scheduled then
				t.flush_scheduled = true
				local gen = (t.flush_gen or 0) + 1
				t.flush_gen = gen
				local wait = math.max(1, interval - elapsed)
				ctx:spawn(function()
					mare.task.sleep(wait)
					t.flush_scheduled = false
					if t.flush_gen == gen and t.pending_flush and not t.done then
						t.pending_flush = false
						flush_tool_output(t)
					end
				end)
			end
			return
		end
		local inner_ev = ev.kind == "event" and ev.event or nil
		local ev_type = inner_ev and inner_ev.type
		if ev.kind == "text" then
			local delta = type(ev.delta) == "string" and ev.delta or ""
			if delta ~= "" then
				finish_reasoning()
				cur.step_had_output = true
				if not cur.text then
					close_group()
					local bid = U.push("assistant", { markdown = "" })
					attempt_blocks[#attempt_blocks + 1] = bid
					cur.text = { id = bid, buffer = mare.stream.buffer() }
				end
				cur.text.buffer:append(delta)
				if U.has_markdown_transforms("assistant") then
					local md = U.transform_markdown(cur.text.buffer:snapshot(), {
						message_type = "assistant",
						is_streaming = true,
						available_width = U.width(),
						message_id = tostring(cur.text.id),
					})
					U.update(cur.text.id, {
						markdown = md,
					})
					present_text(cur.text.id, md, nil, false)
				else
					U.append(cur.text.id, delta)
					local window = (cur.text.fence_tail or "") .. delta
					if
						not cur.text.has_fence_marker
						and (window:find("```", 1, true) or window:find("~~~", 1, true))
					then
						cur.text.has_fence_marker = true
					end
					cur.text.fence_tail = window:sub(-3)
					local view = S.presentation_views[tostring(cur.text.id)]
					if
						(cur.text.has_fence_marker and D.has_markdown_presenters and D.has_markdown_presenters())
						or (view and view.projected)
					then
						present_text(cur.text.id, cur.text.buffer:snapshot(), nil, false)
					end
				end
				cur.out_chars = cur.out_chars + #delta
			end
		elseif ev.kind == "reasoning" then
			local delta = type(ev.delta) == "string" and ev.delta or ""
			if delta ~= "" then
				if not cur.reasoning and cur.last_reasoning and cur.last_reasoning.item_id == ev.item_id then
					local lr = cur.last_reasoning
					lr.buffer:append(delta)
					if string.match(delta, "%S") then
						if not render_reasoning_block(lr.id, lr.buffer:snapshot(), lr.secs) then
							pcall(U.remove, lr.id)
							cur.last_reasoning = nil
						end
					end
					cur.out_chars = cur.out_chars + #delta
				elseif cur.reasoning or (not cur.step_had_output and string.match(delta, "%S")) then
					if not cur.reasoning then
						close_group()
						cur.reasoning_start = mare.task.clock()
						local bid = U.push("reasoning", { markdown = "" })
						attempt_blocks[#attempt_blocks + 1] = bid
						cur.reasoning = { id = bid, buffer = mare.stream.buffer(), item_id = ev.item_id }
					end
					cur.reasoning.buffer:append(delta)
					if U.has_markdown_transforms("assistant-reasoning") then
						U.update(cur.reasoning.id, {
							markdown = U.transform_markdown(cur.reasoning.buffer:snapshot(), {
								message_type = "assistant-reasoning",
								is_streaming = true,
								available_width = U.width(),
								message_id = tostring(cur.reasoning.id),
							}),
						})
					else
						U.append(cur.reasoning.id, delta)
					end
					cur.out_chars = cur.out_chars + #delta
				end
			end
		elseif ev.kind == "tool_arguments" then
			cur.out_chars = cur.out_chars + #(ev.delta or "")
		elseif ev_type == "tool_call_start" then
			finish_reasoning()
			cur.step_had_output = true
			finish_text()
		elseif ev_type == "hosted_tool_start" or ev_type == "hosted_tool_update" then
			working(function()
				return W.verb("exploring", T("Searching"))
			end)
		end
		local now = mare.task.clock()
		local is_reasoning = cur.reasoning ~= nil
		local label_key = is_reasoning and "reasoning" or "responding"
		if label_key ~= cur.last_working_label or now - cur.last_working > W.text_throttle_ms() then
			cur.last_working = now
			cur.last_working_label = label_key
			working(function()
				return is_reasoning and W.verb("reasoning", T("Thinking")) or W.verb("responding", T("Responding"))
			end)
		end
	end)

	on("ui/presenter-changed", function(ev)
		if ev and ev.action == "registered" and cur.text then
			local source = cur.text.buffer:snapshot()
			if U.has_markdown_transforms("assistant") then
				source = U.transform_markdown(source, {
					message_type = "assistant",
					is_streaming = true,
					available_width = U.width(),
					message_id = tostring(cur.text.id),
				})
			end
			present_text(cur.text.id, source, nil, false)
		end
	end)

	on("pipeline/tool-dispatching", function(ev)
		local call = ev.call
		local tools_svc = ctx:get("tools")
		local policy = projector.tool_transcript_policy(tools_svc, call)
		if policy and policy.defer_until_result then
			cur.tools[call.id] = { call = call, deferred = true, policy = policy, last = 0 }
		else
			local kind, label = classify(call)
			if kind ~= "Unknown" and not should_bypass_group(call) then
				if (kind == "Read" or kind == "ListFiles") and type(label) == "string" and label ~= "" then
					local envs = ctx and ctx:get("environments") or nil
					local b = envs and envs.child_binding and envs:child_binding() or nil
					if b and b.env_id and b.env_id ~= "local" then
						local sess = ctx and ctx:get("session") or nil
						local sid = sess and sess.info and sess:info().session_id or nil
						if
							kind == "Read"
							and type(call.arguments) == "table"
							and require("mare_lib.local_spill").is_local_spill_path(call.arguments.path, sid)
						then
							label = "local:" .. label
						else
							label = b.env_id .. ":" .. label
						end
					end
				end
				-- joins (or starts) the exploration group; no separate block
				local item = { call = call, kind = kind, label = label }
				if not S.group then
					S.group = { id = U.push("tool", {}), items = {} }
				end
				table.insert(S.group.items, item)
				U.update(S.group.id, { node = group_node(S.group, false) })
				cur.tools[call.id] = { id = S.group.id, call = call, last = 0, item = item }
				working(function()
					return W.verb("exploring", T("Exploring"))
				end)
				return
			end
			close_group()
			local node = call.name == "bash" and bash_node(call, nil, false) or tool_node(call, nil, false)
			local id = U.push("tool", { node = node })
			cur.tools[call.id] = { id = id, call = call, last = 0 }
		end
		-- the tool's verb in the present tense when it has one
		-- shell commands carry `background`: the core offers the background key under them,
		-- whatever `verbs.shell` words the label
		local display_call = unwrap_call_tool(call)
		local display_name = display_call and display_call.name or call.name
		local display_args = display_call and display_call.arguments or call.arguments
		local shell = display_name == "bash" or display_name == "powershell"
		working(function()
			local default_label
			if display_name == "subagent_wait" then
				local target = resolve_subagent_name(display_args and display_args.id)
				default_label = target and T("{name} · Running", { name = target }) or T("Waiting for subagent")
			elseif display_name == "subagent" then
				local target = trim_non_empty(display_args and display_args.name)
					or trim_non_empty(display_args and display_args.description)
				default_label = target and T("{name} · Running", { name = target }) or T("Running subagent")
			else
				default_label = U.ToolCall:verb(display_name, "running") or T("Running {name}", { name = display_name })
			end
			return W.verb(shell and "shell" or "tool", default_label)
		end, shell and call.target == nil)
	end)

	on("turn/completed", function(res)
		finish_reasoning()
		cur.last_reasoning = nil
		finish_text()
		if res and (res.error or res.status == "cancelled" or res.termination_reason == "interrupted") then
			for id in pairs(S.turn_documents) do
				presentation_service.cancel_markdown(presentation_service, ctx, id)
			end
		end
		close_group()
		cur.base_working = nil
		refresh_working()
		for _, t in pairs(cur.tools) do
			cancel_tool_flush(t)
			if t.id then
				U.finish(t.id)
			end
		end
		cur.tools = {}
		local interrupted = res and (res.status == "cancelled" or res.termination_reason == "interrupted")
		local failed = res and res.error and not interrupted
		if failed then
			if not cur.error_shown then
				local text = clean_error(require("mare_lib").error_message(res.error))
				push_done(
					"error",
					{ node = U.Notice:render(res.not_sent and T("not sent: {text}", { text = text }) or text, "error") }
				)
			end
		end
		cur.error_shown = false
		-- a dim closing line per turn: "worked 4s · 1.2k tokens · 02:46", or "interrupted after 4s"
		-- nothing was sent: no "stopped after 0s" line under the "not sent" notice
		if res and res.not_sent then
			cur.started = nil
			-- "not sent: <reason>" above, the prompt back in the input box, in front of
			-- anything typed since
			if cur.prompt and (cur.prompt ~= "" or (cur.prompt_images and #cur.prompt_images > 0)) then
				U.set_editor(
					cur.prompt,
					{ prepend = true, images = cur.prompt_images, image_markers = cur.prompt_image_markers }
				)
			end
		end
		cur.prompt = nil
		cur.prompt_images = nil
		cur.prompt_image_markers = nil
		if cur.started then
			local secs = (mare.task.clock() - cur.started) / 1000
			cur.started = nil
			local node = U.TurnEnd:render({
				secs = secs,
				interrupted = interrupted,
				failed = failed,
				output_tokens = res and res.usage and res.usage.output or 0,
				clock = os.date("%H:%M"),
			})
			if node then
				push_done("info", { node = node })
			end
		end
	end)

	local format_retry_labels = require("ui.retry_label").format_retry_labels

	on("step/completed", function(ev)
		if not (type(ev) == "table" and ev.will_retry) then
			return
		end
		if ev.reset then
			-- the partial answer is discarded and the request re-sent: drop what was streamed
			for key in pairs(attempt_presentations) do
				pcall(presentation_service.delete_markdown, presentation_service, ctx, key)
				S.presentation_views[key] = nil
				S.turn_documents[key] = nil
			end
			for i = #attempt_blocks, 1, -1 do
				pcall(U.remove, attempt_blocks[i])
			end
			attempt_blocks, attempt_presentations = {}, {}
			if cur.text then
				local key = tostring(cur.text.id)
				pcall(presentation_service.delete_markdown, presentation_service, ctx, key)
				S.presentation_views[key] = nil
				S.turn_documents[key] = nil
				pcall(U.remove, cur.text.id)
				cur.text = nil
			end
			if cur.reasoning then
				pcall(U.remove, cur.reasoning.id)
				cur.reasoning = nil
			end
			if cur.last_reasoning then
				pcall(U.remove, cur.last_reasoning.id)
				cur.last_reasoning = nil
			end
		end
		local log_label, display_label = format_retry_labels(ev)
		local err_msg = (type(ev.error) == "table" and ev.error.message) or ev.error or ""
		if err_msg ~= "" then
			mare.log("warn", ("%s: %s"):format(log_label, tostring(err_msg)))
		else
			mare.log("warn", log_label)
		end
		cur.last_working_label = log_label
		working(display_label)
	end)
	on("host/notice", function(ev)
		U.notify(ev.text or tostring(ev), ev.level or "warning")
	end)
	-- a failing handler: under the turn's prompt during a turn, a notice outside one
	-- (plugins/lua/ui/handler_errors.lua); the traceback is in /plugins, doctor and the log
	local handler_errors
	local function errors()
		handler_errors = handler_errors
			or require("ui.handler_errors")({ U = U, push_done = push_done, clean_error = clean_error })
		return handler_errors
	end
	on("kernel/error", function(ev)
		errors().on_error(ev)
	end)
	-- a plugin stuck loading, unloading or waiting (announced once per stall); one notice per plugin
	on("kernel/stalled", function(ev)
		ui.notify(ev.summary, "warning", { id = "plugin-stalled:" .. ev.plugin })
	end)
	on("turn/started", function()
		errors().turn_start()
	end)
	on("turn/completed", function()
		errors().turn_end()
	end)

	-- replay history after resume / tree navigation (ui.replay); returns how many earlier
	-- messages stay hidden
	local replay = require("ui.replay")({
		ctx = ctx,
		U = U,
		cur = cur,
		S = S,
		push_done = push_done,
		close_group = close_group,
		present_text = present_text,
		classify = classify,
		tool_nodes = {
			group_node = group_node,
			bash_node = bash_node,
			tool_node = tool_node,
			should_bypass_group = should_bypass_group,
		},
		denied = denied,
		messages = messages,
	})
	local earlier = require("ui.earlier")(ctx, replay, 30)
	on("session/loaded", earlier.loaded)

	on("session/new", function()
		earlier.reset()
		S.presentation_views, S.turn_documents = {}, {}
		cur.last_reasoning = nil
		U.clear()
		S.group = nil -- its block went with the clear
		S.interrupted_shown = false
		local banner = D.new_session_banner and D.new_session_banner()
		push_done("info", {
			node = banner or ui.Line({ ui.Span(T("⎯ New session ⎯")):hl("MareDim") }),
		})
	end)

	return { push_done = push_done, dispatch = dispatch, earlier = earlier.run }
end
