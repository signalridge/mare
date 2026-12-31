-- tools-apply-patch.case_move: local case-only rename detection for case-insensitive volumes.
local M = {}

-- Parent directory (lexical spelling, both separators) and last name of a path.
function M.parent_and_name(path)
	local ok, resolved = pcall(mare.fs.resolve_path, path)
	local abs = ok and type(resolved) == "table" and resolved.logical or path
	local dir, sep, name = abs:match("^(.*)([/\\])([^/\\]+)$")
	if not dir or not name then
		return nil, nil
	end
	if dir == "" then
		dir = sep
	elseif dir:match("^%a:$") then
		dir = dir .. sep
	end
	return dir, name
end

-- Is `name` an entry of `dir`, spelled exactly like that? true | false | nil (the
-- directory could not be read, so the spelling cannot be confirmed)
function M.lists_name(dir, name)
	if not dir or not name then
		return nil
	end
	local listed, entries = pcall(mare.fs.list, dir, { strict = true })
	if not listed or type(entries) ~= "table" then
		return nil
	end
	for _, e in ipairs(entries) do
		if e.name == name then
			return true
		end
	end
	return false
end

-- A move whose two names resolve to one directory entry on a case-insensitive volume.
-- Returns true (alias), false (not an alias) or nil, error when the two names reach one file
-- but the entries cannot be told apart.
function M.case_only_move(from, to)
	local a, b = mare.fs.resolve(from), mare.fs.resolve(to)
	if a == b then
		return false
	end
	local dir_a, name_a = M.parent_and_name(a)
	local dir_b, name_b = M.parent_and_name(b)
	if not dir_a or not dir_b or name_a == name_b then
		return false
	end
	local id = mare.fs.identity(a)
	if not id or mare.fs.identity(b) ~= id or mare.fs.identity(dir_a) ~= mare.fs.identity(dir_b) then
		return false
	end
	local real
	local okr, rerr = pcall(function()
		real = mare.fs.realpath(dir_a)
	end)
	local listed, entries, lerr = false, nil, nil
	if okr then
		listed, entries, lerr = pcall(mare.fs.list, real, { no_follow = true, strict = true })
	end
	if not listed or type(entries) ~= "table" then
		return nil,
			("apply_patch %s: cannot tell whether %s is the same directory entry (%s)"):format(
				from,
				to,
				tostring(rerr or lerr)
			)
	end
	local stored, dst_is_entry = nil, false
	for _, e in ipairs(entries) do
		if e.name == name_b then
			dst_is_entry = true
		elseif e.name == name_a then
			if e.kind ~= "file" then
				return false
			end
			stored = e.name
		end
	end
	if not stored then
		for _, e in ipairs(entries) do
			if mare.fs.identity(real .. "/" .. e.name) == id then
				if e.kind ~= "file" or (stored and stored ~= e.name) then
					return false
				end
				stored = e.name
			end
		end
	end
	if not stored then
		return nil, ("apply_patch %s: cannot find the entry that %s names"):format(from, to)
	end
	return not dst_is_entry and stored ~= name_b
end

-- Remote case-only rename detection (same directory, names differ only by case).
-- Returns true when the directory does not list both spellings as distinct entries
-- (so writing to `from` and calling `target.fs.rename(from, to)` avoids deleting the
-- only copy on case-insensitive targets such as macOS), false otherwise, or nil, err, code.
function M.remote_case_only_move(target, from, to, base_cwd)
	local a = target.fs.resolve(from, base_cwd)
	local b = target.fs.resolve(to, base_cwd)
	if a == b then
		return false
	end
	local dir_a, name_a = a:match("^(.*)/([^/]+)$")
	local dir_b, name_b = b:match("^(.*)/([^/]+)$")
	if not dir_a or not dir_b or not name_a or not name_b then
		return false
	end
	if dir_a == "" then
		dir_a = "/"
	end
	if dir_b == "" then
		dir_b = "/"
	end
	if dir_a ~= dir_b or name_a == name_b or name_a:lower() ~= name_b:lower() then
		return false
	end
	local entries, lerr, lcode = target.fs.list(dir_a, { strict = true })
	if not entries then
		return nil, lerr, lcode
	end
	local has_a, has_b = false, false
	for _, e in ipairs(entries) do
		if e.name == name_a then
			has_a = true
		elseif e.name == name_b then
			has_b = true
		end
	end
	return not (has_a and has_b)
