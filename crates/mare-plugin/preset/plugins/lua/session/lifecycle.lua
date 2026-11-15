-- session.lifecycle: opening a session file (load_file / load_opened), new sessions, the
-- per-session sandbox mode and model restore, then the service is provided;
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, S, disabled, session = D.ctx, D.cfg, D.S, D.disabled, D.session
	local close_file, reset, changed, add = D.store.close_file, D.store.reset, D.store.changed, D.store.add
	-- Capture the host binding before plugins can replace the public Lua table field. The opaque
	-- PolicyUd snapshot bypasses Lua-table parsing when restoring the session baseline.
	local restore_sandbox_base = mare.proc.sandbox.restore_snapshot
	local restoring_model = false -- resume sets the model: not a new model record
	local warn = D.store.warn
	-- nil alone is a legitimate success for setters; false or nil accompanied by
	-- an error is a reported failure and must not be mistaken for restoration.
	local function critical_call(fn, ...)
		local result = table.pack(fn(...))
		if result[1] == false or (result[1] == nil and result.n > 1 and result[2] ~= nil) then
			error(tostring(result[2] or "restoration refused"), 0)
		end
		return table.unpack(result, 1, result.n)
	end
	local function same_state(a, b)
		if type(a) ~= type(b) then
			return false
		end
		if type(a) ~= "table" then
			return a == b
		end
		for k, v in pairs(a) do
			if not same_state(v, b[k]) then
				return false
			end
		end
		for k in pairs(b) do
			if a[k] == nil then
				return false
			end
		end
		return true
	end
	-- A setter error is recoverable only when the setter left its own observable state unchanged.
	-- Its checked events happen after mutation, so a listener error must retain the poison barrier.
	local function recoverable_llm_call(fn, ...)
		local before = ctx.llm:_restore_snapshot()
		local result = table.pack(pcall(fn, ...))
		local failure
		if not result[1] then
			failure = result[2] or "setter failed"
		elseif result[2] == false then
			failure = result[3] or "restoration refused"
		elseif result[2] == nil and result.n > 2 and result[3] ~= nil then
			failure = result[3]
		else
			return true, table.unpack(result, 2, result.n)
		end
		if not same_state(before, ctx.llm:_restore_snapshot()) then
			error(tostring(failure), 0)
		end
		return false, failure
	end
	local function restore_default_model()
		local restored, model = recoverable_llm_call(ctx.llm.reset_session_model, ctx.llm)
		if not restored then
			warn("default model not restored: " .. tostring(model))
			return false
		end
		if not model then
			warn("no available default model; configure one before the next turn")
			return false
		end
		return true
	end
	local function restore_default_effort(note)
		local restored, err = recoverable_llm_call(ctx.llm.reset_session_effort, ctx.llm)
		if restored then
			warn(note)
		else
			warn(note .. "; default effort not restored: " .. tostring(err))
		end
	end
	-- Sandbox level per session (SPEC §5.9): a switch is written to the session log, applies
	-- from the next call and comes back on resume; a session without one uses the policy that
	-- was current before any session switched (the permissions plugin's default).
	local sandbox_base -- false = unconfined; nil = not captured yet
	local sandbox_base_snapshot
	local function capture_sandbox_base()
		if sandbox_base ~= nil then
			return
		end
		local policy, snapshot, omitted = mare.proc.sandbox.snapshot_current()
		sandbox_base = policy or false
		sandbox_base_snapshot = snapshot or false
		for _, path in ipairs(omitted) do
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
	end
	local function sandbox_apply(mode)
		capture_sandbox_base()
		local target = mode or sandbox_base or nil
		local omitted = {}
		if mode and type(mode) == "table" then
			target = {}
			for k, v in pairs(mode) do
				target[k] = v
			end
			for _, key in ipairs({ "writable", "write" }) do
				if type(mode[key]) == "table" then
					local roots = {}
					for _, path in ipairs(mode[key]) do
						if type(path) == "string" and mare.proc.sandbox.root_missing(path) then
							omitted[#omitted + 1] = path
						else
							roots[#roots + 1] = path
						end
					end
					target[key] = roots
				end
			end
		end
		local before_generation = mare.proc.sandbox.generation()
		local before_policy = mare.proc.sandbox.current()
		local ok, pol = pcall(critical_call, mare.proc.sandbox.set_current, target)
		local emit_changed = true
		if not ok then
			local failure = pol
			if
				mare.proc.sandbox.generation() ~= before_generation
				or not same_state(before_policy, mare.proc.sandbox.current())
			then
				error("sandbox mode restore failed after changing policy: " .. tostring(failure), 0)
			end
			local fallback_generation = mare.proc.sandbox.generation()
			local fallback_policy = mare.proc.sandbox.current()
			local restored, fallback = pcall(critical_call, mare.proc.sandbox.set_current, sandbox_base or nil)
			if not restored then
				local current = mare.proc.sandbox.current()
				if
					mare.proc.sandbox.generation() ~= fallback_generation
					or not same_state(fallback_policy, current)
				then
					error("sandbox default policy restore failed after changing policy: " .. tostring(fallback), 0)
				end
				local host_generation = mare.proc.sandbox.generation()
				local host_policy = mare.proc.sandbox.current()
				local host_restored, host_fallback, omitted_default, host_snapshot =
					pcall(restore_sandbox_base, sandbox_base_snapshot or false)
				if not host_restored then
					local after = mare.proc.sandbox.current()
					if mare.proc.sandbox.generation() ~= host_generation or not same_state(host_policy, after) then
						error(
							"host sandbox default restore failed after changing policy: " .. tostring(host_fallback),
							0
						)
					end
					if
						not same_state(after, sandbox_base or nil)
						or tostring(host_fallback):find("SANDBOX_INVALID_ROOT", 1, true)
					then
						error(
							"sandbox default policy cannot be confirmed after both restore paths failed: "
								.. tostring(host_fallback),
							0
						)
					end
					pol = after
					emit_changed = false
					warn(
						"session sandbox mode not restored: "
							.. tostring(failure)
							.. "; Lua and host setters failed before mutation; retained the known default policy: "
							.. tostring(host_fallback)
					)
				else
					pol = host_fallback
					sandbox_base = host_fallback or false
					sandbox_base_snapshot = host_snapshot or false
					warn(
						"session sandbox mode not restored: "
							.. tostring(failure)
							.. "; restored the default policy through the captured host PolicyUd snapshot after Lua fallback failed: "
							.. tostring(fallback)
					)
					for _, path in ipairs(omitted_default or {}) do
						warn("sandbox additional writable directory no longer exists: " .. path)
					end
				end
			else
				pol = fallback
				warn("session sandbox mode not restored: " .. tostring(failure) .. "; using the default policy")
			end
		end
		for _, path in ipairs(omitted) do
			if not mare.proc.sandbox.root_missing(path) then
				error("sandbox additional writable directory changed during restoration: " .. path, 0)
			end
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
		if emit_changed then
			ctx:emit("sandbox/changed", { policy = pol })
		end
		return pol
	end

	local load_opened -- the rest of load_file, once the open was tried
	function D.prepare_settings(leaf, history_mod, snapshot)
		local target = snapshot or S
		local hist = history_mod or D.history
		local settings = hist.settings_for(leaf)
		if target.restore_cwd ~= false then
			local cwd = settings.cwd or target.resume_cwd or mare.cwd
			local st = mare.fs.stat(cwd)
			if not (st and st.kind == "dir") then
				settings.cwd_warning = "the selected shell directory no longer exists: " .. tostring(cwd)
				cwd = target.resume_cwd or mare.cwd
			end
			settings.shell_cwd = cwd
		end
		return settings
	end
	function D.restore_settings(leaf, settings)
		settings = settings or D.prepare_settings(leaf)
		if settings.cwd_warning then
			warn(settings.cwd_warning)
		end
		S.shell_cwd = settings.shell_cwd
		S.sandbox_mode = settings.sandbox
		if settings.sandbox or sandbox_base ~= nil then
			sandbox_apply(settings.sandbox)
		end
		if ctx.llm then
			local rec = settings.model
			local src = mare.config_sources and (mare.config_sources() or {}).model
			local requested = src and src.layer == "cli" and mare.config.model or nil
			local source_model = rec and rec.model or nil
			if not source_model and requested then
				-- An explicit model record on this path is authoritative. With none,
				-- the last assistant's current-format metadata identifies the source.
				local path = D.history.path_to(leaf)
				for i = #path, 1, -1 do
					local message = path[i].type == "message" and path[i].message
					if message and message.role == "assistant" and message.model and message.provider then
						source_model = message.provider .. "/" .. message.model
						break
					end
				end
			end
			local msgs = ctx.agent:messages()
			if requested and not source_model and #msgs > 0 then
				ctx:emit_checked_local("llm/model-changing", { model = ctx.llm:current(), source_unknown = true })
			end
			if not requested or rec or source_model then
				restoring_model = true
				local restoring <close> = setmetatable({}, {
					__close = function()
						restoring_model = false
					end,
				})
				local restored_default_model = false
				if not rec then
					if not requested then
						restored_default_model = restore_default_model()
					end
					if not restored_default_model then
						restore_default_effort("branch has no effort record")
					end
				end
				if source_model then
					local restored, err = recoverable_llm_call(
						ctx.llm.set_model,
						ctx.llm,
						source_model,
						{ save = false, checked = true, restoring = true }
					)
					if not restored then
						warn("session model not restored: " .. tostring(err))
						if requested then
							ctx:emit_checked_local(
								"llm/model-changing",
								{ model = ctx.llm:current(), source_unknown = true }
							)
						end
						restored_default_model = restore_default_model()
					end
				end
				if rec and not rec.effort and not requested and not restored_default_model then
					restore_default_effort("branch has no effort record")
				end
				if rec and rec.effort then
					local restored, err =
						recoverable_llm_call(ctx.llm.set_effort, ctx.llm, rec.effort, { save = false, checked = true })
					if not restored then
						restore_default_effort("session effort not restored: " .. tostring(err))
					end
				end
			end
			if requested then
				-- CLI/child overrides must pass the same budget gate as Lua and RPC.
				-- Failure leaves the restored model in place and blocks startup requests.
				restoring_model = false
				critical_call(ctx.llm.set_model, ctx.llm, requested, { save = false, checked = true })
			end
		end
	end

	local function load_file(path, known, opts)
		local skip_policy = type(opts) == "table" and opts.skip_policy == true
		if not skip_policy then
			local before = ctx:policy("session/before-switch", { reason = "resume", target_path = path })
			if not before or before.decision ~= "allow" then
				error((before and before.reason) or "session switch cancelled", 0)
			end
		end
		local lease <close> = D.store.begin_switch()
		D.store.require_idle()
		local owner = S.id
		local drained, drain_err = D.store.drain_side(nil, owner)
		if not drained then
			if mare.ui.connected() then
				ui.notify(drain_err, "warning")
			end
			error(drain_err, 0)
		end
		-- one writer per session (SPEC §3.6): take the lock first — `open` validates the file,
		-- checks its format under the lock — and only then read. A file
		-- locked elsewhere or damaged (a bad line that isn't a torn tail) is left untouched; the
		-- user chooses a read-only view or a fork.
		-- --no-session (and a child agent) persist nothing (SPEC §5.1): `open` would take the
		-- lock the file and the session would then append to it — refused
		-- before anything touches the file
		if disabled then
			error(
				mare.mode == "child" and "a child agent doesn't resume sessions"
					or "--no-session: sessions are neither resumed nor written",
				0
			)
		end
		D.store.require_idle()
		-- Keep the current writer open while reading its own session. A concurrent turn must not
		-- lose its journal or fail because this load temporarily owns its lock.
		local revision = D.store.revision()
		local reuse = S.file ~= nil and S.file:matches_path(path)
		local opened, f
		if reuse then
			lease.reuse_path = path
			opened, f = true, S.file
		else
			-- `existing`: a missing path never creates a new headerless session.
			opened, f = pcall(mare.store.open, path, { existing = true, defer_activation = true })
			if opened then
				lease.target = f
				lease.discard_target = true
			end
		end
		-- Anything failing before handing the opened handle to S.file releases it now.
		local res = table.pack(pcall(load_opened, path, known, opened, f, revision, reuse, lease))
		if not res[1] then
			error(res[2], 0)
		end
		return table.unpack(res, 2, res.n)
	end
	load_opened = function(path, known, opened, f, revision, reuse, lease)
		local fork_it, readonly, lenient, readonly_opened = false, false, false, false
		if not opened then
			local msg = tostring(f)
			local here = msg:find("session is already open in this process", 1, true) ~= nil
			local locked = here or msg:find("session locked", 1, true) ~= nil
			local corrupt = msg:find("session file is corrupt", 1, true) ~= nil
			if not (locked or corrupt) then
				error(f, 0)
			end
			local hint = here and "this session is already open in this mare process (e.g. by a sub-agent)"
				or corrupt and ("this session file is damaged and was left untouched (" .. msg .. ")")
				or "this session is open in another mare process"
			if not mare.ui.connected() then
				error(
					hint
						.. (
							locked and ": close the other writer and reopen, or view read-only in the TUI"
							or ": back up or repair the source, or view read-only in the TUI"
						),
					0
				)
			end
			local items = {}
			local fork_available = locked and not corrupt
			local snapshot_error
			if fork_available then
				-- A lock error may hide a damaged source. Offer Fork only after a strict stable
				-- snapshot and completed-turn validation; the chosen action reads its own snapshot.
				local read_ok, observed = pcall(mare.store.read_fork_snapshot, path, known and known.id or nil)
				if not read_ok then
					snapshot_error = tostring(observed)
				else
					local valid, validation_error = pcall(D.validate_fork_source, observed, path)
					if not valid then
						snapshot_error = tostring(validation_error)
					end
				end
				if snapshot_error then
					fork_available = false
					if snapshot_error:find("session file is corrupt", 1, true) then
						corrupt = true
					elseif snapshot_error:find("id mismatch", 1, true) then
						error("Cannot fork: " .. snapshot_error, 0)
					end
				end
			end
			if corrupt and snapshot_error then
				hint = "this session file is damaged and was left untouched (" .. snapshot_error .. ")"
			elseif snapshot_error then
				hint = hint
					.. ": a stable completed snapshot could not be read; view read-only or retry after the writer finishes"
			end
			if fork_available then
				items[#items + 1] = { label = "Fork into a new session", detail = "use the last completed snapshot" }
			end
			items[#items + 1] = {
				label = "View read-only",
				detail = corrupt and "unreadable lines are skipped; nothing is written"
					or "nothing is written; tools with side effects won't run",
			}
			local i = ui.select({ title = hint, items = items })
			if i == nil then
				error("session switch cancelled", 0)
			end
			if fork_available and i == 1 then
				fork_it = true
			else
				readonly = true
			end
			lenient = corrupt
		end
		-- read backwards to the latest compaction only (SPEC §3.2.1): long sessions resume
		-- without parsing their whole history (a damaged file is read whole, leniently)
		local tail
		local skipped = 0
		-- lock-free reads (another writer, or a damaged file) are stat-checked: a file that keeps
		-- changing may still roll back its last batch (SPEC §3.6 part four)
		local stable = true
		if not opened then
			local all, nskipped
			if fork_it then
				all = mare.store.read_fork_snapshot(path, known and known.id or nil)
				D.validate_fork_source(all, path)
			else
				all, nskipped = mare.store.read_bound(path, lenient)
			end
			skipped = nskipped or 0
			local h = all[1]
			tail = { entries = all, partial = false, header = (h and h.type == "session") and h or nil }
		else
			tail = mare.store.read_tail_snapshot(f)
			lease.target_revision = tail.revision
			stable = tail.stable ~= false
		end
		if not opened and not stable and fork_it then
			error(
				"this session is being written right now and its end may still change — fork it again in a moment",
				0
			)
		end
		local entries = tail.entries
		local active = S
		local S = D.store.new_snapshot()
		local history = require("session.history")({ ctx = ctx, S = S, disabled = disabled, store = D.store })
		local path_to, context_for, apply_entries, tail_covers_leaf =
			history.path_to, history.context_for, history.apply_entries, history.tail_covers_leaf
		S.path = path
		S.lenient = lenient or nil
		S.partial = tail.partial
		if tail.header and tail.header.id then
			S.id = tail.header.id
			S.parent_session = tail.header.parent_session
			S.created = tail.header.created
		end
		-- the session was recorded somewhere else (SPEC §3.6 part four): never switch silently;
		-- the recorded directory is kept in the file whatever is chosen
		local rec = tail.header and tail.header.cwd
		local preparation_warnings = {}
		local last_to
		for _, e in ipairs(tail.entries or {}) do
			if e.type == "custom" and e.kind == "working-directory/change" and e.data then
				last_to = e.data.to
			end
		end
		S.resume_cwd = nil
		if type(rec) == "string" and rec ~= mare.cwd and not readonly then
			local st = mare.fs.stat(rec)
			local exists = st and st.kind == "dir"
			local mode = cfg.resume_cwd
			if mode == "ask" and mare.ui.connected() then
				local items = {}
				if exists then
					items[#items + 1] = { label = "Use the session's directory", detail = rec }
				end
				items[#items + 1] = { label = "Use the current directory", detail = mare.cwd }
				items[#items + 1] = { label = "View read-only", detail = "nothing is written" }
				local i = ui.select({
					title = exists and "This session was recorded in another directory"
						or ("This session's directory no longer exists: " .. rec),
					items = items,
				})
				if i == nil then
					error("session switch cancelled", 0)
				end
				local pick = items[i].label
				if pick == "View read-only" then
					readonly = true
					if opened then
						readonly_opened = true
						lease.source_file, lease.source_path, lease.source_revision = f, path, tail.revision
						lease.discard_target = not reuse
					end
				elseif pick == "Use the session's directory" then
					S.resume_cwd = rec
				end
			elseif mode == "session" and exists then
				S.resume_cwd = rec
			end
			if not exists and not S.resume_cwd and not readonly then
				-- never fall back silently (pi session-cwd.ts): say where it runs instead
				local note = ("the session's directory %s no longer exists; continuing in %s"):format(rec, mare.cwd)
				preparation_warnings[#preparation_warnings + 1] = note
			end
		end
		-- where the shell starts: the last recorded directory when resuming in the session's
		-- own directory (or when it was chosen), otherwise the launch directory — and only
		-- while that directory still exists
		S.restore_cwd = rec == mare.cwd or S.resume_cwd ~= nil
		S.shell_cwd = nil
		if rec == mare.cwd or S.resume_cwd then
			S.shell_cwd = last_to or S.resume_cwd
			local st = S.shell_cwd and mare.fs.stat(S.shell_cwd)
			if S.shell_cwd and not (st and st.kind == "dir") then
				local note = ("the shell's last directory %s no longer exists; it starts in %s"):format(
					S.shell_cwd,
					S.resume_cwd or mare.cwd
				)
				preparation_warnings[#preparation_warnings + 1] = note
				S.shell_cwd = S.resume_cwd
			end
		end
		S.msg_count = known and known.messages or 0
		S.preview = known and known.preview or nil
		if not known then
			for _, e in ipairs(entries) do
				if e.type == "message" then
					S.msg_count = S.msg_count + 1
				end
			end
		end
		apply_entries(entries, fork_it)
		-- The tail's current branch must include its compaction ancestry.
		if S.partial and (readonly_opened or fork_it or not tail_covers_leaf()) then
			S.entries, S.list = {}, {}
			local all, _, _, st
			if opened then
				all, st = mare.store.read_snapshot(f, tail.revision), true
			else
				all, _, _, st = mare.store.read(path)
			end
			apply_entries(all)
			S.partial = false
			if st == false then
				stable = false
				if not opened and fork_it then
					error(
						"this session is being written right now and its end may still change — fork it again in a moment",
						0
					)
				end
			end
		end
		local precomputed_settings
		if S.partial then
			-- Inbox snapshots, message commit identities, and branch settings can precede
			-- the compaction tail. Replay a detached projection without expanding live history.
			local inbox = D.store.new_snapshot()
			inbox.restore_cwd, inbox.resume_cwd = S.restore_cwd, S.resume_cwd
			local all = opened and mare.store.read_snapshot(f, tail.revision) or mare.store.read(path)
			local inbox_history =
				require("session.history")({ ctx = ctx, S = inbox, disabled = disabled, store = D.store })
			inbox_history.apply_entries(all, true)
			S.queue = inbox.queue
			S.operations = inbox.operations or {}
			precomputed_settings = D.prepare_settings(S.leaf, inbox_history, inbox)
		end

		if not opened and not stable then
			S.unstable = true
		end
		local source_path = path
		local made_fork = fork_it
		local msgs
		if made_fork then
			S = D.completed_fork_source(S, nil, true)
			S, msgs = D.prepare_fork(S, nil, true)
			D.store.prepare_file(S, lease)
			f, path, opened, readonly = S.file, S.path, S.file ~= nil, false
			history = require("session.history")({ ctx = ctx, S = S, disabled = disabled, store = D.store })
			path_to = history.path_to
		else
			msgs = context_for(S.leaf)
		end
		if readonly_opened then
			opened = false
		end
		S.file = opened and f or nil
		S.readonly = readonly or nil
		S.crashed = opened and not made_fork and S.last_state ~= "closed" or nil
		D.store.publish(lease, S, revision, msgs)
		S = active
		return D.store.finish_switch(lease, function(attempt)
			attempt(function()
				for _, note in ipairs(preparation_warnings) do
					ctx:log("warn", note)
					if not mare.ui.connected() then
						io.stderr:write("mare: " .. note .. "\n")
					end
				end
				if S.unstable and mare.ui.connected() then
					ui.notify(
						"Unstable: this session is being written right now — the read-only view may be incomplete",
						"warning"
					)
				end
			end)
			attempt(function()
				if opened and not made_fork then
					-- no clean close after the last open: that run crashed or was killed (an older
					-- file without markers counts as one too — it can't prove otherwise)
					critical_call(f.append, f, { type = "state", state = "running", timestamp = mare.task.now() })
				end
			end, true)
			attempt(function()
				if readonly then
					if mare.ui.connected() then
						ui.notify(require("session.readonly")().notice, "info")
					end
				end
			end)
			attempt(function()
				D.restore_settings(S.leaf, precomputed_settings)
			end, true)
			attempt(function()
				-- inputs queued when the process stopped (dsh inbox) run as follow-ups
				if S.queue and ((#(S.queue.steer or {}) + #(S.queue.follow or {})) > 0) then
					if mare.ui.connected() then
						ui.notify(
							"Restored queued messages from the last run — they run after your next prompt",
							"info"
						)
					end
				end
			end)
			attempt(function()
				ctx:emit("agent/messages-replaced", { messages = ctx.agent:messages() })
			end)
			-- a request that never got a reply (crash mid-request): the agent records `aborted`
			-- and retries it with the same request id (SPEC §3.6 part four)
			attempt(function()
				if S.pending_request and S.file and ctx.agent.set_pending_request then
					critical_call(
						ctx.agent.set_pending_request,
						ctx.agent,
						S.pending_request,
						{ clean = not S.crashed }
					)
					S.pending_request = nil
				else
					S.pending_request = nil
				end
			end, true)
			attempt(function()
				changed(made_fork and "fork" or "resume")
			end)
			attempt(function()
				ctx:emit("session/loaded", {
					messages = ctx.agent:messages(),
					path = path,
					name = S.name,
					shell_cwd = S.shell_cwd,
					compacted = ctx.agent:messages() ~= msgs or nil,
				})
			end)
			attempt(function()
				if ctx.agent:interrupted() and mare.ui.connected() then
					ui.notify("The last turn was interrupted — /continue resumes it from here", "warning")
				end
			end)
			attempt(function()
				-- never skip damaged records silently (unlike pi): say how many were left out
				if skipped > 0 then
					local what = fork_it and "the fork keeps only the history before the first damaged record"
						or "read-only view"
					if mare.ui.connected() then
						ui.notify(
							("Skipped %d damaged record%s — %s"):format(skipped, skipped == 1 and "" or "s", what),
							"warning"
						)
					end
				end
			end)
			if skipped > 0 then
				attempt(function()
					ctx:emit("session/damaged", { path = source_path, skipped = skipped, fork = fork_it })
				end)
			end
			return msgs
		end)
	end
	function session.switching(_, _)
		return D.store.switching()
	end
	function session.load(_, _, path)
		return load_file(path)
	end
	function session.new(_, _)
		local before = ctx:policy("session/before-switch", { reason = "new" })
		if not before or before.decision ~= "allow" then
			error((before and before.reason) or "session switch cancelled", 0)
		end
		local lease <close> = D.store.begin_switch()
		D.store.require_idle()
		local owner = S.id
		local drained, drain_err = D.store.drain_side(nil, owner)
		if not drained then
			if mare.ui.connected() then
				ui.notify(drain_err, "warning")
			end
			error(drain_err, 0)
		end
		local revision = D.store.revision()
		local snapshot = D.store.new_snapshot()
		D.store.publish(lease, snapshot, revision, {})
		return D.store.finish_switch(lease, function(attempt)
			attempt(function()
				if sandbox_base ~= nil then
					sandbox_apply(nil)
				end
			end, true)
			attempt(function()
				ctx:emit("agent/messages-replaced", { messages = {} })
			end)
			attempt(function()
				changed("new")
			end)
			attempt(function()
				ctx:emit("session/new", { id = S.id, path = S.planned })
			end)
		end)
	end
	--- set_sandbox_mode(spec) -> policy | nil (unconfined): switch this session's sandbox policy
	--- (`mare.proc.sandbox.set_current` spec). Logged in the session, effective from the next
	--- call, restored on resume. Errors on an invalid spec (e.g. a bad extra root).
	function session.set_sandbox_mode(_, _, spec)
		capture_sandbox_base()
		local pol = mare.proc.sandbox.set_current(spec)
		S.sandbox_mode = pol or { level = "danger-full-access" }
		add({
			type = "custom",
			kind = "sandbox/mode",
			data = S.sandbox_mode,
			at = S.leaf or false,
			timestamp = mare.task.now(),
		}, S.file ~= nil)
		ctx:emit("sandbox/changed", { policy = pol })
		return pol
	end
	-- Optional internal hook for the permissions plugin: set the host's configured baseline before
	-- applying its initial preset, even when the session service was loaded first with no policy.
	function session.set_default_sandbox_mode(_, _, spec)
		local policy, snapshot, omitted = mare.proc.sandbox.snapshot_policy(spec)
		sandbox_base = policy or false
		sandbox_base_snapshot = snapshot or false
		for _, path in ipairs(omitted) do
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
		return true
	end
	ctx:on_local("llm/model-changed", function(ev)
		if ev.model and not restoring_model and not ev.scoped_only then
			local effort = ev.global_effort
			if effort == nil and ev.scope == nil then
				effort = ev.effort
			end
			local ok, err =
				add({ type = "model", model = ev.model.ref, effort = effort, at = S.leaf or false }, S.file ~= nil)
			if not ok then
				-- not fatal (the next resume picks the default model), but never silent
				ctx:log("warn", "model switch not recorded in the session: " .. tostring(err))
			end
		end
	end)

	return { load_file = load_file, reset = reset }
end
