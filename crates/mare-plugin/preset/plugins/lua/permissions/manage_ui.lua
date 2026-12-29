-- permissions.manage_ui: the `/permission rules` list — a picker that revokes after a question, or
-- read-only text where nobody can answer one; part of the `permissions` plugin
-- (plugins/permissions.lua). The entries and the revoke itself are in permissions.manage.
return function(D)
	local lib = D.lib
	local M = {}

	local TITLE = "Permission rules and grants"
	-- the row, not the preview, says where a read-only rule comes from: give the list the room
	---@type { ratio: number, min: integer }
	local SPLIT = { ratio = 0.6, min = 60 }
	-- display order; a group without entries is left out
	local GROUPS = {
		{ title = "Remembered (every session)", sources = { file = true } },
		{ title = "This session", sources = { session_rule = true, session_call = true } },
		{ title = "Granted access", sources = { grant_session = true, grant_turn = true } },
		{ title = "Configured", sources = { config = true } },
		{ title = "Added by plugins", sources = { plugin = true } },
	}
	-- what revoking a rule that is not an `allow` takes away
	local LOOSENS = {
		forbidden = " Calls it blocked will no longer be blocked.",
		prompt = " Calls it made mare ask about may run without asking.",
	}

	--- the list in display order: rows of { header = text }, { note = text } or { entry = entry }
	local function rows()
		local entries, err = D.manage.list()
		local out = {}
		for _, group in ipairs(GROUPS) do
			local at = #out + 1
			if group.sources.file and err then
				-- two rows: the reason starts with the path and would push the advice off the row
				out[#out + 1] = { header = "The rules file was not read; fix or remove it:" }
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
			out[1] = { note = "No remembered rules or session grants" }
		end
		return out
	end

	local function show_text()
		local lines = { TITLE }
		for _, row in ipairs(rows()) do
			local entry = row.entry
			lines[#lines + 1] = entry and ("  %s — %s"):format(entry.label, entry.lifetime) or row.header or row.note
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
			question = ("Revoke %s? Every mare session stops using it at its next tool call.%s"):format(
				entry.label,
				LOOSENS[decision] or ""
			)
		else
			local span = entry.source == "grant_turn" and "turn" or "session"
			question = ("Revoke %s for the rest of this %s?"):format(entry.label, span)
		end
		if not mare.ui.confirm(question, false) then
			return
		end
		local ok, err = D.manage.revoke(entry)
		if ok then
			mare.ui.notify("Revoked: " .. entry.label, "success")
		elseif err == "gone" then
			local what = entry.source == "file" and "removed" or "ended"
			mare.ui.notify(("Already %s; nothing changed."):format(what), "warning")
		else
			mare.ui.notify("permissions.json could not be changed: " .. lib.sanitize_label(err), "error")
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
						detail = entry.lifetime,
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
				counts[#counts + 1] = ("%d remembered"):format(remembered)
			end
			if temporary > 0 then
				counts[#counts + 1] = ("%d this session"):format(temporary)
			end
			local i, why, _, typed = mare.ui.select({
				title = TITLE,
				title_right = #counts > 0 and table.concat(counts, " · ") or nil,
				items = items,
				split = SPLIT,
				filter = filter,
				accept_label = "revoke",
				keys = { { key = "ctrl+d", label = "revoke (asks first)" } },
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
