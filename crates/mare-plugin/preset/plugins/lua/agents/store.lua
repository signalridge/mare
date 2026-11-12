-- agents.store: what /agents lists, as plain data (no UI). Three sources, merged:
--   1. this session's sub-session files (`session:children()`, header `parent_session` = this
--      session): one member per file, keyed `<run_id>/<seq>`; its open/close markers say running,
--      done or crashed (the resume rule; a `running` marker older than this process means it
--      never closed: crashed);
--   2. live events: `agent/child-start/end {id, label, ok}` (a sub-agent without a file still
--      shows), `workflow/*` (run names, a member's outcome);
--   3. approvals: the one being asked (`agent/child-approval`, until its `tool/approval-result`)
--      and the queue behind it (`agent/approval-queue`), origins `{id, label, run_id, phase}`:
--      their members are marked waiting, with their place in the (FIFO) order.
-- Kimi subagent-activity-store.ts keeps the same separation (pure state, the views read it);
-- the order is first-seen (Codex app/agent_navigation.rs:18-20), never re-sorted.
return function(ctx)
	local M = {}
	-- a `running` marker older than this process (kept across /reload) never closed: crashed
	local t0 = rawget(mare, "_agents_t0") or mare.task.now()
	rawset(mare, "_agents_t0", t0)
	local heads = {} -- path -> {head = header entry} (read once)
	local tails = {} -- path -> {size, mtime, last = "running"|"closed"|nil, at}
	local live, live_order = {}, {} -- child id -> {id, label, state}
	local asking, queue = nil, {} -- approvals: the open one, the ones behind it
	local runs = {} -- run id -> {name, total}
	local outcome = {} -- "<run>/<seq>" -> false when the workflow reported a failure

	local function key_of(run_id, seq)
		return tostring(run_id) .. "/" .. tostring(tonumber(seq) or seq)
	end

	ctx:on("agent/child-start", function(e)
		if type(e) == "table" and e.id and not live[e.id] then
			live[e.id] = { id = e.id, label = e.label, state = "running" }
			live_order[#live_order + 1] = e.id
		end
	end)
	ctx:on("agent/child-end", function(e)
		local c = type(e) == "table" and live[e.id]
		if c then
			c.state = e.ok == false and "failed" or "done"
		end
	end)
	ctx:on("agent/approval-queue", function(e)
		queue = type(e) == "table" and type(e.pending) == "table" and e.pending or {}
	end)
	ctx:on("agent/child-approval", function(e)
		asking = type(e) == "table" and e.origin or nil
	end)
	ctx:on("tool/approval-result", function(e)
		local o = type(e) == "table" and type(e.call) == "table" and e.call.origin
		if o and asking and o.id == asking.id then
			asking = nil
		end
	end)
	ctx:on("workflow/start", function(e)
		if type(e) == "table" and e.run_id then
			runs[e.run_id] = { name = e.name, total = tonumber(e.total) }
		end
	end)
	ctx:on("workflow/agent-end", function(e)
		if type(e) == "table" and e.run_id and e.seq and e.ok == false then
			outcome[key_of(e.run_id, e.seq)] = false
		end
	end)

	--- the first entry of a sub-session file (read once)
	local function head(path)
		local h = heads[path]
		if not h then
			local ok, entries = pcall(mare.store.read, path, { lenient = true })
			h = { head = ok and type(entries) == "table" and entries[1] or {} }
			heads[path] = h
		end
		return h.head
	end

	--- the file's last open/close marker, re-read only when the file changed
	local function marker(path)
		local st = mare.fs.stat(path)
		local t = tails[path]
		if t and st and t.size == st.size and t.mtime == st.mtime then
			return t.last, t.at, t.activity
		end
		local last, at, activity
		for _, n in ipairs({ 4, 64 }) do
			local ok, tail = pcall(mare.store.read_tail, path, n)
			for _, e in ipairs(ok and tail or {}) do
				if e.type == "state" then
					last, at = e.state, e.timestamp
				end
				-- what it did last, in one line (Claude Code's agents view shows one per session;
				-- Codex agent_status_feed.rs:140-200 summarises commands and tools the same way)
				local m = e.type == "message" and e.message
				if m and m.role == "assistant" then
					for _, b in ipairs(type(m.content) == "table" and m.content or {}) do
						if b.type == "text" and b.text ~= "" then
							activity = b.text:match("[^\n]*[^%s\n][^\n]*") or activity
						elseif b.type == "tool_call" then
							activity = "● " .. tostring(b.name)
						end
					end
				end
			end
			if (last and activity) or not ok then
				break
			end
		end
		tails[path] = { size = st and st.size, mtime = st and st.mtime, last = last, at = at, activity = activity }
		return last, at, activity
	end

	--- {members, runs, jobs, waiting}: members in first-seen order — runs oldest first, then
	--- each run's members by seq; sub-agents without a file after them
	function M.snapshot()
		local sid = ctx.session and ctx.session:info().id
		local files = {}
		if sid then
			local ok, list = pcall(function()
				return ctx.session:children()
			end)
			for _, f in ipairs(ok and list or {}) do
				local h = head(f.path)
				if h.parent_session == sid then
					files[#files + 1] = { f = f, h = h, seq = tonumber(f.name:match("^(%d+)%-")) or 0 }
				end
			end
		end
		table.sort(files, function(a, b)
			local ca, cb = a.h.created or 0, b.h.created or 0
			if a.f.run_id ~= b.f.run_id then
				return ca < cb or (ca == cb and a.f.run_id < b.f.run_id)
			end
			return a.seq < b.seq
		end)
		local members, by_label = {}, {}
		for _, x in ipairs(files) do
			local meta = type(x.h.meta) == "table" and x.h.meta or {}
			local m = {
				key = key_of(x.f.run_id, x.seq),
				run_id = x.f.run_id,
				seq = x.seq,
				label = x.h.label or meta.label or ("agent " .. x.seq),
				type = meta.type or meta.agent,
				phase = meta.phase,
				task = meta.task or meta.description,
				path = x.f.path,
				started = x.h.created,
			}
			local last, at, activity = marker(x.f.path)
			m.activity = activity
			if last == "closed" then
				m.state = outcome[m.key] == false and "failed" or "done"
			elseif last == "running" and (at or 0) < t0 then
				m.state = "crashed"
			else
				m.state = "running"
			end
			members[#members + 1] = m
			by_label[m.label] = by_label[m.label] or {}
			table.insert(by_label[m.label], m)
		end
		-- live sub-agents: matched to a file of the same label (in order), else listed bare
		for _, id in ipairs(live_order) do
			local c = live[id]
			local m
			for _, cand in ipairs(by_label[c.label or ""] or {}) do
				if not cand.live_id then
					m = cand
					break
				end
			end
			if m then
				m.live_id = id
				if c.state == "failed" then
					m.state = "failed"
				end
			else
				members[#members + 1] = {
					key = "live/" .. tostring(id),
					label = c.label or ("agent-" .. tostring(id)),
					state = c.state,
					live_id = id,
				}
			end
		end
		-- waiting for approval, in the order they will be asked (the open one is #0)
		local order = {}
		if asking then
			order[1] = asking
		end
		for _, o in ipairs(queue) do
			order[#order + 1] = o
		end
		local waiting = 0
		for i, o in ipairs(order) do
			for _, m in ipairs(members) do
				local hit = (o.id ~= nil and m.live_id == o.id)
					or (o.run_id ~= nil and o.run_id == m.run_id and o.label == m.label)
				if hit and not m.waiting then
					m.waiting = asking and (i - 1) or i
					waiting = waiting + 1
					break
				end
			end
		end
		local jobs = {}
		if ctx.jobs then
			for _, j in ipairs(ctx.jobs:list()) do
				-- sub-agents tracked as jobs are listed as members already
				if not tostring(j.kind or ""):find("agent", 1, true) then
					jobs[#jobs + 1] = j
				end
			end
		end
		return { members = members, runs = runs, jobs = jobs, waiting = waiting }
	end

	--- the other mare sessions on this machine (the peer registry, SPEC §5.11), oldest first
	function M.peers()
		local ok, list = pcall(function()
			return mare.peers and mare.peers.list() or {}
		end)
		local me = mare.peers and mare.peers.self()
		local out = {}
		for _, p in ipairs(ok and list or {}) do
			if not (me and me.pid == p.pid) then
				local pl = type(p.plugins) == "table" and p.plugins or {}
				out[#out + 1] = {
					name = tostring(p.name or p.pid),
					pid = p.pid,
					cwd = p.cwd,
					started = p.started,
					status = type(p.status) == "table" and p.status or {},
					held = type(pl.status) == "table" and tonumber(pl.status.held) or 0,
					session = type(pl.session) == "table" and pl.session or {},
				}
			end
		end
		return out
	end

	return M
end
