-- Parent-session `subagent` records (`start` / `end`), their transcript rendering, owner
-- tracking, and the interrupted (lost) subagents of a loaded session.
local T = mare.i18n.bind("subagent")
---@param ctx mare.Ctx
---@param svc subagent.Services
return function(ctx, lib, svc, state)
	local notices, active_watchers = state.notices, state.active_watchers
	local watcher_gen, watcher_cancels = state.watcher_gen, state.watcher_cancels
	-- Background subagents the model starts are recorded in the parent session (`start`, then
	-- `end` once the result is delivered). A resumed session settles every `start` without an
	-- `end` whose child is gone: the process that ran it exited, so it was interrupted.
	local function now_ms()
		return lib.to_epoch_ms(mare.task.now())
	end
	local function record(data, owner)
		local session = svc.session
		if not (session and session.add_record) then
			return
		end
		local opts
		if type(owner) == "string" and owner ~= "" then
			opts = { owner = owner }
		elseif type(owner) == "table" and type(owner.owner) == "string" and owner.owner ~= "" then
			opts = { owner = owner.owner }
		end
		local ok, saved = pcall(session.add_record, session, "subagent", data, opts)
		if not ok then
			mare.log("warn", "Subagent record was not saved: " .. tostring(saved))
		end
	end
	-- session_id -> { committed?, waiters = senders to wake once the in-flight `end` write lands }
	local end_writing = {}
	local rendered_end_entries = {}
	local function supersede_watcher(session_id)
		watcher_gen[session_id] = (watcher_gen[session_id] or 0) + 1
		local prev_cancel = watcher_cancels[session_id]
		watcher_cancels[session_id] = nil
		if prev_cancel then
			prev_cancel:cancel()
		end
		notices[session_id] = nil
		active_watchers[session_id] = nil
		state.ended_recorded[session_id] = nil
	end
	local function sum_usage_tokens(u)
		if type(u) ~= "table" then
			return 0
		end
		return (tonumber(u.input) or 0)
			+ (tonumber(u.output) or 0)
			+ (tonumber(u.cache_read) or 0)
			+ (tonumber(u.cache_write) or 0)
			+ (tonumber(u.cache_write_1h) or 0)
	end
	local function first_line_sanitized(v, max_w)
		if type(v) ~= "string" then
			return nil
		end
		local clean = mare.text.sanitize(v):match("^[^\r\n]+")
		if not clean or clean == "" then
			return nil
		end
		if max_w then
			return mare.text.trunc_width(clean, max_w)
		end
		return clean
	end
	local function fmt_dur_ms(ms)
		local s = math.max(0, math.floor((tonumber(ms) or 0) / 1000))
		if s < 60 then
			return s .. "s"
		elseif s < 3600 then
			return ("%dm%02ds"):format(s // 60, s % 60)
		end
		return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
	end
	local function fmt_tok_count(tok)
		local n = math.max(0, math.floor(tonumber(tok) or 0))
		if n >= 1000 then
			return T("{n}k tokens", { n = ("%.1f"):format(n / 1000) })
		end
		return T("{n} tokens", { n = tostring(n) })
	end
	local function status_word(st)
		if st == "completed" then
			return T("completed")
		elseif st == "failed" then
			return T("failed")
		elseif st == "cancelled" then
			return T("cancelled")
		elseif st == "interrupted" then
			return T("interrupted")
		end
		return tostring(st)
	end
	local function capture_owner()
		local session = svc.session
		if not session then
			return nil
		end
		local info = session:info()
		local token = session.identity and session:identity() or nil
		if not info and not token then
			return nil
		end
		return {
			session_id = info and info.session_id or nil,
			session_epoch = info and info.session_epoch or nil,
			owner = token,
		}
	end
	local function current_owner_matches(owner)
		local session = svc.session
		if not owner then
			return true
		end
		if type(owner) == "table" and type(owner.owner) == "string" and session and session.identity then
			return session:identity() == owner.owner
		end
		local current = session and session:info()
		return current ~= nil
			and owner.session_id == current.session_id
			and owner.session_epoch == current.session_epoch
	end
	local function current_session_owner()
		local info = svc.session and svc.session:info()
		if not info then
			return nil
		end
		return { session_id = info.session_id, session_epoch = info.session_epoch }
	end
	local session_owner = current_session_owner()
	local function owner_active(owner)
		return type(owner) == "table"
			and type(owner.session_id) == "string"
			and owner.session_id ~= ""
			and current_owner_matches(owner)
	end
	local function reset_lost_state()
		state.lost, state.lost_order, state.lost_owner = {}, {}, nil
	end
	local function reset_session_state()
		reset_lost_state()
		state.ended_recorded = {}
		rendered_end_entries = {}
		session_owner = current_session_owner()
	end
	local function begin_subagent_record(session_id, name, label, agent_type, started_at_ms, owner)
		record({
			event = "start",
			subagent_id = session_id,
			name = name,
			label = label or name or session_id,
			type = agent_type,
			started_at_ms = started_at_ms or now_ms(),
		}, owner)
	end
	local function finish_subagent_record(session_id, name, label, agent_type, started_at_ms, res, err, owner)
		if state.ended_recorded[session_id] or not current_owner_matches(owner) then
			return
		end
		state.ended_recorded[session_id] = true
		local writing = { waiters = {} }
		end_writing[session_id] = writing
		local written <close> = setmetatable({}, {
			__close = function()
				if end_writing[session_id] == writing then
					end_writing[session_id] = nil
				end
				for _, tx in ipairs(writing.waiters) do
					tx:send(true)
				end
			end,
		})
		local tasks_svc = svc.tasks
		local task = tasks_svc and tasks_svc.by_subagent and tasks_svc:by_subagent(session_id) or nil
		local suppress_summary = tasks_svc
				and tasks_svc.has_workflow_parent
				and tasks_svc:has_workflow_parent(session_id)
			or false
		local status = state.draining and "cancelled" or (type(res) == "table" and res.status or "failed")
		if status ~= "completed" and status ~= "failed" and status ~= "cancelled" and status ~= "interrupted" then
			status = err and "failed" or "completed"
		end
		local fs = type(res) == "table" and type(res.final_status) == "table" and res.final_status or {}
		local tool_count = math.max(tonumber(fs.tool_count) or 0, tonumber(task and task.tool_count) or 0)
		local tokens = math.max(
			tonumber(fs.tokens) or 0,
			sum_usage_tokens(type(res) == "table" and res.usage or nil),
			tonumber(task and task.tokens) or 0
		)
		local ended_at_ms = (task and task.ended_at_ms) or now_ms()
		local t0 = started_at_ms or (task and task.started_at_ms) or ended_at_ms
		local err_msg
		if status ~= "completed" then
			local raw_err = (type(res) == "table" and res.error ~= nil and lib.error_message(res.error))
				or (err ~= nil and lib.error_message(err))
				or nil
			err_msg = first_line_sanitized(raw_err, 120)
		end
		local summary = status == "completed" and first_line_sanitized(type(res) == "table" and res.text or nil, 160)
			or nil
		record({
			event = "end",
			subagent_id = session_id,
			name = name,
			label = label or (task and task.label) or name or session_id,
			type = agent_type or (task and task.type),
			status = status,
			started_at_ms = t0,
			ended_at_ms = ended_at_ms,
			duration_ms = math.max(0, ended_at_ms - t0),
			tool_count = tool_count,
			tokens = tokens,
			error = err_msg,
			summary = summary,
			suppress_summary = suppress_summary or nil,
		}, owner)
	end
	-- `add_record` dispatches `session/recorded` before it returns. Wake `end` waiters as soon as
	-- the entry is committed, so a later listener that waits on this subagent cannot deadlock.
	ctx:on("session/recorded", function(ev)
		local entry = type(ev) == "table" and type(ev.entry) == "table" and ev.entry or nil
		local d = entry and entry.kind == "subagent" and type(entry.data) == "table" and entry.data or nil
		local writing = d and d.event == "end" and end_writing[d.subagent_id] or nil
		if writing and not writing.committed then
			writing.committed = true
			for _, tx in ipairs(writing.waiters) do
				tx:send(true)
			end
			writing.waiters = {}
		end
	end, { prepend = true })
	local function render_subagent_entry(entry, expanded)
		local d = type(entry) == "table" and type(entry.data) == "table" and entry.data or nil
		if not d or d.event ~= "end" or d.suppress_summary == true then
			return nil
		end
		if d.subagent_id and entry.entry_id then
			local prev = rendered_end_entries[d.subagent_id]
			if prev and prev ~= entry.entry_id then
				return nil
			end
			rendered_end_entries[d.subagent_id] = entry.entry_id
		end
		local st = d.status or "completed"
		local ok = st == "completed"
		local sym = ok and "✓" or "✗"
		local hl = ok and "MareSuccess" or "MareError"
		local lbl = first_line_sanitized(d.label or d.name or d.subagent_id or T("subagent"), 48) or T("subagent")
		local spans = {
			ui.Span(sym .. " " .. T("Agent") .. " "):hl(hl),
			ui.Span(lbl):hl("MareTitle"),
		}
		if d.type and d.type ~= "" then
			spans[#spans + 1] = ui.Span(" [" .. tostring(d.type) .. "]"):hl("MareDim")
		end
		if not ok then
			spans[#spans + 1] = ui.Span(" " .. status_word(st)):hl("MareError")
		end
		local parts = {}
		local tc = tonumber(d.tool_count)
		if tc and tc > 0 then
			local n = math.floor(tc)
			parts[#parts + 1] = n == 1 and T("{count} tool", { count = n }) or T("{count} tools", { count = n })
		end
		if tonumber(d.tokens) and tonumber(d.tokens) > 0 then
			parts[#parts + 1] = fmt_tok_count(d.tokens)
		end
		local dur_ms = tonumber(d.duration_ms)
			or (tonumber(d.ended_at_ms) and tonumber(d.started_at_ms) and (tonumber(d.ended_at_ms) - tonumber(
				d.started_at_ms
			)))
			or nil
		if dur_ms ~= nil then
			parts[#parts + 1] = fmt_dur_ms(dur_ms)
		end
		if not ok and d.error and d.error ~= "" then
			parts[#parts + 1] = first_line_sanitized(d.error, 60)
		end
		if #parts > 0 then
			spans[#spans + 1] = ui.Span(" · " .. table.concat(parts, " · ")):hl("MareDim")
		end
		local line = ui.Line(spans)
		if not expanded then
			return line
		end
		local detail = (not ok and d.error) or d.summary
		if detail and detail ~= "" then
			return ui.Lines({
				line,
				ui.Indent("  ", ui.Line({ ui.Span(detail):hl(ok and "MareMuted" or "MareError") })),
			})
		end
		return line
	end
	ctx:inject({ "ui" }, function(c)
		c.ui:register_entry_renderer("subagent", {
			compact = function(e)
				return render_subagent_entry(e, false)
			end,
			expanded = function(e)
				return render_subagent_entry(e, true)
			end,
		})
	end)
	ctx:on("session/new", reset_session_state)
	ctx:on("session/changed", function()
		if not owner_active(session_owner) then
			reset_session_state()
		elseif not owner_active(state.lost_owner) then
			reset_lost_state()
		end
	end)
	local function find_lost(ref)
		if type(ref) ~= "string" then
			return nil
		end
		if not owner_active(state.lost_owner) then
			reset_lost_state()
			return nil
		end
		if state.lost[ref] then
			return state.lost[ref]
		end
		for _, id in ipairs(state.lost_order) do
			if state.lost[id].name == ref then
				return state.lost[id]
			end
		end
	end
	local function lost_wait(info)
		return {
			subagent_id = info.subagent_id,
			status = "interrupted",
			timed_out = false,
			error = lib.structured_error("subagent was stopped when the previous mare process exited", "interrupted"),
			error_kind = "interrupted",
		}
	end
	local function with_lost(list)
		local seen, out = {}, {}
		for _, item in ipairs(list) do
			seen[item.subagent_id] = true
			out[#out + 1] = item
		end
		if not owner_active(state.lost_owner) then
			reset_lost_state()
			return out
		end
		for _, id in ipairs(state.lost_order) do
			if not seen[id] then
				out[#out + 1] = lib.copy_deep(state.lost[id])
			end
		end
		return out
	end
	local function transcript_paths(session)
		local ok, children = pcall(session.children, session)
		local paths = {}
		if ok and type(children) == "table" then
			for _, entry in ipairs(children) do
				if type(entry.name) == "string" and type(entry.path) == "string" then
					paths[#paths + 1] = entry
				end
			end
		end
		return function(id)
			for _, entry in ipairs(paths) do
				if entry.name:find(id, 1, true) then
					return entry.path
				end
			end
		end
	end

	return {
		now_ms = now_ms,
		record = record,
		end_writing = end_writing,
		supersede_watcher = supersede_watcher,
		capture_owner = capture_owner,
		current_owner_matches = current_owner_matches,
		current_session_owner = current_session_owner,
		reset_session_state = reset_session_state,
		begin_subagent_record = begin_subagent_record,
		finish_subagent_record = finish_subagent_record,
		find_lost = find_lost,
		lost_wait = lost_wait,
		with_lost = with_lost,
		transcript_paths = transcript_paths,
	}
end
