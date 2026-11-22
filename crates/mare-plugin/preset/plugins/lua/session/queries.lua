-- session.queries: the read-only `session` service methods (info, availability, entries,
-- leaf, ids, the session list);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, disabled, dir, session = D.ctx, D.S, D.disabled, D.dir, D.session
	local path_to, ensure_full = D.history.path_to, D.history.ensure_full

	-- A page token identifies one authorized view, not an authorization grant. Callers must
	-- assemble and filter the current view before invoking this helper on every request.
	function D.page(method, opts, rows, identity, extra_generation)
		local lib = require("mare_lib")
		local limit = opts.limit
		if limit == nil then
			limit = 20
		end
		if type(limit) ~= "number" or limit < 1 or limit % 1 ~= 0 then
			lib.fail("invalid_arguments", "limit must be a positive integer")
		end
		local caller_owner = (ctx.host_internal and ctx.host_internal.caller_owner and ctx.host_internal:caller_owner())
			or "host"
		local binding = mare.crypto.sha256(mare.json.encode_strict({
			method = method,
			owner = caller_owner,
			identity = identity,
		}))
		local row_hashes = {}
		for _, row in ipairs(rows) do
			row_hashes[#row_hashes + 1] = mare.crypto.sha256(mare.json.encode_strict(row))
		end
		local generation = mare.crypto.sha256(mare.json.encode_strict({
			session_id = S.id or false,
			generation = S.generation or false,
			epoch = ctx.kernel:session_epoch(),
			leaf_id = S.leaf or false,
			rows = mare.crypto.sha256(table.concat(row_hashes)),
			extra = extra_generation or false,
		}))
		local offset = 0
		if opts.cursor ~= nil then
			if type(opts.cursor) ~= "string" or #opts.cursor > 4096 then
				lib.fail("invalid_arguments", "invalid session cursor")
			end
			local ok, raw = pcall(mare.crypto.base64url_decode, opts.cursor)
			local decoded, token = false, nil
			if ok and type(raw) == "string" then
				decoded, token = pcall(mare.json.decode_lossless, raw)
			end
			if
				not decoded
				or type(token) ~= "table"
				or token.version ~= 1
				or type(token.method) ~= "string"
				or type(token.binding) ~= "string"
				or type(token.generation) ~= "string"
				or type(token.offset) ~= "number"
				or token.offset < 1
				or token.offset % 1 ~= 0
			then
				lib.fail("invalid_arguments", "invalid session cursor")
			end
			if token.method ~= method or token.binding ~= binding or token.generation ~= generation then
				lib.fail("stale_session", "session view changed; restart pagination")
			end
			if token.offset >= #rows then
				lib.fail("invalid_arguments", "invalid session cursor position")
			end
			offset = token.offset
		end
		local data = mare.json.array({})
		local last = offset + math.min(limit, #rows - offset)
		for i = offset + 1, last do
			data[#data + 1] = rows[i]
		end
		local result = { data = data }
		if last < #rows then
			result.next_cursor = mare.crypto.base64url_encode(mare.json.encode_strict({
				version = 1,
				method = method,
				binding = binding,
				generation = generation,
				offset = last,
			}))
		end
		return result
	end

	function session.info(_, _)
		-- ephemeral (--no-session, SPEC §5.1): nothing is persisted, no crash recovery
		return {
			id = S.id,
			generation = S.generation,
			session_epoch = ctx.kernel:session_epoch(),
			path = S.path or D.recorded_path,
			-- where the file is (or will be, from the first message on): fixed per session,
			-- so files kept next to it (snapshot journal) can be placed before it exists
			planned = (not disabled or D.recorded_path) and (S.path or D.recorded_path or S.planned) or nil,
			children_dir = (not disabled or D.recorded_path) and D.child_dir() or nil,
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
	function session.list_items(_, _, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "session.list_items options must be a table")
		end
		opts = opts or {}
		local branch = opts.branch or "all"
		if branch ~= "current" and branch ~= "all" then
			lib.fail("invalid_arguments", "branch must be `current` or `all`")
		end
		local direction = opts.direction or "asc"
		if direction ~= "asc" and direction ~= "desc" then
			lib.fail("invalid_arguments", "direction must be `asc` or `desc`")
		end
		local types_set
		if opts.types ~= nil then
			if type(opts.types) ~= "table" then
				lib.fail("invalid_arguments", "types must be an array of strings")
			end
			types_set = {}
			for _, t in ipairs(opts.types) do
				if type(t) ~= "string" or t == "" then
					lib.fail("invalid_arguments", "types entries must be non-empty strings")
				end
				types_set[t] = true
			end
		end
		ensure_full()
		local source = branch == "current" and (S.leaf and path_to(S.leaf) or {}) or S.list
		local entries = mare.projection.project(source, { preserve_invalid = true })
		local items = mare.store.project_items(mare.json.array(entries))
		local out = {}
		local n = #items
		local start_i, stop_i, step_i = 1, n, 1
		if direction == "desc" then
			start_i, stop_i, step_i = n, 1, -1
		end
		for i = start_i, stop_i, step_i do
			local item = items[i]
			if not types_set or types_set[item.type] then
				out[#out + 1] = item
			end
		end
		local types = false
		if types_set then
			types = mare.json.array({})
			for kind in pairs(types_set) do
				types[#types + 1] = kind
			end
			table.sort(types)
		end
		local res = D.page("session.list_items", opts, out, { branch = branch, types = types, direction = direction })
		if type(S.leaf) == "string" and S.leaf ~= "" then
			res.leaf_id = S.leaf
		end
		return res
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
		if snap.loaded and type(opts.session_epoch) == "string" and opts.session_epoch ~= "" then
			snap.session_epoch = opts.session_epoch
		end
		if type(opts.name) == "string" then
			snap.name = opts.name
		end
		if opts.name_revision ~= nil then
			snap.name_revision = math.floor(tonumber(opts.name_revision) or 0)
		end
		if type(opts.path) == "string" and opts.path ~= "" then
			snap.path = opts.path
		end
		if type(opts.parent_session_id) == "string" and opts.parent_session_id ~= "" then
			snap.parent_session_id = opts.parent_session_id
		end
		if type(opts.source_leaf_id) == "string" and opts.source_leaf_id ~= "" then
			snap.source_leaf_id = opts.source_leaf_id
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

	function D.normalize_cwd(p)
		local r = mare.fs.resolve(p)
		return (#r > 1 and r:gsub("[/\\]+$", "")) or r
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
			session_epoch = (ctx.kernel and ctx.kernel:session_epoch()) or nil,
			name = S.name,
			name_revision = S.name_revision or 0,
			cwd = S.cwd or mare.cwd,
			path = S.path or ((not disabled) and S.planned) or nil,
			parent_session_id = S.parent_session,
			leaf_id = S.leaf,
			loaded = true,
			status = (ctx.agent and ctx.agent:activity().busy) and "busy" or "idle",
			ephemeral = disabled == true,
			archived = archived,
			created_at = created,
			updated_at = tonumber(idx_updated) or math.max(created, mare.task.now()),
		})
	end

	function session.get(_, caller, session_id)
		local lib = require("mare_lib")
		if type(session_id) ~= "string" or session_id == "" then
			lib.fail("invalid_arguments", "session_id must be a non-empty string")
		end
		local unrestricted = mare.contracts.permitted("session", "update", caller)
		local resolved_host_cwd = D.normalize_cwd(mare.cwd)
		local function same_project(cwd)
			return type(cwd) == "string" and cwd ~= "" and D.normalize_cwd(cwd) == resolved_host_cwd
		end
		if
			session_id == S.id
			or (
				unrestricted
				and S.path
				and (session_id == S.path or D.normalize_cwd(session_id) == D.normalize_cwd(S.path))
			)
		then
			if not unrestricted and not same_project(S.cwd or mare.cwd) then
				lib.fail("unknown_session", ("no session matches %q"):format(session_id))
			end
			return D.current_session_snapshot()
		end
		local resolved_query = (not unrestricted and (session_id:find("[/\\]") or session_id:find("%.jsonl$"))) and nil
			or session_id
		local aok, arows = pcall(mare.store.index_read, { scope = "all", archived = "any", kind = "any" })
		local hits = {}
		local resolved_path = unrestricted and mare.fs.exists(session_id) and mare.fs.resolve(session_id) or nil
		if aok and type(arows) == "table" then
			for _, r in ipairs(arows) do
				-- Fail closed for restricted callers: rows without an explicit matching cwd are
				-- excluded before id/prefix matching so cross-project sessions cannot be probed.
				if unrestricted or same_project(r.cwd) then
					if resolved_path and (r.path == resolved_path or r.path == session_id) then
						hits = { r }
						break
					elseif resolved_query and r.id == resolved_query then
						hits = { r }
						break
					elseif
						resolved_query
						and type(r.id) == "string"
						and r.id:sub(1, #resolved_query) == resolved_query
					then
						hits[#hits + 1] = r
					end
				end
			end
		end
		if #hits > 1 then
			lib.fail("invalid_arguments", ("session id %q is ambiguous (%d matches)"):format(session_id, #hits))
		end
		local row = hits[1]
		if row then
			if row.id == S.id then
				if not unrestricted and not same_project(S.cwd or mare.cwd) then
					lib.fail("unknown_session", ("no session matches %q"):format(session_id))
				end
				return D.current_session_snapshot()
			end
			local known_row_cwd = type(row.cwd) == "string" and row.cwd ~= "" and row.cwd or nil
			local hdr = {}
			if type(row.path) == "string" and row.path ~= "" then
				local ok_rc, rc = pcall(mare.store.read_from_compaction, row.path)
				if ok_rc and type(rc) == "table" and type(rc.header) == "table" then
					hdr = rc.header
				end
			end
			local header_cwd = type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd or nil
			if not unrestricted and not same_project(header_cwd or known_row_cwd) then
				lib.fail("unknown_session", ("no session matches %q"):format(session_id))
			end
			local row_cwd = header_cwd or known_row_cwd or (unrestricted and mare.cwd) or nil
			local created = tonumber(hdr.created) or tonumber(row.created) or 0
			return D.session_snapshot({
				session_id = row.id,
				name = (type(row.title) == "string" and row.title ~= "" and row.title)
					or (type(hdr.name) == "string" and hdr.name ~= "" and hdr.name)
					or nil,
				cwd = (type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd) or row_cwd,
				path = row.path,
				parent_session_id = (
					type(hdr.parent_session) == "string"
					and hdr.parent_session ~= ""
					and hdr.parent_session
				)
					or (type(row.parent_session) == "string" and row.parent_session ~= "" and row.parent_session)
					or nil,
				loaded = false,
				archived = row.archived == true,
				created_at = created,
				updated_at = tonumber(row.updated) or created,
			})
		end
		if resolved_path then
			local ok_rc, rc = pcall(mare.store.read_from_compaction, resolved_path)
			local hdr = (ok_rc and type(rc) == "table" and type(rc.header) == "table") and rc.header or nil
			if hdr and type(hdr.id) == "string" and hdr.id ~= "" then
				local st = mare.fs.stat(resolved_path)
				local created = tonumber(hdr.created) or (st and tonumber(st.mtime)) or 0
				return D.session_snapshot({
					session_id = hdr.id,
					name = type(hdr.name) == "string" and hdr.name ~= "" and hdr.name or nil,
					cwd = (type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd) or mare.cwd,
					path = resolved_path,
					parent_session_id = type(hdr.parent_session) == "string"
							and hdr.parent_session ~= ""
							and hdr.parent_session
						or nil,
					loaded = false,
					archived = false,
					created_at = created,
					updated_at = (st and tonumber(st.mtime)) or created,
				})
			end
		end
		lib.fail("unknown_session", ("no session matches %q"):format(session_id))
	end

	function session.list(_, caller, opts)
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
		local unrestricted = mare.contracts.permitted("session", "update", caller)
		local normalize_cwd = D.normalize_cwd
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
		local host_loaded = ctx.host_internal
				and ctx.host_internal.loaded_sessions
				and ctx.host_internal:loaded_sessions()
			or nil
		local loaded_map, loaded_snapshot = {}, {}
		if type(host_loaded) == "table" then
			for _, item in ipairs(host_loaded) do
				if type(item) == "table" and type(item.session_id) == "string" and item.session_id ~= "" then
					loaded_map[item.session_id] = true
					loaded_snapshot[#loaded_snapshot + 1] = {
						session_id = item.session_id,
						session_epoch = item.session_epoch or false,
					}
				end
			end
			table.sort(loaded_snapshot, function(a, b)
				return a.session_id < b.session_id
			end)
		elseif type(S.id) == "string" and S.id ~= "" then
			loaded_map[S.id] = true
			loaded_snapshot[1] = { session_id = S.id, session_epoch = ctx.kernel:session_epoch() }
		end
		local filtered = {}
		for _, row in ipairs(out) do
			local hdr = type(row.header) == "table" and row.header or {}
			local idx = (type(hdr.id) == "string" and idx_by_id[hdr.id])
				or (type(row.path) == "string" and idx_by_path[row.path])
			local sid = (type(hdr.id) == "string" and hdr.id ~= "" and hdr.id) or (idx and idx.id) or ""
			local is_local = S.id ~= nil and sid ~= "" and sid == S.id
			local is_loaded = sid ~= "" and loaded_map[sid] == true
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
				local name = (is_local and S.name)
					or (idx and type(idx.title) == "string" and idx.title ~= "" and idx.title)
					or (type(hdr.name) == "string" and hdr.name ~= "" and hdr.name)
					or nil
				local created = tonumber(hdr.created) or (idx and tonumber(idx.created)) or tonumber(row.mtime) or 0
				local updated = (idx and tonumber(idx.updated)) or tonumber(row.mtime) or created
				filtered[#filtered + 1] = D.session_snapshot({
					session_id = sid,
					name = name,
					name_revision = is_local and (S.name_revision or 0) or nil,
					cwd = row_cwd,
					path = row.path,
					parent_session_id = parent_id,
					leaf_id = is_local and S.leaf or nil,
					loaded = is_loaded,
					status = is_local and ((ctx.agent and ctx.agent:activity().busy) and "busy" or "idle") or nil,
					ephemeral = is_local and (disabled == true) or nil,
					archived = is_arch,
					created_at = created,
					updated_at = updated,
				})
			end
		end
		announce()
		table.sort(filtered, function(a, b)
			if a.updated_at ~= b.updated_at then
				return a.updated_at > b.updated_at
			end
			if a.session_id ~= b.session_id then
				return a.session_id < b.session_id
			end
			return (a.path or "") < (b.path or "")
		end)
		return D.page("session.list", opts, filtered, {
			cwd = resolved_cwd_filter or false,
			archived = archived,
			parent_session_id = parent_filter or false,
			loaded = loaded_filter == nil and "any" or (loaded_filter and "loaded" or "unloaded"),
			all = all,
			unrestricted = unrestricted,
		}, loaded_snapshot)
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
				cwd = S.cwd or mare.cwd,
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
			session_epoch = ctx.kernel:session_epoch(),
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

	local function run_history(store_fn, args)
		if not (ctx.host_internal and ctx.host_internal.run_query) then
			require("mare_lib").fail("unavailable", "history query host capability is unavailable")
		end
		local snap = session.live_snapshot(session, ctx)
		local exec_opts = snap and { live_sessions = { snap } } or nil
		return ctx.host_internal:run_query(store_fn, args, exec_opts)
	end

	function session.search(_, _, opts)
		return run_history(mare.store.search_sessions, opts or {})
	end

	function session.search_items(_, _, opts)
		return run_history(mare.store.search_items, opts or {})
	end

	function session.get_item(_, _, opts)
		return run_history(mare.store.read_item, opts or {})
	end

	function session.trace(_, _, session_id)
		return run_history(mare.store.trace_session, { session_id = session_id })
	end

	function session.trace_item(_, _, opts)
		return run_history(mare.store.trace_item, opts or {})
	end
end
