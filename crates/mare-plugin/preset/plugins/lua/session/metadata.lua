-- session.metadata: public session metadata and lifecycle mutation APIs
-- (rename, label, archive, unarchive, delete, rewind);
-- part of the `session` plugin (plugins/session.lua), loaded during apply.
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session
	local add = D.store.add
	local index_update = D.history.index_update

	local function resolve_any(arg)
		if type(arg) ~= "string" or arg == "" then
			return nil, "session id or path is required"
		end
		if mare.fs.exists(arg) then
			local resolved = mare.fs.resolve(arg)
			local rows = mare.store.index_read({ scope = "all", archived = "any" })
			for _, row in ipairs(rows) do
				if row.path == resolved or row.path == arg then
					return { id = row.id, path = row.path }
				end
			end
			return { id = (S.path == resolved or S.path == arg) and S.id or nil, path = resolved }
		end
		local rows = mare.store.index_read({ scope = "all", archived = "any" })
		local hits = {}
		for _, row in ipairs(rows) do
			if row.id == arg then
				return { id = row.id, path = row.path }
			end
			if type(row.id) == "string" and row.id:sub(1, #arg) == arg then
				hits[#hits + 1] = row
			end
		end
		if #hits == 1 then
			return { id = hits[1].id, path = hits[1].path }
		elseif #hits > 1 then
			return nil, ("session id %q is ambiguous (%d matches)"):format(arg, #hits)
		end
		return nil, ("no session matches %q"):format(arg)
	end

	local function is_current(target)
		if target.id and S.id and target.id == S.id then
			return true
		end
		if
			target.path
			and S.path
			and (target.path == S.path or mare.fs.resolve(target.path) == mare.fs.resolve(S.path))
		then
			return true
		end
		return false
	end

	local function annotate(path, entry)
		local okf, f = pcall(mare.store.open, path, { existing = true, auxiliary = true })
		if not okf then
			if tostring(f):find("session locked", 1, true) then
				return nil, "the session is open in another window"
			end
			return nil, tostring(f)
		end
		local ok, err = pcall(f.append, f, entry, { sync = true })
		pcall(f.close, f)
		if not ok then
			return nil, tostring(err)
		end
		local iok, ierr = pcall(mare.store.index_append, { path = path })
		if not iok then
			mare.log("warn", "session index not updated: " .. tostring(ierr))
		end
		return true
	end

	local function archive_children(parent_id, archived, ts, failures, reconciled)
		failures = failures or {}
		if type(parent_id) ~= "string" or parent_id == "" then
			return failures
		end
		if not reconciled then
			local rok, rres = pcall(mare.store.index_reconcile)
			if not rok then
				local msg = "session index reconcile failed: " .. tostring(rres)
				failures[#failures + 1] = { id = parent_id, error = msg }
				mare.log("warn", msg)
			elseif type(rres) == "table" and ((rres.failed or 0) > 0 or (rres.pending or 0) > 0) then
				local msg = ("session index reconcile incomplete (failed=%d, pending=%d)"):format(
					rres.failed or 0,
					rres.pending or 0
				)
				failures[#failures + 1] = { id = parent_id, error = msg }
				mare.log("warn", msg)
			end
		end
		local ok, rows = pcall(mare.store.index_read, {
			scope = "all",
			archived = "any",
			kind = "agent",
			parent = parent_id,
		})
		if not ok or type(rows) ~= "table" then
			failures[#failures + 1] = {
				id = parent_id,
				error = type(rows) == "string" and rows or "failed to list child sessions",
			}
			mare.log("warn", ("child session archive list (%s): %s"):format(tostring(parent_id), tostring(rows)))
			return failures
		end
		for _, row in ipairs(rows) do
			if type(row.path) == "string" and row.path ~= "" then
				local aok, aerr = annotate(row.path, { type = "archive", archived = archived, timestamp = ts })
				if not aok then
					failures[#failures + 1] = {
						id = row.id,
						path = row.path,
						error = tostring(aerr),
					}
					mare.log("warn", ("child session archive (%s): %s"):format(tostring(row.id), tostring(aerr)))
				end
				archive_children(row.id, archived, ts, failures, true)
			end
		end
		return failures
	end

	local function with_child_failures(res, failures, verb)
		if #failures == 0 then
			return res
		end
		res.partial = true
		res.failed_children = failures
		local parts = {}
		for _, f in ipairs(failures) do
			parts[#parts + 1] = ("%s (%s)"):format(tostring(f.id or f.path or "?"), tostring(f.error))
		end
		return res, ("%s parent, but %d child session(s) failed: %s"):format(verb, #failures, table.concat(parts, "; "))
	end

	local function delete_files(path, id)
		local ok, err = mare.store.delete(path)
		if not ok and not tostring(err):find("session file not found", 1, true) then
			return nil, err
		end
		local tok, terr = pcall(mare.store.index_append, { id = id, path = path, deleted = true })
		if not tok then
			mare.log("warn", "session index row not removed: " .. tostring(terr))
		end
		return true
	end

	function session.rename(_, _, name, opts)
		if type(name) ~= "string" then
			return nil, "session name must be a string"
		end
		local target_arg = type(opts) == "table" and opts.session or nil
		if target_arg ~= nil then
			local target, rerr = resolve_any(target_arg)
			if not target then
				return nil, rerr
			end
			if not is_current(target) then
				local ok, err = annotate(target.path, { type = "name", name = name })
				if not ok then
					return nil, err
				end
				return { id = target.id, path = target.path, name = name }
			end
		end
		local ok, err = session.set_name(session, ctx, name)
		if not ok then
			return nil, err
		end
		return { id = S.id, generation = S.generation, path = S.path, name = S.name, leaf = S.leaf }
	end

	function session.label(_, _, label, opts)
		if label ~= nil and type(label) ~= "string" then
			return nil, "label must be a string"
		end
		if ctx.agent and ctx.agent:busy() then
			return nil, "a turn is running — interrupt it first"
		end
		local target = (type(opts) == "table" and opts.target) or S.leaf
		if not target then
			return nil, "nothing to label yet"
		end
		if not S.entries[target] then
			return nil, "no such session entry: " .. tostring(target)
		end
		local text = label or ""
		local ok, err = add({ type = "label", target = target, label = text, timestamp = mare.task.now() })
		if not ok then
			return nil, "session write failed: " .. tostring(err)
		end
		S.labels[target] = text ~= "" and text or nil
		index_update()
		return {
			id = S.id,
			generation = S.generation,
			path = S.path,
			leaf = S.leaf,
			target = target,
			label = S.labels[target],
		}
	end

	function session.archive(_, _, opts)
		local ts = mare.task.now()
		local target_arg = type(opts) == "table" and opts.session or nil
		if target_arg ~= nil then
			local target, rerr = resolve_any(target_arg)
			if not target then
				return nil, rerr
			end
			if not is_current(target) then
				local ok, err = annotate(target.path, { type = "archive", archived = true, timestamp = ts })
				if not ok then
					return nil, err
				end
				local failures = archive_children(target.id, true, ts)
				return with_child_failures({
					archived_id = target.id,
					archived_path = target.path,
					id = S.id,
					generation = S.generation,
					path = S.path,
					leaf = S.leaf,
				}, failures, "archived")
			end
		end
		if not S.path or not mare.fs.exists(S.path) or not S.file then
			return nil, "nothing saved to archive"
		end
		if ctx.agent and ctx.agent:busy() then
			return nil, "a turn is running — interrupt it first"
		end
		local prev_id, prev_generation, prev_path, prev_file = S.id, S.generation, S.path, S.file
		local switched, serr = pcall(D.lifecycle.new_session, {
			expected_session = {
				id = prev_id,
				generation = prev_generation,
				path = prev_path,
				file = prev_file,
			},
			close_entries = {
				{ type = "archive", archived = true, timestamp = ts },
			},
		})
		if not switched then
			return nil, tostring(serr)
		end
		local iok, ierr = pcall(mare.store.index_append, { path = prev_path })
		if not iok then
			mare.log("warn", "session index not updated: " .. tostring(ierr))
		end
		local failures = archive_children(prev_id, true, ts)
		return with_child_failures({
			archived_id = prev_id,
			archived_path = prev_path,
			id = S.id,
			generation = S.generation,
			path = S.path,
			leaf = S.leaf,
		}, failures, "archived")
	end

	function session.unarchive(_, _, target_arg)
		local target, rerr = resolve_any(target_arg)
		if not target then
			return nil, rerr
		end
		local ts = mare.task.now()
		local ok, err = annotate(target.path, { type = "archive", archived = false, timestamp = ts })
		if not ok then
			return nil, err
		end
		local failures = archive_children(target.id, false, ts)
		return with_child_failures({ id = target.id, path = target.path, archived = false }, failures, "unarchived")
	end

	function session.delete(_, _, target_arg)
		if target_arg ~= nil then
			local target, rerr = resolve_any(target_arg)
			if not target then
				return nil, rerr
			end
			if not is_current(target) then
				local ok, err = delete_files(target.path, target.id)
				if not ok then
					return nil, tostring(err)
				end
				return {
					deleted_id = target.id,
					deleted_path = target.path,
					id = S.id,
					generation = S.generation,
					path = S.path,
					leaf = S.leaf,
				}
			end
		end
		if not S.path or not mare.fs.exists(S.path) then
			return nil, "nothing saved to delete"
		end
		if ctx.agent and ctx.agent:busy() then
			return nil, "a turn is running — interrupt it first"
		end
		local prev_id, prev_path = S.id, S.path
		local switched, serr = pcall(session.new, session, ctx)
		if not switched then
			return nil, tostring(serr)
		end
		local ok, err = delete_files(prev_path, prev_id)
		if not ok then
			local rok, rerr = pcall(D.lifecycle.load_file, prev_path, nil, { skip_policy = true })
			if not rok then
				return nil, ("%s (rollback failed: %s)"):format(tostring(err), tostring(rerr))
			end
			return nil, tostring(err)
		end
		return {
			deleted_id = prev_id,
			deleted_path = prev_path,
			id = S.id,
			generation = S.generation,
			path = S.path,
			leaf = S.leaf,
		}
	end

	function session.rewind(_, _, before, opts)
		local ok, err, detail = session.rewind_conversation(session, ctx, before, opts)
		if not ok then
			if type(detail) == "table" and detail.rewound then
				return nil,
					err,
					{
						rewound = true,
						id = S.id,
						generation = S.generation,
						path = S.path,
						name = S.name,
						leaf = S.leaf,
						summarizeError = detail.summarize_error,
					}
			end
			return nil, err
		end
		return {
			id = S.id,
			generation = S.generation,
			path = S.path,
			name = S.name,
			leaf = S.leaf,
		}
	end

	return {}
end