end

-- Display `<env>:<rel_to_cwd>` for a remote path inside apply_patch summaries.
function M.remote_display_path(target, base_cwd, p)
	local full = target.fs.resolve(p, base_cwd)
	local display = full
	if type(base_cwd) == "string" and base_cwd ~= "" then
		local prefix = base_cwd == "/" and "/" or (base_cwd:gsub("/+$", "") .. "/")
		if full:sub(1, #prefix) == prefix then
			display = full:sub(#prefix + 1)
		end
	end
	return target:id() .. ":" .. display
end

function M.format_remote_summary(target, base_cwd, changes)
	local slines = { "Success. Updated the following files:" }
	for _, ch in ipairs(changes) do
		local tag = ch.kind == "add" and "A" or (ch.kind == "delete" and "D" or "M")
		slines[#slines + 1] = tag .. " " .. M.remote_display_path(target, base_cwd, ch.move_to or ch.path)
	end
	return table.concat(slines, "\n")
end

function M.expected_hash_for(cur_state, planned_old)
	if not cur_state or not cur_state.version then
		return nil
	end
	if type(planned_old) == "string" then
		return mare.crypto.sha256(planned_old)
	end
	if type(cur_state.version) == "table" and type(cur_state.version.hash) == "string" then
		return cur_state.version.hash
	end
	return nil
end

function M.commit_remote_move(
	tools,
	target,
	base_cwd,
	ch,
	cur,
	dest,
	st,
	gopts,
	commit_opts,
	env_error_fmt,
	is_env_code
)
	local ralias, rerr, rcode = M.remote_case_only_move(target, ch.path, ch.move_to, base_cwd)
	if ralias == nil then
		return nil, is_env_code(rcode) and env_error_fmt(target:id(), rerr, rcode) or rerr, rcode
	end
	if ralias then
		local ok, werr, wcode = tools:fs_commit(
			ch.path,
			ch.new or "",
			cur,
			"apply_patch",
			commit_opts(st and st.mode or nil, M.expected_hash_for(cur, ch.old))
		)
		if ok then
			ok, werr, wcode = target.fs.rename(ch.path, ch.move_to)
			if not ok and is_env_code(wcode) then
				werr = env_error_fmt(target:id(), werr, wcode)
			end
		end
		if ok then
			tools:observe(ch.move_to, nil, gopts)
		end
		return ok, werr, wcode
	end
	local ok, werr, wcode = tools:fs_commit(
		ch.move_to,
		ch.new or "",
		dest,
		"apply_patch",
		commit_opts(st and st.mode or nil, M.expected_hash_for(dest, nil))
	)
	if ok then
		local rfrom, rferr, rfk = target.fs.realpath(ch.path)
		local rto, rterr, rtk = target.fs.realpath(ch.move_to)
		if is_env_code(rfk) then
			return nil, env_error_fmt(target:id(), rferr, rfk), rfk
		elseif is_env_code(rtk) then
			return nil, env_error_fmt(target:id(), rterr, rtk), rtk
		elseif (rfrom or ch.path) ~= (rto or ch.move_to) then
			ok, werr, wcode = target.fs.remove(ch.path)
			if is_env_code(wcode) then
				werr = env_error_fmt(target:id(), werr, wcode)
			end
			tools:observe(ch.path, nil, gopts)
		end
	end
	return ok, werr, wcode
end

return M
