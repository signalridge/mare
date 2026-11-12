-- session.fork: moving the leaf (set_leaf) and forking into a new session (session:fork);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, dir, session = D.ctx, D.S, D.dir, D.session
	local reset, changed, ensure_file, add = D.store.reset, D.store.changed, D.store.ensure_file, D.store.add
	local path_to, context_for, index_update, ensure_full =
		D.history.path_to, D.history.context_for, D.history.index_update, D.history.ensure_full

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
	--- Fork: new session containing the path up to (excluding) `before_id`.
	--- What belongs to the copied entries goes with them (pi createBranchedSession,
	--- labels.test.ts): their labels, prunes (a pruned output stays pruned), the model record
	--- of the path and the sandbox mode; the message count and preview follow the copy.
	function session.fork(_, _, before_id, keep_all, opts)
		D.store.require_idle()
		local owner, old_leaf = S.id, S.leaf
		local drained, drain_err = D.store.drain_side(nil, owner)
		if not drained then
			if mare.ui.connected() then
				ui.notify(drain_err, "warning")
			end
			error(drain_err, 0)
		end
		opts = opts or {}
		if
			opts.id
			and not (type(opts.id) == "string" and opts.id:match("^[%w%-_]+$") and #opts.id >= 8 and #opts.id <= 64)
		then
			error(("session id %q: use 8-64 letters, digits, - or _"):format(tostring(opts.id)), 0)
		end
		ensure_full()
		local path = path_to(keep_all and S.leaf or (S.entries[before_id] and S.entries[before_id].parent))
		local old_name = S.name
		local parent_id = S.id
		local on_path = {}
		for _, e in ipairs(path) do
			on_path[e.id] = true
		end
		local labels, prunes, any_prune = {}, {}, false
		for id, l in pairs(S.labels) do
			if on_path[id] then
				labels[id] = l
			end
		end
		for id, c in pairs(S.prunes) do
			if on_path[id] then
				prunes[id], any_prune = c, true
			end
		end
		local model_rec
		for i = #S.model_recs, 1, -1 do
			local m = S.model_recs[i]
			if m.at == nil or on_path[m.at] then
				model_rec = m
				break
			end
		end
		-- Usage belongs to the branch point captured when the side request started.
		-- The custom entry has no tree id; its data id stays stable in the fork.
		local side_usage = {}
		for _, e in ipairs(S.list) do
			if e.type == "custom" and e.kind == "usage/side-v1" and type(e.data) == "table" then
				local at = e.data.at
				if at == nil or at == mare.json.null or on_path[at] then
					side_usage[#side_usage + 1] = table.copy(e)
				end
			end
		end
		local sandbox = S.sandbox_mode
		D.store.require_idle()
		if S.id ~= owner or S.leaf ~= old_leaf then
			error("Cannot switch sessions: the active session changed", 0)
		end
		reset()
		if opts.id then
			S.id = opts.id
			S.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(S.id, -8))
			ctx.agent:set_session_id(S.id)
		end
		S.parent_session = parent_id
		local count, preview = 0, nil
		for _, e in ipairs(path) do
			local c = table.copy(e)
			add(c, false)
			S.leaf = c.id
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
		for _, e in ipairs(side_usage) do
			add(e, false)
		end
		local now = mare.task.now()
		for id, l in pairs(labels) do
			S.labels[id] = l
			add({ type = "label", target = id, label = l, timestamp = now }, false)
		end
		if any_prune then
			for id, c in pairs(prunes) do
				S.prunes[id] = c
			end
			add({ type = "prune", targets = prunes, timestamp = now }, false)
		end
		if model_rec then
			local m = table.copy(model_rec)
			S.model_recs[1] = m
			add(m, false)
		end
		if sandbox then
			S.sandbox_mode = sandbox
			add({ type = "custom", kind = "sandbox/mode", data = sandbox, timestamp = now }, false)
		end
		S.msg_count, S.preview = count, preview
		local name = opts.name or (old_name and (old_name .. " (fork)"))
		if name then
			S.name = name
			add({ type = "name", name = S.name }, false)
		end
		ensure_file()
		index_update()
		local msgs = context_for(S.leaf)
		ctx.agent:set_messages(msgs)
		changed("fork")
		ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name })
		return msgs
	end
end
