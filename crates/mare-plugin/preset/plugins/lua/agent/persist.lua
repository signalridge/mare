-- agent.persist: the persistence barrier (records, fault queue, append) and the lazy orphans hook;
-- part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, A = D.ctx, D.A
	local function owner()
		local session = ctx:inject("session")
		local info = session and session:info() or nil
		return { id = info and info.id or A.session_id, generation = info and info.generation or nil }
	end
	local function same_owner(a, b)
		return a.id == b.id and a.generation == b.generation
	end
	local function hold_write()
		A.persist_inflight = A.persist_inflight + 1
		return setmetatable({}, {
			__close = function()
				A.persist_inflight = A.persist_inflight - 1
			end,
		})
	end

	--- write one record through whoever stores the session (agent/persist for messages,
	--- agent/tool-state for call states). `durable` asks for an fsync (fault recovery).
	--- A persistent session requires an explicit acknowledgement. Only --no-session and
	--- child sessions may proceed without a persistence listener.
	local function write_record(rec, durable, record_owner)
		local r
		durable = durable or rec.durable
		if rec.kind == "message" then
			r = ctx:bail(
				"agent/persist",
				{ message = rec.msg, durable = durable or nil, _session_owner = record_owner }
			)
		elseif
			rec.kind == "request"
			or rec.kind == "request-end"
			or rec.kind == "request-aborted"
			or rec.kind == "run-end"
		then
			local p = table.copy(rec.payload)
			p.durable = durable or nil
			p._session_owner = record_owner
			r = ctx:bail("agent/" .. rec.kind, p)
		else
			local p = table.copy(rec.payload)
			p.durable = durable or nil
			p._session_owner = record_owner
			r = ctx:bail("agent/tool-state", p)
		end
		if type(r) == "table" and r.error then
			return nil, tostring(r.error)
		end
		if r ~= true and not ((mare.args and mare.args.no_session) or mare.mode == "child") then
			return nil, "session persistence was not acknowledged; enable a session provider or use --no-session"
		end
		return true
	end

	--- Re-write the records that failed, in order, durably. The fault is cleared only when all
	--- of them made it (a later successful write alone never clears it — SPEC §3.6 part 4).
	local function flush_pending()
		local held <close> = hold_write()
		while #A.pending > 0 do
			local pending, current = A.pending[1], owner()
			if not same_owner(pending.owner, current) then
				A.persist_error = "pending session records belong to a different session generation"
				return false
			end
			local ok, err = write_record(pending.record, true, pending.owner)
			if not ok then
				A.persist_error = err
				return false
			end
			table.remove(A.pending, 1)
		end
		if A.persist_error then
			A.persist_error = nil
			ctx:emit("agent/notice", { level = "info", text = "session writes recovered" })
		end
		return true
	end

	--- persistence barrier (SPEC §3.6): every record goes through here, in order. During a
	--- fault new records queue behind the missing ones (never written out of order).
	local function persist(rec, record_owner)
		local held <close> = hold_write()
		record_owner = record_owner or owner()
		if #A.pending > 0 then
			flush_pending()
		end
		if not same_owner(record_owner, owner()) then
			A.persist_error = "pending session records belong to a different session generation"
			table.insert(A.pending, { record = rec, owner = record_owner })
			return nil, A.persist_error
		end
		if #A.pending == 0 then
			local ok, err = write_record(rec, nil, record_owner)
			if ok then
				return true
			end
			if not A.persist_error then
				ctx:emit("agent/notice", { level = "error", text = err })
			end
			A.persist_error = err
		end
		table.insert(A.pending, { record = rec, owner = record_owner })
		return nil, A.persist_error
	end

	local function append_with_status(msg, opts)
		local held <close> = hold_write()
		local record_owner = owner()
		-- a failed write doesn't stop pure conversation, but no tool runs until the missing
		-- records are written again (checked in run_tool)
		local saved = persist({ kind = "message", msg = msg }, record_owner)
		if not same_owner(record_owner, owner()) then
			return nil, "session changed while a message was being persisted", false
		end
		table.insert(A.messages, msg)
		if A.run_msgs then
			-- messages of the current run, tracked by identity (robust to mid-run compaction)
			table.insert(A.run_msgs, msg)
		end
		if not (opts and opts.message_started) then
			ctx:emit("agent/message-start", { message = msg })
		end
		ctx:emit("agent/message", { message = msg })
		ctx:emit("agent/message-end", { message = msg })
		return true, nil, saved == true
	end

	local function append(msg, opts)
		local ok, err = append_with_status(msg, opts)
		return ok, err
	end

	-- calls left without a result (crash, kill, dispose mid-run): plugins/lua/agent/orphans.lua
	local orphans_impl
	local function orphans()
		orphans_impl = orphans_impl or require("agent.orphans")({ ctx = ctx, A = A, append = append })
		return orphans_impl
	end

	return {
		flush_pending = flush_pending,
		persist = persist,
		append = append,
		append_with_status = append_with_status,
		orphans = orphans,
	}
end
