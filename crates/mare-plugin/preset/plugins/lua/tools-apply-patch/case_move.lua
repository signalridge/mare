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

return M
