-- ui.working_status: who owns the working line and what it says: the turn's label, an
-- external `mare.ui.working` call, a child approval waiting, and the running / waiting
-- subagent counts; part of the `ui` plugin, constructed by ui.transcript, which passes its
-- per-turn `cur` (base_working, out_chars) and its event `on`.
local T = mare.i18n.bind("ui")

return function(deps)
	local ctx, U, cur, on = deps.ctx, deps.U, deps.cur, deps.on
	-- Fallback subagent/approval tracking only when the `tasks` service is not loaded
	-- (e.g., stripped unit-test hosts).
	local has_tasks = false
	local live_subagents = {} -- subagent_id -> true
	local asking_approval = nil -- { subagent_id?, name, request_id }
	local queued_approval_ids = {} -- list of subagent_id|false
	local function trim_non_empty(v)
		local s = type(v) == "string" and v:match("^%s*(.-)%s*$") or ""
		return s ~= "" and s or nil
	end
	local function subagent_name_of(o)
		return type(o) == "table"
				and (trim_non_empty(o.label) or trim_non_empty(o.name) or trim_non_empty(o.agent_id) or trim_non_empty(
					o.subagent_id
				))
			or "subagent"
	end
	local function resolve_subagent_name(id_or_name)
		local key = trim_non_empty(id_or_name)
		if not key then
			return nil
		end
		if mare.subagent and mare.subagent.get then
			local ok, info = pcall(mare.subagent.get, key)
			if ok and type(info) == "table" then
				return subagent_name_of(info)
			end
		end
		return key
	end
	local function format_counts_detail(waiting_n, running_n)
		if waiting_n > 0 and running_n > 0 then
			return T("{waiting} waiting · {running} running", { waiting = waiting_n, running = running_n })
		elseif waiting_n > 1 then
			return T("{count} waiting for approval", { count = waiting_n })
		elseif running_n > 1 then
			return T("{count} subagents running", { count = running_n })
		end
		return nil
	end
	local function subagent_counts_detail()
		local tasks_svc = has_tasks and type(ctx.get) == "function" and ctx:get("tasks") or nil
		if has_tasks and tasks_svc and tasks_svc.counts then
			local running_n, waiting_n = tasks_svc:counts()
			local asking = tasks_svc.active_approval and tasks_svc:active_approval() or nil
			local q = tasks_svc.approval_queue and tasks_svc:approval_queue() or {}
			if asking and waiting_n == 0 then
				waiting_n = 1 + #q
			end
			return format_counts_detail(waiting_n, running_n)
		end
		local waiting_ids, waiting_n = {}, 0
		if asking_approval then
			waiting_n = 1
			if asking_approval.subagent_id then
				waiting_ids[asking_approval.subagent_id] = true
			end
		end
		for _, sid in ipairs(queued_approval_ids) do
			if not (sid and waiting_ids[sid]) then
				waiting_n = waiting_n + 1
				if sid then
					waiting_ids[sid] = true
				end
			end
		end
		local running_n = 0
		for id in pairs(live_subagents) do
			if not waiting_ids[id] then
				running_n = running_n + 1
			end
		end
		return format_counts_detail(waiting_n, running_n)
	end

	local raw_working = U.working
	local external_working_state = nil -- { label = any, detail = any, opts = any }
	local internal_working_call = false
	local working_owner = nil -- nil | "turn" | "external" | "approval"
	local refresh_working

	local function set_owned_working(label, detail, opts)
		internal_working_call = true
		local ok, err = pcall(raw_working, label, detail, opts)
		internal_working_call = false
		if not ok then
			error(err, 0)
		end
	end

	U.working = function(label, detail, opts)
		if not internal_working_call then
			if label ~= nil then
				external_working_state = { label = label, detail = detail, opts = opts }
				working_owner = "external"
				return raw_working(label, detail, opts)
			end
			external_working_state = nil
			if working_owner == "external" then
				working_owner = nil
			end
			local res = raw_working(nil, detail, opts)
			if refresh_working then
				refresh_working()
			end
			return res
		end
		return raw_working(label, detail, opts)
	end
	if type(ctx.effect) == "function" then
		ctx:effect(function()
			return function()
				U.working = raw_working
			end
		end)
	end

	local function apply_working(label, background, extra_detail)
		local tokens = cur.out_chars // 4
		local detail_parts = {}
		if extra_detail and extra_detail ~= "" then
			detail_parts[#detail_parts + 1] = extra_detail
		end
		if tokens > 0 then
			detail_parts[#detail_parts + 1] = T("↓ ~{tokens} tokens", {
				tokens = tokens >= 1000 and ("%.1fk"):format(tokens / 1000) or tostring(tokens),
			})
		end
		local detail = #detail_parts > 0 and table.concat(detail_parts, " · ") or nil
		set_owned_working(label, detail, background and { background = true } or nil)
	end

	local function active_child_approval_label()
		local tasks_svc = has_tasks and type(ctx.get) == "function" and ctx:get("tasks") or nil
		if has_tasks and tasks_svc and tasks_svc.active_approval then
			local asking = tasks_svc:active_approval()
			return asking and asking.label or nil
		end
		return asking_approval and asking_approval.name or nil
	end

	refresh_working = function()
		local approval_lbl = active_child_approval_label()
		if cur.base_working then
			working_owner = "turn"
			if approval_lbl then
				apply_working(
					T("{label} · Waiting for approval", { label = approval_lbl }),
					false,
					subagent_counts_detail()
				)
				return
			end
			local lbl = type(cur.base_working.label) == "function" and cur.base_working.label()
				or cur.base_working.label
			apply_working(lbl, cur.base_working.background, subagent_counts_detail())
			return
		end
		if external_working_state then
			if working_owner ~= "external" then
				working_owner = "external"
				set_owned_working(
					external_working_state.label,
					external_working_state.detail,
					external_working_state.opts
				)
			end
			return
		end
		if approval_lbl then
			working_owner = "approval"
			apply_working(
				T("{label} · Waiting for approval", { label = approval_lbl }),
				false,
				subagent_counts_detail()
			)
			return
		end
		if working_owner ~= nil then
			working_owner = nil
			set_owned_working(nil)
		end
	end

	local function working(label, background)
		cur.base_working = { label = label, background = background }
		refresh_working()
	end

	if type(ctx.inject) == "function" then
		ctx:inject({ "tasks" }, function(tasks_ctx)
			has_tasks = true
			local tasks_svc = tasks_ctx and tasks_ctx.tasks
			local unsub = tasks_svc and tasks_svc.on_redraw and tasks_svc:on_redraw(refresh_working) or nil
			refresh_working()
			return function()
				has_tasks = false
				if unsub then
					unsub()
				end
			end
		end)
	end

	on("tasks/changed", function()
		refresh_working()
	end)

	on("locale/changed", function()
		refresh_working()
	end)

	on("subagent/started", function(ev)
		if has_tasks then
			return
		end
		if type(ev) == "table" and ev.subagent_id and not live_subagents[ev.subagent_id] then
			live_subagents[ev.subagent_id] = true
			refresh_working()
		end
	end)

	on("subagent/completed", function(ev)
		if has_tasks then
			return
		end
		if type(ev) == "table" and ev.subagent_id then
			live_subagents[ev.subagent_id] = nil
			if asking_approval and asking_approval.subagent_id == ev.subagent_id then
				asking_approval = nil
			end
			refresh_working()
		end
	end)

	on("agent/child-approval", function(ev)
		if has_tasks then
			return
		end
		if type(ev) == "table" then
			local o = type(ev.origin) == "table" and ev.origin or {}
			asking_approval = {
				subagent_id = o.subagent_id,
				name = subagent_name_of(o),
				request_id = ev.request_id,
			}
			refresh_working()
		end
	end)

	on("agent/approval-queue", function(ev)
		if has_tasks then
			return
		end
		queued_approval_ids = {}
		for i, o in ipairs(type(ev) == "table" and ev.pending or {}) do
			queued_approval_ids[i] = (type(o) == "table" and o.subagent_id) or false
		end
		refresh_working()
	end)

	on("pipeline/approval-decided", function(ev)
		if has_tasks then
			return
		end
		local req_id = type(ev) == "table" and ev.child_approval_id or nil
		if asking_approval and asking_approval.request_id ~= nil and req_id == asking_approval.request_id then
			asking_approval = nil
			refresh_working()
		end
	end)

	return {
		working = working,
		refresh_working = refresh_working,
		trim_non_empty = trim_non_empty,
		resolve_subagent_name = resolve_subagent_name,
	}
end
