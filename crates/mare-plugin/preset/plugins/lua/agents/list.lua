-- agents.list: the /agents screen: tabs `This session │
-- Peers` in mare's select shell (title and tabs in the border, the counts at its right end, a
-- preview pane on a wide terminal), refreshed in place while open; Enter on a sub-agent opens its
-- conversation read-only and live (session:open_transcript), Esc there comes back here and
-- Alt+←/→ steps to the previous / next sub-agent — only in a
-- view this plugin opened. Look: structured marks in mare's colours.
local T = mare.i18n.bind("agents")
---@param ctx mare.Ctx
---@param cfg mare.PluginOpts.Agents
---@param peers { items: (fun(list: any): (mare.SelectItem[], table)), preview: (fun(peer: any): mare.Node), message: fun(peer: any) }
return function(ctx, cfg, store, peers, svc)
	local M = {}
	local views = {} -- transcript title -> member key (the views this plugin opened)
	local task_views = {} -- tasks view_id -> member key

	local function tasks_svc()
		return svc.tasks
	end

	--- "42s", "3m04s", "1h05m"
	local function dur(ms)
		local s = math.max(0, math.floor((ms or 0) / 1000))
		if s < 60 then
			return s .. "s"
		elseif s < 3600 then
			return ("%dm%02ds"):format(s // 60, s % 60)
		end
		return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
	end

	-- state -> symbol, highlight, localized word
	local function state_info(state)
		if state == "done" then
			return "✓", "MareSuccess", T("done")
		elseif state == "failed" then
			return "✗", "MareError", T("failed")
		elseif state == "crashed" then
			return "⚠", "MareWarning", T("never closed")
		end
		return "●", "MareAccent", T("running")
	end

	local function job_status_word(status)
		if status == "running" then
			return T("running")
		elseif status == "completed" then
			return T("completed")
		elseif status == "failed" then
			return T("failed")
		elseif status == "cancelled" then
			return T("cancelled")
		elseif status == "stopped" then
			return T("stopped")
		end
		return tostring(status)
	end

	--- the title of a member's view: unique per member, so another member is another view
	local function view_title(m)
		return ("%s%s · %s #%s"):format(m.label, m.type and (" [" .. m.type .. "]") or "", tostring(m.run_id), m.seq)
	end

	--- one member's row; `!` and its place in the approval order while it waits (mare answers in
	--- order, so the place is shown)
	---@return mare.SelectItem
	local function member_item(m, depth, name_w)
		local sym, hl, word = state_info(m.state)
		if m.waiting then
			sym, hl = "!", "MareError"
			word = m.waiting == 0 and T("waiting for approval")
				or T("waiting for approval #{place}", { place = m.waiting })
		end
		-- the row: `● name [type] state · what it did last · 42s`
		local name = m.label .. (m.type and (" [" .. m.type .. "]") or "")
		local what = m.activity or (not m.path and T("no transcript") or nil)
		if m.unassociated then
			local tag = T("unassociated")
			what = what and (tag .. " · " .. what) or tag
		end
		local age = m.started and dur(mare.task.now() - m.started) or nil
		local detail = word .. (what and (" · " .. what) or "") .. (age and (" · " .. age) or "")
		local pad = math.max(0, (name_w or 0) - 2 * depth - mare.text.width(name))
		local spans = {
			ui.Span(string.rep("  ", depth) .. sym .. " "):hl(hl),
			ui.Span(name .. string.rep(" ", pad)),
			ui.Span("  " .. word):hl(m.waiting and "MareError" or hl == "MareAccent" and "MareMuted" or hl),
		}
		if what then
			spans[#spans + 1] = ui.Span(" · "):hl("MareSubtle")
			spans[#spans + 1] = ui.Span(mare.text.trunc_width(what, 60)):hl("MareDim")
		end
		if age then
			spans[#spans + 1] = ui.Span(" · " .. age):hl("MareSubtle")
		end
		return { item_id = m.key, label = name, detail = detail, lines = { ui.Line(spans) } }
	end

	---@return mare.SelectItem
	local function job_item(j)
		local secs = ((j.ended_at_ms or mare.task.now()) - (j.started_at_ms or mare.task.now()))
		local detail = job_status_word(j.status) .. " · " .. dur(secs)
		return {
			item_id = "job/" .. tostring(j.job_id),
			label = j.label or j.description or j.job_id,
			detail = detail,
			lines = {
				ui.Line({
					ui.Span("⧗ "):hl(j.status == "running" and "MareAccent" or "MareDim"),
					ui.Span(mare.text.trunc_width(j.label or j.description or j.job_id, 40)),
					ui.Span("  " .. detail):hl("MareMuted"),
				}),
			},
		}
	end

	--- the Agents tab: run → phase headings (not selectable), members, then jobs
	---@return mare.SelectItem[], table
	local function agent_items(snap)
		---@type mare.SelectItem[]
		local items = {}
		local map = {}
		---@param item mare.SelectItem
		local function add(item, action)
			items[#items + 1] = item
			map[#items] = action
		end
		local by_run, run_order = {}, {}
		for _, m in ipairs(snap.members) do
			local r = m.run_id or ""
			if not by_run[r] then
				by_run[r] = {}
				run_order[#run_order + 1] = r
			end
			table.insert(by_run[r], m)
		end
		-- one name column for every member (aligned column with room for run indentation), up to 30
		local name_w = 0
		for _, m in ipairs(snap.members) do
			local n = m.label .. (m.type and (" [" .. m.type .. "]") or "")
			name_w = math.min(30, math.max(name_w, mare.text.width(n) + 2))
		end
		for _, r in ipairs(run_order) do
			local list = by_run[r]
			local info = snap.runs[r] or {}
			local phased = false
			for _, m in ipairs(list) do
				phased = phased or m.phase ~= nil
			end
			-- a single sub-agent call is one row; a workflow run gets its heading
			local headed = r ~= "" and (#list > 1 or phased or info.name ~= nil)
			if headed then
				local done = 0
				for _, m in ipairs(list) do
					done = done + ((m.state == "done" or m.state == "failed") and 1 or 0)
				end
				add({
					label = ("▾ %s  %d/%d"):format(info.name or r, done, info.total or #list),
					header = true,
				}, { header = true })
			end
			local phase
			for _, m in ipairs(list) do
				if m.phase and m.phase ~= phase then
					phase = m.phase
					add({ label = "  " .. phase, header = true }, { header = true })
				end
				add(member_item(m, headed and 1 or 0, name_w), { member = m })
			end
		end
		for _, j in ipairs(snap.jobs) do
			add(job_item(j), { job = j })
		end
		return items, map
	end

	--- the preview of a member: what it is, then the end of its conversation (lazily, the
	--- highlighted row only:16-19 shows the last few too)
	local function member_preview(m)
		local function meta(k, v)
			local pad = string.rep(" ", math.max(0, 8 - mare.text.width(k)))
			return ui.Line({ ui.Span(k .. pad):hl("MareDim"), ui.Span(tostring(v)) })
		end
		local _, hl, word = state_info(m.state)
		---@type mare.Node[]
		local out = {
			ui.Line({ ui.Span(m.label):hl("MareTitle"), ui.Span("  " .. word):hl(hl) }),
		}
		if m.task then
			out[#out + 1] = meta(T("task"), m.task)
		end
		if m.run_id then
			out[#out + 1] = meta(T("run"), m.run_id .. (m.phase and (" · " .. m.phase) or ""))
		end
		if m.started then
			out[#out + 1] = meta(T("started"), mare.date("%H:%M:%S", m.started))
		end
		if m.path then
			local ok, tail = pcall(mare.store.read_tail, m.path, 12)
			local lines = {}
			for _, e in ipairs(ok and tail or {}) do
				local msg = e.type == "message" and e.message
				if msg and (msg.role == "assistant" or msg.role == "user") then
					for _, b in ipairs(type(msg.content) == "table" and msg.content or {}) do
						if b.type == "text" and b.text ~= "" then
							lines[#lines + 1] = (b.text:gsub("%s+", " "))
						elseif b.type == "tool_call" then
							lines[#lines + 1] = "● " .. tostring(b.name)
						end
					end
				end
			end
			if #lines > 0 then
				out[#out + 1] = ui.Gap(1)
				for k = math.max(1, #lines - 4), #lines do
					out[#out + 1] = ui.Line({ ui.Span(mare.text.trunc_width(lines[k], 200)):hl("MareMuted") })
				end
			end
		end
		return ui.Lines(out)
	end

	--- the select spec for a snapshot, plus the row actions of each tab
	---@return mare.UiSelectOpts, table
	local function build(snap, peer_list, st)
		local a_items, a_map = agent_items(snap)
		local p_items, p_map = peers.items(peer_list)
		local maps = { a_map, p_map }
		---@type {name: string, items: mare.SelectItem[], selected?: integer}[]
		local tabs = {
			{ name = T("This session"), items = a_items, selected = 1 },
			{ name = T("Peers"), items = p_items, selected = 1 },
		}
		for t, map in ipairs(maps) do
			for i, a in pairs(map) do
				local k = a.member and a.member.key or (a.peer and ("peer/" .. a.peer.pid))
				if k and k == st.focus then
					tabs[t].selected = i
				end
			end
		end
		local held = 0
		for _, p in ipairs(peer_list) do
			held = held + (p.held or 0)
		end
		local running = 0
		for _, m in ipairs(snap.members) do
			if m.state == "running" and m.waiting == nil then
				running = running + 1
			end
		end
		-- header counts aligned with SPEC (`N agents · M waiting · R running · K sessions · J held`)
		local parts = {
			#snap.members == 1 and T("{count} agent", { count = #snap.members })
				or T("{count} agents", { count = #snap.members }),
		}
		if snap.waiting > 0 then
			parts[#parts + 1] = T("{count} waiting", { count = snap.waiting })
		end
		if running > 0 then
			parts[#parts + 1] = T("{count} running", { count = running })
		end
		parts[#parts + 1] = #peer_list == 1 and T("{count} session", { count = #peer_list })
			or T("{count} sessions", { count = #peer_list })
		if held > 0 then
			parts[#parts + 1] = T("{count} held", { count = held })
		end
		local right = table.concat(parts, " · ")
		return {
			title = T("Agents"),
			title_right = right,
			split = cfg.split or { ratio = 0.5, min = 80 },
			tabs = tabs,
			tab = st.tab,
			keys = { { key = "ctrl+g", label = T("sessions (/resume)"), allow_empty = true } },
		},
			maps
	end

	--- whether there is anything to list (the ← key declines otherwise)
	function M.any()
		local snap = store.snapshot()
		return #snap.members > 0 or #snap.jobs > 0 or #store.peers() > 0
	end

	-- the view's header names its own keys by their current bindings (a rebind changes it)
	local function view_keys()
		return {
			{ action = "agents.back", label = T("list") },
			{ action = { "agents.prev", "agents.next" }, label = T("agent") },
			{ action = "view.close", label = T("close") },
		}
	end

	--- open a member's conversation via `tasks` when tracked, else read-only file transcript
	local function watch(m, opts)
		local tsvc = tasks_svc()
		if tsvc and m.subagent_id and tsvc.by_subagent and tsvc:by_subagent(m.subagent_id) then
			local cur_t = ui.transcript_title()
			if cur_t and views[cur_t] then
				ui.transcript_close(cur_t)
			end
			local from_agents = not (opts and opts.from_agents == false)
			if tsvc:open_subagent(m.subagent_id, { from_agents = from_agents }) then
				if from_agents then
					local vid = (ui.transcript_id and ui.transcript_id()) or ("subagent:" .. m.subagent_id)
					task_views[vid] = m.key
				end
				return
			end
		end
		if not m.path then
			ui.notify(T("{name} left no transcript (its runner doesn't record one)", { name = m.label }))
			return
		end
		local cur_v = tsvc and tsvc.current_view and tsvc:current_view()
		if cur_v and tsvc.close_view then
			tsvc:close_view()
		end
		local title = view_title(m)
		views[title] = m.key
		svc.session:load_transcript(m.path, title, { keys = view_keys() })
	end

	--- the /agents screen; `focus` = the member key (or "peer/<pid>") to start on
	function M.open(focus)
		local st = { focus = focus, tab = 1 }
		local snap, peer_list = store.snapshot(), store.peers()
		if #snap.members == 0 and #snap.jobs == 0 and #peer_list > 0 then
			st.tab = 2
		end
		if focus and focus:find("^peer/") then
			st.tab = 2
		end
		local spec, maps = build(snap, peer_list, st)
		local cur = { maps = maps }
		local PREVIEW_MIN_WIDTH = 84
		local wide = (ui.width() or 0) >= PREVIEW_MIN_WIDTH
		if wide then
			spec.on_highlight = function(i, t)
				local a = cur.maps[t] and cur.maps[t][i]
				if a and a.member then
					return member_preview(a.member)
				elseif a and a.peer then
					return peers.preview(a.peer)
				end
			end
		end
		-- live while open: a new snapshot only when something changed (in place, sel:update)
		spec.on_open = function(sel)
			ctx:spawn(function()
				local last = nil
				while sel:is_open() do
					mare.task.sleep(cfg.refresh_ms or 1000)
					if not sel:is_open() then
						return
					end
					local s2, p2 = store.snapshot(), store.peers()
					local n_spec, n_maps = build(s2, p2, st)
					local parts = { mare.i18n.locale(), n_spec.title_right }
					for _, tb in ipairs(n_spec.tabs) do
						for _, it in ipairs(tb.items) do
							parts[#parts + 1] = (it.label or "") .. "\0" .. (it.detail or "")
						end
						parts[#parts + 1] = "\1"
					end
					local fp = table.concat(parts, "\n")
					if fp ~= last then
						last = fp
						cur.maps = n_maps
						sel:update({ tabs = n_spec.tabs })
					end
				end
			end)
		end
		local i, tab, key = ui.select(spec)
		if key == "ctrl+g" then
			if not (svc.commands and pcall(svc.commands.run, svc.commands, "/resume")) then
				ui.notify(T("/resume needs the session plugin"), "warning")
			end
			return
		end
		if not i then
			return
		end
		local a = cur.maps[tab or 1] and cur.maps[tab or 1][i]
		if not a or a.header then
			return
		end
		if a.member then
			local tsvc = tasks_svc()
			local has_task = tsvc
				and a.member.subagent_id
				and tsvc.by_subagent
				and tsvc:by_subagent(a.member.subagent_id)
			if has_task or (a.member.path and svc.session) then
				return watch(a.member)
			end
			ui.notify(T("{name} left no transcript (its runner doesn't record one)", { name = a.member.label }))
		elseif a.job then
			if not (svc.commands and pcall(svc.commands.run, svc.commands, "/jobs")) then
				ui.notify(T("/jobs needs the jobs plugin"), "warning")
			end
		elseif a.peer then
			peers.message(a.peer)
		end
	end

	--- the member of the view on screen, when this plugin opened it
	---@return string|nil
	local function current_view()
		local t = ui.transcript_title()
		return t and views[t] and t or nil
	end

	--- Esc in a member's view: back to the list, on that member; elsewhere declines
	function M.back()
		local tsvc = tasks_svc()
		local cur_v = tsvc and tsvc.current_view and tsvc:current_view()
		if cur_v and cur_v.from_agents ~= true then
			return false
		end
		local cur_id = ui.transcript_id and ui.transcript_id() or nil
		local vid = (cur_id and task_views[cur_id] and cur_id)
			or (cur_v and cur_v.from_agents and cur_v.view_id and task_views[cur_v.view_id] and cur_v.view_id)
			or nil
		if vid then
			local back_key = task_views[vid]
			task_views[vid] = nil
			if tsvc and tsvc.close_view then
				tsvc:close_view()
			else
				ui.transcript_close({ id = vid })
			end
			M.open(back_key)
			return
		end
		local t = current_view()
		if not t then
			return false
		end
		ui.transcript_close(t)
		M.open(views[t])
	end

	--- Alt+←/→ in a member's view: the previous / next member with a conversation (wrapping);
	--- elsewhere declines. Outside /agents, scopes siblings to the active parent/context in active dock order.
	function M.step(delta)
		local tsvc = tasks_svc()
		local cur_v = tsvc and tsvc.current_view and tsvc:current_view()
		local cur_id = ui.transcript_id and ui.transcript_id() or nil
		local cur_t = current_view()
		local from_agents = false
		local cur_key = nil
		local cur_subagent_id = nil
		if cur_v then
			from_agents = cur_v.from_agents == true
			cur_key = from_agents and cur_id and task_views[cur_id] or nil
			cur_subagent_id = cur_v.subagent_id
		elseif cur_id and task_views[cur_id] then
			from_agents = true
			cur_key = task_views[cur_id]
		elseif cur_t then
			from_agents = true
			cur_key = views[cur_t]
		else
			return false
		end

		if not from_agents and tsvc and tsvc.all then
			local all = tsvc:all()
			local cur_task = nil
			for _, task in ipairs(all) do
				if cur_v and task.task_id == cur_v.task_id then
					cur_task = task
					break
				end
			end
			if not cur_task then
				return true
			end
			local function is_terminal_status(st)
				return st == "completed" or st == "failed" or st == "cancelled" or st == "interrupted"
			end
			local function is_openable_task(t)
				return t.subagent_id ~= nil or t.kind == "workflow"
			end
			local target_parent = cur_task.parent_id
			local pinned, workflows, others = {}, {}, {}
			for idx, task in ipairs(all) do
				if
					task.parent_id == target_parent
					and is_openable_task(task)
					and (not is_terminal_status(task.status) or task.task_id == cur_task.task_id)
				then
					local entry = { task = task, idx = idx }
					if task.waiting then
						pinned[#pinned + 1] = entry
					elseif target_parent == nil and task.kind == "workflow" then
						workflows[#workflows + 1] = entry
					else
						others[#others + 1] = entry
					end
				end
			end
			table.sort(pinned, function(a, b)
				local pa = (type(a.task.metrics) == "table" and a.task.metrics.waiting_place) or 999999
				local pb = (type(b.task.metrics) == "table" and b.task.metrics.waiting_place) or 999999
				if pa ~= pb then
					return pa < pb
				end
				local sa = a.task.started_at_ms or 0
				local sb = b.task.started_at_ms or 0
				if sa ~= sb then
					return sa < sb
				end
				return a.idx < b.idx
			end)
			local tasks_list = {}
			for _, e in ipairs(pinned) do
				tasks_list[#tasks_list + 1] = e.task
			end
			for _, e in ipairs(workflows) do
				tasks_list[#tasks_list + 1] = e.task
			end
			for _, e in ipairs(others) do
				tasks_list[#tasks_list + 1] = e.task
			end
			local at = nil
			for i, task in ipairs(tasks_list) do
				if task.task_id == cur_task.task_id then
					at = i
					break
				end
			end
			if not at or #tasks_list < 2 then
				return true
			end
			local nxt = tasks_list[(at - 1 + delta) % #tasks_list + 1]
			tsvc:open_task(nxt.task_id, { from_agents = false })
			return true
		end

		local list = {}
		for _, m in ipairs(store.snapshot().members) do
			local has_task = tsvc and m.subagent_id and tsvc.by_subagent and tsvc:by_subagent(m.subagent_id)
			if m.path or has_task then
				list[#list + 1] = m
			end
		end
		local at
		for k, m in ipairs(list) do
			if (cur_key and m.key == cur_key) or (cur_subagent_id and m.subagent_id == cur_subagent_id) then
				at = k
			end
		end
		if not at or #list < 2 then
			return true
		end
		watch(list[(at - 1 + delta) % #list + 1], { from_agents = from_agents })
	end

	return M
end
