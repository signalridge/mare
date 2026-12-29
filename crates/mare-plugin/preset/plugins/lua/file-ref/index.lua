-- The workspace file index behind `@` references and its ranking; loaded on the first search.
local CWD_LIMIT = 50000
local EXTRA_DIR_LIMIT = 20000

--- Index the current workspace directories. The result is the search: the best `limit` matches of
--- `query`, or the first indexed paths for an empty query.
---@param refresh_ms integer the index checks for changes at most this often
---@return fun(query: string, limit: integer): { data: { path: string, is_directory: boolean }[], truncated: boolean }
return function(refresh_ms)
	-- kept current incrementally (mare.fs.index: one stat per known directory, changed directories
	-- re-listed), not rescanned
	local indexes = {
		{ idx = mare.fs.index(".", { limit = CWD_LIMIT, dirs = true }), prefix = "", limit = CWD_LIMIT },
	} -- { idx, prefix, limit, gen }
	-- extra workspace directories (/add-dir): absolute paths, with `/` on every platform like the
	-- index's own relative paths
	if mare.workspace then
		for _, d in ipairs(mare.workspace.dirs()) do
			if d ~= mare.cwd then
				local root = mare.os == "windows" and d:gsub("\\", "/") or d
				indexes[#indexes + 1] = {
					idx = mare.fs.index(d, { limit = EXTRA_DIR_LIMIT, dirs = true }),
					prefix = root .. "/",
					limit = EXTRA_DIR_LIMIT,
				}
			end
		end
	end
	local files = {} -- the combined list
	local truncated = false -- an index reached its entry limit

	local function all_files()
		local changed = false
		for _, x in ipairs(indexes) do
			local gen = x.idx:refresh({ min_interval_ms = refresh_ms })
			changed = changed or gen ~= x.gen
			x.gen = gen
		end
		if changed then
			files, truncated = {}, false
			for _, x in ipairs(indexes) do
				local own = x.idx:files()
				truncated = truncated or #own >= x.limit
				for _, p in ipairs(own) do
					files[#files + 1] = x.prefix .. p
				end
			end
		end
		return files
	end

	return function(query, limit)
		local list = all_files()
		local matched = query == "" and table.move(list, 1, math.min(#list, limit), 1, {})
			or mare.text.fuzzy(query, list, limit)
		---@type { path: string, is_directory: boolean }[]
		local data = {}
		for i, p in ipairs(matched) do
			data[i] = { path = p, is_directory = string.sub(p, -1) == "/" }
		end
		return { data = data, truncated = truncated }
	end
end
