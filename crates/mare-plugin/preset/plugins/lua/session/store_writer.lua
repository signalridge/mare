-- session.store_writer: single host writer coroutine for tool-context calls and
-- abort-safe session commits; helper submodule of `session.store`.
return function(opts)
	local ctx, S, sw = opts.ctx, opts.S, opts.sw
	local poison_reason, stale_msg = opts.poison_reason, opts.stale_msg
	local is_deleting, get_writer_state, wake_retire_waiters =
		opts.is_deleting, opts.get_writer_state, opts.wake_retire_waiters

	local active_writes, drain_waiters = 0, {}
	local function enter_write()
		active_writes = active_writes + 1
	end
	local function leave_write()
		active_writes = active_writes - 1
		if active_writes == 0 and next(drain_waiters) then
			local waiters = drain_waiters
			drain_waiters = {}
			for _, ch in ipairs(waiters) do
				ch:send(true)
			end
		end
	end

	local writer_tx, writer_rx = mare.task.channel()
	local commit_tx, commit_rx = mare.task.channel()
	local pending, commit_pending, writer_closed, active_worker, commit_task_id = {}, {}, false, false, nil

	local function drain_accepted_writes()
		if not coroutine.isyieldable() or writer_closed then
			return
		end
		if next(pending) ~= nil and not writer_closed then
			local btx, brx = mare.task.channel()
			if writer_tx:send({ barrier = btx }) then
				brx:recv()
			end
		end
		if next(commit_pending) ~= nil and not writer_closed then
			local btx, brx = mare.task.channel()
			if commit_tx:send({ barrier = btx }) then
				brx:recv()
			end
		end
		while active_writes > 0 and not writer_closed do
			local tx, rx = mare.task.channel()
			drain_waiters[#drain_waiters + 1] = tx
			rx:recv()
		end
	end

	local function host_valid(owner, completion_token)
		local writer_state = get_writer_state()
		return (writer_state == "open" or writer_state == "draining")
			and not is_deleting()
			and not writer_closed
			and not poison_reason()
			-- During finish_switch (sw.is_transferred()), allow only writes originating from
			-- the active completion coroutine's lease token; all other writes remain blocked.
			and (not sw.is_transferred() or sw.matches_completion(completion_token))
			and (not owner or (owner.id == S.id and owner.generation == S.generation))
	end
	local function valid(req)
		return not req.cancelled and host_valid(req.owner, req.completion_token)
	end
	local function abandon(req)
		if req.abandon and req.result and req.result[1] and req.result[2] then
			pcall(req.abandon, req.result[2])
			req.result = nil
		end
	end

	local function should_dispatch_commit()
		return coroutine.isyieldable()
			and not writer_closed
			and (not commit_task_id or mare.task.id() ~= commit_task_id)
			and sw.completion_token() == nil
	end

	local function run_commit(fn, opts)
		local must_run = type(opts) == "table" and opts.must_run == true
		if not should_dispatch_commit() then
			return fn()
		end
		enter_write()
		local tx, rx = mare.task.channel()
		local req = { commit = fn, reply = tx, must_run = must_run }
		local guard <close> = setmetatable({}, {
			__close = function()
				if not req.delivered and not must_run then
					req.cancelled = true
					commit_pending[req] = nil
				end
			end,
		})
		commit_pending[req] = true
		if not commit_tx:send(req) then
			commit_pending[req] = nil
			leave_write()
			return nil, "session writer is unavailable", false, "writer_retired"
		end
		local res = rx:recv()
		commit_pending[req] = nil
		req.delivered = true
		if not res then
			return nil, "session writer stopped before responding", false, "writer_retired"
		end
		if not res[1] then
			error(res[2], 0)
		end
		return table.unpack(res, 2, res.n)
	end

	local function run_host(fn, owner, on_abandon)
		local writer_state = get_writer_state()
		local completion_token = sw.completion_token()
		if not mare.exec.current() then
			if writer_state ~= "open" or is_deleting() or S.close_failed then
				return nil, "session writer is retired", nil, nil, "writer_retired"
			end
			if not host_valid(owner, completion_token) then
				return nil, stale_msg, nil, nil, "stale_session"
			end
			return fn(function()
				return host_valid(owner, completion_token)
			end)
		end
		if writer_closed or writer_state ~= "open" or is_deleting() or not coroutine.isyieldable() then
			return nil, "session writer is unavailable in this tool context"
		end
		local tx, rx = mare.task.channel()
		local req = {
			run = fn,
			owner = owner,
			completion_token = completion_token,
			reply = tx,
			abandon = on_abandon,
		}
		-- Keep active_writes > 0 from acceptance until the caller receives the reply (or cancels)
		-- so drain_accepted_writes() cannot close/emit session/closed while the reply is still
		-- queued for the tool coroutine to resume.
		enter_write()
		local guard <close> = setmetatable({}, {
			__close = function()
				if not req.delivered then
					req.cancelled = true
					pending[req] = nil
					-- A completed result may contain a resource. Dispose it on the host worker,
					-- never by invoking host operations inside the cancelled tool context.
					if req.result then
						writer_tx:send({ cleanup = req })
					end
				end
				leave_write()
			end,
		})
		pending[req] = true
		if not writer_tx:send(req) then
			pending[req] = nil
			return nil, "session writer is unavailable"
		end
		local result = rx:recv()
		pending[req] = nil
		req.delivered = true
		req.result = nil
		if not result then
			return nil, "session writer stopped before responding"
		end
		if not result[1] then
			error(result[2], 0)
		end
		return table.unpack(result, 2, result.n)
	end

	local function defer_host(fn)
		writer_tx:send({ cleanup = fn })
	end

	local function start()
		-- Session-owned file operations sometimes originate in a sandboxed tool (for example a
		-- shell cwd change). This private worker starts with the plugin, outside tool context; it
		-- accepts only closures constructed by session's own modules, never a public escape API.
		if mare.exec.current() then
			error("session writer cannot initialize inside a tool context", 0)
		end
		ctx:effect(function()
			return function()
				writer_closed = true
				for req in pairs(pending) do
					req.reply:send(table.pack(false, "session writer was disposed"))
				end
				for req in pairs(commit_pending) do
					req.reply:send(table.pack(false, "session writer was disposed"))
				end
				local waiters = drain_waiters
				drain_waiters = {}
				for _, ch in ipairs(waiters) do
					ch:send(true)
				end
				wake_retire_waiters()
			end
		end, "session writer queue")
		-- Dedicated commit coroutine: disk appends and in-memory publication finish together even
		-- if the caller coroutine is aborted, without sharing the queue with longer run_host work.
		ctx:spawn(function()
			commit_task_id = mare.task.id()
			while true do
				local req = commit_rx:recv()
				if not req then
					return
				end
				if req.barrier then
					req.barrier:send(true)
				elseif req.commit then
					local _wk_guard <close> = setmetatable({}, {
						__close = function()
							leave_write()
						end,
					})
					if not writer_closed and (req.must_run or (commit_pending[req] and not req.cancelled)) then
						local res = table.pack(pcall(req.commit, function()
							return not req.must_run and req.cancelled
						end))
						commit_pending[req] = nil
						req.reply:send(res)
					else
						commit_pending[req] = nil
						if not writer_closed then
							req.reply:send(
								table.pack(true, nil, "session transaction became stale", false, "stale_session")
							)
						end
					end
				end
			end
		end)
		ctx:spawn(function()
			while true do
				local req = writer_rx:recv()
				if not req then
					return
				end
				if req.barrier then
					req.barrier:send(true)
				elseif req.cleanup then
					if type(req.cleanup) == "function" then
						pcall(req.cleanup)
					else
						abandon(req.cleanup)
					end
				elseif not writer_closed and pending[req] then
					local result
					if not valid(req) then
						result = table.pack(true, nil, stale_msg, nil, nil, "stale_session")
					else
						active_worker = true
						local _wk_guard <close> = setmetatable({}, {
							__close = function()
								active_worker = false
							end,
						})
						result = table.pack(pcall(req.run, function()
							return valid(req)
						end))
					end
					pending[req] = nil
					req.result = result
					if req.cancelled then
						abandon(req)
					else
						req.reply:send(result)
					end
				end
			end
		end)
	end

	return {
		enter_write = enter_write,
		leave_write = leave_write,
		has_active_writes = function()
			return active_writes > 0
		end,
		is_worker_active = function()
			return active_worker
		end,
		is_closed = function()
			return writer_closed
		end,
		should_dispatch_commit = should_dispatch_commit,
		drain_accepted_writes = drain_accepted_writes,
		run_commit = run_commit,
		run_host = run_host,
		defer_host = defer_host,
		start = start,
	}
end
