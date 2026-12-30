-- ui.replay: redraws the transcript after resume / tree navigation (`session/loaded`, through
-- ui.earlier): the last `limit` messages of the current branch, with their tool blocks,
-- ui/card records and custom entries in place; part of the `ui` plugin, constructed by
-- ui.transcript, which passes its view state `S`.
local T = mare.i18n.bind("ui")

return function(deps)
	local ctx, U, cur, S = deps.ctx, deps.U, deps.cur, deps.S
	local push_done, close_group, present_text = deps.push_done, deps.close_group, deps.present_text
	local classify, tn, denied, msg = deps.classify, deps.tool_nodes, deps.denied, deps.messages
	local group_node, bash_node, tool_node, should_bypass_group =
		tn.group_node, tn.bash_node, tn.tool_node, tn.should_bypass_group
	local is_denied_result, denied_node = denied.is_denied_result, denied.denied_node
	local user_text, push_user, push_interrupted = msg.user_text, msg.push_user, msg.push_interrupted
	local parse_shell, push_shell, push_notification = msg.parse_shell, msg.push_shell, msg.push_notification
	local render_assistant, append_citations = msg.render_assistant, msg.append_citations
	local render_custom_message, render_custom_entry = msg.render_custom_message, msg.render_custom_entry
	local replay_path = require("ui.replay_path")
	local projector = require("mare_lib.transcript_projector")

	-- replay history after resume / tree navigation: the last `limit` messages (ui.earlier
	-- picks the window); returns how many earlier messages stay hidden
	local function replay(ev, limit)
		S.presentation_views, S.turn_documents = {}, {}
		cur.last_reasoning = nil
		U.clear()
		S.group = nil -- its block went with the clear
		S.interrupted_shown = false
		local title = ev.name and T("Resumed: {name}", { name = ev.name })
			or (ev.navigated and T("Moved to branch") or T("Resumed session"))
		push_done("info", { node = ui.Line({ ui.Span("⎯ " .. title .. " ⎯"):hl("MareDim") }) })
		local pending = {}
		-- render only the most recent messages; start at a user message so
		-- tool results never lose their calls; /earlier draws older ones
		local all_msgs = ev.messages or {}
		local first = 1
		if #all_msgs > limit then
			first = #all_msgs - limit + 1
			while first > 1 and all_msgs[first].role ~= "user" do
				first = first - 1
			end
			push_done("info", {
				node = ui.Line({
					ui.Span(T("… {count} earlier messages (/earlier to show them)", { count = first - 1 }))
						:hl("MareDim"),
				}),
			})
		end
		-- collect durable ui/card records and align them with message/compaction entries
		local cards_after = {}
		local tail_cards = {}
		local anchor_ids = {}
		local session_service = ctx:get("session")
		-- every branch is in the entry list; only the current path is replayed
		local entries = session_service and session_service.entries and session_service:entries({ expand = false })
			or {}
		local path = replay_path(entries, session_service and session_service.leaf and session_service:leaf())
		if session_service and session_service.list_records then
			local cards = require("mare_lib").all_records(session_service, "ui/card", { loaded_only = true }) or {}
			if #cards > 0 then
				local start_idx = 1
				for i, e in ipairs(entries) do
					if e.type == "compaction" and path.on_path(e.entry_id) then
						start_idx = i
					end
				end
				local entry_anchor = {}
				local last_anchor
				for i = start_idx, #entries do
					local e = entries[i]
					if path.visible(e.entry_id) then
						if e.type == "message" or e.type == "compaction" or e.type == "branch_summary" then
							last_anchor = e.entry_id
							anchor_ids[#anchor_ids + 1] = e.entry_id
						end
						if e.entry_id and last_anchor then
							entry_anchor[e.entry_id] = last_anchor
						end
					end
				end
				local aligned = (#anchor_ids == #all_msgs)
				for _, card in ipairs(cards) do
					-- a card written on an abandoned branch is not redrawn
					if path.visible(card.after_entry_id) then
						local aid = aligned and card.after_entry_id and entry_anchor[card.after_entry_id] or nil
						if aid then
							cards_after[aid] = cards_after[aid] or {}
							cards_after[aid][#cards_after[aid] + 1] = card
						else
							tail_cards[#tail_cards + 1] = card
						end
					end
				end
			end
		end
		local function emit_cards(list)
			if not list then
				return
			end
			close_group()
			for _, card in ipairs(list) do
				local card_title = card.title or ""
				if type(card.ns) == "string" and card.ns ~= "" then
					card_title = mare.i18n.t(card.ns, card_title)
				end
				push_done(card.kind or "info", {
					title = card_title,
					markdown = card.markdown or "",
				})
			end
		end
		local custom_entries, ce_idx = {}, 1
		local subagent_records = {}
		do
			local min_ts = first > 1 and all_msgs[first] and all_msgs[first].timestamp or nil
			for _, e in ipairs(entries) do
				if
					e.type == "custom"
					and e.kind == "subagent"
					and type(e.data) == "table"
					and type(e.data.subagent_id) == "string"
				then
					subagent_records[e.data.subagent_id] = true
				end
				if e.type == "custom" and U.get_entry_renderer(e.kind) and path.visible(e.at_entry_id) then
					if not min_ts or not e.created_at_ms or e.created_at_ms >= min_ts then
						custom_entries[#custom_entries + 1] = e
					end
				end
			end
		end
		local tools_svc = ctx:get("tools")
		local function flush_custom_until(ts)
			while ce_idx <= #custom_entries do
				local ce = custom_entries[ce_idx]
				if ts and ce.created_at_ms and ce.created_at_ms > ts then
					break
				end
				render_custom_entry(ce)
				ce_idx = ce_idx + 1
			end
		end
		for idx, m in ipairs(all_msgs) do
			if idx < first then
				goto continue
			end
			flush_custom_until(m.timestamp)
			if m.role == "user" then
				if m.compaction then
					local summary_md = U.transform_markdown(m.summary or user_text(m), {
						message_type = "summary",
						is_streaming = false,
						available_width = U.width(),
						created_at_ms = m.timestamp,
					})
					push_done("info", {
						node = ui.Line({
							ui.Span("◆ "):hl("MareMark"),
							ui.Span(T("Conversation compacted")):hl("MareDim"),
						}),
						expanded = ui.Markdown(summary_md),
					})
				elseif m.notification or m.turn_aborted or m.context_disclosure then
					push_notification(m)
				else
					local cmd, code, body = parse_shell(user_text(m))
					if cmd then
						push_shell(cmd, code, body)
					else
						push_user(user_text(m), m, true)
					end
				end
			elseif m.role == "custom" then
				render_custom_message(m)
			elseif m.role == "assistant" then
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" and b.text ~= "" then
						local md = U.transform_markdown(append_citations(b.text, b.citations), {
							message_type = "assistant",
							is_streaming = false,
							available_width = U.width(),
							created_at_ms = m.timestamp,
						})
						local node = render_assistant(md)
						close_group()
						local id = U.push("assistant", node and { node = node } or { markdown = md })
						present_text(id, md, node, true)
						U.finish(id)
					elseif b.type == "tool_call" and not b.hosted then
						pending[b.id] = b
					end
				end
				if m.stop_reason == "aborted" then
					push_interrupted()
				end
			elseif m.role == "tool_result" then
				local call = pending[m.tool_call_id] or { name = m.tool_name, arguments = {} }
				local res = { content = m.content, is_error = m.is_error, details = m.details }
				local policy = projector.tool_transcript_policy(tools_svc, call)
				if
					not (
						policy
						and projector.should_suppress_result(policy, call, res, {
							ctx = ctx,
							mode = "replay",
							subagent_records = subagent_records,
						})
					)
				then
					if is_denied_result(res) then
						push_done(
							"tool",
							{ node = denied_node(call, res, false), expanded = denied_node(call, res, true) }
						)
					else
						-- the same blocks the live view drew: exploration groups, "Ran cmd", tool cards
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
										and require("mare_lib.local_spill").is_local_spill_path(
											call.arguments.path,
											sid
										)
									then
										label = "local:" .. label
									else
										label = b.env_id .. ":" .. label
									end
								end
							end
							if not S.group then
								S.group = { id = U.push("tool", {}), items = {} }
							end
							table.insert(S.group.items, { call = call, kind = kind, label = label, res = res })
							U.update(
								S.group.id,
								{ node = group_node(S.group, false), expanded = group_node(S.group, true) }
							)
						elseif call.name == "bash" then
							push_done(
								"tool",
								{ node = bash_node(call, res, false), expanded = bash_node(call, res, true) }
							)
						else
							push_done(
								"tool",
								{ node = tool_node(call, res, false), expanded = tool_node(call, res, true) }
							)
						end
					end
				end
			end
			if anchor_ids[idx] then
				emit_cards(cards_after[anchor_ids[idx]])
			end
			::continue::
		end
		flush_custom_until(nil)
		close_group()
		emit_cards(tail_cards)
		return first - 1
	end
	return replay
end
