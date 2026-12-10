-- ui.explore_summary: the header of a group of consecutive read / list / search calls as
-- counts, "Read 3 files, searched 2 patterns, listed 1 directory". Collapsed
-- read/search group: present tense while it runs and past tense when done (CHANGELOG.md:4868),
-- "Listed N directories" for listings (:3714)'s "Explored" header carries no counts.
-- Pure: the ui plugin hands it the group's items ({ kind = "Read" | "ListFiles" | "Search",
-- label = … }).
local M = {}

local PHRASES = {
	-- kind, past verb, present verb, infinitive verb, singular, plural
	{ "Read", "read", "reading", "read", "file", "files" },
	{ "Search", "searched", "searching", "search", "pattern", "patterns" },
	{ "ListFiles", "listed", "listing", "list", "directory", "directories" },
}

local function count_bucket(items, include)
	local n, seen = { Read = 0, Search = 0, ListFiles = 0 }, {}
	for _, it in ipairs(items) do
		if include(it) then
			if it.kind == "Read" then
				local key = tostring(it.label or (it.call and it.call.name) or "")
				if not seen[key] then
					seen[key] = true
					n.Read = n.Read + 1
				end
			elseif n[it.kind] then
				n[it.kind] = n[it.kind] + 1
			end
		end
	end
	return n
end

--- counts per kind: reads count distinct files (the same file read twice is one file), searches
--- and listings count calls
function M.counts(items)
	return count_bucket(items, function()
		return true
	end)
end

local function format_parts(n, verb_idx)
	local parts = {}
	for _, p in ipairs(PHRASES) do
		local count = n[p[1]]
		if count > 0 then
			parts[#parts + 1] = ("%s %d %s"):format(p[verb_idx], count, count == 1 and p[5] or p[6])
		end
	end
	return parts
end

--- "Read 3 files, searched 2 patterns" (`running`: "Reading 3 files, searching 2 patterns");
--- failed calls never count under past-tense success verbs and surface under "failed to ..."
function M.text(items, running)
	if running then
		local parts = format_parts(M.counts(items), 3)
		if #parts == 0 then
			return "Exploring"
		end
		local text = table.concat(parts, ", ")
		return (text:gsub("^%l", string.upper))
	end

	local has_err = false
	for _, it in ipairs(items) do
		if it.res and it.res.is_error then
			has_err = true
			break
		end
	end
	if not has_err then
		local parts = format_parts(M.counts(items), 2)
		if #parts == 0 then
			return "Explored"
		end
		local text = table.concat(parts, ", ")
		return (text:gsub("^%l", string.upper))
	end

	local ok_parts = format_parts(
		count_bucket(items, function(it)
			return not (it.res and it.res.is_error)
		end),
		2
	)
	local err_parts = format_parts(
		count_bucket(items, function(it)
			return it.res ~= nil and it.res.is_error == true
		end),
		4
	)
	local err_text = #err_parts > 0 and ("failed to " .. table.concat(err_parts, ", ")) or "failed"
	if #ok_parts == 0 then
		return (err_text:gsub("^%l", string.upper))
	end
	local text = table.concat(ok_parts, ", ") .. ", " .. err_text
	return (text:gsub("^%l", string.upper))
end

return M
