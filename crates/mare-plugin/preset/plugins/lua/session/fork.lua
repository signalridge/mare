-- session.fork: moving the leaf (set_leaf) and forking into a new session (session:fork);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, dir, session = D.ctx, D.S, D.dir, D.session
	local changed, add = D.store.changed, D.store.add
	local context_for, index_update, ensure_full = D.history.context_for, D.history.index_update, D.history.ensure_full

	--- Move the leaf (tree navigation). Rebuilds the agent context.
	--- set_leaf(id) -> new context | nil, err. `id` must be an entry of this session (nil: the
	--- root, before the first message); the leaf moves only once the move is written (pi
	--- branch() throws on an unknown id).
	function session.set_leaf(_, _, id)
		if id ~= nil and not S.entries[id] then
			ensure_full()
		end
		if id ~= nil and not S.entries[id] then
			return nil, "no such session entry: " .. tostring(id)
		end
		local ok, err = add({ type = "leaf", target = id })
		if not ok then
			return nil, "session write failed: " .. tostring(err)
		end
		S.leaf = id
		local msgs = context_for(id)
		ctx.agent:set_messages(msgs)
		ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name, navigated = true })
		return msgs
	end
	-- Build a fork entirely off the live state. The source may itself be an
	-- uncommitted read-only or damaged-session snapshot.
	local function prepare_fork(source, before_id, keep_all, opts)
		opts = opts or {}
		if
			opts.id
			and not (type(opts.id) == "string" and opts.id:match("^[%w%-_]+$") and #opts.id >= 8 and #opts.id <= 64)
		then
			error(("session id %q: use 8-64 letters, digits, - or _"):format(tostring(opts.id)), 0)
		end
		local source_history =
			require("session.history")({ ctx = ctx, S = source, disabled = D.disabled, store = D.store })
		local path = source_history.path_to(
			keep_all and source.leaf or (source.entries[before_id] and source.entries[before_id].parent)
		)
		local on_path = {}
		for _, e in ipairs(path) do
			on_path[e.id] = true
		end
		local snapshot = D.store.new_snapshot()
		if opts.id then
			snapshot.id = opts.id
			snapshot.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(opts.id, -8))
		end
		snapshot.parent_session = source.id
		snapshot.resume_cwd = source.resume_cwd
		snapshot.shell_cwd = source.shell_cwd
		local entries, count, preview = {}, 0, nil
		for _, e in ipairs(path) do
			local source_content = e.message and e.message.content
			if type(source_content) == "table" then
				for _, block in ipairs(source_content) do
					if type(block) == "table" and block.attachment then
						error("Cannot fork safely: a source attachment was read from an unbound path", 0)
					end
				end
			end
			local c = table.copy(e)
			entries[#entries + 1] = c
			local m = c.type == "message" and c.message
			if m then
				count = count + 1
				if not preview and m.role == "user" and not m.compaction and not m.notification then
					for _, b in ipairs(m.content or {}) do
						if b.type == "text" then
							preview = b.text
							break
						end
					end
				end
			end
		end
		for _, e in ipairs(source.list) do
			if e.type == "custom" and e.kind == "usage/side-v1" and type(e.data) == "table" then
				local at = e.data.at
				if at == nil or at == mare.json.null or on_path[at] then
					entries[#entries + 1] = table.copy(e)
				end
			end
		end
		local now = mare.task.now()
		for id, label in pairs(source.labels) do
			if on_path[id] then
				entries[#entries + 1] = { type = "label", target = id, label = label, timestamp = now }
			end
		end
		local prunes = {}
		for id, value in pairs(source.prunes) do
			if on_path[id] then
				prunes[id] = value
			end
		end
		if next(prunes) then
			entries[#entries + 1] = { type = "prune", targets = prunes, timestamp = now }
		end
		for i = #source.model_recs, 1, -1 do
			local m = source.model_recs[i]
			if m.at == nil or on_path[m.at] then
				entries[#entries + 1] = table.copy(m)
				break
			end
		end
		if source.sandbox_mode then
			entries[#entries + 1] =
				{ type = "custom", kind = "sandbox/mode", data = source.sandbox_mode, timestamp = now }
		end
		local name = opts.name or (source.name and (source.name .. " (fork)"))
		if name then
			entries[#entries + 1] = { type = "name", name = name }
		end
		local history = require("session.history")({ ctx = ctx, S = snapshot, disabled = D.disabled, store = D.store })
		history.apply_entries(entries)
		snapshot.msg_count, snapshot.preview = count, preview
		return snapshot, history.context_for(snapshot.leaf)
	end
	D.prepare_fork = prepare_fork

	function session.fork(_, _, before_id, keep_all, opts)
		local lease <close> = D.store.begin_switch()
		D.store.require_idle()
		if S.readonly and S.path then
			error(
				S.lenient and "Cannot fork a damaged read-only view; back up or repair the source first"
					or "Cannot fork a read-only session safely; close the other writer and reopen the session",
				0
			)
		end
		local owner = S.id
		local drained, err = D.store.drain_side(nil, owner)
		if not drained then
			error(err, 0)
		end
		local revision = D.store.revision()
		local source = S
		if S.partial and S.path then
			if not S.file then
				error(
					"Cannot fork a partial read-only session safely; close the other writer and reopen the session",
					0
				)
			end
			lease.source_file, lease.source_path = S.file, S.path
			if not S.file:matches_path(S.path) then
				error("Cannot fork: the source file changed before it was read", 0)
			end
			local tail = mare.store._read_tail_snapshot(S.file)
			lease.source_revision = tail._revision
			local entries = mare.store._read_snapshot(S.file, lease.source_revision)
			if lease.source_file and not lease.source_file:matches_path(lease.source_path) then
				error("Cannot fork: the source file changed while it was read", 0)
			end
			source = D.store.new_snapshot()
			source.path = S.path
			local history =
				require("session.history")({ ctx = ctx, S = source, disabled = D.disabled, store = D.store })
			history.apply_entries(entries, true)
			source.leaf = revision.leaf
			source.resume_cwd, source.shell_cwd = S.resume_cwd, S.shell_cwd
		end
		local snapshot, msgs = prepare_fork(source, before_id, keep_all, opts)
		D.store.prepare_file(snapshot, lease)
		D.store.publish(lease, snapshot, revision, msgs)
		return D.store.finish_switch(lease, function(attempt)
			attempt(index_update)
			attempt(function()
				ctx:emit("agent/messages-replaced", { messages = msgs })
			end)
			attempt(function()
				changed("fork")
			end)
			attempt(function()
				ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name, shell_cwd = S.shell_cwd })
			end)
			return msgs
		end)
	end
end
