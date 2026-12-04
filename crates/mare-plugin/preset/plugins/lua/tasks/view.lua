-- tasks.view: live and finished subagent/workflow child session view in `ui.transcript`,
-- with per-view composer, steering receipt & single-echo reconciliation, child approval footer,
-- cancel confirmation, and sibling navigation.
return function(ctx, store, svc)
	local M = {}

	local focus_seq = 0
	local session_gen = 0
	local active_view = nil -- { seq, task_id, subagent_id, view_id, reader, live, messages, active_items, queue, pending_steers, from_agents, on_back, step_list }
	local pending_steers_by_view = {} -- view_id -> { { client_id?, input_id?, revision, text, created_at_ms } }
	local submitted_revisions_by_view = {} -- view_id -> last accepted/inflight draft revision (retained until failure or editor clears/edits)
	local seen_lagged = {}
	local close_reader, draw_view
	local open_confirm = nil -- { task_id, token, handle? }

	local function close_open_confirm(task_id)
		local cur_confirm = open_confirm
		if not cur_confirm then
			return
		end
		if task_id ~= nil and cur_confirm.task_id ~= task_id then
			return
		end
		if task_id ~= nil then
			local t = store.internal_get(task_id)
			if t and not store.is_terminal(t.status) and store.can_cancel(t) then
				return
			end
		end
		open_confirm = nil
		if cur_confirm.token and type(cur_confirm.token.cancel) == "function" then
			pcall(cur_confirm.token.cancel, cur_confirm.token)
		end
		if cur_confirm.handle and type(cur_confirm.handle.close) == "function" then
			pcall(cur_confirm.handle.close, cur_confirm.handle)
		end
	end

	local parent_working_label = nil
	local function parent_has_pending_turn()
		return parent_working_label ~= nil
	end
	ctx:on("turn/started", function()
		parent_working_label = "Working"
	end)
	ctx:on("item/started", function(ev)
		local item = type(ev) == "table" and ev.item
		if item and item.type == "tool_call" and parent_working_label ~= nil then
			parent_working_label = "Running " .. tostring(item.name or "tool")
		end
	end)
	ctx:on("item/delta", function()
		if parent_working_label ~= nil then
			parent_working_label = "Responding"
		end
	end)
	ctx:on("turn/completed", function()
		parent_working_label = nil
	end)

	local function get_projector()
		return require("mare_lib.transcript_projector")
	end

	local function trim_non_empty(v)
		if type(v) ~= "string" then
			return nil
		end
		local s = v:match("^%s*(.-)%s*$")
		return s ~= "" and s or nil
	end

	local function fmt_duration(ms)
		local s = math.max(0, math.floor((ms or 0) / 1000))
		if s < 60 then
			return s .. "s"
		elseif s < 3600 then
			return ("%dm%02ds"):format(s // 60, s % 60)
		end
		return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
	end

	local function view_id_for(task)
		if task.subagent_id and task.subagent_id ~= "" then
			return "subagent:" .. task.subagent_id
		end
		return "task:" .. tostring(task.id)
	end

	---@return string
	local function readonly_reason_for(task)
		if task._cancelling then
			return "Cancelling subagent… (read-only until stopped)"
		end
		if task.kind == "workflow" and not task.subagent_id then
			return "Workflow overview (read-only — open a member subagent to steer)"
		end
		local st = tostring(task.status or "finished")
		return ("Read-only — subagent %s (send a prompt in parent chat to continue)"):format(st)
	end

	---@return {prompt?: string, placeholder?: string, submit_action?: string, readonly_reason?: string}
	local function build_composer(task)
		if
			task.kind == "subagent"
			and task.subagent_id
			and not store.is_terminal(task.status)
			and not task._cancelling
		then
			return {
				prompt = "› ",
				placeholder = ("Steer %s… (Enter send · Shift+Enter newline · Esc back)"):format(
					task.label or task.subagent_id
				),
				submit_action = "tasks.steer",
			}
		end
		return {
			readonly_reason = readonly_reason_for(task),
		}
	end

	local function build_header(task, v)
		local tc, tok = store.aggregate_metrics(task)
		local sym, hl
		if task.waiting then
			sym, hl = "!", "MareError"
		elseif task.status == "completed" then
			sym, hl = "✓", "MareSuccess"
		elseif task.status == "failed" or task.status == "cancelled" or task.status == "interrupted" then
			sym, hl = "✗", "MareError"
		else
			sym, hl = "●", "MareAccent"
		end
		local status_word = task._cancelling and "cancelling"
			or (task.waiting and (task.waiting_reason or "waiting for approval") or tostring(task.status))
		local spans = {
			ui.Span(" " .. sym .. " "):hl(hl),
			ui.Span(task.label or task.id):hl("MareTitle"),
		}
		if task.type then
			spans[#spans + 1] = ui.Span(" [" .. task.type .. "]"):hl("MareDim")
		end
		spans[#spans + 1] = ui.Span(" · " .. status_word):hl(task.waiting and "MareError" or hl)
		if tc > 0 then
			spans[#spans + 1] = ui.Span((" · %d %s"):format(tc, tc == 1 and "tool" or "tools")):hl("MareDim")
		end
		if tok > 0 then
			local tk = tok >= 1000 and ("%.1fk"):format(tok / 1000) or tostring(tok)
			spans[#spans + 1] = ui.Span((" · %s tok"):format(tk)):hl("MareDim")
		end
		---@type mare.Node[]
		local items = { ui.Line(spans) }
		if not store.is_terminal(task.status) and task.started_at_ms then
			local now_ms = (mare.task and mare.task.now and mare.task.now()) or (os.time() * 1000)
			items[#items + 1] = ui.Span(" · "):hl("MareDim")
			items[#items + 1] = ui.Elapsed(math.max(0, now_ms - task.started_at_ms), { style = "MareDim" })
		elseif task.ended_at_ms and task.started_at_ms then
			items[#items + 1] = ui.Span(" · "):hl("MareDim")
			items[#items + 1] = ui.Span(fmt_duration(task.ended_at_ms - task.started_at_ms)):hl("MareDim")
		end
		return ui.Row(items)
	end

	local function build_footer(task)
		local spans = {}
		local active_ap = store.active_approval()
		if active_ap and active_ap.subagent_id ~= task.subagent_id then
			spans[#spans + 1] = ui.Span("! Approval needed on " .. tostring(active_ap.label) .. " (Esc to return)")
				:hl("MareError")
		elseif parent_has_pending_turn() then
			spans[#spans + 1] = ui.Span("Parent: " .. tostring(parent_working_label)):hl("MareMuted")
		else
			spans[#spans + 1] = ui.Span("Parent: idle"):hl("MareDim")
		end
		if task.error and store.is_terminal(task.status) then
			spans[#spans + 1] = ui.Span(" · Error: " .. mare.text.trunc_width(task.error, 80)):hl("MareError")
		end
		return ui.Line(spans)
	end

	local function collect_input_ids(messages)
		local input_ids, client_ids = {}, {}
		for _, m in ipairs(messages or {}) do
			if type(m) == "table" then
				local iid = m.input_id
				if type(iid) == "string" and iid ~= "" then
					input_ids[iid] = true
				end
				if type(m.client_id) == "string" and m.client_id ~= "" then
					client_ids[m.client_id] = true
				end
			end
		end
		return input_ids, client_ids
	end

	local function reconcile_pending_steers(v)
		local pending = pending_steers_by_view[v.view_id]
		if not pending or #pending == 0 then
			return
		end
		local recorded_inputs, recorded_clients = collect_input_ids(v.messages)
		local queued_inputs, queued_clients = {}, {}
		for _, lane in ipairs({ v.queue and v.queue.steer, v.queue and v.queue.follow_up }) do
			for _, q in ipairs(lane or {}) do
				if type(q) == "table" then
					if type(q.input_id) == "string" and q.input_id ~= "" then
						queued_inputs[q.input_id] = true
					end
					if type(q.client_id) == "string" and q.client_id ~= "" then
						queued_clients[q.client_id] = true
					end
				end
			end
		end
		local keep = {}
		for _, p in ipairs(pending) do
			local matched_input = type(p.input_id) == "string"
				and p.input_id ~= ""
				and (recorded_inputs[p.input_id] or queued_inputs[p.input_id])
			local matched_client = type(p.client_id) == "string"
				and p.client_id ~= ""
				and (recorded_clients[p.client_id] or queued_clients[p.client_id])
			if not (matched_input or matched_client) then
				keep[#keep + 1] = p
			end
		end
		if #keep == 0 then
			pending_steers_by_view[v.view_id] = nil
		else
			pending_steers_by_view[v.view_id] = keep
		end
	end

	local function read_saved_child_file(subagent_id)
		local sess = svc.session
		if not (sess and sess.children) then
			return nil
		end
		local ok, files = pcall(sess.children, sess)
		if not ok or type(files) ~= "table" then
			return nil
		end
		for _, f in ipairs(files) do
			if type(f.name) == "string" and f.name:find(subagent_id, 1, true) and type(f.path) == "string" then
				local rok, entries = pcall(mare.store.read, f.path, { lenient = true })
				if rok and type(entries) == "table" then
					return entries
				end
			end
		end
		return nil
	end

	local function render_child_body(v, task)
		local projector = get_projector()
		local items = {}
		if task.kind == "workflow" and not task.subagent_id then
			if task.description then
				items[#items + 1] = ui.Line({ ui.Span(task.description):hl("MareMuted") })
				items[#items + 1] = ui.Gap(1)
			end
			for _, child in ipairs(store.internal_all()) do
				if child.parent_id == task.id then
					local sym = child.waiting and "!"
						or (
							child.status == "completed" and "✓"
							or (store.is_terminal(child.status) and "✗" or "●")
						)
					local hl = child.waiting and "MareError"
						or (
							child.status == "completed" and "MareSuccess"
							or (store.is_terminal(child.status) and "MareError" or "MareAccent")
						)
					local line = {
						ui.Span(sym .. " "):hl(hl),
						ui.Span(child.label or child.id):hl("MareTitle"),
						ui.Span("  " .. tostring(child.status)):hl("MareDim"),
					}
					if child.last_action then
						line[#line + 1] = ui.Span(" · " .. tostring(child.last_action)):hl("MareMuted")
					end
					items[#items + 1] = ui.Line(line)
				end
			end
			if #items == 0 then
				items[1] = ui.Line({ ui.Span("(no workflow members recorded yet)"):hl("MareDim") })
			end
			return ui.Lines(items)
		end

		if v.entries then
			if projector and projector.project_entries then
				return projector.project_entries(v.entries, { width = ui.width(), ctx = ctx })
			end
		end
		if projector and projector.project_snapshot then
			local pending = pending_steers_by_view[v.view_id] or {}
			v._proj_cache = v._proj_cache or {}
			return projector.project_snapshot({
				messages = v.messages or {},
				active_items = v.active_items or {},
				queue = v.queue or {},
				pending_steers = pending,
				empty_label = v.live and "(starting…)" or "(empty)",
				width = ui.width(),
				ctx = ctx,
				cache = v._proj_cache,
			})
		end
		return ui.Line({ ui.Span("(transcript renderer unavailable)"):hl("MareDim") })
	end

	draw_view = function(v, initial)
		if not active_view or active_view.seq ~= v.seq then
			return
		end
		if not initial and mare.ui.connected() then
			local cur_id = mare.ui.transcript_id and mare.ui.transcript_id() or nil
			if cur_id ~= v.view_id then
				close_reader(v)
				active_view = nil
				return
			end
		end
		local task = store.internal_get(v.task_id)
		if not task then
			return
		end
		reconcile_pending_steers(v)
		---@type {action: string|string[], label: string}[]
		local keys = v.from_agents
				and {
					{ action = "agents.back", label = "list" },
					{ action = { "agents.prev", "agents.next" }, label = "agent" },
					{ action = "view.close", label = "close" },
				}
			or {
				{ action = { "view.back", "tasks.parent" }, label = "parent" },
				{ action = { "agents.prev", "agents.next" }, label = "sibling" },
			}
		if store.can_cancel(task) then
			keys[#keys + 1] = { action = "tasks.cancel", label = "cancel" }
		end
		ui.transcript(task.label or task.id, render_child_body(v, task), {
			id = v.view_id,
			subagent_id = task.subagent_id,
			header = build_header(task, v),
			footer = build_footer(task),
			composer = build_composer(task),
			keys = keys,
		})
	end

	close_reader = function(v)
		if v and v.reader then
			pcall(v.reader.close, v.reader)
			v.reader = nil
		end
	end

	local function partial_output_text(partial)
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

	local function normalize_active_item(raw, envelope_id)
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

	local function apply_snapshot(v, snap)
		v.live = snap.live == true
		v.messages = type(snap.messages) == "table" and snap.messages or {}
		local active = {}
		for _, raw in ipairs(type(snap.active_items) == "table" and snap.active_items or {}) do
			local norm = normalize_active_item(raw, type(raw) == "table" and raw.item_id or nil)
			if norm then
				active[#active + 1] = norm
			end
		end
		v.active_items = active
		v.queue = type(snap.queue) == "table" and snap.queue or {}
		if not v.live and snap.has_session_file and v.subagent_id then
			local entries = read_saved_child_file(v.subagent_id)
			if entries then
				v.entries = entries
			end
		end
	end

	local function active_item_matches(existing, iid, tcid)
		if type(iid) == "string" and iid ~= "" and (existing.item_id == iid or existing.id == iid) then
			return true
		end
		if type(tcid) == "string" and tcid ~= "" and existing.tool_call_id == tcid then
			return true
		end
		return false
	end

	local function apply_live_event(v, ev)
		local kind = ev.kind
		local name = ev.name
		local p = ev.payload or {}
		if kind == "cursor_lagged" or kind == "cursor_dropped" then
			if not seen_lagged[v.seq] then
				seen_lagged[v.seq] = true
			end
			if v.subagent_id and mare.subagent and mare.subagent.open_transcript then
				close_reader(v)
				local ok, reader = pcall(mare.subagent.open_transcript, v.subagent_id)
				if ok and reader then
					v.reader = reader
					apply_snapshot(v, reader:snapshot())
					draw_view(v)
					return true
				end
			end
			return false
		elseif name == "queue/changed" then
			local steer, follow = {}, {}
			for _, it in ipairs(p.items or {}) do
				if it.lane == "steer" then
					steer[#steer + 1] = it
				elseif it.lane == "follow_up" then
					follow[#follow + 1] = it
				end
			end
			v.queue = { steer = steer, follow_up = follow }
			draw_view(v)
		elseif name == "item/started" and type(p.item) == "table" then
			local item = normalize_active_item(p.item, p.item_id)
			if item and item.type ~= "user_message" then
				local replaced = false
				for i, existing in ipairs(v.active_items) do
					if active_item_matches(existing, item.item_id, item.tool_call_id) then
						v.active_items[i] = item
						replaced = true
						break
					end
				end
				if not replaced then
					v.active_items[#v.active_items + 1] = item
				end
				draw_view(v)
			end
		elseif name == "item/delta" then
			local iid = p.item_id
			local tcid = p.tool_call_id
			local target = nil
			for _, existing in ipairs(v.active_items) do
				if active_item_matches(existing, iid, tcid) then
					target = existing
					break
				end
			end
			if
				not target
				and type(iid) == "string"
				and iid ~= ""
				and (p.kind == "text" or p.kind == "reasoning" or p.kind == nil)
			then
				target = { item_id = iid, type = "assistant_message", text = "", reasoning = "", output = "" }
				v.active_items[#v.active_items + 1] = target
			end
			if target then
				if p.kind == "text" or p.kind == nil then
					target.text = (target.text or "") .. tostring(p.delta or "")
				elseif p.kind == "reasoning" then
					target.reasoning = (target.reasoning or "") .. tostring(p.delta or "")
				elseif p.kind == "tool_output" then
					local out, is_cumulative = partial_output_text(p.partial)
					if is_cumulative and type(out) == "string" then
						target.output = out
					elseif type(out) == "string" then
						target.output = (target.output or "") .. out
					elseif type(p.delta) == "string" then
						target.output = (target.output or "") .. p.delta
					elseif type(p.partial) == "string" then
						target.output = p.partial
					end
				end
				draw_view(v)
			end
		elseif name == "item/completed" and type(p.item) == "table" then
			local item = p.item
			local iid = p.item_id or item.item_id
			local tcid = item.tool_call_id
			for i = #v.active_items, 1, -1 do
				if active_item_matches(v.active_items[i], iid, tcid) then
					table.remove(v.active_items, i)
				end
			end
			if type(item.message) == "table" then
				local msg_iid = item.message.input_id
				local msg_cid = item.message.client_id
				local dup = false
				for _, existing in ipairs(v.messages) do
					local ex_iid = existing.input_id
					local ex_cid = existing.client_id
					if
						(type(msg_iid) == "string" and msg_iid ~= "" and ex_iid == msg_iid)
						or (type(msg_cid) == "string" and msg_cid ~= "" and ex_cid == msg_cid)
					then
						dup = true
						break
					end
				end
				if not dup then
					v.messages[#v.messages + 1] = item.message
				end
			end
			draw_view(v)
		elseif name == "turn/completed" or name == "status/changed" then
			draw_view(v)
		end
		return true
	end

	local function pump_reader(v)
		while active_view and active_view.seq == v.seq and v.reader do
			local ev = v.reader:next_event()
			if not ev then
				close_reader(v)
				v.live = false
				if v.subagent_id then
					local task = store.internal_get(v.task_id)
					if task and task.has_session_file ~= false then
						local entries = read_saved_child_file(v.subagent_id)
						if entries then
							v.entries = entries
						end
					end
				end
				draw_view(v)
				return
			end
			if not active_view or active_view.seq ~= v.seq then
				return
			end
			apply_live_event(v, ev)
		end
	end

	function M.open(task_id, opts)
		local task = store.internal_get(task_id)
		if not task then
			return false
		end
		if task._callbacks and type(task._callbacks.open) == "function" and not task.subagent_id then
			task._callbacks.open(task.id)
			return true
		end

		focus_seq = focus_seq + 1
		local seq = focus_seq
		local prev_on_back = active_view and active_view.on_back or nil
		if active_view then
			close_reader(active_view)
		end

		local from_agents = opts and opts.from_agents == true or false
		local on_back = (opts and opts.on_back) or (not from_agents and prev_on_back) or nil

		local v = {
			seq = seq,
			task_id = task.id,
			subagent_id = task.subagent_id,
			view_id = view_id_for(task),
			from_agents = from_agents,
			on_back = on_back,
			live = not store.is_terminal(task.status),
			messages = {},
			active_items = {},
			queue = {},
		}
		active_view = v
		draw_view(v, true)

		if v.subagent_id and mare.subagent and mare.subagent.open_transcript then
			ctx:spawn(function()
				local ok, reader = pcall(mare.subagent.open_transcript, v.subagent_id)
				if not active_view or active_view.seq ~= seq then
					if ok and reader then
						pcall(reader.close, reader)
					end
					return
				end
				if ok and reader then
					v.reader = reader
					apply_snapshot(v, reader:snapshot())
					draw_view(v)
					if v.live then
						pump_reader(v)
					else
						close_reader(v)
					end
				else
					local entries = read_saved_child_file(v.subagent_id)
					if entries and active_view and active_view.seq == seq then
						v.entries = entries
						draw_view(v)
					end
				end
			end)
		end
		return true
	end

	function M.current()
		if not active_view then
			return nil
		end
		if mare.ui.connected() then
			local cur_id = mare.ui.transcript_id and mare.ui.transcript_id() or nil
			if cur_id ~= active_view.view_id then
				close_reader(active_view)
				active_view = nil
				return nil
			end
		end
		return active_view
	end

	function M.refresh_if_open(task_id)
		local v = M.current()
		if v and (task_id == nil or v.task_id == task_id) then
			draw_view(v)
		end
	end

	function M.steer(ev)
		local v = M.current()
		if not v or type(ev) ~= "table" then
			return false
		end
		if ev.view_id ~= v.view_id then
			return false
		end
		local text = type(ev.text) == "string" and ev.text or ""
		if text:match("^%s*$") then
			return true
		end
		local task = store.internal_get(v.task_id)
		if not task or store.is_terminal(task.status) or task._cancelling then
			ui.notify("Subagent already finished — draft preserved", "warning")
			return true
		end
		local revision = ev.revision
		local view_id = v.view_id
		if revision ~= nil and submitted_revisions_by_view[view_id] == revision then
			return true
		end
		if revision ~= nil then
			submitted_revisions_by_view[view_id] = revision
		end
		local client_id = "steer:" .. mare.crypto.random_hex(12)
		local pending_list = pending_steers_by_view[view_id]
		if not pending_list then
			pending_list = {}
			pending_steers_by_view[view_id] = pending_list
		end
		local pending = {
			client_id = client_id,
			revision = revision,
			text = text,
			created_at_ms = mare.task.now(),
		}
		pending_list[#pending_list + 1] = pending
		draw_view(v)

		local target_subagent = v.subagent_id
		local submit_gen = session_gen
		ctx:spawn(function()
			local ok, receipt
			if task._callbacks and type(task._callbacks.steer) == "function" then
				ok, receipt = pcall(task._callbacks.steer, task.id, text, { client_id = client_id })
				if ok then
					receipt = type(receipt) == "table" and receipt or { accepted = receipt ~= false }
				end
			elseif target_subagent and mare.subagent and mare.subagent.steer_with_receipt then
				ok, receipt = pcall(mare.subagent.steer_with_receipt, target_subagent, text, { client_id = client_id })
			elseif target_subagent and mare.subagent and mare.subagent.steer then
				local sok, sres = pcall(mare.subagent.steer, target_subagent, text)
				ok = sok
				receipt = sok and { accepted = sres == true } or sres
			else
				ok, receipt = false, "steer unavailable"
			end
			if submit_gen ~= session_gen then
				return
			end
			if ok and type(receipt) == "table" and receipt.accepted then
				pending.input_id = receipt.input_id
				if mare.ui.transcript_clear_draft then
					mare.ui.transcript_clear_draft(view_id, revision)
				end
			else
				if revision ~= nil and submitted_revisions_by_view[view_id] == revision then
					submitted_revisions_by_view[view_id] = nil
				end
				local list = pending_steers_by_view[view_id]
				if list then
					for i = #list, 1, -1 do
						if list[i] == pending then
							table.remove(list, i)
						end
					end
					if #list == 0 then
						pending_steers_by_view[view_id] = nil
					end
				end
				ui.notify(
					"Could not steer subagent: "
						.. tostring((type(receipt) == "table" and receipt.error) or receipt or "rejected"),
					"warning"
				)
			end
			if active_view and active_view.view_id == view_id then
				draw_view(active_view)
			end
		end)
		return true
	end

	function M.cancel(task_id)
		local target_id = task_id
		if not target_id then
			local v = M.current()
			target_id = v and v.task_id or nil
		end
		local task = target_id and store.internal_get(target_id) or nil
		if not task or store.is_terminal(task.status) then
			return false
		end
		if not store.can_cancel(task) then
			if not task._cancelling then
				ui.notify(("Task %q cannot be stopped"):format(task.label or task.id), "warning")
			end
			return true
		end
		local cancel_tok = mare.task and mare.task.token and mare.task.token() or nil
		local confirm_state = { task_id = target_id, token = cancel_tok, handle = nil }
		open_confirm = confirm_state
		local task_kind = task.kind or "task"
		local task_name = task.label or task.id
		local pick = ui.select({
			title = ("Cancel task? Stop running %s %q"):format(task_kind, task_name),
			kind = "confirm",
			accept_label = "stop",
			items = {
				{ label = "Yes", detail = "request cooperative stop" },
				{ label = "No", detail = "return without stopping" },
			},
			cancel = cancel_tok,
			on_open = function(sel)
				if open_confirm == confirm_state then
					confirm_state.handle = sel
					local latest = store.internal_get(target_id)
					if not latest or store.is_terminal(latest.status) or not store.can_cancel(latest) then
						close_open_confirm(nil)
					end
				end
			end,
		})
		if open_confirm == confirm_state then
			open_confirm = nil
		end
		if pick ~= 1 then
			return true
		end
		task = store.internal_get(target_id)
		if not task or store.is_terminal(task.status) then
			M.refresh_if_open(target_id)
			return true
		end
		local cb = not task._non_cancellable
				and task._callbacks
				and type(task._callbacks.cancel) == "function"
				and task._callbacks.cancel
			or nil
		local has_sub = not task._non_cancellable
			and type(task.subagent_id) == "string"
			and task.subagent_id ~= ""
			and mare.subagent ~= nil
			and type(mare.subagent.cancel) == "function"
		if not cb and not has_sub then
			ui.notify(("Task %q cannot be stopped"):format(task.label or task.id), "warning")
			M.refresh_if_open(task.id)
			return true
		end
		store.set_cancelling(task.id, true)
		M.refresh_if_open(task.id)
		local ok, res
		if cb then
			ok, res = pcall(cb, task.id)
		else
			ok, res = pcall(mare.subagent.cancel, task.subagent_id)
			if ok and res == false then
				ok, res = false, "subagent already finished or unavailable"
			end
		end
		if not ok or res == false then
			store.set_cancelling(task.id, false)
			M.refresh_if_open(task.id)
			ui.notify(
				("Could not stop %q: %s"):format(task.label or task.id, tostring(res or "cancel rejected")),
				"warning"
			)
		end
		return true
	end

	function M.to_parent()
		local v = M.current()
		if not v then
			return false
		end
		local on_back = v.on_back
		close_reader(v)
		active_view = nil
		mare.ui.transcript_close({ id = v.view_id })
		if on_back then
			on_back(v.task_id)
		end
		return true
	end

	local function reset_view_state()
		session_gen = session_gen + 1
		close_open_confirm(nil)
		local v = M.current()
		if v then
			close_reader(v)
			active_view = nil
			mare.ui.transcript_close({ id = v.view_id })
		end
		submitted_revisions_by_view = {}
		pending_steers_by_view = {}
		seen_lagged = {}
	end

	ctx:on("session/new", reset_view_state)
	ctx:on("session/loaded", reset_view_state)
	ctx:on("tasks/changed", function(ev)
		if ev and ev.action == "reset" then
			reset_view_state()
			return
		end
		if open_confirm then
			close_open_confirm(open_confirm.task_id)
		end
		local v = M.current()
		if not v then
			return
		end
		draw_view(v)
	end)

	ctx:on("tasks/progress", function(ev)
		local v = M.current()
		if v and ev and (ev.task_id == v.task_id or ev.id == v.task_id) then
			draw_view(v)
		end
	end)

	store.on_redraw(function(ev)
		if open_confirm then
			close_open_confirm(open_confirm.task_id)
		end
		if
			type(ev) == "table"
			and (ev.reason == "approval" or ev.reason == "approval_queue" or ev.reason == "approval_decided")
		then
			M.refresh_if_open()
		end
	end)

	ctx:on("turn/started", function()
		M.refresh_if_open()
	end)
	ctx:on("turn/completed", function()
		M.refresh_if_open()
	end)

	ctx:effect(function()
		return function()
			close_open_confirm(nil)
			if active_view then
				close_reader(active_view)
				active_view = nil
			end
		end
	end)

	return M
end
