-- context.skill_completion: `$` completion in the TUI for mentionable skills; part of the
-- `context` plugin (plugins/context.lua).
-- Offers the exact set of skills `$name` mentions can expand (context/skill_mentions.lua):
-- enabled skills (including `disable-model-invocation`, excluding `disabled_skills`) whose
-- name fits `[%w_%-]+`, triggered only on `$` at a word start outside shell mode.
local LIMIT = 50
local MAX_DETAIL_WIDTH = 60

return function(D)
	local one_line = D.one_line

	local function clean_detail(s)
		if type(s) ~= "string" or s == "" then
			return nil
		end
		local cleaned = one_line(mare.text.strip_invisible(mare.text.sanitize(s)))
		if cleaned == "" then
			return nil
		end
		return mare.text.trunc_width(cleaned, MAX_DETAIL_WIDTH)
	end

	local function register(sub)
		-- Cached per active `$` token `(line_index, start)` so typing inside a mention does not
		-- re-stat every skill directory on each keystroke. Refreshed on every new `$` token, on
		-- explicit Tab (`ev.force`), on workspace/session changes, and on plugin reload.
		local cached = nil
		local function clear_cache()
			cached = nil
		end
		sub:on("workspace/changed", clear_cache)
		sub:on("session/changed", clear_cache)

		local function load_entries()
			local ok, skills = pcall(D.skills.enabled_skills)
			if not ok or type(skills) ~= "table" then
				mare.log("warn", "context: reading skills for $ completion failed: " .. tostring(skills))
				return nil
			end
			local names, items_by_name = {}, {}
			for _, sk in ipairs(skills) do
				local name = sk.name
				if type(name) == "string" and name:match("^[%w_%-]+$") then
					names[#names + 1] = name
					items_by_name[name] = {
						label = "$" .. name,
						insert = "$" .. name .. " ",
						consume_trailing = " ",
						detail = clean_detail(sk.description),
						style = "MareAccent",
					}
				end
			end
			table.sort(names)
			return names, items_by_name
		end

		sub.ui:completion_register({
			name = "skills",
			triggers = { "$" },
			min_prefix = 0,
			score_offset = 5,
			enabled = function(ev)
				if ev.shell_mode then
					return false
				end
				local tok = ev.token or ""
				return string.match(tok, "^%$[%w_%-]*$") ~= nil
			end,
			complete = function(ev)
				local query = string.match(ev.token or "", "^%$([%w_%-]*)$")
				if not query then
					return {}
				end
				local line, start = ev.line_index, ev.start
				local entry = cached
				if not entry or ev.force or query == "" or entry.line ~= line or entry.start ~= start then
					local names, items_by_name = load_entries()
					if not names then
						return {}
					end
					entry = { line = line, start = start, names = names, items_by_name = items_by_name }
					cached = entry
				end
				if #entry.names == 0 then
					return {}
				end
				local matched = mare.text.fuzzy(query, entry.names, LIMIT)
				local items = {}
				for _, name in ipairs(matched) do
					local it = entry.items_by_name[name]
					items[#items + 1] = {
						label = it.label,
						insert = it.insert,
						consume_trailing = it.consume_trailing,
						detail = it.detail,
						style = it.style,
					}
				end
				return items
			end,
		})
	end

	return { register = register }
end
