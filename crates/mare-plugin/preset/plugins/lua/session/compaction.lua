-- session.compaction: recording compactions and prunes (append_compaction / append_prune);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session
	local new_id, add = D.store.new_id, D.store.add
	local path_to, context_for = D.history.path_to, D.history.context_for

	--- Every message of the live context is a session entry (so the context can be rebuilt from
	--- the log). Not true for messages a plugin or test put in with agent:set_messages.
	local function all_tracked(msgs)
		for _, m in ipairs(msgs) do
			if not S.ids[m] then
				return false
			end
		end
		return true
	end
	--- Record a compaction; returns the new context.
	--- append_compaction(...) -> new context | nil, err. The compaction is committed in memory
	--- (leaf moved) only after it was durably written.
	--- `extra` (SPEC §5.5.1 record): {method, range = {from_msg, to_msg}, tokens_after,
	--- preserved = {user messages kept verbatim}, remote = {provider, model, items},
	--- projections = {[original_message] = replacement_content} (committed with a model-switch summary)}
	function session.append_compaction(_, _, summary, first_kept_msg, tokens_before, details, extra)
		extra = extra or {}
		local live_msgs = ctx.agent:messages()
		local live_tracked = all_tracked(live_msgs)
		local projections = {}
		for msg, content in pairs(extra.projections or {}) do
			if S.ids[msg] then
				projections[S.ids[msg]] = content
			end
		end
		local id = new_id()
		local range = extra.range and { from = S.ids[extra.range[1]] or nil, to = S.ids[extra.range[2]] or nil } or nil
		local ok, err = add({
			type = "compaction",
			id = id,
			parent = S.leaf,
			summary = summary,
			details = details,
			first_kept = first_kept_msg and S.ids[first_kept_msg],
			tokens_before = tokens_before,
			tokens_after = extra.tokens_after,
			method = extra.method,
			range = range,
			preserved = extra.preserved,
			remote = extra.remote,
			projections = next(projections) and projections or nil,
			timestamp = mare.task.now(),
		})
		if not ok then
			-- roll back: the entry is not on disk, so nothing may reference it
			S.entries[id] = nil
			for i = #S.list, 1, -1 do
				if S.list[i].id == id then
					table.remove(S.list, i)
					break
				end
			end
			return nil, "session write failed: " .. tostring(err)
		end
		for target, content in pairs(projections) do
			S.prunes[target] = content
		end
		S.leaf = id
		-- resume reads from the latest compaction: repeat the sandbox mode after it
		if S.sandbox_mode then
			add({ type = "custom", kind = "sandbox/mode", data = S.sandbox_mode, timestamp = mare.task.now() })
		end
		-- prunes of messages that are still in the context (kept after the cut)
		local live = {}
		local any = false
		for _, e in ipairs(path_to(id)) do
			if S.prunes[e.id] then
				live[e.id] = S.prunes[e.id]
				any = true
			end
		end
		if any then
			add({ type = "prune", targets = live, timestamp = mare.task.now() })
		end
		-- ... and the model / effort and the name, so a tail read still restores them
		local m = ctx.llm and ctx.llm:current()
		if m then
			add({ type = "model", model = m.ref, effort = ctx.llm:effort(), at = id })
		end
		if S.name then
			add({ type = "name", name = S.name })
		end
		-- integrity checkpoint (SPEC §3.6): the next open validates only what follows
		if S.file and S.file.checkpoint then
			local cok, cerr = pcall(S.file.checkpoint, S.file)
			if not cok then
				ctx:log("warn", "session checkpoint not recorded: " .. tostring(cerr))
			end
		end
		if live_tracked then
			return context_for(id)
		end
		-- the live context isn't all session entries: build it from what's there
		local new = context_for(id)
		local start
		for i, m in ipairs(live_msgs) do
			if m == first_kept_msg then
				start = i
				break
			end
		end
		if start then
			local head = {}
			for _, m in ipairs(new) do
				if m.compaction or m.preserved then
					head[#head + 1] = m
				end
			end
			for i = start, #live_msgs do
				local m = live_msgs[i]
				if extra.projections and extra.projections[m] then
					m = table.copy(m)
					m.content, m.pruned = extra.projections[live_msgs[i]], true
				end
				head[#head + 1] = m
			end
			new = head
		end
		return new
	end
	--- append_prune(map) -> new context | nil, err: replace the content of some messages (by
	--- message table) in the model's view, e.g. oversized old tool outputs cut to head/tail
	--- (dsh compaction-tool-result-pruner). Stored history is untouched; the prune entry is
	--- applied whenever the context is rebuilt.
	--- `meta` = {method = "prune"|"offload", tokens_before, tokens_after} (recorded with it)
	function session.append_prune(_, _, map, meta)
		meta = meta or {}
		local targets, n = {}, 0
		for msg, content in pairs(map) do
			local id = S.ids[msg]
			if id then
				targets[id] = content
				n = n + 1
			end
		end
		-- the replacement as seen live (also for messages that aren't session entries)
		local live = ctx.agent:messages()
		local function applied()
			local out = {}
			for _, m in ipairs(live) do
				local c = map[m]
				if c then
					local copy = table.copy(m)
					copy.content, copy.pruned = c, true
					S.ids[copy] = S.ids[m]
					out[#out + 1] = copy
				else
					out[#out + 1] = m
				end
			end
			return out
		end
		if n == 0 then
			return applied()
		end
		local ok, err = add({
			type = "prune",
			targets = targets,
			method = meta.method,
			tokens_before = meta.tokens_before,
			tokens_after = meta.tokens_after,
			timestamp = mare.task.now(),
		})
		if not ok then
			return nil, "session write failed: " .. tostring(err)
		end
		for id, c in pairs(targets) do
			S.prunes[id] = c
		end
		if all_tracked(live) then
			return context_for(S.leaf)
		end
		return applied()
	end
end
