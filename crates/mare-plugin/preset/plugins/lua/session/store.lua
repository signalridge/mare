-- session.store: the JSONL writer — entry ids, open / close / reset of the session file,
-- image attachments and `add` (each entry written exactly once);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, disabled, dir = D.ctx, D.S, D.disabled, D.dir
	local session_guard, poison, poison_reason, session_spawn =
		mare.task.publish, mare.task.fail_session, mare.task.session_error, mare.task.spawn_completion
	local call_sync = mare.task.call_sync

	local function warn(note)
		pcall(ctx.log, ctx, "warn", note)
		local connected_ok, connected = pcall(mare.ui.connected)
		if connected_ok and connected then
			local shown = pcall(ui.notify, note, "warning")
			if shown then
				return
			end
		end
		pcall(io.stderr.write, io.stderr, "mare: " .. note .. "\n")
	end

	local function new_id()
		-- 16 hex chars (64 bits), retried on a collision with a loaded entry (pi generateId).
		-- A resumed session may have loaded only its tail, so the check can't see older
		-- entries: the id space has to make a collision (and the parent cycle it could
		-- create) negligible on its own
		for _ = 1, 16 do
			local id = mare.crypto.random_hex(8)
			if not S.entries[id] then
				return id
			end
		end
		return mare.crypto.random_hex(16)
	end

	--- release the open session file now (lock + in-process registry: a second open of the same
	--- session in this process is refused while a handle is open — SPEC §3.6 part four)
	local function checked_call(fn, ...)
		local result = table.pack(fn(...))
		if result[1] == false or (result[1] == nil and result.n > 1 and result[2] ~= nil) then
			error(tostring(result[2] or "operation refused"), 0)
		end
		return table.unpack(result, 1, result.n)
	end

	local function close_file()
		local f = S.file
		S.file = nil
		if f and f.close then
			-- Attempt both steps: neither an append failure nor a close failure proves
			-- the old writer was cleanly retired.
			local ok_append, appended, append_err = pcall(
				f.append,
				f,
				{ type = "state", state = "closed", timestamp = mare.task.now() },
				{ sync = true }
			)
			local ok_close, closed, close_err = pcall(f.close, f)
			if not ok_append or appended == false or (appended == nil and append_err ~= nil) then
				return nil, "old session close marker failed: " .. tostring(ok_append and append_err or appended)
			end
			if not ok_close or closed == false or (closed == nil and close_err ~= nil) then
				return nil, "old session close failed: " .. tostring(ok_close and close_err or closed)
			end
		end
		return true
	end
	ctx:on_dispose(close_file)

	-- busy can turn false before agent/end listeners finish; track the whole event dispatch.
	local turns_in_flight = ctx.agent:busy() and 1 or 0
	ctx:on("agent/start", function()
		turns_in_flight = turns_in_flight + 1
	end, { priority = math.maxinteger })
	ctx:on("agent/end", function()
		turns_in_flight = math.max(0, turns_in_flight - 1)
	end, { priority = math.mininteger })
	local function turn_active()
		return turns_in_flight > 0 or ctx.agent:busy()
	end
	-- All public session switches share this guard, including RPC and plugin callers.
	local function require_idle()
		if turn_active() then
			error("Cannot switch sessions while a turn is running or ending", 0)
		end
		local failure = ctx.agent:persist_error()
		if failure then
			error("Cannot switch sessions while persistence records are pending: " .. tostring(failure), 0)
		end
	end

	-- Only the transaction owner may release this lease. The to-be-closed scope
	-- runs on normal exit, errors and cancellation of a Lua async call.
	local switch_lease
	local disposed = false
	local function switching()
		return switch_lease ~= nil or poison_reason() ~= nil
	end
	local function release_switch(lease)
		if switch_lease ~= lease then
			return
		end
		switch_lease = nil
		if poison_reason() then
			return
		end
		pcall(ctx.spawn, ctx, function()
			ctx:emit("session/switch-complete", {})
		end)
	end
	local function begin_switch()
		local failure = poison_reason()
		if failure then
			error(failure, 0)
		end
		if disposed then
			error("Cannot switch sessions: session service was disposed", 0)
		end
		if mare.exec.current() then
			error("Cannot switch sessions from inside a tool call", 0)
		end
		if switch_lease then
			error("Cannot switch sessions while another switch is in progress; retry", 0)
		end
		local lease = {}
		switch_lease = lease
		return setmetatable(lease, {
			__close = function(self)
				if not self.transferred then
					if self.stage then
						pcall(self.stage.close, self.stage)
					end
					if self.target then
						pcall(self.discard_target and self.target.discard or self.target.close, self.target)
					end
					release_switch(self)
				end
			end,
		})
	end
	local function poison_interrupted_completion()
		if switch_lease and switch_lease.transferred then
			poison("session completion was interrupted by service disposal")
		end
	end
	ctx:on_dispose(function()
		disposed = true
		poison_interrupted_completion()
		if switch_lease and switch_lease.stage then
			pcall(switch_lease.stage.close, switch_lease.stage)
		end
		if switch_lease and switch_lease.target then
			pcall(
				switch_lease.discard_target and switch_lease.target.discard or switch_lease.target.close,
				switch_lease.target
			)
		end
		switch_lease = nil
	end)

	-- A switch must not close the writer while an auxiliary request can still
	-- report usage. Non-yieldable callers fail rather than switch unsafely.
	local function requests_pending(owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		return (llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner))
			or (compact and type(compact.busy) == "function" and compact:busy())
	end

	local function drain_side(wait_turn, expected_owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		local owner = expected_owner or S.id
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		local function side_pending()
			return llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner)
		end
		if side_pending() then
			if type(llm.cancel_side_requests) ~= "function" then
				return nil, "Cannot switch sessions: side requests cannot be cancelled"
			end
			llm:cancel_side_requests(owner)
		end
		if compact and type(compact.busy) == "function" and compact:busy() then
			if type(compact.abort) ~= "function" then
				return nil, "Cannot switch sessions: compaction cannot be cancelled"
			end
			compact:abort()
		end
		local function pending()
			return (wait_turn and wait_turn()) or requests_pending(owner)
		end
		if not pending() then
			return true
		end
		if not coroutine.isyieldable() then
			return nil, "Cannot switch sessions: requests are still stopping; try again"
		end
		local deadline = mare.task.clock() + 1000
		while pending() do
			if S.id ~= owner then
				return nil, "Could not start a new session: the active session changed"
			end
			if mare.task.clock() >= deadline then
				if wait_turn and wait_turn() then
					return nil, "Could not start a new session: the previous turn did not stop in time"
				end
				return nil, "Cannot switch sessions: side requests did not stop in time"
			end
			mare.task.sleep(10)
		end
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		return true
	end

	-- A detached state for a pending load. No live session or agent state is touched.
	local function new_snapshot()
		local id = mare.crypto.uuid()
		return {
			id = id,
			generation = mare.crypto.uuid(),
			created = mare.task.now(),
			planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(id, -8)),
			entries = {},
			list = {},
			operations = {},
			labels = {},
			tool_states = {},
			model_recs = {},
			prunes = {},
			ids = setmetatable({}, { __mode = "k" }),
			partial = false,
			msg_count = 0,
		}
	end

	local table_revision = require("mare_lib.table_revision")
	local function revision()
		return {
			id = S.id,
			leaf = S.leaf,
			count = #S.list,
			file = S.file,
			state = table_revision.snapshot(S),
			agent_provider = ctx:service("agent"),
			agent = session_guard(function()
				local token, err = ctx.agent:session_revision()
				if (token == nil or token == false) and err ~= nil then
					error(tostring(err), 0)
				end
				return token
			end),
		}
	end

	-- Commit is non-yielding: agent adoption is a synchronous service contract, then
	-- the journal and the shared session table are handed over in the same Lua turn.
	local function publish(lease, snapshot, revision, messages)
		return call_sync(function()
			if disposed or switch_lease ~= lease then
				error("Cannot switch sessions: session service was disposed", 0)
			end
			require_idle()
			if
				S.id ~= revision.id
				or S.leaf ~= revision.leaf
				or #S.list ~= revision.count
				or S.file ~= revision.file
				or not table_revision.unchanged(revision.state)
			then
				error("Cannot switch sessions: the active session changed; agent context may also have changed", 0)
			end
			local agent = ctx:service("agent")
			if not rawequal(agent, revision.agent_provider) then
				error("Cannot switch sessions: agent provider changed", 0)
			end
			local target = snapshot.file
			local function source_matches()
				return not lease.source_file
					or (
						lease.source_file:matches_path(lease.source_path)
						and (
							not lease.source_revision
							or mare.store.snapshot_matches(lease.source_file, lease.source_revision)
						)
					)
			end
			local function target_matches()
				return not target
					or (
						snapshot.path
						and target:matches_path(snapshot.path)
						and (not lease.target_revision or mare.store.snapshot_matches(target, lease.target_revision))
					)
			end
			if not target_matches() or not source_matches() then
				error("Cannot switch sessions: the file changed while it was being prepared", 0)
			end
			if snapshot.queue ~= nil then
				require("mare_lib").validate_inbox(snapshot.queue)
			end
			-- Provider lookup and revision checking can execute arbitrary Lua. A throw or
			-- yield here is ambiguous, so the Rust guard poisons before returning it.
			local ok, valid = pcall(session_guard, function()
				local valid, err = agent:check_session_revision(ctx, revision.agent)
				if type(valid) ~= "boolean" or (valid == false and err ~= nil) then
					error(tostring(err or "invalid agent revision result"), 0)
				end
				return valid
			end)
			if not ok then
				error("agent revision check failed or yielded: " .. tostring(valid), 0)
			end
			if not valid then
				error("Cannot switch sessions: agent context changed", 0)
			end
			if not rawequal(ctx:service("agent"), agent) or not table_revision.unchanged(revision.state) then
				error("Cannot switch sessions: the active session or agent provider changed", 0)
			end
			if not target_matches() or not source_matches() then
				error("Cannot switch sessions: the file changed while it was being prepared", 0)
			end
			local activated, activation_err = pcall(session_guard, function()
				if target then
					checked_call(target.activate, target)
				end
			end)
			if not activated then
				local restored, restore_err = true, nil
				if S.file then
					restored, restore_err = pcall(checked_call, S.file.activate, S.file)
				end
				error(
					"target journal activation failed: "
						.. tostring(activation_err)
						.. (not restored and "; previous journal restore failed: " .. tostring(restore_err) or ""),
					0
				)
			end
			local adopted, err = pcall(session_guard, function()
				local adopt = agent.adopt_session
				if type(adopt) ~= "function" then
					error("agent service does not support atomic session publication", 0)
				end
				if not rawequal(ctx:service("agent"), agent) or not table_revision.unchanged(revision.state) then
					error("the active session or agent provider changed during publication", 0)
				end
				checked_call(adopt, agent, ctx, {
					id = snapshot.id,
					messages = messages,
					tool_states = snapshot.tool_states,
					queue = snapshot.queue,
					revision = revision.agent,
				})
				if not target_matches() or not source_matches() then
					error("the source or target file changed during agent publication", 0)
				end
			end)
			if not adopted then
				local restored, restore_err = true, nil
				if S.file then
					restored, restore_err = pcall(checked_call, S.file.activate, S.file)
				end
				error(
					"agent session publication failed or yielded: "
						.. tostring(err)
						.. (not restored and "; previous journal restore failed: " .. tostring(restore_err) or ""),
					0
				)
			end
			local old_source = lease.defer_source_close or lease.source_file
			local deferred_old = old_source and rawequal(old_source, S.file) and S.file or nil
			if deferred_old then
				-- A source that is also the active writer must retain its lock until the
				-- new state is installed; retire that writer immediately afterwards.
				S.file = nil
			elseif target and target == S.file then
				S.file = nil
			end
			local closed, close_err = close_file()
			if not closed then
				poison("session publication failed: " .. tostring(close_err))
				error("session publication failed: " .. tostring(close_err), 0)
			end
			local checked, matches = pcall(function()
				return target_matches() and source_matches()
			end)
			if not checked or not matches then
				if deferred_old then
					S.file = deferred_old
				end
				local err = "session publication failed: source or target changed during old session close"
				poison(err .. (not checked and ": " .. tostring(matches) or ""))
				error(err, 0)
			end
			for k in pairs(S) do
				S[k] = nil
			end
			for k, v in pairs(snapshot) do
				S[k] = v
			end
			if deferred_old then
				local checked, bound = pcall(function()
					return deferred_old:matches_path(deferred_old:path())
				end)
				local marked, marker_err, retire
				if not checked or type(bound) ~= "boolean" then
					marked = false
					marker_err = "old session binding could not be verified: " .. tostring(bound)
					retire = deferred_old.discard
				elseif not bound then
					-- The validated snapshot has already been installed. A detached writer
					-- cannot publish another marker or checkpoint at its former path.
					marked, retire = true, deferred_old.discard
					lease.retirement_warning =
						"Previous session file or lock changed externally; continuing from the captured snapshot"
				else
					marked, marker_err = pcall(
						checked_call,
						deferred_old.append,
						deferred_old,
						{ type = "state", state = "closed", timestamp = mare.task.now() },
						{ sync = true }
					)
					retire = deferred_old.close
				end
				local retired, retire_err = pcall(checked_call, retire, deferred_old)
				if not marked or not retired then
					local fallback_error
					if not retired then
						local discarded, err = pcall(function()
							checked_call(deferred_old.discard, deferred_old)
						end)
						if not discarded then
							fallback_error = err
						end
					end
					local err = not marked and marker_err or retire_err
					local message = "session publication failed: old session close failed: " .. tostring(err)
					if fallback_error then
						message = message .. "; fallback discard failed: " .. tostring(fallback_error)
					end
					poison(message)
					error(message, 0)
				end
			end
			-- Keep the source lock until the new live state is installed, then discard
			-- its inactive reservation before completion can fail to start.
			if lease.discard_target and lease.target and lease.target ~= target then
				local discarded, discard_err = pcall(checked_call, lease.target.discard, lease.target)
				if not discarded then
					poison("session publication failed: target discard failed: " .. tostring(discard_err))
					error("session publication failed: target discard failed: " .. tostring(discard_err), 0)
				end
			end
			lease.target = nil
		end)
	end

	local function finish_switch(lease, fn)
		local tx, rx = mare.task.channel()
		local ok, task = pcall(session_spawn, ctx, function()
			local sent = false
			if poison_reason() then
				return
			end
			local finish <close> = setmetatable({}, {
				__close = function()
					if not sent then
						poison("session completion was interrupted")
						tx:send(table.pack(false, "session completion was interrupted"))
					end
					release_switch(lease)
				end,
			})
			if lease.retirement_warning then
				local note = lease.retirement_warning
				lease.retirement_warning = nil
				pcall(warn, note)
			end
			local failure
			local function attempt(step, critical)
				local ok, err = pcall(step)
				if not ok then
					if critical then
						poison("session completion failed: " .. tostring(err))
					end
					failure = failure or err
				end
			end
			local result = table.pack(pcall(fn, attempt))
			if result[1] and failure then
				result = table.pack(false, "session committed but completion failed: " .. tostring(failure))
			elseif not result[1] then
				poison("session completion failed unexpectedly: " .. tostring(result[2]))
				result[2] = "session committed but completion failed: " .. tostring(result[2])
			end
			if not result[1] then
				ctx:log("error", result[2])
			end
			sent = true
			tx:send(result)
		end)
		if not ok then
			poison("session committed but completion could not start: " .. tostring(task))
			release_switch(lease)
			error("session committed but completion could not start: " .. tostring(task), 0)
		end
		lease.transferred = true
		local result = rx:recv()
		if not result then
			error("session committed but completion was interrupted", 0)
		end
		if not result[1] then
			error(result[2], 0)
		end
		return table.unpack(result, 2, result.n)
	end

	local function reset()
		close_file()
		S.unstable = nil
		-- a new or loaded session ends a startup -c / --resume failure (the TUI unblocks)
		S.resume_error = nil
		S.file, S.path, S.entries, S.list, S.leaf, S.name = nil, nil, {}, {}, nil, nil
		S.step_boundary = nil
		S.labels = {}
		S.tool_states = {}
		S.readonly = nil
		S.lenient = nil
		S.partial = false
		S.msg_count = 0
		S.preview = nil
		S.sandbox_mode = nil
		S.model_recs = {}
		S.initial_model_recorded = nil
		S.prunes = {} -- entry id -> replacement content (pruned tool outputs)
		S.queue = nil
		S.operations = {}
		S.pending_request = nil -- the last request marker without a reply (SPEC §3.6 part four)
		S.last_state = nil -- the last {type="state"} record read: "running" | "closed"
		S.crashed = nil -- the run that wrote this session last ended without a clean close
		S.parent_session = nil
		S.created = mare.task.now()
		S.id = mare.crypto.uuid()
		S.generation = mare.crypto.uuid()
		S.ids = setmetatable({}, { __mode = "k" })
		-- the file is created on the first write, but its path is fixed now so session events
		-- can report it (e.g. for terminal multiplexers that offer `mare -r <id>`)
		S.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(S.id, -8))
		ctx.agent:set_session_id(S.id)
	end

	--- session/changed {id, path, reason}: reason = "start"|"resume"|"new"|"fork"
	local function changed(reason)
		ctx:emit("session/changed", { id = S.id, path = S.path or S.planned, reason = reason })
	end

	local stored_form -- below: the entry as written (images moved to attachment files)
	local function ensure_file(valid)
		if S.readonly then
			error("session is open read-only (another process is writing it)", 0)
		end
		if S.file or disabled then
			return
		end
		local f = mare.store.open(S.planned)
		if valid and not valid() then
			pcall(f.close, f)
			error("session writer request was cancelled or its owner changed", 0)
		end
		-- the header and the entries so far go in as one synced batch; if that fails the
		-- handle (and its lock) is released at once and nothing refers to the file
		local batch = {
			{
				type = "session",
				version = 2,
				id = S.id,
				cwd = mare.cwd,
				created = S.created or mare.task.now(),
				parent_session = S.parent_session,
			},
		}
		local planned, generation = S.planned, S.generation
		S.path = planned -- attachments of copied (forked) entries go next to it
		for _, e in ipairs(S.list) do
			local stored = stored_form(e, nil, nil, valid)
			-- Attachment writes can yield. A write already issued may still complete,
			-- but cancellation must stop the parent and requested record from committing.
			if valid and not valid() then
				if S.generation == generation and S.path == planned then
					S.path = nil
				end
				pcall(f.close, f)
				error("session writer request was cancelled or its owner changed", 0)
			end
			batch[#batch + 1] = stored
		end
		batch[#batch + 1] = { type = "state", state = "running", timestamp = mare.task.now() }
		local ok, err = pcall(f.append_batch, f, batch, { sync = true })
		if not ok then
			S.path = nil
			pcall(f.close, f)
			error(err, 0)
		end
		local active, activation_error = pcall(f.activate, f)
		if not active then
			S.path = nil
			pcall(f.close, f)
			error(activation_error, 0)
		end
		S.file = f
	end

	-- pasted images live in `<session>.attachments/` next to the session file, referenced by
	-- path from the JSONL instead of inlined, and are deleted with the session (SPEC §3.3.1)
	local IMG_EXT = { ["image/png"] = "png", ["image/jpeg"] = "jpg", ["image/gif"] = "gif", ["image/webp"] = "webp" }
	local function attachments_dir(path)
		path = path or S.path
		return path and ((path:gsub("%.jsonl$", "")) .. ".attachments") or nil
	end
	--- the entry as written: user-message image data moved to attachment files (the in-memory
	--- entry keeps its data); unchanged when there's nothing to move or no session file
	stored_form = function(entry, path, stage, valid)
		local m = entry.type == "message" and entry.message
		if not (m and m.role == "user" and type(m.content) == "table") then
			return entry
		end
		local dir = attachments_dir(path)
		if not dir then
			return entry
		end
		local content, moved = {}, false
		for i, b in ipairs(m.content) do
			content[i] = b
			if b.type == "image" and type(b.data) == "string" and b.data ~= "" then
				if valid and not valid() then
					return nil
				end
				local bytes = mare.crypto.base64_decode(b.data)
				if not bytes then
					error("invalid base64 image data", 0)
				end
				local name = mare.crypto.sha256(bytes) .. "." .. (IMG_EXT[b.mime or ""] or "bin")
				local path = dir .. "/" .. name
				local wrote
				if stage then
					local ok, result = pcall(stage.write, stage, name, bytes)
					wrote = ok and result
				else
					-- A pathname is not proof of a complete object. Always atomically replace
					-- from the verified bytes, syncing the object and its parent directories
					-- before a message may durably refer to it (dsh attachment-local).
					wrote = mare.fs.write(path, bytes, { mode = 384, atomic = true, sync_boundary = dir .. "/.." })
				end
				if valid and not valid() then
					return nil
				end
				if not wrote then
					error("image attachment could not be durably written", 0)
				end
				if wrote then
					local c = {}
					for k, v in pairs(b) do
						c[k] = v
					end
					c.data, c.attachment = nil, name
					content[i], moved = c, true
				end
			end
		end
		if not moved then
			return entry
		end
		local msg = {}
		for k, v in pairs(m) do
			msg[k] = v
		end
		msg.content = content
		local e = {}
		for k, v in pairs(entry) do
			e[k] = v
		end
		e.message = msg
		return e
	end
	--- an entry read back: attachment references get their image data again
	local function hydrate(entry, path)
		local m = entry.type == "message" and entry.message
		if not (m and type(m.content) == "table") then
			return
		end
		local dir = attachments_dir(path)
		for _, b in ipairs(m.content) do
			if b.type == "image" and b.attachment and not b.data and dir then
				local bytes = mare.fs.read(dir .. "/" .. b.attachment)
				if bytes then
					b.data = mare.crypto.base64_encode(bytes)
				else
					-- the file is gone: say so instead of sending an empty image
					b.type, b.text = "text", "[image attachment missing: " .. b.attachment .. "]"
				end
			end
		end
	end

	-- Open and durably stage a new fork without selecting its journal.
	local function prepare_file(snapshot, lease)
		if disabled then
			return
		end
		snapshot.path = snapshot.planned
		local stage = snapshot.planned:gsub("%.jsonl$", "") .. ".u1-" .. mare.crypto.uuid() .. ".jsonl"
		local has_images = false
		for _, e in ipairs(snapshot.list) do
			local m = e.type == "message" and e.message
			if m and m.role == "user" and type(m.content) == "table" then
				for _, b in ipairs(m.content) do
					if b.type == "image" and type(b.data) == "string" and b.data ~= "" then
						has_images = true
						break
					end
				end
			end
		end
		-- Early checks avoid creating any staging artifacts for known collisions. Exclusive
		-- creation below remains authoritative if either path changes during preparation.
		if mare.fs.exists(snapshot.planned) then
			error("session file already exists: " .. snapshot.planned, 0)
		end
		local att_dir = attachments_dir(snapshot.planned)
		if has_images and att_dir and mare.fs.exists(att_dir) then
			error("session attachment directory already exists: " .. att_dir, 0)
		end
		if has_images then
			lease.stage = mare.store.reserve_staging_attachments(stage)
		end
		local batch = {
			{
				type = "session",
				version = 2,
				id = snapshot.id,
				cwd = mare.cwd,
				created = snapshot.created,
				parent_session = snapshot.parent_session,
			},
		}
		for _, e in ipairs(snapshot.list) do
			batch[#batch + 1] = stored_form(e, stage, lease.stage)
		end
		batch[#batch + 1] = { type = "state", state = "running", timestamp = mare.task.now() }
		-- All yielding attachment writes target the private staging directory. Reserve the final
		-- JSONL and attachment directory only after staging, then install and publish without yield.
		local f = mare.store.open(snapshot.planned, { create_new = true, defer_activation = true })
		lease.target = f
		if has_images then
			f:install_staged_attachments(lease.stage)
			lease.stage:close()
			lease.stage = nil
		end
		f:append_batch(batch, { sync = true })
		snapshot.file = f
	end

	-- One writer boundary for ordinary entries and atomic input/compaction batches. All
	-- yielding preparation stays private; the native append and complete publication do not yield.
	local function write_batch(entries, options, validate, publication)
		local failure = poison_reason()
		if failure then
			return nil, failure
		end
		if mare.exec.current() then
			return nil, "session publication is unavailable inside a tool call"
		end
		if S.readonly and not options.allow_readonly then
			return nil, "cannot commit to a read-only session"
		end
		local owner, generation = S.id, S.generation
		local function current()
			return S.id == owner and S.generation == generation and (not validate or validate())
		end
		if not current() then
			return nil, "session transaction became stale"
		end
		local persisting = options.persist ~= false and not S.readonly
		if persisting then
			local ok, err = pcall(ensure_file, current)
			if not ok then
				return nil, err
			end
		end
		local file = S.file
		local stored = {}
		local prepared, prepare_error = pcall(function()
			for i, entry in ipairs(entries) do
				stored[i] = persisting and stored_form(entry, nil, nil, current) or entry
				if not stored[i] then
					error("session transaction became stale", 0)
				end
			end
		end)
		if not prepared then
			return nil, prepare_error
		end
		return call_sync(function()
			local blocked = poison_reason()
			if blocked then
				return nil, blocked
			end
			if mare.exec.current() then
				return nil, "session publication is unavailable inside a tool call"
			end
			if S.file ~= file or not current() then
				return nil, "session transaction became stale"
			end
			if persisting and file then
				local ok, err =
					pcall(checked_call, file.append_batch, file, stored, { sync = options.sync, ack = options.ack })
				if not ok then
					return nil, err
				end
			end
			-- A committed batch cannot be rolled back by a failed or yielding replacement
			-- service. The canonical native guard poisons before exposing that failure.
			local published, publish_error = pcall(session_guard, function()
				for _, entry in ipairs(entries) do
					S.list[#S.list + 1] = entry
					if entry.id then
						S.entries[entry.id] = entry
					end
					if entry.type == "message" and entry.message and entry.message.role == "user" then
						S.turn_id = entry.id
					end
				end
				if publication then
					publication()
				end
			end)
			if not published then
				error("session committed but publication failed; recovery required: " .. tostring(publish_error), 0)
			end
			return true
		end)
	end

	local function add(entry, persist, sync, validate, publication)
		local parent = entry.parent
		local function current()
			return (not validate or validate()) and (entry.type ~= "message" or S.leaf == parent)
		end
		return write_batch({ entry }, {
			persist = persist,
			allow_readonly = true,
			sync = sync == true
				or entry.type == "message"
				or entry.type == "compaction"
				or (entry.type == "tool_state" and entry.state == "started"),
			ack = entry.type == "tool_state" and entry.state == "started" and entry.call_id or nil,
		}, current, publication)
	end

	local function add_batch(entries, validate, publication)
		return write_batch(entries, { persist = true, sync = true }, validate, publication)
	end

	-- Session-owned file operations sometimes originate in a sandboxed tool (for example a
	-- shell cwd change). This private worker starts with the plugin, outside tool context; it
	-- accepts only closures constructed by session's own modules, never a public escape API.
	if mare.exec.current() then
		error("session writer cannot initialize inside a tool context", 0)
	end
	local writer_tx, writer_rx = mare.task.channel()
	local pending, writer_closed = {}, false
	ctx:on_dispose(function()
		writer_closed = true
		for req in pairs(pending) do
			req.reply:send(table.pack(false, "session writer was disposed"))
		end
	end)
	local function valid(req)
		return not req.cancelled
			and not writer_closed
			and not switching()
			and (not req.owner or (req.owner.id == S.id and req.owner.generation == S.generation))
	end
	local function abandon(req)
		if req.abandon and req.result and req.result[1] and req.result[2] then
			pcall(req.abandon, req.result[2])
			req.result = nil
		end
	end
	ctx:spawn(function()
		while true do
			local req = writer_rx:recv()
			if not req then
				return
			end
			if req.cleanup then
				if type(req.cleanup) == "function" then
					pcall(req.cleanup)
				else
					abandon(req.cleanup)
				end
			elseif not writer_closed and pending[req] then
				local result
				if not valid(req) then
					result = table.pack(true, nil, "the originating session changed before the record was saved")
				else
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
	local function run_host(fn, owner, on_abandon)
		if not mare.exec.current() then
			if switching() or (owner and (owner.id ~= S.id or owner.generation ~= S.generation)) then
				return nil, "the originating session changed before the record was saved"
			end
			return fn(function()
				return not writer_closed
					and not switching()
					and (not owner or (owner.id == S.id and owner.generation == S.generation))
			end)
		end
		if writer_closed or not coroutine.isyieldable() then
			return nil, "session writer is unavailable in this tool context"
		end
		local tx, rx = mare.task.channel()
		local req = { run = fn, owner = owner, reply = tx, abandon = on_abandon }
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

	-- Do not let a caller-supplied metatable run later in the host worker.
	local function copy_from_tool(value)
		if mare.exec.current() then
			return mare.json.decode(mare.json.encode(value))
		end
		return value
	end

	return {
		warn = warn,
		drain_side = drain_side,
		require_idle = require_idle,
		turn_active = turn_active,
		switching = switching,
		begin_switch = begin_switch,
		poison_interrupted_completion = poison_interrupted_completion,
		release_switch = release_switch,
		requests_pending = requests_pending,
		new_id = new_id,
		revision = revision,
		new_snapshot = new_snapshot,
		prepare_file = prepare_file,
		publish = publish,
		finish_switch = finish_switch,
		close_file = close_file,
		reset = reset,
		changed = changed,
		ensure_file = ensure_file,
		hydrate = hydrate,
		add = add,
		add_batch = add_batch,
		run_host = run_host,
		defer_host = defer_host,
		copy_from_tool = copy_from_tool,
	}
end
