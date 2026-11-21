-- Helper functions for session/lifecycle.lua's load_opened flow.
local M = {}

local function one_line_err(err)
	local s = tostring(err)
	s = s:match("^(.-)\nstack traceback:") or s
	return (s:gsub("[\r\n]+", " "))
end
M.one_line_err = one_line_err

--- Prompt or fail when opening a locked or corrupt session file that could not be opened directly.
function M.resolve_unopened_mode(D, path, known, f)
	local msg = one_line_err(f)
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
		if locked and not corrupt and mare.args and mare.args.fork_session then
			local read_ok, err = pcall(D.read_validated_fork_snapshot, path, known and known.id or nil)
			if not read_ok then
				error(tostring(err), 0)
			end
			return true, false, false
		end
		require("mare_lib").fail(
			locked and "busy" or "corrupt",
			hint
				.. (
					locked and ": close the other writer and reopen, or view read-only in the TUI"
					or ": back up or repair the source, or view read-only in the TUI"
				)
		)
	end
	local items = {}
	local fork_available = locked and not corrupt
	local snapshot_error
	if fork_available then
		-- A lock error may hide a damaged source. Offer Fork only after a strict stable
		-- snapshot and completed-turn validation; the chosen action reads its own snapshot.
		local read_ok, err = pcall(D.read_validated_fork_snapshot, path, known and known.id or nil)
		if not read_ok then
			snapshot_error = tostring(err)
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
	local fork_it = fork_available and i == 1
	local readonly = not fork_it
	return fork_it, readonly, corrupt
end

--- Read backwards to the latest compaction only (SPEC §3.2.1), or read whole damaged/forked files.
function M.read_session_tail(D, path, known, opened, f, lease, fork_it, lenient)
	local tail
	local skipped = 0
	-- Lock-free reads (another writer, or a damaged file) are stat-checked: a file that keeps
	-- changing may still roll back its last batch (SPEC §3.6 part four).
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
		error("this session is being written right now and its end may still change — fork it again in a moment", 0)
	end
	return tail, skipped, stable
end

