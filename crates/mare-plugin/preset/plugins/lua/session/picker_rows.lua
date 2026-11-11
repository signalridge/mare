-- session.picker_rows: the rows of the /resume picker — the session list sorted and grouped
-- (day headings, forks under their parent), each row's select item and its preview pane.
-- Part of the `session` plugin's browser (session/browser.lua); pure building, no I/O but the
-- lazily read conversation tail of the highlighted row.
return function(deps)
	local msg_text, own_prompt = deps.msg_text, deps.own_prompt

	--- "just now", "5m ago", "3h ago", "2d ago", else a date (Claude Code / Kimi pickers)
	local function relative_time(ms)
		local d = (mare.task.now() - ms) / 1000
		if d < 60 then
			return "just now"
		elseif d < 3600 then
			return ("%dm ago"):format(d // 60)
		elseif d < 86400 then
			return ("%dh ago"):format(d // 3600)
		elseif d < 7 * 86400 then
			return ("%dd ago"):format(d // 86400)
		end
		return mare.date("%Y-%m-%d", ms)
	end

	--- "Today" / "Yesterday" / "N days ago" (Cursor's /resume grouping)
	local function day_group(ms)
		local function day(t)
			return mare.date("%Y-%m-%d", t)
		end
		local now = mare.task.now()
		if day(ms) == day(now) then
			return "Today"
		elseif day(ms) == day(now - 86400000) then
			return "Yesterday"
		end
		local d = math.max(2, math.floor((now - ms) / 86400000))
		return d < 30 and (d .. " days ago") or mare.date("%Y-%m", ms)
	end

	-- preview pane for a session row (multi-pane overlay, SPEC §6.3.1): the index fields at
	-- once, the end of the conversation read only for the row the user is on (cached)
	local tail_cache = {}
	local function session_preview(s, with_tail)
		local meta = function(k, v)
			return ui.Line({ ui.Span(("%-9s"):format(k)):hl("MareDim"), ui.Span(tostring(v or "")) })
		end
		local items = {
			ui.Line({ ui.Span(s.title or s.preview or "(empty)"):hl("MareTitle") }),
			ui.Gap(1),
			meta("updated", relative_time(s.updated or 0)),
			meta("messages", s.messages or "?"),
			meta("id", string.sub(s.id or "?", 1, 8)),
		}
		if s.cwd then
			items[#items + 1] = meta("cwd", s.cwd)
		end
		if s.labels then
			items[#items + 1] = meta("labels", table.concat(s.labels, ", "))
		end
		local tail = with_tail and tail_cache[s.path]
		if with_tail and tail == nil then
			local ok, entries = pcall(mare.store.read_tail, s.path, 40)
			tail = {}
			for _, e in ipairs(ok and entries or {}) do
				local m = e.type == "message" and e.message
				if m and (own_prompt(m) or m.role == "assistant") then
					local t = msg_text(m)
					if t ~= "" then
						tail[#tail + 1] = { role = m.role, text = t }
					end
				end
			end
			while #tail > 6 do
				table.remove(tail, 1)
			end
			tail_cache[s.path] = tail
		end
		if tail and #tail > 0 then
			items[#items + 1] = ui.Gap(1)
			for _, t in ipairs(tail) do
				local who = t.role == "user" and "you  " or "mare "
				items[#items + 1] = ui.Line({
					ui.Span(who):hl(t.role == "user" and "MareAccent" or "MareDim"),
					ui.Span(mare.text.trunc_width((t.text:gsub("%s+", " ")), 200)):hl("MareMuted"),
				})
			end
		elseif s.preview and s.preview ~= s.title then
			items[#items + 1] = ui.Gap(1)
			items[#items + 1] = ui.Paragraph(ui.Line({ ui.Span(s.preview):hl("MareMuted") }))
		end
		return ui.Lines(items)
	end

	--- the picker's rows: sorted by the chosen time, forks under their parent (the index
	--- records it), only named sessions with `st.named`. "updated" keeps the index's order
	--- (its monotonic `seq`, not wall-clock times: SPEC §8.1); `key` only labels day groups.
	local function picker_rows(list, st)
		local key = function(e)
			return (st.sort == "created" and (e.created or e.updated) or e.updated) or 0
		end
		local rows, by_id, kids, pos = {}, {}, {}, {}
		for _, e in ipairs(list) do
			if not st.named or e.title then
				rows[#rows + 1] = e
				pos[e] = #rows
				if e.id then
					by_id[e.id] = e
				end
			end
		end
		-- table.sort isn't stable: equal keys fall back to the index position
		table.sort(rows, function(a, b)
			if st.sort == "created" and key(a) ~= key(b) then
				return key(a) > key(b)
			end
			return pos[a] < pos[b]
		end)
		local roots = {}
		for _, e in ipairs(rows) do
			local p = e.parent_session and by_id[e.parent_session]
			if p and p ~= e then
				kids[p] = kids[p] or {}
				table.insert(kids[p], e)
			else
				roots[#roots + 1] = e
			end
		end
		local out, placed = {}, {}
		local function put(e, depth, group)
			if placed[e] then
				return
			end
			placed[e] = true
			out[#out + 1] = { s = e, depth = depth, group = group }
			for _, k in ipairs(kids[e] or {}) do
				put(k, depth + 1, group)
			end
		end
		for _, e in ipairs(roots) do
			put(e, 0, day_group(key(e)))
		end
		-- a fork cycle in a damaged index: list what's left flat
		for _, e in ipairs(rows) do
			put(e, 0, day_group(key(e)))
		end
		return out
	end

	-- The /resume card (Kimi session-picker.ts:368-445 look, Codex resume_picker.rs:2558-2613
	-- second line): rows of segment names, each segment `fn(s, info) -> text, hl` (nil: left
	-- out; a row with nothing left is dropped). `session` config: `picker_card` (the rows),
	-- `picker_segments` (add or replace segments). info = {current, open = peer name?, crashed}.
	local DEFAULT_CARD = { { "title", "time", "mark" }, { "id", "dir", "branch" }, { "input" } }
	local SEGMENTS = {
		title = function(s)
			return mare.text.trunc_width(s.title or s.preview or "(empty)", 60), "MareText"
		end,
		time = function(s)
			return relative_time(s.updated or 0), "MareMuted"
		end,
		-- the session open here, in another process (its peer registry entry), or one whose last
		-- run never closed it (the resume's crash-recovery rule, SPEC §3.6 part four)
		mark = function(_, info)
			if info.current then
				return "← current", "MareSuccess"
			elseif info.open then
				return "◌ open in " .. info.open, "MareWarning"
			elseif info.crashed then
				return "⚠ crashed", "MareError"
			end
		end,
		-- the whole id (Kimi): session ids are UUIDv7, whose first 8 digits are the creation
		-- time and so the same for sessions started minutes apart
		id = function(s)
			return s.id or "?", "MareDim"
		end,
		dir = function(s)
			return s.cwd and ui.display_path(s.cwd, 40), "MareMuted"
		end,
		branch = function(s)
			return s.git_branch and mare.text.trunc_width(s.git_branch, 24), "MareMuted"
		end,
		messages = function(s)
			return s.messages and (s.messages .. " msgs"), "MareDim"
		end,
		labels = function(s)
			return s.labels and table.concat(s.labels, ", "), "MareAccent"
		end,
		-- the first prompt (what the index keeps), when the title isn't already it
		input = function(s)
			if s.title and s.preview and s.preview ~= s.title then
				return "› " .. mare.text.trunc_width((s.preview:gsub("%s+", " ")), 76), "MareDim"
			end
		end,
	}

	--- the card of session `s` at fork depth `depth`: one ui.Line per row with something in it
	local function card_lines(s, depth, info, look)
		local segs = look.segments or {}
		local lines = {}
		for _, names in ipairs(look.card or DEFAULT_CARD) do
			local spans = {}
			for _, name in ipairs(names) do
				local f = segs[name] or SEGMENTS[name]
				local text, hl
				if f then
					local ok, t, h = pcall(f, s, info)
					text, hl = ok and t or nil, h
				end
				if type(text) == "string" and text ~= "" then
					if #spans > 0 then
						spans[#spans + 1] = ui.Span("  ")
					end
					spans[#spans + 1] = hl and ui.Span(text):hl(hl) or ui.Span(text)
				end
			end
			if #spans > 0 then
				local lead = "  "
				if depth > 0 then
					lead = string.rep("  ", depth - 1) .. (#lines == 0 and "  ↳ " or "    ")
				end
				table.insert(spans, 1, ui.Span(lead))
				lines[#lines + 1] = ui.Line(spans)
			end
		end
		return lines
	end

	--- select items for picker rows: day headings (not selectable), then the sessions; a
	--- "load more" row past `limit` (the first page shows at once) or when the index holds
	--- `more` rows beyond the page
	--- `look` = {cards, wide, card?, segments?, marks = {current, open = {[id] = peer name},
	--- crashed = {[path] = true}}}: cards draw each session as its card (`lines`; the preview
	--- only on a wide terminal); label and detail stay the search text either way, and in the
	--- compact rows the mark ends the detail
	local function picker_items(rows, show_cwd, limit, deleting, more, look)
		look = look or {}
		local marks = look.marks or {}
		local items, map = {}, {}
		local function row(item, action)
			items[#items + 1] = item
			map[#items] = action
		end
		local group = nil
		for i, r in ipairs(rows) do
			if i > limit then
				row({
					label = ("▼ %d more session%s — Enter to load"):format(
						#rows - limit,
						#rows - limit == 1 and "" or "s"
					),
				}, { more = true })
				break
			end
			local s = r.s
			if r.group ~= group and r.depth == 0 then
				group = r.group
				row({ label = "── " .. group .. " ──", header = true }, { header = true })
			end
			local label = s.title or s.preview or "(empty)"
			local detail = relative_time(s.updated or 0)
			-- typing filters on label + detail (Codex resume_picker: name and first message):
			-- a named session shows its first message here so both can be searched
			if s.title and s.preview and s.preview ~= s.title then
				detail = mare.text.trunc_width(s.preview, 40) .. " · " .. detail
			end
			if s.messages then
				detail = detail .. " · " .. s.messages .. " msgs"
			end
			-- the git branch the session ran on (Codex resume_picker.rs git_branch)
			if s.git_branch then
				detail = detail .. " · " .. mare.text.trunc_width(s.git_branch, 24)
			end
			if s.labels then
				detail = detail .. " · " .. table.concat(s.labels, ", ")
			end
			if show_cwd and s.cwd then
				detail = detail .. " · " .. s.cwd
			end
			local info = {
				current = s.id ~= nil and s.id == marks.current,
				open = s.id and (marks.open or {})[s.id],
				crashed = (marks.crashed or {})[s.path],
			}
			local mark = SEGMENTS.mark(s, info)
			local indent = r.depth > 0 and (string.rep("  ", r.depth - 1) .. "  ↳ ") or "  "
			local item = {
				id = s.id,
				label = (deleting and "✕ " or "") .. indent .. mare.text.trunc_width(label, 62 - 2 * r.depth),
				detail = detail .. " · " .. string.sub(s.id or "?", 1, 8) .. (mark and (" · " .. mark) or ""),
				preview = (not look.cards or look.wide) and session_preview(s, false) or nil,
			}
			if look.cards then
				item.lines = card_lines(s, r.depth, info, look)
			end
			row(item, { session = s, current = info.current, open = info.open })
		end
		if more and more > 0 and #rows <= limit then
			row({
				label = ("▼ %d more session%s — Enter to load"):format(more, more == 1 and "" or "s"),
			}, { more = true })
		end
		return items, map
	end

	return {
		relative_time = relative_time,
		day_group = day_group,
		session_preview = session_preview,
		picker_rows = picker_rows,
		picker_items = picker_items,
		tail_cache = tail_cache,
	}
end
