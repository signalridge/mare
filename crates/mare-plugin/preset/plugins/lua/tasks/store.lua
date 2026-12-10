-- tasks.store: authoritative session- and epoch-scoped live task state for subagents,
-- workflow runs, approval waiting state, and cumulative child metrics.
return function(ctx, svc)
	local lib = require("mare_lib")
	local M = {}

	local tasks_by_id = {} -- id -> internal task record
	local order = {} -- insertion order of task ids
	local subagent_index = {} -- subagent_id -> task id
	local asking = nil -- { subagent_id?, label?, parent_session_id?, parent_session_epoch? }
	local asking_request_id = nil
	local queue = {} -- pending approval origins
	local changed_listeners = {}
	local progress_listeners = {}
	local redraw_listeners = {}
	local dock_focused = false

	local cur_sid, cur_epoch = nil, nil
	local function refresh_session_identity()
		local info = svc.session and svc.session:info()
		if type(info) == "table" then
			cur_sid = info.session_id
			cur_epoch = info.session_epoch
		end
	end
	refresh_session_identity()

	local function is_terminal(status)
		return status == "completed" or status == "failed" or status == "cancelled" or status == "interrupted"
	end

	local TASKS_CARRY = "tasks.carry"
	local kernel = ctx.kernel
	local function reload_generation()
		return kernel and kernel.reload_generation and kernel:reload_generation() or 0
	end
	local carried = type(mare.g) == "table" and mare.g[TASKS_CARRY] or nil
	if type(mare.g) == "table" then
		mare.g[TASKS_CARRY] = nil
	end
	if type(carried) ~= "table" or carried.generation ~= reload_generation() then
		carried = nil
	end
	if ctx.effect then
		ctx:effect(function()
			return function()
				local snap = {}
				local any = false
				for _, id in ipairs(order) do
					local t = tasks_by_id[id]
					if t and not is_terminal(t.status) and type(t.subagent_id) == "string" and t.subagent_id ~= "" then
						snap[t.subagent_id] = {
							started_at_ms = t.started_at_ms,
							tool_count = t.tool_count,
							tokens = t.tokens,
							last_action = t.last_action,
							type = t.type,
							label = t.label,
							description = t.description,
							run_id = t.run_id,
							seq = t.seq,
						}
						any = true
					end
				end
				if any and type(mare.g) == "table" then
					mare.g[TASKS_CARRY] = {
						generation = reload_generation(),
						session_id = cur_sid,
						tasks = snap,
					}
				end
			end
		end, "tasks carry")
	end

	local function trim_non_empty(v)
		if type(v) ~= "string" then
			return nil
		end
		local s = v:match("^%s*(.-)%s*$")
		return s ~= "" and s or nil
	end

	local function now_ms()
		return mare.task.now()
	end

	local function belongs(ev)
		if type(ev) ~= "table" then
			return true
		end
		if ev.parent_session_id ~= nil and cur_sid ~= nil and ev.parent_session_id ~= cur_sid then
			return false
		end
		if ev.parent_session_epoch ~= nil and cur_epoch ~= nil and ev.parent_session_epoch ~= cur_epoch then
			return false
		end
		return true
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

	local function aggregate_descendants(t)
		local tc = t.tool_count or 0
		local tok = t.tokens or 0
		if t.kind == "workflow" then
			local c_tc, c_tok = 0, 0
			for _, cid in ipairs(order) do
				local child = tasks_by_id[cid]
				if child and child.parent_id == t.id then
					local child_tc, child_tok = aggregate_descendants(child)
					c_tc = c_tc + child_tc
					c_tok = c_tok + child_tok
				end
			end
			tc = math.max(tc, c_tc)
			tok = math.max(tok, c_tok)
		end
		return tc, tok
	end

	local PUBLIC_FIELDS = {
		"kind",
		"type",
		"label",
		"description",
		"status",
		"parent_id",
		"run_id",
		"seq",
		"phase",
		"subagent_id",
		"session_id",
		"started_at_ms",
		"ended_at_ms",
		"tool_count",
		"tokens",
		"last_action",
		"summary",
		"error",
		"waiting",
		"waiting_reason",
	}

	local function public_task(t)
		if not t then
			return nil
		end
		local out = { task_id = t.id }
		for _, k in ipairs(PUBLIC_FIELDS) do
			if t[k] ~= nil then
				out[k] = t[k]
			end
		end
		local tc, tok = aggregate_descendants(t)
		out.tool_count = tc
		out.tokens = tok
		out.metrics = {
			tool_count = tc,
			tokens = tok,
			last_action = t.last_action,
			waiting_place = t._waiting_place,
		}
		if type(t.meta) == "table" then
			out.meta = lib.copy_deep(t.meta)
		end
		return out
	end

	local function public_list(opts)
		local out = {}
		local want_parent = opts and opts.parent_id or nil
		local want_kind = opts and opts.kind or nil
		local include_finished = opts == nil or opts.include_finished ~= false
		for _, id in ipairs(order) do
			local t = tasks_by_id[id]
			if t then
				if
					(want_parent == nil or t.parent_id == want_parent)
					and (want_kind == nil or t.kind == want_kind)
					and (include_finished or not is_terminal(t.status))
				then
					out[#out + 1] = public_task(t)
				end
			end
		end
		return out
	end

	local function notify_listeners(list, arg)
		for _, fn in ipairs(list) do
			pcall(fn, arg)
		end
	end

	local function emit_changed(action, task)
		local pub = task and public_task(task) or nil
		local snap = public_list({ include_finished = true })
		ctx.bus:emit("tasks/changed", {
			action = action,
			task = pub,
			tasks = { data = snap },
		})
		notify_listeners(changed_listeners, { action = action, task = pub })
		notify_listeners(redraw_listeners, { immediate = true, reason = action })
	end

	local function emit_progress(t)
		local payload = {
			task_id = t.id,
			tool_count = t.tool_count or 0,
			tokens = t.tokens or 0,
			last_action = t.last_action,
			phase = t.phase,
		}
		ctx.bus:emit("tasks/progress", payload)
		notify_listeners(progress_listeners, payload)
		notify_listeners(redraw_listeners, { immediate = false, reason = "progress" })
	end

	local function recompute_approvals()
		local wait_order = {}
		local current_asking = asking and belongs(asking)
		if current_asking then
			wait_order[1] = asking
		end
		for _, o in ipairs(queue) do
			if belongs(o) then
				wait_order[#wait_order + 1] = o
			end
		end
		for _, id in ipairs(order) do
			local t = tasks_by_id[id]
			if t then
				if t._manual_waiting == true and not is_terminal(t.status) then
					t.waiting = true
					t.waiting_reason = t._manual_waiting_reason
				else
					t.waiting = false
					t.waiting_reason = nil
				end
				t._waiting_place = nil
			end
		end
		for i, o in ipairs(wait_order) do
			local sid = type(o) == "table" and o.subagent_id or nil
			local tid = sid and subagent_index[sid] or nil
			local t = tid and tasks_by_id[tid] or nil
			if t and not is_terminal(t.status) then
				local place = current_asking and (i - 1) or i
				t.waiting = true
				t._waiting_place = place
				t.waiting_reason = place == 0 and "Waiting for approval"
					or ("Waiting for approval (#" .. tostring(place) .. ")")
			end
		end
	end

	local function merge_child_fields(dst, src)
		if src.started_at_ms and (not dst.started_at_ms or src.started_at_ms < dst.started_at_ms) then
			dst.started_at_ms = src.started_at_ms
		end
		if src.type and not dst.type then
			dst.type = src.type
		end
		if src.last_action and not dst.last_action then
			dst.last_action = src.last_action
		end
		dst.tool_count = math.max(dst.tool_count or 0, src.tool_count or 0)
		dst.tokens = math.max(dst.tokens or 0, src.tokens or 0)
		if src.waiting then
			dst.waiting = true
			dst.waiting_reason = src.waiting_reason
			dst._waiting_place = src._waiting_place
		end
		if is_terminal(src.status) and not is_terminal(dst.status) then
			dst.status = src.status
			dst.ended_at_ms = src.ended_at_ms or dst.ended_at_ms or now_ms()
			dst.error = src.error or dst.error
			dst.summary = src.summary or dst.summary
			dst.waiting = false
			dst.waiting_reason = nil
			dst._waiting_place = nil
		end
	end

	local function bind_subagent_locked(task, subagent_id)
		if type(subagent_id) ~= "string" or subagent_id == "" then
			return
		end
		task.subagent_id = subagent_id
		task.session_id = task.session_id or subagent_id
		local existing_id = subagent_index[subagent_id]
		if existing_id and existing_id ~= task.id then
			local auto = tasks_by_id[existing_id]
			if auto and auto._auto then
				merge_child_fields(task, auto)
				tasks_by_id[existing_id] = nil
				for i, oid in ipairs(order) do
					if oid == existing_id then
						table.remove(order, i)
						break
					end
				end
			end
		end
		subagent_index[subagent_id] = task.id
	end

	local function reset_session()
		local had_state = next(tasks_by_id) ~= nil or #order > 0 or asking ~= nil or #queue > 0
		refresh_session_identity()
		tasks_by_id = {}
		order = {}
		subagent_index = {}
		asking = nil
		asking_request_id = nil
		queue = {}
		dock_focused = false
		if had_state then
			emit_changed("reset", nil)
		else
			notify_listeners(changed_listeners, { action = "reset", task = nil })
			notify_listeners(redraw_listeners, { immediate = true, reason = "reset" })
		end
	end

	local hydrate_running_subagents
	ctx:on("session/new", function()
		carried = nil
		reset_session()
	end)
	ctx:on("session/loaded", function()
		local prev_sid = cur_sid
		reset_session()
		if carried and (cur_sid == carried.session_id or prev_sid == carried.session_id) then
			hydrate_running_subagents()
		else
			carried = nil
		end
	end)
	ctx:on("reload/completed", function()
		carried = nil
	end)
	ctx:on("session/started", function(data, ev)
		local prev_sid, prev_ep = cur_sid, cur_epoch
		local sid = type(data) == "table" and data.session_id or nil
		local ep = type(ev) == "table" and ev.session_epoch or nil
		refresh_session_identity()
		if sid then
			cur_sid = sid
		end
		if ep then
			cur_epoch = ep
		end
		local sid_changed = prev_sid ~= nil and cur_sid ~= nil and cur_sid ~= prev_sid
		local had_state = next(tasks_by_id) ~= nil or #order > 0 or asking ~= nil or #queue > 0
		if sid_changed or (prev_ep ~= nil and cur_epoch ~= nil and cur_epoch ~= prev_ep and had_state) then
			reset_session()
		end
	end)
	ctx:on("session/changed", function(data, ev)
		local prev_sid, prev_ep = cur_sid, cur_epoch
		local sid = type(data) == "table" and data.session_id or nil
		local ep = type(ev) == "table" and ev.session_epoch or nil
		refresh_session_identity()
		if sid then
			cur_sid = sid
		end
		if ep then
			cur_epoch = ep
		end
		if cur_sid ~= prev_sid or cur_epoch ~= prev_ep then
			reset_session()
		end
	end)

	local function workflow_parent_by_run(run_id)
		if not run_id then
			return nil
		end
		for _, id in ipairs(order) do
			local existing = tasks_by_id[id]
			if
				existing
				and existing.kind == "workflow"
				and existing.run_id == run_id
				and not is_terminal(existing.status)
			then
				return existing.id
			end
		end
		return nil
	end

	local function upsert_running_subagent(ev, emit_events)
		if type(ev) ~= "table" or type(ev.subagent_id) ~= "string" or ev.subagent_id == "" then
			return nil
		end
		if not belongs(ev) then
			return nil
		end
		local sid = ev.subagent_id
		local existing_id = subagent_index[sid]
		if existing_id and tasks_by_id[existing_id] then
			local t = tasks_by_id[existing_id]
			if ev.type and not t.type then
				t.type = trim_non_empty(ev.type)
			end
			if ev.run_id and not t.run_id then
				t.run_id = trim_non_empty(ev.run_id)
			end
			if ev.seq and not t.seq then
				t.seq = ev.seq
			end
			if t.parent_id == nil and t.run_id then
				t.parent_id = workflow_parent_by_run(t.run_id)
			end
			if emit_events then
				recompute_approvals()
				emit_changed("updated", t)
			end
			return t
		end
		local carried_entry = carried and type(carried.tasks) == "table" and carried.tasks[sid] or nil
		local started_at = (carried_entry and tonumber(carried_entry.started_at_ms))
			or tonumber(ev.started_at_ms)
			or now_ms()
		local run_id = trim_non_empty(ev.run_id) or (carried_entry and carried_entry.run_id)
		local parent_id = workflow_parent_by_run(run_id)
		local id = "subagent:" .. sid
		local label = trim_non_empty(ev.label)
			or trim_non_empty(ev.name)
			or trim_non_empty(ev.task)
			or trim_non_empty(ev.agent_id)
			or (carried_entry and carried_entry.label)
			or sid
		local t = {
			id = id,
			parent_id = parent_id,
			kind = "subagent",
			type = trim_non_empty(ev.type) or (carried_entry and carried_entry.type),
			label = label,
			description = trim_non_empty(ev.task) or (carried_entry and carried_entry.description),
			status = "running",
			run_id = run_id,
			seq = ev.seq or (carried_entry and carried_entry.seq),
			subagent_id = sid,
			session_id = sid,
			started_at_ms = started_at,
			tool_count = carried_entry and tonumber(carried_entry.tool_count) or 0,
			tokens = carried_entry and tonumber(carried_entry.tokens) or 0,
			last_action = carried_entry and carried_entry.last_action or nil,
			waiting = false,
			_auto = true,
		}
		tasks_by_id[id] = t
		order[#order + 1] = id
		subagent_index[sid] = id
		if emit_events then
			recompute_approvals()
			emit_changed("started", t)
		end
		return t
	end

	local function ensure_waiting_target(o)
		local sid = type(o) == "table" and o.subagent_id or nil
		if type(sid) == "string" and sid ~= "" and belongs(o) and not subagent_index[sid] then
			upsert_running_subagent(o, false)
		end
	end

	-- Hydrate any live running subagents that started before `tasks` was enabled/reloaded.
	hydrate_running_subagents = function()
		if not (mare.subagent and mare.subagent.list) then
			return
		end
		local ok_list, running = pcall(mare.subagent.list)
		if ok_list and type(running) == "table" then
			for _, info in ipairs(running) do
				if type(info) == "table" and info.status == "running" then
					if info.parent_session_id == nil or cur_sid == nil or info.parent_session_id == cur_sid then
						upsert_running_subagent(info, false)
					end
				end
			end
		end
	end
	hydrate_running_subagents()

	ctx:on("subagent/started", function(ev)
		upsert_running_subagent(ev, true)
	end)

	ctx:on("subagent/progress", function(ev)
		if type(ev) ~= "table" or type(ev.subagent_id) ~= "string" then
			return
		end
		if not belongs(ev) then
			return
		end
		local tid = subagent_index[ev.subagent_id]
		local t = tid and tasks_by_id[tid] or nil
		if not t or is_terminal(t.status) then
			return
		end
		local p = type(ev.progress) == "table" and ev.progress or {}
		local changed = false
		local tc = tonumber(p.tool_count)
		if tc and tc > (t.tool_count or 0) then
			t.tool_count = math.floor(tc)
			changed = true
		end
		local tok = tonumber(p.tokens)
		if tok and tok > (t.tokens or 0) then
			t.tokens = math.floor(tok)
			changed = true
		end
		local action = trim_non_empty(p.last_action) or trim_non_empty(p.message)
		if action and action ~= "idle" and action ~= t.last_action then
			t.last_action = action
			changed = true
		end
		if changed then
			emit_progress(t)
		end
	end)

	ctx:on("subagent/completed", function(ev)
		if type(ev) ~= "table" or type(ev.subagent_id) ~= "string" then
			return
		end
		if not belongs(ev) then
			return
		end
		local sid = ev.subagent_id
		if asking and asking.subagent_id == sid then
			asking = nil
		end
		local tid = subagent_index[sid]
		local t = tid and tasks_by_id[tid] or nil
		if not t or is_terminal(t.status) then
			recompute_approvals()
			return
		end
		local fs = type(ev.final_status) == "table" and ev.final_status or {}
		local fs_tc = tonumber(fs.tool_count)
		if fs_tc then
			t.tool_count = math.max(t.tool_count or 0, math.floor(fs_tc))
		end
		local final_tok = math.max(tonumber(fs.tokens) or 0, sum_usage_tokens(ev.usage))
		if final_tok > 0 then
			t.tokens = math.max(t.tokens or 0, math.floor(final_tok))
		end
		local status = ev.status
		if status ~= "completed" and status ~= "failed" and status ~= "cancelled" and status ~= "interrupted" then
			status = ev.error and "failed" or "completed"
		end
		t.status = status
		t.ended_at_ms = now_ms()
		t._cancelling = nil
		t.waiting = false
		t.waiting_reason = nil
		t._waiting_place = nil
		t._manual_waiting = nil
		t._manual_waiting_reason = nil
		if ev.error ~= nil then
			local emsg = lib.error_message(ev.error)
			if type(emsg) == "string" and emsg ~= "" then
				t.error = mare.text.sanitize(emsg):match("^[^\r\n]+") or emsg
			end
		end
		if type(ev.text) == "string" and ev.text ~= "" and not t.summary then
			t.summary = mare.text.sanitize(ev.text):match("^[^\r\n]+")
		end
		recompute_approvals()
		emit_changed("finished", t)
	end)

	ctx:on("agent/child-approval", function(ev)
		if type(ev) ~= "table" then
			return
		end
		asking = type(ev.origin) == "table" and ev.origin or {}
		asking_request_id = ev.request_id
		ensure_waiting_target(asking)
		recompute_approvals()
		notify_listeners(redraw_listeners, { immediate = true, reason = "approval" })
	end)

	ctx:on("agent/approval-queue", function(ev)
		queue = type(ev) == "table" and type(ev.pending) == "table" and ev.pending or {}
		for _, o in ipairs(queue) do
			ensure_waiting_target(o)
		end
		recompute_approvals()
		notify_listeners(redraw_listeners, { immediate = true, reason = "approval_queue" })
	end)

	ctx:on("pipeline/approval-decided", function(ev)
		local req_id = type(ev) == "table" and ev.child_approval_id or nil
		if asking and asking_request_id ~= nil and req_id == asking_request_id then
			asking = nil
			asking_request_id = nil
			recompute_approvals()
			notify_listeners(redraw_listeners, { immediate = true, reason = "approval_decided" })
		end
	end)

	function M.list(_, _, opts)
		return { data = public_list(opts) }
	end

	function M.get(_, _, task_id)
		local t = tasks_by_id[task_id]
		if not t then
			lib.fail("tasks.unknown_task", "unknown task: " .. tostring(task_id))
		end
		return public_task(t)
	end

	function M.register(_, caller, spec)
		local id = spec.task_id or spec.id
		if tasks_by_id[id] then
			lib.fail("tasks.duplicate_task", "duplicate task: " .. tostring(id))
		end
		if spec.parent_id ~= nil and not tasks_by_id[spec.parent_id] then
			lib.fail("tasks.invalid_parent", "unknown parent task: " .. tostring(spec.parent_id))
		end
		local cbs = type(spec.callbacks) == "table" and spec.callbacks or {}
		local t = {
			id = id,
			kind = spec.kind,
			type = trim_non_empty(spec.type),
			label = spec.label,
			description = trim_non_empty(spec.description),
			status = "running",
			parent_id = spec.parent_id,
			run_id = trim_non_empty(spec.run_id),
			seq = spec.seq,
			phase = trim_non_empty(spec.phase),
			subagent_id = nil,
			session_id = nil,
			started_at_ms = spec.started_at_ms or now_ms(),
			tool_count = tonumber(spec.tool_count) or 0,
			tokens = tonumber(spec.tokens) or 0,
			last_action = trim_non_empty(spec.last_action),
			waiting = false,
			_non_cancellable = spec.cancellable == false or nil,
			meta = type(spec.meta) == "table" and lib.copy_deep(spec.meta) or nil,
			_callbacks = {
				cancel = spec.cancel or cbs.cancel,
				open = spec.open or cbs.open,
				steer = spec.steer or cbs.steer,
			},
			_auto = false,
		}
		tasks_by_id[id] = t
		order[#order + 1] = id
		if type(spec.subagent_id) == "string" and spec.subagent_id ~= "" then
			bind_subagent_locked(t, spec.subagent_id)
		end
		if t.kind == "workflow" and t.run_id then
			for _, child_id in ipairs(order) do
				local child = tasks_by_id[child_id]
				if child and child.id ~= id and child.parent_id == nil and child.run_id == t.run_id then
					child.parent_id = id
				end
			end
		end
		recompute_approvals()
		emit_changed("started", t)

		local released = false
		return lib.owned(caller, function()
			if released then
				return
			end
			released = true
			local cur = tasks_by_id[id]
			if cur then
				cur._callbacks = nil
				if not is_terminal(cur.status) then
					cur.status = "cancelled"
					cur.ended_at_ms = now_ms()
					cur.waiting = false
					cur.waiting_reason = nil
					cur._waiting_place = nil
					emit_changed("finished", cur)
				end
			end
		end, "task " .. tostring(id))
	end

	function M.update(_, _, spec)
		local id = spec.task_id or spec.id
		local t = tasks_by_id[id]
		if not t then
			lib.fail("tasks.unknown_task", "unknown task: " .. tostring(id))
		end
		if is_terminal(t.status) then
			return public_task(t)
		end
		local structural = false
		local progress = false
		for _, k in ipairs({ "label", "description", "type", "phase", "summary" }) do
			if spec[k] ~= nil and t[k] ~= spec[k] then
				t[k] = spec[k]
				if k == "phase" then
					progress = true
				else
					structural = true
				end
			end
		end
		if spec.waiting ~= nil then
			if spec.waiting == true then
				t._manual_waiting = true
				t._manual_waiting_reason = spec.waiting_reason or t._manual_waiting_reason
			else
				t._manual_waiting = nil
				t._manual_waiting_reason = nil
			end
			local was_waiting = t.waiting
			local was_reason = t.waiting_reason
			recompute_approvals()
			if t.waiting ~= was_waiting or t.waiting_reason ~= was_reason then
				structural = true
			end
		elseif spec.waiting_reason ~= nil and t._manual_waiting then
			t._manual_waiting_reason = spec.waiting_reason
			local was_waiting = t.waiting
			local was_reason = t.waiting_reason
			recompute_approvals()
			if t.waiting ~= was_waiting or t.waiting_reason ~= was_reason then
				structural = true
			end
		end
		if spec.subagent_id ~= nil and t.subagent_id ~= spec.subagent_id then
			bind_subagent_locked(t, spec.subagent_id)
			recompute_approvals()
			structural = true
		end
		if type(spec.meta) == "table" then
			t.meta = lib.copy_deep(spec.meta)
			structural = true
		end
		local spec_tc = tonumber(spec.tool_count)
		if spec_tc and spec_tc >= (t.tool_count or 0) then
			local v = math.floor(spec_tc)
			if v ~= t.tool_count then
				t.tool_count = v
				progress = true
			end
		end
		local spec_tok = tonumber(spec.tokens)
		if spec_tok and spec_tok >= (t.tokens or 0) then
			local v = math.floor(spec_tok)
			if v ~= t.tokens then
				t.tokens = v
				progress = true
			end
		end
		if spec.last_action ~= nil and spec.last_action ~= t.last_action then
			t.last_action = spec.last_action
			progress = true
		end
		if spec.status ~= nil and spec.status ~= t.status then
			if is_terminal(spec.status) then
				return M.finish(nil, nil, spec)
			end
		end
		if structural then
			emit_changed("updated", t)
		elseif progress then
			emit_progress(t)
		end
		return public_task(t)
	end

	function M.finish(_, _, task_id_or_spec, status, opts)
		local spec
		if type(task_id_or_spec) == "table" then
			spec = task_id_or_spec
		else
			spec = type(opts) == "table" and lib.copy_deep(opts) or {}
			spec.task_id = task_id_or_spec
			spec.status = status
		end
		local id = spec.task_id or spec.id
		local t = tasks_by_id[id]
		if not t then
			lib.fail("tasks.unknown_task", "unknown task: " .. tostring(id))
		end
		if is_terminal(t.status) then
			return public_task(t)
		end
		local st = spec.status
		if not is_terminal(st) then
			st = "completed"
		end
		t.status = st
		t.ended_at_ms = spec.ended_at_ms or now_ms()
		t._cancelling = nil
		t.waiting = false
		t.waiting_reason = nil
		t._waiting_place = nil
		t._manual_waiting = nil
		t._manual_waiting_reason = nil
		if spec.summary ~= nil then
			t.summary = spec.summary
		end
		if spec.error ~= nil then
			t.error = spec.error
		end
		local spec_tc = tonumber(spec.tool_count)
		if spec_tc then
			t.tool_count = math.max(t.tool_count or 0, math.floor(spec_tc))
		end
		local spec_tok = tonumber(spec.tokens)
		if spec_tok then
			t.tokens = math.max(t.tokens or 0, math.floor(spec_tok))
		end
		if spec.last_action ~= nil then
			t.last_action = spec.last_action
		end
		if type(spec.meta) == "table" then
			t.meta = lib.copy_deep(spec.meta)
		end
		recompute_approvals()
		emit_changed("finished", t)
		return public_task(t)
	end

	-- Internal helpers strictly for sibling modules inside `tasks` (dock.lua, view.lua)
	function M.internal_all()
		local out = {}
		for _, id in ipairs(order) do
			local t = tasks_by_id[id]
			if t then
				out[#out + 1] = t
			end
		end
		return out
	end

	function M.internal_get(id)
		return tasks_by_id[id]
	end

	function M.by_subagent(subagent_id)
		local tid = subagent_index[subagent_id]
		return tid and tasks_by_id[tid] or nil
	end

	-- Sanitized projections for sibling built-in plugins via `tasks` service contract (no `_`-fields).
	function M.bridge_all()
		local out = {}
		for _, id in ipairs(order) do
			local t = tasks_by_id[id]
			if t then
				out[#out + 1] = public_task(t)
			end
		end
		return mare.json.array(out)
	end

	function M.bridge_by_subagent(subagent_id)
		local tid = subagent_index[subagent_id]
		local t = tid and tasks_by_id[tid] or nil
		return t and public_task(t) or nil
	end

	function M.has_workflow_parent(subagent_id)
		local t = M.by_subagent(subagent_id)
		if not t then
			return false
		end
		return t.parent_id ~= nil and tasks_by_id[t.parent_id] ~= nil
	end

	function M.counts()
		local running, waiting, workflow_running = 0, 0, nil
		for _, id in ipairs(order) do
			local t = tasks_by_id[id]
			if t and not is_terminal(t.status) then
				if t.kind == "workflow" then
					workflow_running = workflow_running or t
				end
				if t.waiting then
					waiting = waiting + 1
				elseif t.kind == "subagent" then
					running = running + 1
				end
			end
		end
		return running, waiting, workflow_running
	end

	function M.bridge_counts()
		local running, waiting, workflow_running = M.counts()
		return running, waiting, workflow_running and public_task(workflow_running) or nil
	end

	function M.active_approval()
		if not (asking and belongs(asking)) then
			return nil
		end
		return {
			subagent_id = asking.subagent_id,
			label = trim_non_empty(asking.label)
				or trim_non_empty(asking.name)
				or trim_non_empty(asking.agent_id)
				or trim_non_empty(asking.subagent_id)
				or "subagent",
			request_id = asking_request_id,
		}
	end

	function M.approval_queue()
		local out = {}
		for _, o in ipairs(queue) do
			if belongs(o) then
				out[#out + 1] = o
			end
		end
		return mare.json.array(out)
	end

	function M.sync_approvals(asking_ev, pending_list, request_id)
		local next_asking = nil
		local next_req_id = nil
		if type(asking_ev) == "table" and belongs(asking_ev) then
			next_asking = lib.copy_deep(asking_ev)
			next_req_id = request_id
			ensure_waiting_target(next_asking)
		end
		local next_queue = {}
		if type(pending_list) == "table" then
			for _, o in ipairs(pending_list) do
				if type(o) == "table" and belongs(o) then
					local copy = lib.copy_deep(o)
					next_queue[#next_queue + 1] = copy
					ensure_waiting_target(copy)
				end
			end
		end
		asking = next_asking
		asking_request_id = next_req_id
		queue = next_queue
		recompute_approvals()
		notify_listeners(redraw_listeners, { immediate = true, reason = "approval_queue" })
	end

	function M.can_cancel(t)
		if not t or is_terminal(t.status) or t._cancelling or t._non_cancellable then
			return false
		end
		local has_cb = t._callbacks and type(t._callbacks.cancel) == "function"
		local has_sub = type(t.subagent_id) == "string"
			and t.subagent_id ~= ""
			and mare.subagent ~= nil
			and type(mare.subagent.cancel) == "function"
		return has_cb or has_sub
	end

	function M.set_cancelling(id, active)
		local t = tasks_by_id[id]
		if not t or is_terminal(t.status) then
			return
		end
		local next_val = active == true
		if (t._cancelling == true) == next_val then
			return
		end
		t._cancelling = next_val and true or nil
		emit_changed("updated", t)
	end

	function M.is_terminal(status)
		return is_terminal(status)
	end

	function M.aggregate_metrics(t)
		return aggregate_descendants(t)
	end

	function M.dock_focused()
		return dock_focused
	end

	function M.set_dock_focused(on)
		on = on == true
		if dock_focused == on then
			return
		end
		dock_focused = on
		notify_listeners(redraw_listeners, { immediate = true, reason = "focus" })
	end

	function M.on_redraw(fn)
		redraw_listeners[#redraw_listeners + 1] = fn
		local removed = false
		return function()
			if removed then
				return
			end
			removed = true
			for i = #redraw_listeners, 1, -1 do
				if redraw_listeners[i] == fn then
					table.remove(redraw_listeners, i)
					break
				end
			end
		end
	end

	return M
end