--- Resolve resume_cwd and shell_cwd when the session was recorded in another directory.
function M.resolve_resume_cwd(cfg, tail, path, opened, f, reuse, lease, snap, readonly)
	local rec = tail.header and tail.header.cwd
	local preparation_warnings = {}
	local last_to
	for _, e in ipairs(tail.entries or {}) do
		if e.type == "custom" and e.kind == "working-directory/change" and e.data then
			last_to = e.data.to
		end
	end
	local readonly_opened = false
	snap.resume_cwd = nil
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
				snap.resume_cwd = rec
			end
		elseif mode == "session" and exists then
			snap.resume_cwd = rec
		end
		if not exists and not snap.resume_cwd and not readonly then
			-- Never fall back silently (pi session-cwd.ts): say where it runs instead.
			local note = ("the session's directory %s no longer exists; continuing in %s"):format(rec, mare.cwd)
			preparation_warnings[#preparation_warnings + 1] = note
		end
	end
	-- Where the shell starts: the last recorded directory when resuming in the session's
	-- own directory (or when it was chosen), otherwise the launch directory — and only
	-- while that directory still exists.
	snap.restore_cwd = rec == mare.cwd or snap.resume_cwd ~= nil
	snap.shell_cwd = nil
	if rec == mare.cwd or snap.resume_cwd then
		snap.shell_cwd = last_to or snap.resume_cwd
		local st = snap.shell_cwd and mare.fs.stat(snap.shell_cwd)
		if snap.shell_cwd and not (st and st.kind == "dir") then
			local note = ("the shell's last directory %s no longer exists; it starts in %s"):format(
				snap.shell_cwd,
				snap.resume_cwd or mare.cwd
			)
			preparation_warnings[#preparation_warnings + 1] = note
			snap.shell_cwd = snap.resume_cwd
		end
	end
	return readonly, readonly_opened, preparation_warnings
end

--- Apply tail entries to the snapshot, handle partial compaction fallback, and prepare fork if needed.
function M.hydrate_snapshot(
	D,
	ctx,
	disabled,
	snap,
	history,
	tail,
	path,
	known,
	opened,
	f,
	lease,
	fork_it,
	readonly,
	readonly_opened,
	stable
)
	local entries = tail.entries
	local context_for, apply_entries, tail_covers_leaf =
		history.context_for, history.apply_entries, history.tail_covers_leaf
	snap.msg_count = known and known.messages or 0
	snap.preview = known and known.preview or nil
	if not known then
		for _, e in ipairs(entries) do
			if e.type == "message" then
				snap.msg_count = snap.msg_count + 1
			end
		end
	end
	apply_entries(entries, fork_it)
	-- The tail's current branch must include its compaction ancestry.
	if snap.partial and (readonly_opened or fork_it or not tail_covers_leaf()) then
		snap.entries, snap.list = {}, {}
		local all, _, _, st
		if opened then
			all, st = mare.store.read_snapshot(f, tail.revision), true
		else
			all, _, _, st = mare.store.read(path)
		end
		apply_entries(all)
		snap.partial = false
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
	local precomputed_settings, usage_stale
	if snap.partial then
		-- Inbox snapshots, message commit identities, and branch settings can precede
		-- the compaction tail. Replay a detached projection without expanding live history.
		local inbox = D.store.new_snapshot()
		inbox.restore_cwd, inbox.resume_cwd = snap.restore_cwd, snap.resume_cwd
		local all = opened and mare.store.read_snapshot(f, tail.revision) or mare.store.read(path)
		local inbox_history = require("session.history")({ ctx = ctx, S = inbox, disabled = disabled, store = D.store })
		inbox_history.apply_entries(all, true)
		snap.queue = inbox.queue
		snap.operations = inbox.operations or {}
		precomputed_settings = D.prepare_settings(snap.leaf, inbox_history, inbox)
		usage_stale = require("mare_lib").path_usage_stale(inbox_history.path_to(snap.leaf), inbox.list, false)
	end
	if not opened and not stable then
		snap.unstable = true
	end
	local made_fork = fork_it
	local msgs
	if made_fork then
		local before_id = mare.args and mare.args.fork_before_entry or nil
		local keep_all = before_id == nil
		local fork_opts = mare.args and { id = mare.args.session_id, name = mare.args.name } or nil
		snap = D.completed_fork_source(snap, before_id, keep_all)
		if D.ctx and D.ctx.host_internal and D.ctx.host_internal.take_fork_verified_images then
			local ok, verified = pcall(function()
				return D.ctx.host_internal:take_fork_verified_images()
			end)
			if ok and verified then
				D.hydrate_verified_fork_images(snap, verified)
			end
		end
		snap, msgs = D.prepare_fork(snap, nil, true, fork_opts)
		D.store.prepare_file(snap, lease)
		f, path, opened, readonly = snap.file, snap.path, snap.file ~= nil, false
	else
		msgs = context_for(snap.leaf)
	end
	if usage_stale == nil then
		local path_fn = made_fork
				and require("session.history")({ ctx = ctx, S = snap, disabled = disabled, store = D.store }).path_to
			or history.path_to
		usage_stale = require("mare_lib").path_usage_stale(path_fn(snap.leaf), snap.list, false)
	end
	if readonly_opened then
		opened = false
	end
	snap.file = opened and f or nil
	snap.readonly = readonly or nil
	snap.crashed = opened and not made_fork and snap.last_state ~= "closed" or nil
	return snap, msgs, f, path, opened, readonly, made_fork, precomputed_settings, usage_stale
end

--- Run post-publish finish_switch notifications, state appends, and lifecycle events.
function M.run_finish_switch(D, ctx, S, critical_call, changed, lease, opts)
	local preparation_warnings = opts.preparation_warnings
	local opened, made_fork, f, readonly = opts.opened, opts.made_fork, opts.f, opts.readonly
	local msgs, path, skipped = opts.msgs, opts.path, opts.skipped
	local fork_it, source_path = opts.fork_it, opts.source_path
	return D.store.finish_switch(lease, function(attempt)
		attempt(function()
			for _, note in ipairs(preparation_warnings) do
				mare.log("warn", note)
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
				-- No clean close after the last open: that run crashed or was killed (an older
				-- file without markers counts as one too — it can't prove otherwise).
				critical_call(f.append, f, { type = "state", state = "running", timestamp = mare.task.now() })
			end
		end, true)
		attempt(function()
			if readonly and mare.ui.connected() then
				ui.notify(require("session.readonly")().notice, "info")
			end
		end)
		attempt(function()
			D.restore_settings(S.leaf, opts.precomputed_settings)
		end, true)
		attempt(function()
			-- Inputs queued when the process stopped (dsh inbox) run as follow-ups.
			if S.queue and ((#(S.queue.steer or {}) + #(S.queue.follow or {})) > 0) and mare.ui.connected() then
				ui.notify("Restored queued messages from the last run — they run after your next prompt", "info")
			end
		end)
		attempt(function()
			local ag = ctx.agent --[[@as mare.AgentSpi]]
			ctx.bus:emit("agent/messages-replaced", { messages = ag:messages() })
		end)
		-- A request that never got a reply (crash mid-request): the agent records `aborted`
		-- and retries it with the same request id (SPEC §3.6 part four).
		attempt(function()
			if S.pending_request and S.file and ctx.agent.set_pending_request then
				critical_call(ctx.agent.set_pending_request, ctx.agent, S.pending_request, { clean = not S.crashed })
				S.pending_request = nil
			else
				S.pending_request = nil
			end
		end, true)
		attempt(function()
			changed(made_fork and "fork" or "resume")
		end)
		attempt(function()
			local ag = ctx.agent --[[@as mare.AgentSpi]]
			local current_msgs = ag:messages()
			local compacted = current_msgs ~= msgs or nil
			D.emit_loaded({
				messages = current_msgs,
				path = path,
				name = S.name,
				shell_cwd = S.shell_cwd,
				compacted = compacted,
				usage_stale = compacted == true or opts.usage_stale == true,
			})
		end)
		attempt(function()
			if ctx.agent:interrupted() and mare.ui.connected() then
				ui.notify("The last turn was interrupted — /continue resumes it from here", "warning")
			end
		end)
		attempt(function()
			-- Never skip damaged records silently (unlike pi): say how many were left out.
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
				ctx.bus:emit("session/damaged", { path = source_path, skipped = skipped, fork = fork_it })
			end)
		end
		return msgs
	end)
end

return M
