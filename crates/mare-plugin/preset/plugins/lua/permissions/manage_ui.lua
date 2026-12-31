-- permissions.manage_ui: the `/permission rules` list — a picker that revokes after a question, or
-- read-only text where nobody can answer one; part of the `permissions` plugin
-- (plugins/permissions.lua). The entries and the revoke itself are in permissions.manage.
local T = mare.i18n.bind("permissions")
return function(D)
	local lib = D.lib
	local M = {}

	-- the row, not the preview, says where a read-only rule comes from: give the list the room
	---@type { ratio: number, min: integer }
	local SPLIT = { ratio = 0.6, min = 60 }
	-- display order; a group without entries is left out
	local function groups()
		return {
			{ title = T("Remembered (every session)"), sources = { file = true } },
			{ title = T("This session"), sources = { session_rule = true, session_call = true } },
			{ title = T("Granted access"), sources = { grant_session = true, grant_turn = true } },
			{ title = T("Configured"), sources = { config = true } },
			{ title = T("Added by plugins"), sources = { plugin = true } },
		}
	end
	-- what revoking a rule that is not an `allow` takes away
	local function loosens(decision)
		if decision == "forbidden" then
			return T(" Calls it blocked will no longer be blocked.")
		elseif decision == "prompt" then
			return T(" Calls it made mare ask about may run without asking.")
		end
		return ""
	end

	--- the list in display order: rows of { header = text }, { note = text } or { entry = entry }
	local function rows()
		local entries, err = D.manage.list()
		local out = {}
		for _, group in ipairs(groups()) do
			local at = #out + 1
			if group.sources.file and err then
				-- two rows: the reason starts with the path and would push the advice off the row
				out[#out + 1] = { header = T("The rules file was not read; fix or remove it:") }
				out[#out + 1] = { header = lib.sanitize_label(err) }
			end
			for _, entry in ipairs(entries) do
				if group.sources[entry.source] then
					out[#out + 1] = { entry = entry }
				end
			end
			if out[at] then
				table.insert(out, at, { header = group.title })
			end
		end
		if #out == 0 then
			out[1] = { note = T("No remembered rules or session grants") }
		end
		return out
	end

	local function lifetime_ui(lifetime)
		if lifetime == "every session, this cwd only" then
			return T("every session, this cwd only")
		elseif lifetime == "every session, every project" then
			return T("every session, every project")
		elseif lifetime == "this session" then
			return T("this session")
		elseif lifetime == "this turn" then
			return T("this turn")
		elseif lifetime == "set in your configuration; edit it there" then
			return T("set in your configuration; edit it there")
		end
		local owner = type(lifetime) == "string"
			and lifetime:match("^added by plugin `([^`]+)`; disable the plugin to remove it$")
		if owner then
			return T("added by plugin `{owner}`; disable the plugin to remove it", { owner = owner })
		end
		return lifetime
	end

	local function show_text()
		local lines = { T("Permission rules and grants") }
		for _, row in ipairs(rows()) do
			local entry = row.entry
			lines[#lines + 1] = entry and ("  %s — %s"):format(entry.label, lifetime_ui(entry.lifetime))
				or row.header
				or row.note
		end
		mare.ui.notify(table.concat(lines, "\n"), "info")
	end

	---@param entry permissions.Entry
	local function preview(entry)
		local lines = {}
		for i, text in ipairs(D.manage.fields(entry)) do
			lines[i] = ui.Line({ ui.Span(text) })
		end
		return ui.Lines(lines)
	end

	--- ask, revoke and say what happened
	---@param entry permissions.Entry
	local function revoke(entry)
		local decision = type(entry.ref) == "table" and entry.ref.decision or nil
		local question
		if entry.source == "file" then
			question = T("Revoke {label}? Every mare session stops using it at its next tool call.{note}", {
				label = entry.label,
				note = loosens(decision),
			})
		else
			local span = entry.source == "grant_turn" and T("turn") or T("session")
			question = T("Revoke {label} for the rest of this {span}?", { label = entry.label, span = span })
		end
		if not mare.ui.confirm(question, false) then
			return
		end
		local ok, err = D.manage.revoke(entry)
		if ok then
			mare.ui.notify(T("Revoked: {label}", { label = entry.label }), "success")
		elseif err == "gone" then
			local what = entry.source == "file" and T("removed") or T("ended")
			mare.ui.notify(T("Already {what}; nothing changed.", { what = what }), "warning")
		else
			mare.ui.notify(
				T("permissions.json could not be changed: {err}", { err = lib.sanitize_label(err) }),
				"error"
			)
		end
	end

	--- `/permission rules`
	function M.open()
		if not mare.ui.connected() then
			return show_text()
		end
		local filter, reopened = "", false
		while true do
			local list = rows()
			---@type mare.SelectItem[]
			local items = {}
			local remembered, temporary = 0, 0
			for i, row in ipairs(list) do
				local entry = row.entry
				if entry then
					if entry.source == "file" then
						remembered = remembered + 1
					elseif entry.removable then
						temporary = temporary + 1
					end
					items[i] = {
						label = entry.label,
						detail = lifetime_ui(entry.lifetime),
						disabled = not entry.removable,
						item_id = entry.id,
					}
				else
					items[i] =
						{ label = row.header or row.note, header = row.header ~= nil, disabled = row.note ~= nil }
				end
			end
			local counts = {}
			if remembered > 0 then
				counts[#counts + 1] = T("{count} remembered", { count = remembered })
			end
			if temporary > 0 then
				counts[#counts + 1] = T("{count} this session", { count = temporary })
			end
			local i, why, _, typed = mare.ui.select({
				title = T("Permission rules and grants"),
				title_right = #counts > 0 and table.concat(counts, " · ") or nil,
				items = items,
				split = SPLIT,
				filter = filter,
				accept_label = T("revoke"),
				keys = { { key = "ctrl+d", label = T("revoke (asks first)") } },
				preserve_selection = reopened,
				on_highlight = function(at)
					local entry = list[at] and list[at].entry
					return entry and preview(entry) or nil
				end,
			})
			if i == nil and why == "unavailable" then
				return show_text()
			end
			local entry = i and list[i] and list[i].entry
			if not entry or not entry.removable then
				return
			end
			revoke(entry)
			filter, reopened = typed or "", true
		end
	end

	return M
end
