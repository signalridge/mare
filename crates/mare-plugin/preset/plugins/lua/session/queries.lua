-- session.queries: the read-only `session` service methods (info, availability, entries,
-- leaf, ids, the session list);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply.
return function(D)
	local ctx, S, disabled, dir, session = D.ctx, D.S, D.disabled, D.dir, D.session
	local native_store_list = mare.store and mare.store.list
	local native_store_index_read = mare.store and mare.store.index_read
	local native_store_list_stamp = mare.store and mare.store.list_stamp
	local native_store_dir = mare.store and mare.store.dir
	local native_fs_list = mare.fs and mare.fs.list
	local function path_to(...)
		return D.history.path_to(...)
	end
	local function ensure_full(...)
		return D.history.ensure_full(...)
	end

	local function validate_limit(opts, lib)
		local limit = opts.limit
		if limit == nil then
			limit = 20
		end
		if type(limit) ~= "number" or limit < 1 or limit % 1 ~= 0 then
			lib.fail("invalid_arguments", "limit must be a positive integer")
		end
		return limit
	end

	local function decode_cursor(opts, expected_method, lib)
		if opts.cursor == nil then
			return nil
		end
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
			or type(token.key) ~= "table"
		then
			lib.fail("invalid_arguments", "invalid session cursor")
		end
		if token.method ~= expected_method then
			lib.fail("stale_session", "session view changed; restart pagination")
		end
		return token
	end

	local function encode_cursor(method, scope, key)
		local payload = { version = 1, method = method, key = key }
		for k, v in pairs(scope or {}) do
			payload[k] = v
		end
		return mare.crypto.base64url_encode(mare.json.encode_strict(payload))
	end

	local function scope_matches(token, scope, lib)
		for k, v in pairs(scope or {}) do
			if token[k] ~= v then
				lib.fail("stale_session", "session view changed; restart pagination")
			end
		end
	end

	-- Stateless keyset pagination: callers assemble and filter the current view on every
	-- call, and cursors encode only the resume key plus query/session-epoch scope.
	function D.page(method, opts, rows, spec)
		local lib = require("mare_lib")
		local limit = validate_limit(opts, lib)
		local token = decode_cursor(opts, method, lib)
		local start_idx = 1
		if token then
			if not spec.valid_key(token.key) then
				lib.fail("invalid_arguments", "invalid session cursor")
			end
			scope_matches(token, spec.scope, lib)
			start_idx = spec.find_start(rows, token.key)
		end
		local data = mare.json.array({})
		local last = math.min(start_idx + limit - 1, #rows)
		for i = start_idx, last do
			data[#data + 1] = lib.copy_deep(rows[i])
		end
		local result = { data = data }
		if last >= start_idx and last < #rows then
			result.next_cursor = encode_cursor(method, spec.scope, spec.key_of(rows[last], last))
		end
		return result
	end

	local function anchor_page_spec(scope, key_field, lookup_fn)
		return {
			scope = scope,
			key_of = function(row, i)
				return { id = lookup_fn(row, i) }
			end,
			valid_key = function(key)
				return type(key.id) == "string" and key.id ~= ""
			end,
			find_start = function(rows, key)
				local lib = require("mare_lib")
				for i = 1, #rows do
					if lookup_fn(rows[i], i) == key.id then
						return i + 1
					end
				end
				lib.fail("stale_session", ("cursor %s not found; restart pagination"):format(key_field))
			end,
		}
	end

	D.anchor_page_spec = anchor_page_spec

	local function lru_get(cache, key)
		local val = cache.entries[key]
		if val == nil then
			return nil
		end
		for i = 1, #cache.order do
			if cache.order[i] == key then
				if i < #cache.order then
					table.remove(cache.order, i)
					cache.order[#cache.order + 1] = key
				end
				break
			end
		end
		return val
	end

	local function lru_set(cache, limit, key, val)
		if cache.entries[key] == nil then
			cache.order[#cache.order + 1] = key
			if #cache.order > limit then
				local oldest = table.remove(cache.order, 1)
				cache.entries[oldest] = nil
			end
		else
			lru_get(cache, key)
		end
		cache.entries[key] = val
	end

	function session.identity(_, _)
		return D.store.current_owner()
	end

	function session.info(_, _)
		-- ephemeral: nothing is persisted, no crash recovery
		return {
			session_id = S.id,
			session_epoch = D.store.current_epoch(),
			path = S.path or D.recorded_path,
			-- where the file is (or will be, from the first message on): fixed per session,
			-- so files kept next to it (snapshot journal) can be placed before it exists
			planned = (not disabled or D.recorded_path) and (S.path or D.recorded_path or S.planned) or nil,
			children_dir = (not disabled or D.recorded_path) and D.child_dir() or nil,
			name = S.name,
			leaf_entry_id = S.leaf,
			count = #S.list,
			ephemeral = (mare.args and mare.args.no_session) and true or nil,
			readonly = S.readonly or nil,
			-- read-only view of a file whose end still moved on the re-read
			unstable = S.unstable or nil,
			-- the run that last wrote this (resumed) session ended without a clean close
			crashed = S.crashed,
			-- why -c / --resume found nothing to resume
			resume_error = S.resume_error,
			resume_error_code = S.resume_error_code,
		}
	end
	--- available() -> true | false, why: whether the session store can be used now (the
	--- commands' "session" availability). Not under --no-session (nothing is persisted or
	--- resumed), not in a child agent (its sub-session belongs to the parent run)
	--- and not while session writes are failing (switching would drop the records still
	--- waiting to be written)
	function session.available(_, _)
		if mare.mode == "child" then
			return false, "in a child agent"
		end
		if disabled then
			return false, "without a saved session (--no-session)"
		end
		local ok, err = pcall(ctx.agent.persist_error, ctx.agent)
		-- An ordinary in-flight write during an active turn is not a write failure; session
		-- switches still check `agent:persist_error()` directly inside `require_idle()`.
		if ok and err and err ~= "session persistence in progress" then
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
		local VALID_ITEM_TYPES = {
			user_message = true,
			assistant_message = true,
			tool_call = true,
			custom = true,
		}
		local types_set
		if opts.types ~= nil then
			if type(opts.types) ~= "table" then
				lib.fail("invalid_arguments", "types must be an array of strings")
			end
			types_set = {}
			for _, t in ipairs(opts.types) do
				if type(t) ~= "string" or not VALID_ITEM_TYPES[t] then
					lib.fail(
						"invalid_arguments",
						("invalid session item type `%s` (expected user_message, assistant_message, tool_call, or custom)"):format(
							tostring(t)
						)
					)
				end
				types_set[t] = true
			end
		end
		ensure_full()
		local types = nil
		local types_key = ""
		if types_set then
			types = mare.json.array({})
			for kind in pairs(types_set) do
				types[#types + 1] = kind
			end
			table.sort(types)
			types_key = table.concat(types, "\0")
		end
		local source = branch == "current" and (S.leaf and path_to(S.leaf) or {}) or S.list
		local entries = mare.projection.project(source, { preserve_invalid = true, schema = "journal_entry" })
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
		local epoch = ctx.kernel:session_epoch()
		local res = D.page(
			"session.list_items",
			opts,
			out,
			anchor_page_spec(
				{
					session_id = S.id or false,
					epoch = epoch,
					branch = branch,
					direction = direction,
					types = types_key,
					leaf = (branch == "current") and (S.leaf or false) or false,
				},
				"item_id",
				function(row)
					return row.item_id
				end
			)
		)
		if type(S.leaf) == "string" and S.leaf ~= "" then
			res.leaf_entry_id = S.leaf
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
		local lib = require("mare_lib")
		local created_ms = lib.to_epoch_ms(tonumber(opts.created_at_ms)) or 0
		local updated_ms = lib.to_epoch_ms(tonumber(opts.updated_at_ms)) or created_ms
		local snap = {
			session_id = opts.session_id,
			cwd = opts.cwd,
			loaded = opts.loaded == true,
			archived = opts.archived == true,
			created_at_ms = created_ms,
			updated_at_ms = updated_ms,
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
		if type(opts.source_leaf_entry_id) == "string" and opts.source_leaf_entry_id ~= "" then
			snap.source_leaf_entry_id = opts.source_leaf_entry_id
		end
		if type(opts.leaf_entry_id) == "string" and opts.leaf_entry_id ~= "" then
			snap.leaf_entry_id = opts.leaf_entry_id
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
			local ok, rows = pcall(mare.store.index_read, { scope = "all", archived = "any", session_id = S.id })
			if ok and type(rows) == "table" and rows[1] then
				archived = rows[1].archived == true
				idx_updated = rows[1].updated_at_ms
			end
		end
		local parent_session_id = S.parent_session_id
		if not parent_session_id and D.recorded_path then
			local ok_h, hdr = pcall(mare.store.read_header, D.recorded_path)
			if
				ok_h
				and type(hdr) == "table"
				and type(hdr.parent_session_id) == "string"
				and hdr.parent_session_id ~= ""
			then
				parent_session_id = hdr.parent_session_id
				S.parent_session_id = parent_session_id
			end
		end
		local created = tonumber(S.created_at_ms) or mare.task.now()
		return D.session_snapshot({
			session_id = S.id,
			session_epoch = (ctx.kernel and ctx.kernel:session_epoch()) or nil,
			name = S.name,
			name_revision = S.name_revision or 0,
			cwd = S.cwd or mare.cwd,
			path = S.path or D.recorded_path or ((not disabled) and S.planned) or nil,
			parent_session_id = parent_session_id,
			leaf_entry_id = S.leaf,
			loaded = true,
			status = (ctx.agent and ctx.agent:activity().busy) and "busy" or "idle",
			ephemeral = disabled == true,
			archived = archived,
			created_at_ms = created,
			updated_at_ms = tonumber(idx_updated) or math.max(created, mare.task.now()),
		})
	end

	local function loaded_sessions_info()
		local host_loaded = ctx.kernel and ctx.kernel.list_sessions and ctx.kernel:list_sessions() or nil
		local loaded_map, loaded_epochs, loaded_snapshot, loaded_status = {}, {}, {}, {}
		if type(host_loaded) == "table" then
			for _, item in ipairs(host_loaded) do
				if type(item) == "table" and type(item.session_id) == "string" and item.session_id ~= "" then
					loaded_map[item.session_id] = true
					loaded_status[item.session_id] = item.busy ~= nil and (item.busy and "busy" or "idle") or nil
					if type(item.session_epoch) == "string" and item.session_epoch ~= "" then
						loaded_epochs[item.session_id] = item.session_epoch
					end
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
			local epoch = (ctx.kernel and ctx.kernel.session_epoch and ctx.kernel:session_epoch()) or nil
			loaded_map[S.id], loaded_epochs[S.id] = true, epoch
			loaded_snapshot[1] = { session_id = S.id, session_epoch = epoch or false }
		end
		return loaded_map, loaded_epochs, loaded_snapshot, loaded_status
	end

	function session.get(_, caller, session_id)
		local lib = require("mare_lib")
		if type(session_id) ~= "string" or session_id == "" then
			lib.fail("invalid_arguments", "session_id must be a non-empty string")
		end
		local cross_project = not mare.contracts.is_peer(caller)
		local path_like = session_id:find("[/\\]") or session_id:find("%.jsonl$") or session_id:find("%.jsonl%.gz$")
		local allow_path = path_like and mare.contracts.allows_session_path(caller) or false
		local resolved_host_cwd = D.normalize_cwd(mare.cwd)
		local function same_project(cwd)
			return type(cwd) == "string" and cwd ~= "" and D.normalize_cwd(cwd) == resolved_host_cwd
		end
		local cur_path = S.path or D.recorded_path
		if
			session_id == S.id
			or (
				allow_path
				and cur_path
				and (
					session_id == cur_path
					or mare.store.plain_path(D.normalize_cwd(session_id))
						== mare.store.plain_path(D.normalize_cwd(cur_path))
				)
			)
		then
			if not cross_project and not same_project(S.cwd or mare.cwd) then
				lib.fail("unknown_session", ("no session matches %q"):format(session_id))
			end
			return D.current_session_snapshot()
		end
		if path_like and not allow_path and cross_project then
			lib.fail("denied", "restricted callers cannot address sessions by file path")
		end
		local resolved_query = (path_like and not allow_path) and nil or session_id
		local hits = {}
		local resolved_path = allow_path and mare.store.resolve_path(mare.fs.resolve(session_id)) or nil
		local resolved_plain = resolved_path and mare.store.plain_path(resolved_path) or nil
		local function matches_row(r)
			-- Fail closed for restricted callers: rows without an explicit matching cwd are
			-- excluded before id/prefix matching so cross-project sessions cannot be probed.
			return cross_project or same_project(r.cwd)
		end
		if allow_path then
			local lookup_path = resolved_path or mare.fs.resolve(session_id)
			local aok, arows =
				pcall(mare.store.index_read, { scope = "all", archived = "any", kind = "any", path = lookup_path })
			if aok and type(arows) == "table" then
				for _, r in ipairs(arows) do
					if
						matches_row(r)
						and (
							r.path == resolved_path
							or r.path == session_id
							or (resolved_plain and mare.store.plain_path(r.path) == resolved_plain)
						)
					then
						hits = { r }
						break
					end
				end
			end
		elseif resolved_query then
			local eok, erows = pcall(
				mare.store.index_read,
				{ scope = "all", archived = "any", kind = "any", session_id = resolved_query }
			)
			if eok and type(erows) == "table" then
				for _, r in ipairs(erows) do
					if matches_row(r) and r.session_id == resolved_query then
						hits = { r }
						break
					end
				end
			end
			if #hits == 0 then
				local pok, prows = pcall(
					mare.store.index_read,
					{ scope = "all", archived = "any", kind = "any", session_id_prefix = resolved_query }
				)
				if pok and type(prows) == "table" then
					for _, r in ipairs(prows) do
						if matches_row(r) then
							if r.session_id == resolved_query then
								hits = { r }
								break
							elseif
								type(r.session_id) == "string"
								and r.session_id:sub(1, #resolved_query) == resolved_query
							then
								hits[#hits + 1] = r
							end
						end
					end
				end
			end
		end
		if #hits > 1 then
			lib.fail("invalid_arguments", ("session id %q is ambiguous (%d matches)"):format(session_id, #hits))
		end
		local row = hits[1]
		if row then
			if row.session_id == S.id then
				if not cross_project and not same_project(S.cwd or mare.cwd) then
					lib.fail("unknown_session", ("no session matches %q"):format(session_id))
				end
				return D.current_session_snapshot()
			end
			local known_row_cwd = type(row.cwd) == "string" and row.cwd ~= "" and row.cwd or nil
			local hdr = {}
			if type(row.path) == "string" and row.path ~= "" then
				local ok_h, h = pcall(mare.store.read_header, row.path)
				if ok_h and type(h) == "table" then
					hdr = h
				end
			end
			local header_cwd = type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd or nil
			if not cross_project and not same_project(header_cwd or known_row_cwd) then
				lib.fail("unknown_session", ("no session matches %q"):format(session_id))
			end
			local row_cwd = header_cwd or known_row_cwd or (cross_project and mare.cwd) or nil
			local created = tonumber(hdr.created_at_ms) or tonumber(row.created_at_ms) or 0
			local loaded_map, loaded_epochs = loaded_sessions_info()
			local is_loaded = type(row.session_id) == "string" and loaded_map[row.session_id] == true
			return D.session_snapshot({
				session_id = row.session_id,
				session_epoch = is_loaded and loaded_epochs[row.session_id] or nil,
				name = (type(row.title) == "string" and row.title ~= "" and row.title)
					or (type(hdr.name) == "string" and hdr.name ~= "" and hdr.name)
					or nil,
				cwd = (type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd) or row_cwd,
				path = row.path,
				parent_session_id = (
					type(hdr.parent_session_id) == "string"
					and hdr.parent_session_id ~= ""
					and hdr.parent_session_id
				)
					or (type(row.parent_session_id) == "string" and row.parent_session_id ~= "" and row.parent_session_id)
					or nil,
				loaded = is_loaded,
				archived = row.archived == true,
				created_at_ms = created,
				updated_at_ms = tonumber(row.updated_at_ms) or created,
			})
		end
		if resolved_path then
			local ok_h, h = pcall(mare.store.read_header, resolved_path)
			local hdr = (ok_h and type(h) == "table") and h or nil
			if hdr and type(hdr.session_id) == "string" and hdr.session_id ~= "" then
				local st = mare.fs.stat(resolved_path)
				local created = tonumber(hdr.created_at_ms) or (st and tonumber(st.mtime)) or 0
				local loaded_map, loaded_epochs = loaded_sessions_info()
				local is_loaded = loaded_map[hdr.session_id] == true
				return D.session_snapshot({
					session_id = hdr.session_id,
					session_epoch = is_loaded and loaded_epochs[hdr.session_id] or nil,
					name = type(hdr.name) == "string" and hdr.name ~= "" and hdr.name or nil,
					cwd = (type(hdr.cwd) == "string" and hdr.cwd ~= "" and hdr.cwd) or mare.cwd,
					path = resolved_path,
					parent_session_id = type(hdr.parent_session_id) == "string"
							and hdr.parent_session_id ~= ""
							and hdr.parent_session_id
						or nil,
					loaded = is_loaded,
					archived = false,
					created_at_ms = created,
					updated_at_ms = (st and tonumber(st.mtime)) or created,
				})
			end
		end
		lib.fail("unknown_session", ("no session matches %q"):format(session_id))
	end

	local SESSION_RAW_CACHE_MAX = 8
	local session_list_raw_cache = { entries = {}, order = {} }

	local function session_list_raw_get(key)
		return lru_get(session_list_raw_cache, key)
	end
	local function session_list_raw_set(key, val)
		lru_set(session_list_raw_cache, SESSION_RAW_CACHE_MAX, key, val)
	end
	local function after_session_key(row, key)
		if row.updated_at_ms ~= key.updated_at_ms then
			return row.updated_at_ms < key.updated_at_ms
		end
		if row.session_id ~= key.session_id then
			return row.session_id > key.session_id
		end
		return (row.path or "") > key.path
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
		local unrestricted = not mare.contracts.is_peer(caller)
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
		local target_dirs = {}
		if resolved_cwd_filter and not all then
			target_dirs[1] = mare.store.dir(resolved_cwd_filter)
		elseif all then
			for _, d in ipairs(mare.fs.list(mare.store.root) or {}) do
				if d.kind == "dir" then
					target_dirs[#target_dirs + 1] = mare.store.root .. "/" .. d.name
				end
			end
			table.sort(target_dirs)
		else
			target_dirs[1] = dir
		end
		local dirs_key = table.concat(target_dirs, "\0")
		local is_native = type(native_store_list_stamp) == "function"
			and mare.store ~= nil
			and mare.store.list == native_store_list
			and mare.store.index_read == native_store_index_read
			and mare.store.list_stamp == native_store_list_stamp
			and mare.store.dir == native_store_dir
			and mare.fs ~= nil
			and mare.fs.list == native_fs_list
		local raw_stamp
		if is_native then
			local ok_s, st = pcall(mare.store.list_stamp, target_dirs)
			if ok_s and type(st) == "string" then
				raw_stamp = st
			end
		end

		local loaded_map, loaded_epochs, _, loaded_status = loaded_sessions_info()
		local busy_now = (ctx.agent and ctx.agent:activity().busy) == true
		local default_row_cwd = unrestricted and (cwd_filter or mare.cwd) or ""
		local query_scope = {
			cwd = resolved_cwd_filter or false,
			archived = archived,
			parent_session_id = parent_filter or false,
			loaded = loaded_filter == nil and "any" or (loaded_filter and "loaded" or "unloaded"),
			all = all,
		}

		local out, idx_by_id, idx_by_path
		local cached_raw = raw_stamp ~= nil and session_list_raw_get(dirs_key) or nil
		if cached_raw and cached_raw.stamp == raw_stamp then
			out = cached_raw.out
			idx_by_id = cached_raw.idx_by_id
			idx_by_path = cached_raw.idx_by_path
		else
			local warnings = {}
			local function listed(path)
				local rows, unsupported = mare.store.list(path)
				for _, p in ipairs(unsupported or {}) do
					warnings[#warnings + 1] = p
				end
				return rows
			end
			if all then
				out = {}
				for _, p in ipairs(target_dirs) do
					for _, s in ipairs(listed(p)) do
						out[#out + 1] = s
					end
				end
				table.sort(out, function(a, b)
					return a.mtime > b.mtime
				end)
			else
				out = listed(target_dirs[1])
			end
			idx_by_id, idx_by_path = {}, {}
			local aok, arows = pcall(mare.store.index_read, { scope = "all", archived = "any", kind = "any" })
			if aok and type(arows) == "table" then
				for _, r in ipairs(arows) do
					if type(r.session_id) == "string" and r.session_id ~= "" then
						idx_by_id[r.session_id] = r
					end
					if type(r.path) == "string" and r.path ~= "" then
						idx_by_path[r.path] = r
					end
				end
			end
			if #warnings > 0 then
				D.warn_unsupported(warnings)
			end
			if is_native then
				local ok_post, post_st = pcall(mare.store.list_stamp, target_dirs)
				if raw_stamp ~= nil and ok_post and type(post_st) == "string" and post_st == raw_stamp then
					session_list_raw_set(dirs_key, {
						stamp = raw_stamp,
						out = out,
						idx_by_id = idx_by_id,
						idx_by_path = idx_by_path,
					})
				else
					raw_stamp = nil
				end
			end
		end
		local filtered = {}
		for _, row in ipairs(out) do
			local hdr = type(row.header) == "table" and row.header or {}
			local idx = (type(hdr.session_id) == "string" and idx_by_id[hdr.session_id])
				or (type(row.path) == "string" and idx_by_path[row.path])
			local sid = (type(hdr.session_id) == "string" and hdr.session_id ~= "" and hdr.session_id)
				or (idx and idx.session_id)
				or ""
			local is_local = S.id ~= nil and sid ~= "" and sid == S.id
			local is_loaded = sid ~= "" and loaded_map[sid] == true
			local is_arch = (idx and idx.archived == true) or false
			local parent_id = (
				type(hdr.parent_session_id) == "string"
				and hdr.parent_session_id ~= ""
				and hdr.parent_session_id
			)
				or (idx and type(idx.parent_session_id) == "string" and idx.parent_session_id ~= "" and idx.parent_session_id)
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
				local created = tonumber(hdr.created_at_ms)
					or (idx and tonumber(idx.created_at_ms))
					or tonumber(row.mtime)
					or 0
				local updated = (idx and tonumber(idx.updated_at_ms)) or tonumber(row.mtime) or created
				filtered[#filtered + 1] = D.session_snapshot({
					session_id = sid,
					session_epoch = is_loaded and loaded_epochs[sid] or nil,
					name = name,
					name_revision = is_local and (S.name_revision or 0) or nil,
					cwd = row_cwd,
					path = row.path,
					parent_session_id = parent_id,
					leaf_entry_id = is_local and S.leaf or nil,
					loaded = is_loaded,
					status = is_local and (busy_now and "busy" or "idle") or loaded_status[sid],
					ephemeral = is_local and (disabled == true) or nil,
					archived = is_arch,
					created_at_ms = created,
					updated_at_ms = updated,
				})
			end
		end
		table.sort(filtered, function(a, b)
			if a.updated_at_ms ~= b.updated_at_ms then
				return a.updated_at_ms > b.updated_at_ms
			end
			if a.session_id ~= b.session_id then
				return a.session_id < b.session_id
			end
			return (a.path or "") < (b.path or "")
		end)
		return D.page("session.list", opts, filtered, {
			scope = query_scope,
			key_of = function(row)
				return {
					updated_at_ms = row.updated_at_ms,
					session_id = row.session_id,
					path = row.path or "",
				}
			end,
			valid_key = function(key)
				return type(key.updated_at_ms) == "number"
					and type(key.session_id) == "string"
					and type(key.path) == "string"
			end,
			find_start = function(rows, key)
				for i = 1, #rows do
					if after_session_key(rows[i], key) then
						return i
					end
				end
				return #rows + 1
			end,
		})
	end
	local live_snap_cache
	local function build_live_snapshot()
		local path = (not disabled) and (S.path or S.planned) or nil
		if not S.id or not path or S.partial then
			live_snap_cache = nil
			return nil
		end
		local epoch = ctx.kernel:session_epoch()
		local list = S.list
		local n = #list
		local step_boundary = S.step_boundary and (1 + S.step_boundary) or nil
		if live_snap_cache then
			local c = live_snap_cache
			if
				c.id == S.id
				and c.gen == S.generation
				and c.path == path
				and c.epoch == epoch
				and c.leaf == S.leaf
				and c.cwd == (S.cwd or mare.cwd)
				and c.created_at_ms == S.created_at_ms
				and c.parent_session_id == S.parent_session_id
				and c.step_boundary == step_boundary
				and c.list_ref == list
				and c.list_len == n
				and c.list_last == list[n]
			then
				local same = true
				for i = 1, n do
					if c.list_refs[i] ~= list[i] then
						same = false
						break
					end
				end
				if same then
					return c.snap
				end
			end
		end
		local entries = {
			{
				type = "session",
				version = mare.store.format_version,
				session_id = S.id,
				cwd = S.cwd or mare.cwd,
				created_at_ms = require("mare_lib").to_epoch_ms(S.created_at_ms or mare.task.now()),
				parent_session_id = S.parent_session_id,
			},
		}
		local list_refs = {}
		for i = 1, n do
			local e = list[i]
			list_refs[i] = e
			entries[#entries + 1] = table.copy(e)
		end
		local snap = {
			path = path,
			entries = entries,
			session_epoch = epoch,
			step_boundary = step_boundary,
		}
		live_snap_cache = {
			id = S.id,
			gen = S.generation,
			path = path,
			epoch = epoch,
			leaf = S.leaf,
			cwd = S.cwd or mare.cwd,
			created_at_ms = S.created_at_ms,
			parent_session_id = S.parent_session_id,
			step_boundary = step_boundary,
			list_ref = list,
			list_len = n,
			list_last = list[n],
			list_refs = list_refs,
			snap = snap,
		}
		return snap
	end

	function session.live_snapshot(_, _)
		local snap = build_live_snapshot()
		return snap and require("mare_lib").copy_deep(snap) or nil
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
			retained = {
				leaf_entry_id = (type(S.leaf) == "string" and S.leaf ~= "") and S.leaf or mare.json.null,
			},
			parts = {
				{
					name = "entries",
					release = function()
						D._baseline_cuts[cut] = nil
						cut.frozen = nil
					end,
					page = function(cursor, max_bytes, limit)
						return page_slice(cut.frozen or cut.list, cut.count, cursor, max_bytes, limit)
					end,
				},
			},
		}
	end

	local function run_history(store_fn, args)
		local snap = build_live_snapshot()
		local exec_opts = snap and { live_sessions = { snap } } or nil
		return store_fn(args, exec_opts)
	end

	function session.search(_, _, opts)
		local page = run_history(mare.store.search_sessions, opts or {})
		if type(page) == "table" and type(page.data) == "table" then
			for _, hit in ipairs(page.data) do
				hit.event_id = nil
			end
		end
		return page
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
