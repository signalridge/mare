-- ui.queue_edit: the messages queued while a turn runs (SPEC §6.8): listed above the input,
-- ↑ selects one (↑/↓ move, Delete removes, Esc leaves), Enter loads the selected one into the
-- input to edit it in place: Enter saves it back at the same position, Esc puts it back
-- unchanged, an emptied input removes it. Which key becomes which `input/queue-*` event is
-- decided by `mare-tui/src/queue_keys.rs`; this holds the state and the list. Constructed once
-- by the ui plugin. Neither Codex nor pi selects one: Codex `tui/src/chatwidget/input_restore.rs`
-- pops the newest back into the input, pi `restoreQueuedMessagesToEditor` puts them all back
-- (the selection is mare's own, as SPEC §6.8 states).
return function(deps)
	local ctx, U, service = deps.ctx, deps.U, deps.service
	local M = {}
	local MODE_OFF, MODE_SELECTING, MODE_EDITING = 0, 1, 2
	local selected -- the entry table under the selection
	local editing -- the entry table whose text is in the input

	--- the live queue entries in display order: steering first, then follow-ups. A plain string
	--- entry becomes `{ text = … }` so it can be told apart from an equal one
	local function items()
		local q = ctx.agent and ctx.agent:queued() or { steer = {}, follow = {} }
		local out = {}
		for _, kind in ipairs({ "steer", "follow" }) do
			local list = q[kind] or {}
			for i, e in ipairs(list) do
				if type(e) ~= "table" then
					e = { text = e }
					list[i] = e
				end
				out[#out + 1] = { kind = kind, entry = e, list = list }
			end
		end
		return out
	end
	M.items = items

	local function index_of(list, entry)
		for i, it in ipairs(list) do
			if it.entry == entry then
				return i
			end
		end
	end

	-- The agent owns persistence, including claims already awaiting message append.
	local function persist()
		local ok, err = pcall(ctx.agent.persist_queued, ctx.agent)
		if not ok then
			U.notify("Queued input was not changed: " .. tostring(err), "error")
		end
		return ok
	end

	local function set_mode()
		U.set_queue_mode(editing and MODE_EDITING or (selected and MODE_SELECTING or MODE_OFF))
	end

	service.widget(service, ctx, "queued-messages", {
		slot = "above-editor",
		order = -10,
		render = function(width)
			local list = items()
			if #list == 0 then
				return nil
			end
			local lines = {}
			for _, it in ipairs(list) do
				local text = string.gsub(it.entry.text or "", "%s+", " ")
				local mark, note = "  ↳ ", it.kind == "steer" and "  (steering)" or "  (queued)"
				if it.entry == selected then
					mark = "  ▸ "
				elseif it.entry == editing then
					mark, note = "  ✎ ", "  (editing)"
				end
				local active = it.entry == selected or it.entry == editing
				local body = ui.Span(mare.text.trunc_width(text, math.max(10, width - 24)))
				lines[#lines + 1] = ui.Line({
					ui.Span(mark):hl(active and "MareAccent" or "MareDim"),
					active and body or body:hl("MareMuted"),
					ui.Span(note):hl("MareDim"),
				})
			end
			if selected then
				lines[#lines + 1] =
					ui.Line({ ui.Span("    ↑↓ select · Enter edit · Del remove · Esc back"):hl("MareDim") })
			end
			return ui.Lines(lines)
		end,
	})

	--- redraw the list and the counter, and drop a selection or an edit whose message the agent
	--- has taken meanwhile (an edit in the input then turns into a plain draft)
	function M.refresh()
		local list = items()
		if selected and not index_of(list, selected) then
			selected = nil
		end
		if editing and not index_of(list, editing) then
			editing = nil
		end
		set_mode()
		service.invalidate(service, ctx, "queued-messages")
		U.set_queued(#list)
	end

	--- ↑ on an empty input: select the newest queued message
	function M.select()
		local list = items()
		selected = list[#list] and list[#list].entry or nil
		M.refresh()
	end

	--- ↑ / ↓ in the selection; ↓ past the newest leaves it
	function M.move(delta)
		local list = items()
		local at = selected and index_of(list, selected)
		if not at then
			return M.refresh()
		end
		local to = at + delta
		selected = to > #list and nil or list[math.max(1, to)].entry
		M.refresh()
	end

	--- Enter on the selection: its text goes into the input
	function M.edit()
		if not selected then
			return M.refresh()
		end
		editing, selected = selected, nil
		U.set_editor(editing.text or "")
		M.refresh()
	end

	--- Esc: leave the selection, or put the edited message back unchanged
	function M.cancel()
		if editing then
			editing = nil
			U.set_editor("")
		end
		selected = nil
		M.refresh()
	end

	--- Delete on the selection (the selection moves on), or Enter on an emptied input while editing
	function M.remove()
		local target = selected or editing
		local list = items()
		local at = target and index_of(list, target)
		if not at then
			editing = nil
			return M.refresh()
		end
		local removed_at
		for i, e in ipairs(list[at].list) do
			if e == target then
				removed_at = i
				table.remove(list[at].list, i)
				break
			end
		end
		if not persist() then
			table.insert(list[at].list, removed_at, target)
			return M.refresh()
		end
		if selected then
			local next_item = list[at + 1] or list[at - 1]
			selected = next_item and next_item.entry or nil
		else
			editing = nil
			U.set_editor("")
		end
		M.refresh()
	end

	--- the input was submitted: when it holds an edited queued message, the text replaces it in
	--- place (its images stay, new ones join) and the submit is done. Returns true when consumed;
	--- a message the agent took meanwhile is no edit any more, it goes on as a normal submit
	function M.submit(ev)
		if not editing then
			return false
		end
		local entry = editing
		editing = nil
		if not index_of(items(), entry) then
			M.refresh()
			return false
		end
		local old_text, old_images = entry.text, entry.images
		entry.text = ev.text
		if ev.images and #ev.images > 0 then
			entry.images = {}
			for _, img in ipairs(old_images or {}) do
				entry.images[#entry.images + 1] = img
			end
			for _, img in ipairs(ev.images) do
				entry.images[#entry.images + 1] = img
			end
		end
		if not persist() then
			entry.text, entry.images = old_text, old_images
			editing = entry
			U.set_editor(ev.text, { images = ev.images })
		end
		M.refresh()
		return true
	end

	return M
end
