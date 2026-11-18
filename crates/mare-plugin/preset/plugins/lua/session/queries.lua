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
	function session.list(_, _, opts)
		local all = type(opts) == "table" and opts.all == true or false
		local archived = type(opts) == "table" and opts.archived == true or false
		local limit = type(opts) == "table"
				and type(opts.limit) == "number"
				and opts.limit >= 1
				and math.floor(opts.limit)
			or nil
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
		if all then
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
		local archived_ids, archived_paths = {}, {}
		local aok, arows = pcall(mare.store.index_read, { scope = "all", archived = true, kind = "any" })
		if aok and type(arows) == "table" then
			for _, r in ipairs(arows) do
				if type(r.id) == "string" and r.id ~= "" then
					archived_ids[r.id] = true
				end
				if type(r.path) == "string" and r.path ~= "" then
					archived_paths[r.path] = true
				end
			end
		end
		local filtered = {}
		for _, row in ipairs(out) do
			local id = type(row.header) == "table" and row.header.id
			local is_arch = (type(id) == "string" and archived_ids[id] == true)
				or (type(row.path) == "string" and archived_paths[row.path] == true)
			if is_arch == archived then
				filtered[#filtered + 1] = row
				if limit and #filtered >= limit then
					break
				end
			end
		end
		announce()
		return mare.json.array(filtered)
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
end
