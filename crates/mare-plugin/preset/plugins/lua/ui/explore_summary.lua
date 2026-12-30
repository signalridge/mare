-- ui.explore_summary: the header of a group of consecutive read / list / search calls as
-- counts, "Read 3 files, searched 2 patterns, listed 1 directory". Collapsed
-- read/search group: present tense while it runs and past tense when done (CHANGELOG.md:4868),
-- "Listed N directories" for listings (:3714)'s "Explored" header carries no counts.
-- Pure: the ui plugin hands it the group's items ({ kind = "Read" | "ListFiles" | "Search",
-- label = … }).
local T = mare.i18n.bind("ui")
local M = {}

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

local function format_parts(n, mode)
	local parts = {}
	if n.Read > 0 then
		if mode == "present" then
			parts[#parts + 1] = n.Read == 1 and T("reading 1 file") or T("reading {count} files", { count = n.Read })
		elseif mode == "past" then
			parts[#parts + 1] = n.Read == 1 and T("read 1 file") or T("read {count} files", { count = n.Read })
		else
			parts[#parts + 1] = n.Read == 1 and T("read 1 file") or T("read {count} files", { count = n.Read })
		end
	end
	if n.Search > 0 then
		if mode == "present" then
			parts[#parts + 1] = n.Search == 1 and T("searching 1 pattern")
				or T("searching {count} patterns", { count = n.Search })
		elseif mode == "past" then
			parts[#parts + 1] = n.Search == 1 and T("searched 1 pattern")
				or T("searched {count} patterns", { count = n.Search })
		else
			parts[#parts + 1] = n.Search == 1 and T("search 1 pattern")
				or T("search {count} patterns", { count = n.Search })
		end
	end
	if n.ListFiles > 0 then
		if mode == "present" then
			parts[#parts + 1] = n.ListFiles == 1 and T("listing 1 directory")
				or T("listing {count} directories", { count = n.ListFiles })
		elseif mode == "past" then
			parts[#parts + 1] = n.ListFiles == 1 and T("listed 1 directory")
				or T("listed {count} directories", { count = n.ListFiles })
		else
			parts[#parts + 1] = n.ListFiles == 1 and T("list 1 directory")
				or T("list {count} directories", { count = n.ListFiles })
		end
	end
	return parts
end

local function capitalize_ascii(s)
	return (s:gsub("^%l", string.upper))
end

--- "Read 3 files, searched 2 patterns" (`running`: "Reading 3 files, searching 2 patterns");
--- failed calls never count under past-tense success verbs and surface under "failed to ..."
function M.text(items, running)
	local sep = T(", ")
	if running then
		local parts = format_parts(M.counts(items), "present")
		if #parts == 0 then
			return T("Exploring")
		end
		return capitalize_ascii(table.concat(parts, sep))
	end

	local has_err = false
	for _, it in ipairs(items) do
		if it.res and it.res.is_error then
			has_err = true
			break
		end
	end
	if not has_err then
		local parts = format_parts(M.counts(items), "past")
		if #parts == 0 then
			return T("Explored")
		end
		return capitalize_ascii(table.concat(parts, sep))
	end

	local ok_parts = format_parts(
		count_bucket(items, function(it)
			return not (it.res and it.res.is_error)
		end),
		"past"
	)
	local err_parts = format_parts(
		count_bucket(items, function(it)
			return it.res ~= nil and it.res.is_error == true
		end),
		"infinitive"
	)
	if #ok_parts == 0 then
		if #err_parts > 0 then
			return capitalize_ascii(T("failed to {parts}", { parts = table.concat(err_parts, sep) }))
		end
		return capitalize_ascii(T("failed"))
	end
	if #err_parts > 0 then
		return capitalize_ascii(
			T("{ok}, failed to {err}", { ok = table.concat(ok_parts, sep), err = table.concat(err_parts, sep) })
		)
	end
	return capitalize_ascii(T("{ok}, failed", { ok = table.concat(ok_parts, sep) }))
end

return M
