-- session.queries: the read-only `session` service methods (info, availability, entries,
-- leaf, ids, the session list);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, disabled, dir, session = D.ctx, D.S, D.disabled, D.dir, D.session
	local path_to, ensure_full = D.history.path_to, D.history.ensure_full

	function session.info(_, _)
		-- ephemeral (--no-session, SPEC §5.1): nothing is persisted, no crash recovery
		return {
			id = S.id,
			generation = S.generation,
			path = S.path,
			-- where the file is (or will be, from the first message on): fixed per session,
			-- so files kept next to it (snapshot journal) can be placed before it exists
			planned = (not disabled) and (S.path or S.planned) or nil,
			children_dir = (not disabled) and D.child_dir() or nil,
			name = S.name,
			leaf = S.leaf,
			count = #S.list,
			ephemeral = (mare.args and mare.args.no_session) and true or nil,
			readonly = S.readonly or nil,
			-- read-only view of a file whose end still moved on the re-read (SPEC §3.6 part four)
			unstable = S.unstable or nil,
			-- the run that last wrote this (resumed) session ended without a clean close
			crashed = S.crashed,
			-- why -c / --resume found nothing to resume (headless exits 1 on it, SPEC §5.3.2)
			resume_error = S.resume_error,
		}
	end
	--- available() -> true | false, why: whether the session store can be used now (the
	--- commands' "session" availability). Not under --no-session (nothing is persisted or
	--- resumed, SPEC §5.1), not in a child agent (its sub-session belongs to the parent run)
	--- and not while session writes are failing (switching would drop the records still
	--- waiting to be written, SPEC §3.6 part four)
	function session.available(_, _)
		if mare.mode == "child" then
			return false, "in a child agent"
		end
		if disabled then
			return false, "without a saved session (--no-session)"
		end
		local ok, err = pcall(ctx.agent.persist_error, ctx.agent)
		if ok and err then
			return false, "while session writes are failing"
		end
		return true
	end
	function session.entries(_, _, opts)
		if not (type(opts) == "table" and opts.expand == false) then
			ensure_full()
		end
		return S.list
	end
	function session.path_to(_, _, leaf)
		ensure_full()
		return path_to(leaf or S.leaf)
	end
	function session.leaf(_, _)
		return S.leaf
	end
	function session.entry_id(_, _, msg)
		return S.ids[msg]
	end
	function D.session_snapshot(opts)
		local snap = {
			session_id = opts.session_id,
			cwd = opts.cwd,
			loaded = opts.loaded == true,
			archived = opts.archived == true,
			created_at = math.floor(tonumber(opts.created_at) or 0),
			updated_at = math.floor(tonumber(opts.updated_at) or tonumber(opts.created_at) or 0),
		}
		if type(opts.name) == "string" then
			snap.name = opts.name
		end
		if type(opts.path) == "string" and opts.path ~= "" then
			snap.path = opts.path
		end
		if type(opts.parent_session_id) == "string" and opts.parent_session_id ~= "" then
			snap.parent_session_id = opts.parent_session_id
		end
		if type(opts.leaf_id) == "string" and opts.leaf_id ~= "" then
			snap.leaf_id = opts.leaf_id
		end
		if opts.status == "idle" or opts.status == "busy" then
			snap.status = opts.status
		end
		if opts.ephemeral ~= nil then
			snap.ephemeral = opts.ephemeral == true
		end
		return snap
	end

	function D.current_session_snapshot()
		local archived = false
		local idx_updated
		if S.path then
			local ok, rows = pcall(mare.store.index_read, { scope = "all", archived = "any", id = S.id })
			if ok and type(rows) == "table" and rows[1] then
				archived = rows[1].archived == true
				idx_updated = rows[1].updated
			end
		end
		local created = tonumber(S.created) or mare.task.now()
		return D.session_snapshot({
			session_id = S.id,
			name = S.name,
			cwd = mare.cwd,
			path = S.path,
			parent_session_id = S.parent_session,
			leaf_id = S.leaf,
			loaded = true,
			status = (ctx.agent and ctx.agent:busy()) and "busy" or "idle",
			ephemeral = disabled == true,
			archived = archived,
			created_at = created,
			updated_at = tonumber(idx_updated) or math.max(created, mare.task.now()),
		})
	end

	function session.list(_, _, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "session.list options must be a table")
		end
		opts = opts or {}
		local all = opts.all == true
		local archived = opts.archived == true
		local cwd_filter = opts.cwd
		if cwd_filter ~= nil and (type(cwd_filter) ~= "string" or cwd_filter == "") then
			lib.fail("invalid_arguments", "cwd must be a non-empty string")
		end
		local parent_filter = opts.parent_session_id
		if parent_filter ~= nil and (type(parent_filter) ~= "string" or parent_filter == "") then
			lib.fail("invalid_arguments", "parent_session_id must be a non-empty string")
		end
		local loaded_filter = opts.loaded
		if loaded_filter ~= nil and type(loaded_filter) ~= "boolean" then
			lib.fail("invalid_arguments", "loaded must be a boolean")
		end
		local unrestricted = mare.contracts.permitted("session", "update")
		local function normalize_cwd(p)
			local r = mare.fs.resolve(p)
			return (#r > 1 and r:gsub("[/\\]+$", "")) or r
		end
		local resolved_host_cwd = normalize_cwd(mare.cwd)
		local resolved_cwd_filter = cwd_filter and normalize_cwd(cwd_filter) or nil
		if not unrestricted then
			if all then
				lib.fail("denied", "restricted callers cannot list sessions across projects")
			end
			if
				resolved_cwd_filter ~= nil
				and (mare.store.dir(resolved_cwd_filter) ~= dir or resolved_cwd_filter ~= resolved_host_cwd)
			then
				lib.fail("denied", "restricted callers cannot list sessions outside the current project")
			end
		end
		local limit
		if opts.limit ~= nil then
			if type(opts.limit) ~= "number" or opts.limit < 1 or opts.limit % 1 ~= 0 then
				lib.fail("invalid_arguments", "limit must be a positive integer")
			end
			limit = opts.limit
		end
		local warnings = {}
		local function listed(path)
			local rows, unsupported = mare.store.list(path)
			for _, p in ipairs(unsupported or {}) do
				warnings[#warnings + 1] = p
			end
			return rows
		end
		local function announce()
			if #warnings > 0 then
				D.warn_unsupported(warnings)
			end
		end
		local out
		if resolved_cwd_filter and not all then
			out = listed(mare.store.dir(resolved_cwd_filter))
		elseif all then
			out = {}
			for _, d in ipairs(mare.fs.list(mare.store.root) or {}) do
				if d.kind == "dir" then
					for _, s in ipairs(listed(mare.store.root .. "/" .. d.name)) do
						out[#out + 1] = s
					end
				end
			end
			table.sort(out, function(a, b)
				return a.mtime > b.mtime
			end)
		else
			out = listed(dir)
		end
		local idx_by_id, idx_by_path = {}, {}
		local aok, arows = pcall(mare.store.index_read, { scope = "all", archived = "any", kind = "any" })
		if aok and type(arows) == "table" then
			for _, r in ipairs(arows) do
				if type(r.id) == "string" and r.id ~= "" then
					idx_by_id[r.id] = r
				end
				if type(r.path) == "string" and r.path ~= "" then
					idx_by_path[r.path] = r
				end
			end
		end
		local filtered = {}
		for _, row in ipairs(out) do
			local hdr = type(row.header) == "table" and row.header or {}
			local idx = (type(hdr.id) == "string" and idx_by_id[hdr.id])
				or (type(row.path) == "string" and idx_by_path[row.path])
			local sid = (type(hdr.id) == "string" and hdr.id ~= "" and hdr.id) or (idx and idx.id) or ""
			local is_loaded = S.id ~= nil and sid ~= "" and sid == S.id
			local is_arch = (idx and idx.archived == true) or false
			local parent_id = (type(hdr.parent_session) == "string" and hdr.parent_session ~= "" and hdr.parent_session)
				or (idx and type(idx.parent_session) == "string" and idx.parent_session ~= "" and idx.parent_session)
				or nil
			local known_row_cwd = (type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd)
				or (idx and type(idx.cwd) == "string" and idx.cwd ~= "" and idx.cwd)
				or nil
			local row_cwd = known_row_cwd or (unrestricted and (cwd_filter or mare.cwd)) or nil
			if
				is_arch == archived
				and (parent_filter == nil or parent_id == parent_filter)
				and (loaded_filter == nil or is_loaded == loaded_filter)
				and (unrestricted or (row_cwd ~= nil and normalize_cwd(row_cwd) == resolved_host_cwd))
				and (not resolved_cwd_filter or (row_cwd ~= nil and normalize_cwd(row_cwd) == resolved_cwd_filter))
			then
				local name = (is_loaded and S.name)
					or (idx and type(idx.title) == "string" and idx.title ~= "" and idx.title)
					or (type(hdr.name) == "string" and hdr.name ~= "" and hdr.name)
					or nil
				local created = tonumber(hdr.created) or (idx and tonumber(idx.created)) or tonumber(row.mtime) or 0
				local updated = (idx and tonumber(idx.updated)) or tonumber(row.mtime) or created
				filtered[#filtered + 1] = D.session_snapshot({
					session_id = sid,
					name = name,
					cwd = row_cwd,
					path = row.path,
					parent_session_id = parent_id,
					leaf_id = is_loaded and S.leaf or nil,
					loaded = is_loaded,
					status = is_loaded and ((ctx.agent and ctx.agent:busy()) and "busy" or "idle") or nil,
					ephemeral = is_loaded and (disabled == true) or nil,
					archived = is_arch,
					created_at = created,
					updated_at = updated,
				})
				if limit and #filtered >= limit then
					break
				end
			end
		end
		announce()
		return { data = mare.json.array(filtered) }
	end
	--- id_of(msg) -> the session entry id of a message in the current context (nil when unknown)
	function session.id_of(_, _, msg)
		return S.ids[msg]
	end
	function session.live_snapshot(_, _)
		local path = (not disabled) and (S.path or S.planned) or nil
		if not S.id or not path or S.partial then
			return nil
		end
		local entries = {
			{
				type = "session",
				version = mare.store.format_version,
				id = S.id,
				cwd = mare.cwd,
				created = S.created,
				parent_session = S.parent_session,
			},
		}
		for _, e in ipairs(S.list) do
			entries[#entries + 1] = table.copy(e)
		end
		return {
			path = path,
			entries = entries,
			step_boundary = S.step_boundary and (1 + S.step_boundary) or nil,
		}
	end
	function session.baseline_cut(_, _)
		local cut = {
			list = S.list,
			count = #S.list,
			frozen = nil,
		}
		D._baseline_cuts[cut] = true
		local page_slice = require("mare_lib.baseline_page")
		return {
			parts = {
				{
					name = "entries",
					release = function()
						D._baseline_cuts[cut] = nil
						cut.frozen = nil
					end,
					page = function(cursor, max_bytes)
						return page_slice(cut.frozen or cut.list, cut.count, cursor, max_bytes)
					end,
				},
			},
		}
	end
end
