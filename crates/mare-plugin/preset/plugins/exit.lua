-- exit: owns the frontend exit guard (`ui.exit_guard`) for the whole process.
-- On `app/exit-requested`:
--   - Idle: exits immediately with `ui.exit({ force = true })`.
--   - Not detachable: preserves the jobs/tasks confirmation dialog verbatim.
--   - Detachable and work runs: offers a three-choice menu (keep running in the
--     background, stop and quit, stay), keeps the menu fresh if work finishes
--     while it is open, and never traps the user on error or repeated quit.

local function is_terminal(st)
	return st == "completed" or st == "failed" or st == "cancelled" or st == "interrupted"
end

local function now_ms()
	return mare.task.now()
end

local function elapsed(item)
	local ms = (item.ended_at_ms or now_ms()) - item.started_at_ms
	if ms < 60000 then
		return ("%ds"):format(ms // 1000)
	end
	return ("%dm%02ds"):format(ms // 60000, (ms // 1000) % 60)
end

local function task_line(t)
	local since = type(t.started_at_ms) == "number" and t.started_at_ms <= now_ms()
	return ("  %s  %s (%s%s)"):format(
		t.task_id,
		t.label or t.description or t.kind,
		t.kind,
		since and (", " .. elapsed(t)) or ""
	)
end

local function wrap_display(text, width, indent)
	local max_w = math.max(12, width)
	local ind = indent or ""
	local ind_w = mare.text.width(ind)
	local out = {}
	local cur = ind
	local cur_w = ind_w

	local function push_hard(word)
		local chunk = ind
		local chunk_w = ind_w
		for _, cp in utf8.codes(word) do
			local ch = utf8.char(cp)
			local cw = mare.text.width(ch)
			if chunk_w > ind_w and chunk_w + cw > max_w then
				out[#out + 1] = chunk
				chunk = ind .. ch
				chunk_w = ind_w + cw
			else
				chunk = chunk .. ch
				chunk_w = chunk_w + cw
			end
		end
		cur = chunk
		cur_w = chunk_w
	end

	local function push_word(word)
		local ww = mare.text.width(word)
		if cur_w == ind_w then
			if ind_w + ww <= max_w then
				cur = cur .. word
				cur_w = cur_w + ww
			else
				push_hard(word)
			end
		elseif cur_w + 1 + ww <= max_w then
			cur = cur .. " " .. word
			cur_w = cur_w + 1 + ww
		else
			out[#out + 1] = cur
			cur = ind
			cur_w = ind_w
			push_word(word)
		end
	end

	for word in tostring(text or ""):gmatch("%S+") do
		push_word(word)
	end
	if cur_w > ind_w or #out == 0 then
		out[#out + 1] = cur
	end
	return out
end

local function item_lines(label, detail, inner_w)
	local lines = {}
	for _, l in ipairs(wrap_display(label, inner_w, "")) do
		lines[#lines + 1] = ui.Line({ ui.Span(l) })
	end
	if detail and detail ~= "" then
		for _, l in ipairs(wrap_display(detail, inner_w, "  ")) do
			lines[#lines + 1] = ui.Line({ ui.Span(l):hl("MareMuted") })
		end
	end
	return lines
end

local function has_work(snap)
	return snap.jobs > 0
		or snap.subagents > 0
		or snap.waiting > 0
		or snap.workflow
		or snap.turn
		or snap.compacting
		or snap.approval
		or snap.queued > 0
end

local function extract_data(ok, res)
	if not ok or type(res) ~= "table" then
		return {}
	end
	if type(res.data) == "table" then
		return res.data
	end
	return res
end

return {
	name = "exit",
	tags = { "minimal" },
	inject = { "bus", "task" },
	apply = function(ctx, _cfg)
		local T = mare.i18n.bind("exit")
		local function confirm_question(jobs, tasks)
			local n = #jobs + #tasks
			if #tasks == 0 then
				return n == 1 and T("{n} background job is still running — exit and stop it?", { n = n })
					or T("{n} background jobs are still running — exit and stop them?", { n = n })
			end
			if n == 1 then
				return T("{n} background task is still running — exit and stop it?", { n = n })
			elseif #jobs > 0 then
				return T("{n} background jobs and tasks are still running — exit and stop them?", { n = n })
			end
			return T("{n} background tasks are still running — exit and stop them?", { n = n })
		end

		local function join_list(parts)
			if #parts == 0 then
				return ""
			elseif #parts == 1 then
				return parts[1]
			elseif #parts == 2 then
				return T("{a} and {b}", { a = parts[1], b = parts[2] })
			end
			return T("{head} and {last}", { head = table.concat(parts, T(", "), 1, #parts - 1), last = parts[#parts] })
		end

		local function stop_detail(snap)
			local stops = {}
			if snap.jobs > 0 then
				stops[#stops + 1] = snap.jobs == 1 and T("1 job") or T("{n} jobs", { n = snap.jobs })
			end
			if snap.subagents > 0 then
				stops[#stops + 1] = snap.subagents == 1 and T("1 subagent")
					or T("{n} subagents", { n = snap.subagents })
			end
			if snap.waiting > 0 then
				stops[#stops + 1] = snap.waiting == 1 and T("1 waiting task")
					or T("{n} waiting tasks", { n = snap.waiting })
			end
			if snap.workflow then
				stops[#stops + 1] = T("the active workflow")
			end
			if snap.turn then
				stops[#stops + 1] = T("the current turn")
			elseif snap.compacting then
				stops[#stops + 1] = T("the running compaction")
			end
			local clauses = {}
			if #stops > 0 then
				clauses[#clauses + 1] = T("Stops {items}", { items = join_list(stops) })
			end
			if snap.approval then
				clauses[#clauses + 1] = #clauses == 0 and T("Cancels the pending approval")
					or T("cancels the pending approval")
			end
			if snap.queued > 0 then
				local q = snap.queued == 1 and T("1 queued prompt") or T("{n} queued prompts", { n = snap.queued })
				clauses[#clauses + 1] = #clauses == 0 and T("Drops {items}", { items = q })
					or T("drops {items}", { items = q })
			end
			if #clauses == 0 then
				return T("Quit mare")
			end
			return table.concat(clauses, T("; "))
		end
		local lib = require("mare_lib")
		local svc = lib.followers(ctx, { "jobs", "tasks", "status", "agent", "subagent", "compact" })
		local outer_waits = {}
		local pre_existing_blocked = false
		local opening_self = false
		local opening_title = nil
		local self_wait_id = nil
		local asking = false

		if ui and ui.exit_guard then
			pcall(ui.exit_guard, true)
		end
		ctx:effect(function()
			return function()
				if ui and ui.exit_guard then
					pcall(ui.exit_guard, false)
				end
			end
		end, "exit guard")

		ctx:on("ui/wait-started", function(ev)
			local wid = type(ev) == "table" and ev.wait_id or nil
			local title = type(ev) == "table" and ev.title or nil
			if opening_self and title == opening_title then
				self_wait_id = wid
				opening_self = false
				opening_title = nil
				return
			end
			if wid ~= nil then
				outer_waits[wid] = { kind = ev.kind, title = title }
			end
		end)
		ctx:on("ui/wait-completed", function(ev)
			local wid = type(ev) == "table" and ev.wait_id or nil
			if wid ~= nil and wid == self_wait_id then
				self_wait_id = nil
				return
			end
			if wid ~= nil then
				outer_waits[wid] = nil
			else
				pre_existing_blocked = false
			end
			if next(outer_waits) == nil then
				pre_existing_blocked = false
			end
		end)

		local function running_jobs()
			if not svc.jobs or not svc.jobs.list then
				return {}
			end
			local list = extract_data(pcall(svc.jobs.list, svc.jobs))
			local out = {}
			for _, j in ipairs(list) do
				if type(j) == "table" and j.status == "running" then
					out[#out + 1] = j
				end
			end
			return out
		end

		local function running_top_tasks()
			if not svc.tasks or not svc.tasks.list then
				return {}
			end
			local list = extract_data(pcall(svc.tasks.list, svc.tasks, { include_finished = false }))
			local out = {}
			for _, t in ipairs(list) do
				if type(t) == "table" and t.parent_id == nil and not is_terminal(t.status) then
					out[#out + 1] = t
				end
			end
			return out
		end

		local function running_subagents()
			if not svc.tasks or not svc.tasks.list then
				return {}
			end
			local list = extract_data(pcall(svc.tasks.list, svc.tasks, { include_finished = false }))
			local out = {}
			for _, t in ipairs(list) do
				if type(t) == "table" and t.kind == "subagent" and not is_terminal(t.status) then
					out[#out + 1] = t
				end
			end
			return out
		end

		local function snapshot_work(ignore_self_wait, ev_name, ev)
			local jobs = running_jobs()
			local subagents, waiting, wf_running = 0, 0, nil
			if svc.tasks and svc.tasks.counts then
				local ok, r, w, wf = pcall(svc.tasks.counts, svc.tasks)
				if ok then
					subagents = tonumber(r) or 0
					waiting = tonumber(w) or 0
					wf_running = wf
				end
			end
			local status_state = nil
			if svc.status and svc.status.get then
				local ok, st = pcall(svc.status.get, svc.status)
				if ok and type(st) == "table" then
					status_state = st.state
				end
			end
			local busy, queued = false, 0
			if svc.agent and svc.agent.get then
				local ok, ag = pcall(svc.agent.get, svc.agent)
				if ok and type(ag) == "table" then
					busy = ag.busy == true
					queued = tonumber(ag.queued) or 0
				end
			end
			-- `agent/settled` carries the authoritative busy flag after turn drain finishes.
			if ev_name == "agent/settled" and type(ev) == "table" and type(ev.busy) == "boolean" then
				busy = ev.busy
			end
			local compacting = false
			if not busy and svc.compact and svc.compact.busy then
				local ok, cb = pcall(svc.compact.busy, svc.compact)
				if ok and cb == true then
					compacting = true
				end
			end
			if ev_name == "compact/completed" or ev_name == "compact/idle" then
				compacting = false
			elseif ev_name == "compact/started" and not busy then
				compacting = true
			end
			local approval
			if ignore_self_wait then
				approval = next(outer_waits) ~= nil or pre_existing_blocked
			else
				approval = status_state == "blocked" or next(outer_waits) ~= nil
			end
			return {
				jobs = #jobs,
				subagents = subagents,
				waiting = waiting,
				workflow = wf_running ~= nil and not wf_running.waiting,
				turn = busy,
				compacting = compacting,
				approval = approval,
				queued = queued,
			}
		end

		local function stop_active_work()
			for _, j in ipairs(running_jobs()) do
				if j.job_id and svc.jobs and svc.jobs.cancel then
					pcall(svc.jobs.cancel, svc.jobs, j.job_id, "user quit")
				end
			end
			if svc.subagent and svc.subagent.cancel then
				for _, t in ipairs(running_subagents()) do
					local sid = t.subagent_id or t.task_id
					if sid then
						pcall(svc.subagent.cancel, svc.subagent, sid)
					end
				end
			end
			if svc.compact and svc.compact.busy and svc.compact.cancel then
				local ok, cb = pcall(svc.compact.busy, svc.compact)
				if ok and cb == true then
					pcall(svc.compact.cancel, svc.compact)
				end
			end
		end

		local function confirm_non_detachable()
			local jobs, tasks = running_jobs(), running_top_tasks()
			if #jobs + #tasks == 0 then
				ui.exit({ force = true })
				return
			end
			local lines = {}
			for _, j in ipairs(jobs) do
				lines[#lines + 1] = ("  %s  %s (%s)"):format(j.job_id, j.description or j.kind, elapsed(j))
			end
			for _, t in ipairs(tasks) do
				lines[#lines + 1] = task_line(t)
			end
			if #lines > 8 then
				local more = #lines - 8
				for i = #lines, 9, -1 do
					lines[i] = nil
				end
				lines[9] = T("  … and {n} more", { n = more })
			end
			local ok, yes = pcall(ui.confirm, confirm_question(jobs, tasks) .. "\n" .. table.concat(lines, "\n"), false)
			if yes or not ok then
				ui.exit({ force = true })
			end
		end

		local function dialog_detachable()
			local snap = snapshot_work(false)
			if not has_work(snap) then
				ui.exit({ force = true })
				return
			end
			pre_existing_blocked = snap.approval and next(outer_waits) == nil
			local attach_cmd = mare.ui.attach_command and mare.ui.attach_command() or nil
			local bg_detail = attach_cmd and T("Reattach with {cmd}", { cmd = attach_cmd }) or T("Detach this terminal")
			local stop_desc = stop_detail(snap)
			local stay_detail = T("Return to this session")

			local term_w = (ui.width and ui.width()) or 80
			local inner_w = math.max(20, math.min(92, term_w - 8))
			---@param cur_stop_desc string
			---@return mare.SelectItem[]
			local function build_items(cur_stop_desc)
				local bg_label = T("Keep running in the background")
				local stop_label = T("Stop and quit")
				local stay_label = T("Stay")
				return {
					{
						item_id = "background",
						label = bg_label,
						detail = bg_detail,
						lines = item_lines(bg_label, bg_detail, inner_w),
					},
					{
						item_id = "stop",
						label = stop_label,
						detail = cur_stop_desc,
						lines = item_lines(stop_label, cur_stop_desc, inner_w),
					},
					{
						item_id = "stay",
						label = stay_label,
						detail = stay_detail,
						lines = item_lines(stay_label, stay_detail, inner_w),
					},
				}
			end

			local cancel = mare.task.token()
			local offs = {}
			local sel_handle = nil
			local last_stop_desc = stop_desc
			local function make_refresh(ev_name)
				return function(ev)
					if cancel and cancel:is_cancelled() then
						return
					end
					local cur = snapshot_work(true, ev_name, ev)
					if not has_work(cur) then
						if cancel then
							cancel:cancel()
						end
						return
					end
					local next_stop = stop_detail(cur)
					if next_stop ~= last_stop_desc then
						last_stop_desc = next_stop
						if sel_handle and sel_handle.update then
							pcall(sel_handle.update, sel_handle, build_items(next_stop))
						end
					end
				end
			end
			for _, ev_name in ipairs({
				"jobs/changed",
				"tasks/changed",
				"status/changed",
				"queue/changed",
				"agent/settled",
				"compact/started",
				"compact/completed",
				"compact/idle",
				"ui/wait-started",
				"ui/wait-completed",
			}) do
				offs[#offs + 1] = ctx:on(ev_name, make_refresh(ev_name))
			end
			local _unsub <close> = lib.guard(function()
				opening_self = false
				opening_title = nil
				self_wait_id = nil
				pre_existing_blocked = false
				sel_handle = nil
				for _, off in ipairs(offs) do
					pcall(off)
				end
			end)

			opening_title = T("Work is still running")
			opening_self = true
			local ok, idx, second, _, _, item_id = pcall(ui.select, {
				title = opening_title,
				items = build_items(stop_desc),
				selected = 1,
				allow_search = false,
				cancel = cancel,
				on_open = function(sel)
					sel_handle = sel
					local cur = snapshot_work(true)
					if not has_work(cur) then
						if cancel then
							cancel:cancel()
						end
						return
					end
					local next_stop = stop_detail(cur)
					if next_stop ~= last_stop_desc then
						last_stop_desc = next_stop
						if sel and sel.update then
							pcall(sel.update, sel, build_items(next_stop))
						end
					end
				end,
			})
			_unsub:release()
			if not ok then
				ui.exit({ force = true })
				return
			end
			if idx == nil then
				if second == "unavailable" or second == "interrupted" then
					ui.exit({ force = true })
				end
				return
			end
			local chosen = item_id
			if chosen == nil then
				chosen = idx == 1 and "background" or (idx == 2 and "stop" or "stay")
			end
			if chosen == "background" then
				local detached, derr = mare.ui.detach_terminal()
				if not detached and ui and ui.notify then
					pcall(ui.notify, T("Could not detach: {err}", { err = tostring(derr) }), "warning")
				end
			elseif chosen == "stop" then
				stop_active_work()
				ui.exit({ force = true })
			end
		end

		ctx:on("app/exit-requested", function()
			if asking then
				ui.exit({ force = true })
				return
			end
			asking = true
			local _guard <close> = lib.guard(function()
				asking = false
			end)
			local detachable = mare.ui.detachable and mare.ui.detachable() or nil
			local ok, err = pcall(detachable and dialog_detachable or confirm_non_detachable)
			if not ok then
				mare.log("warn", "exit dialog failed: " .. tostring(err))
				ui.exit({ force = true })
			end
		end)
	end,
}
