-- session.children: sub-session files (session:child / children) and their live
-- transcript view;
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg, S, session = D.ctx, D.cfg, D.S, D.session

	local function needs_hash(s)
		return s:find("[[mare-value:", 1, true) ~= nil or (mare.projection.project(s)) ~= s
	end

	local function child_location(dir, run_name, file_name)
		local sep = mare.fs.sep
		local out = (dir or ""):gsub("[/\\]+$", "") .. sep .. "agents"
		if run_name then
			out = out .. sep .. run_name
			if file_name then
				out = out .. sep .. file_name
			end
		end
		return out
	end

	-- The host calls this before starting an automatically recorded child. The parent
	-- header must exist so its auxiliary files remain discoverable and deletable.
	function session.prepare_children(_, _)
		if D.disabled or S.readonly then
			return nil, "child transcripts require a writable saved session"
		end
		local owner = { id = S.id, generation = S.generation }
		return D.store.run_host(function(valid)
			D.store.ensure_file(valid)
			return true
		end, owner)
	end

	--- child(spec) -> handle: a sub-session
	--- stored as `<session dir>/agents/<run_id>/<seq>-<label>.jsonl` in the normal session
	--- format, written and locked through the same store. spec = {run_id, seq, label, meta?}.
	--- handle: {path, id, append(entry, opts), close()} — `append` takes ordinary entries
	--- (e.g. {type="message", message=...}); ids/parents are filled in. The file carries the
	--- session's open/close markers ({type="state"} "running" now, "closed" on close), so a
	--- reader (the agents list) tells a running, a finished and a crashed sub-agent apart by the
	--- same rule as a resumed session.
	function session.child(_, caller, spec)
		if D.disabled then
			error("sub-session transcripts are unavailable without a saved session", 0)
		end
		assert(type(spec) == "table" and spec.run_id, "session:child needs run_id")
		local run_id = tostring(spec.run_id)
		assert(run_id:match("^[%w_-]+$"), "session:child run_id must be a single safe name")
		local seq_num = tonumber(spec.seq) or 0
		assert(
			seq_num >= 0 and seq_num <= 999999 and seq_num % 1 == 0,
			"session:child seq must be a nonnegative integer"
		)
		local seq = math.floor(seq_num)
		local label = tostring(spec.label or "agent"):gsub("[^%w%-_.]", "-")
		local original_label = spec.label ~= nil and tostring(spec.label) or nil
		local raw_label = original_label or "agent"
		local meta = D.store.copy_from_tool(spec.meta)
		local owner = { id = S.id, generation = S.generation }
		local dir = D.child_dir()
		local function close_abandoned(h)
			h.close()
		end
		local handle, err = D.store.run_host(function(valid)
			-- Keep the parent writer lock through creation. Parent deletion holds the same
			-- lock while enumerating and locking every child.
			D.store.ensure_file(valid)
			if valid and not valid() then
				return nil, "session writer request was cancelled or its owner changed"
			end
			local function label_digest()
				return mare.crypto.sha256(owner.id .. "\0" .. run_id .. "\0" .. tostring(seq) .. "\0" .. raw_label)
			end
			local function run_digest(salt)
				return mare.crypto.sha256(owner.id .. "\0" .. run_id .. (salt or ""))
			end
			local projected_run = (mare.projection.project(run_id))
			local dir_run = needs_hash(run_id) and ("run-" .. run_digest():sub(1, 16)) or run_id
			local file_label = (needs_hash(raw_label) or needs_hash(label)) and ("lbl-" .. label_digest():sub(1, 16))
				or label
			local basename = ("%03d-%s.jsonl"):format(seq, file_label)
			local function rel_path()
				return ("agents/%s/%s"):format(dir_run, basename)
			end
			if needs_hash(basename) or needs_hash(dir_run .. "/" .. basename) or needs_hash(rel_path()) then
				file_label = "lbl-" .. label_digest():sub(1, 16)
				basename = ("%03d-%s.jsonl"):format(seq, file_label)
				if needs_hash(basename) then
					basename = "c-" .. label_digest():sub(1, 20) .. ".jsonl"
				end
				if needs_hash(rel_path()) and dir_run == run_id then
					dir_run = "run-" .. run_digest():sub(1, 16)
				end
				if needs_hash(rel_path()) then
					basename = "c-" .. label_digest():sub(1, 20) .. ".jsonl"
					if needs_hash(dir_run) or needs_hash("agents/" .. dir_run) or needs_hash(rel_path()) then
						dir_run = "r-" .. run_digest("\0dir"):sub(1, 16)
					end
					if needs_hash(rel_path()) then
						basename = label_digest():sub(1, 24) .. ".jsonl"
					end
				end
			end
			local rel = rel_path()
			if needs_hash(rel) then
				error("PROJECTION_INVALID: child transcript path overlaps registered value", 0)
			end
			local projected_cwd = (mare.projection.project(mare.cwd))
			local projected_label = original_label ~= nil and (mare.projection.project(original_label)) or nil
			local path = child_location(dir, dir_run, basename)
			local open_fn = coroutine.isyieldable() and mare.store.open_async or mare.store.open
			local ok_open, file = pcall(open_fn, path, { auxiliary = true, create_new = true })
			if not ok_open then
				local msg = tostring(file)
				if msg:lower():find("already exists", 1, true) then
					require("mare_lib").fail(
						"session.already_exists",
						("sub-session transcript already exists: %s"):format(path)
					)
				end
				error(file, 0)
			end
			local load_helpers = require("session.load_helpers")
			local function cleanup_failed_child()
				local has_discard = type(file.discard_async) == "function" or type(file.discard) == "function"
				local close_fn = has_discard and load_helpers.session_io_fn(file, file.discard_async, file.discard)
					or load_helpers.session_io_fn(file, file.close_async, file.close)
				if has_discard then
					local ok_discard, removed = pcall(close_fn, file, { remove_if_empty = true })
					if not ok_discard or removed == false then
						return
					end
				else
					pcall(close_fn, file)
				end
				local st = mare.fs.stat(path)
				if st and st.size > 0 and coroutine.isyieldable() then
					pcall(mare.store.delete, path)
				end
				local run_dir = child_location(dir, dir_run)
				if mare.fs.stat(run_dir) ~= nil then
					if coroutine.isyieldable() then
						pcall(mare.fs.remove, run_dir)
					else
						pcall(os.remove, run_dir)
					end
				end
			end
			local id = mare.crypto.uuid()
			local lib = require("mare_lib")
			local header_entry = {
				type = "session",
				version = mare.store.format_version,
				session_id = id,
				cwd = projected_cwd,
				created_at_ms = lib.to_epoch_ms(mare.task.now()),
				parent_session_id = owner.id,
				run_id = projected_run,
				label = projected_label,
				meta = meta,
			}
			local running_entry =
				{ type = "state", state = "running", created_at_ms = lib.to_epoch_ms(mare.task.now()) }
			local ok_write, write_res, write_extra = pcall(function()
				if
					load_helpers.is_userdata(file)
					and type(file.append_batch_async) == "function"
					and coroutine.isyieldable()
				then
					return file:append_batch_async({ header_entry, running_entry }, { sync = true })
				elseif load_helpers.is_userdata(file) and type(file.append_batch) == "function" then
					return file:append_batch({ header_entry, running_entry }, { sync = true })
				end
				local ok1, lossy = file:append(header_entry, { sync = true })
				if ok1 == false then
					return false, lossy
				end
				local ok2, err2 = file:append(running_entry, { sync = true })
				if ok2 == false then
					return false, err2
				end
				return true, lossy
			end)
			if not ok_write or write_res == false then
				local err_obj = not ok_write and write_res or (write_extra or "failed to write child transcript header")
				cleanup_failed_child()
				error(err_obj, 0)
			end
			D.store.warn_lossy_utf8(write_extra)
			local last
			local seen = {}
			local h = { path = path, session_id = id }
			function h.append(entry, opts)
				entry = D.store.copy_from_tool(entry)
				local sync = (opts and opts.sync) or entry.type == "message"
				return D.store.run_host(function()
					local ok, err = D.store.run_commit(function(is_cancelled)
						if is_cancelled and is_cancelled() then
							return nil, "child transcript write was cancelled"
						end
						if not file then
							error("child transcript is closed", 0)
						end
						if entry.entry_id ~= nil then
							assert(
								type(entry.entry_id) == "string" and entry.entry_id ~= "",
								"child entry id must be a nonempty string"
							)
							assert(not seen[entry.entry_id], "duplicate child entry id: " .. entry.entry_id)
							if needs_hash(entry.entry_id) then
								error("PROJECTION_INVALID: sensitive or reserved child transcript entry_id", 0)
							end
						else
							local eid
							repeat
								eid = mare.crypto.random_hex(8)
							until not seen[eid]
							entry.entry_id = eid
						end
						entry.parent_entry_id = entry.parent_entry_id == nil and last or entry.parent_entry_id
						entry.created_at_ms = entry.created_at_ms or lib.to_epoch_ms(mare.task.now())
						if is_cancelled and is_cancelled() then
							return nil, "child transcript write was cancelled"
						end
						local _, lossy
						if
							require("session.load_helpers").is_userdata(file)
							and type(file.append_batch_async) == "function"
							and coroutine.isyieldable()
						then
							_, lossy = file:append_batch_async({ entry }, { sync = sync })
						else
							_, lossy = file:append(entry, { sync = sync })
						end
						D.store.warn_lossy_utf8(lossy)
						seen[entry.entry_id] = true
						last = entry.entry_id
						return true
					end)
					if not ok then
						error(err, 0)
					end
				end)
			end
			local closed = false
			local dispose_writer
			local dispose_caller
			function h.close()
				if closed then
					return
				end
				closed = true
				local dw = dispose_writer
				dispose_writer = nil
				local dc = dispose_caller
				dispose_caller = nil
				if dw then
					pcall(dw)
				end
				if dc then
					pcall(dc)
				end
				return D.store.run_host(function()
					return D.store.run_commit(function()
						local f = file
						file = nil
						if f then
							local entry = {
								type = "state",
								state = "closed",
								created_at_ms = lib.to_epoch_ms(mare.task.now()),
							}
							if require("session.load_helpers").is_userdata(f) and coroutine.isyieldable() then
								if type(f.append_batch_async) == "function" then
									pcall(f.append_batch_async, f, { entry }, { sync = true })
								else
									pcall(f.append, f, entry, { sync = true })
								end
								local close_fn = type(f.close_async) == "function" and f.close_async or f.close
								pcall(close_fn, f)
							else
								pcall(f.append, f, entry, { sync = true })
								pcall(f.close, f)
							end
						end
					end, { must_run = true })
				end)
			end
			dispose_writer = ctx:effect(function()
				return function()
					if closed then
						return
					end
					-- Child disposers run before the store disposer. Mark interrupted publication
					-- first so closing a child cannot append a misleading clean marker.
					D.store.poison_interrupted_completion()
					h.close()
				end
			end, "session child writer")
			function h._attach_caller(disposer)
				if closed then
					if disposer then
						pcall(disposer)
					end
					return
				end
				dispose_caller = disposer
			end
			return h
		end, owner, close_abandoned)
		if not handle then
			return nil, err
		end
		-- The caller may be supplied by a tool; never invoke it on the host writer.
		-- Its registration can yield or fail, so retain ownership until it returns.
		local attached = false
		local guard <close> = setmetatable({}, {
			__close = function()
				if not attached then
					D.store.defer_host(function()
						handle.close()
					end)
				end
			end,
		})
		local caller_disposer = caller:effect(function()
			return handle.close
		end, "session child")
		handle._attach_caller(caller_disposer)
		handle._attach_caller = nil
		attached = true
		return handle
	end

	local function read_child_header(path)
		local ok, hdr = pcall(mare.store.read_header, path)
		if ok and type(hdr) == "table" then
			return true, hdr
		end
		return false, nil
	end

	--- children(run_id?) -> { {path, run_id, name} } sub-session files (newest run first)
	function session.children(_, _, run_id)
		local out = {}
		local dir = D.child_dir()
		local root = child_location(dir)
		local runs = mare.fs.list(root)
		for _, r in ipairs(runs or {}) do
			if r.kind == "dir" then
				for _, f in ipairs(mare.fs.list(child_location(dir, r.name)) or {}) do
					if f.name:match("%.jsonl$") or f.name:match("%.jsonl%.gz$") then
						local path = child_location(dir, r.name, f.name)
						local ok_header, header = read_child_header(path)
						if ok_header and type(header) == "table" then
							local effective_run_id
							if header.run_id == nil then
								effective_run_id = r.name
							elseif type(header.run_id) == "string" and header.run_id ~= "" then
								effective_run_id = header.run_id
							end
							if effective_run_id and (not run_id or effective_run_id == run_id) then
								out[#out + 1] = {
									path = path,
									run_id = effective_run_id,
									name = f.name,
								}
							end
						end
					end
				end
			end
		end
		table.sort(out, function(a, b)
			return a.path > b.path
		end)
		return out
	end

	-- render a session file's entries using the shared transcript projector
	local function transcript_node(entries)
		return require("mare_lib.transcript_projector").project_entries(entries, { expanded = true })
	end

	local transcript_gen = 0
	local transcript_cancel = nil

	local function cancel_transcript_poller()
		transcript_gen = transcript_gen + 1
		if transcript_cancel then
			transcript_cancel:cancel()
			transcript_cancel = nil
		end
	end

	ctx:effect(function()
		return cancel_transcript_poller
	end)

	--- load_transcript(path, title?, opts?): show any session file — including one still being
	--- written (a running sub-agent) — in the full-screen transcript view, refreshed while open;
	--- `opts.keys` go to `ui.transcript` (the view's own keys in its header)
	---@param opts? {keys?: {action: string|string[], label: string}[]}
	function session.load_transcript(_, _, path, title, opts)
		title = title or (path:match("([^/\\]+)%.jsonl%.gz$") or path:match("([^/\\]+)%.jsonl$") or path)
		cancel_transcript_poller()
		local gen = transcript_gen
		local cancel = mare.task.token()
		transcript_cancel = cancel
		local function show(refresh)
			-- a live file (a running sub-agent) may end in a half-written line; read-only view
			local ok, entries = pcall(mare.store.read, path, { lenient = true })
			if gen ~= transcript_gen or cancel:is_cancelled() then
				return false
			end
			if refresh and ui.transcript_title() ~= title then
				return false
			end
			ui.transcript(title, transcript_node(ok and entries or {}), opts)
			return true
		end
		-- Capture stat before the initial read so an append arriving between show(false)
		-- and the poller's first wake is never absorbed into `last`.
		local last = mare.fs.stat(path)
		if not show(false) then
			return
		end
		ctx:spawn(function()
			while gen == transcript_gen and not cancel:is_cancelled() do
				if not mare.task.sleep(cfg.transcript_poll_ms, cancel) then
					return
				end
				if gen ~= transcript_gen or cancel:is_cancelled() or ui.transcript_title() ~= title then
					return
				end
				local st = mare.fs.stat(path)
				if st and (not last or st.size ~= last.size or st.mtime ~= last.mtime) then
					last = st
					if not show(true) then
						return
					end
				end
			end
		end)
	end
end
