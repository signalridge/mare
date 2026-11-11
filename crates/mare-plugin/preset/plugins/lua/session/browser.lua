-- Session index, resume picker and search. Constructed on first use after the entry has
-- registered its services and commands. The session state remains owned by the entry.
return function(deps)
	local ctx, S, dir = deps.ctx, deps.state, deps.dir
	local msg_text, own_prompt, after_pick = deps.msg_text, deps.own_prompt, deps.after_pick
	local refresh = deps.refresh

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

	--- index rows (newest first) of this directory (`project`: of the project root — the
	--- nearest ancestor holding `.git`, else the directory itself; Claude Code lists the sessions
	--- of the repository's other worktrees too, CHANGELOG v2.1.94 "resume sessions from other
	--- worktrees of the same repo"), or of all with `all`: sessions and forks with messages
	--- (`any`: empty and archived ones too — resolving an id or a name), one page
	--- of `limit` rows (nil: all). A row whose file is gone (deleted behind the index's back,
	--- until the next reconcile) is skipped, never resumed as a new empty session. Returns the
	--- rows and how many the index holds in all.
	local function index_rows(all, include_current, any, limit, project)
		local rows, total = mare.store.index_read({
			scope = all and "all" or (project and "project" or "cwd"),
			archived = any and "any" or false,
			nonempty = not any,
			limit = limit,
		})
		local out = {}
		for _, e in ipairs(rows) do
			if (include_current or e.id ~= S.id) and mare.fs.exists(e.path) then
				out[#out + 1] = e
			end
		end
		return out, total or #out
	end

	--- the same, after a catch-up with the session files: for lookups that need the answer now
	--- (an id, `-N`, content search; Codex `tui/src/lib.rs` ScanAndRepair — stat only for
	--- unchanged files, a few ms, at most once per 2 s). The picker doesn't: it opens on
	--- `index_rows` as it is and refreshes when the background reconcile changed something.
	local function index_list(...)
		refresh.catch_up()
		return index_rows(...)
	end

	--- an archived session isn't resumed by id or name: say how to bring it back (Codex
	--- `thread-store/src/local/read_thread.rs` refuses and points to `codex unarchive`). The
	--- archive list of the picker (Ctrl+A) unarchives with Enter.
	local function refuse_archived(s)
		if s.archived then
			return nil,
				("session %s is archived — unarchive it first: /resume, Ctrl+A lists the archived sessions, Enter unarchives"):format(
					s.id:sub(1, 8)
				)
		end
		return s.path, s
	end

	--- resolve_resume(arg, all) -> path, known | nil, err. `-N`: the Nth most recent session
	--- here (Cursor `--resume -1`); a file path; otherwise an exact id, the session's name
	--- (case-insensitive) or an id prefix — several matches are an error, never "the newest"
	--- (SPEC §5.3.2; no substring match on paths). `interactive` (the TUI's `-r <arg>`, Claude
	--- Code): only a full id, `-N` or a file resumes at once; anything else comes back as
	--- nil, nil, true — "search": the caller opens the picker with `arg` as the search text.
	local function resolve_resume(arg, all, interactive)
		if arg == nil or arg == "" then
			return nil, "no session given"
		end
		local n = tonumber(arg)
		if n and n < 0 and math.floor(n) == n then
			local list = index_list(all)
			local s = list[-n]
			if not s then
				return nil,
					("there %s only %d earlier session%s%s"):format(
						#list == 1 and "is" or "are",
						#list,
						#list == 1 and "" or "s",
						all and "" or " in this directory"
					)
			end
			return s.path, s
		end
		if (arg:find("[/\\]") or arg:find("%.jsonl$")) and mare.fs.exists(arg) then
			return mare.fs.resolve(arg)
		end
		local hits, seen = {}, {}
		local lower = arg:lower()
		for _, s in ipairs(index_list(true, true, true)) do
			if s.id == arg then
				return refuse_archived(s)
			end
			if interactive then
				goto next_row
			end
			local by_name = s.title and s.title:lower() == lower
			local by_id = s.id and s.id:sub(1, #arg) == arg
			if (by_name or by_id) and not seen[s.path] then
				seen[s.path] = true
				hits[#hits + 1] = s
			end
			::next_row::
		end
		if interactive then
			return nil, nil, true
		end
		if #hits == 1 then
			return refuse_archived(hits[1])
		elseif #hits > 1 then
			local names = {}
			for i = 1, math.min(5, #hits) do
				local s = hits[i]
				names[#names + 1] = ("%s (%s)"):format(
					s.title or mare.text.trunc_width(s.preview or "", 30),
					s.id:sub(1, 8)
				)
			end
			return nil,
				("%q matches %d sessions: %s%s — give more of the id"):format(
					arg,
					#hits,
					table.concat(names, ", "),
					#hits > 5 and ", …" or ""
				)
		end
		return nil, ("no session matches %q"):format(arg)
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

	--- delete a session file and everything that belongs to it, under its lock (refused while
	--- another process has it open), then its index row — never a rebuild (Codex
	--- delete_thread.rs)
	local function delete_files(path, id)
		local ok, err = mare.store.delete(path)
		if not ok and not tostring(err):find("session file not found", 1, true) then
			return nil, err
		end
		local tok, terr = pcall(mare.store.index_append, { id = id, path = path, deleted = true })
		if not tok then
			ctx:log("warn", "session index row not removed: " .. tostring(terr))
		end
		return true
	end

	local function delete_session(s)
		if
			not ui.confirm(("Delete session %q? This cannot be undone."):format(s.title or s.preview or s.id), false)
		then
			return false
		end
		local ok, err = delete_files(s.path, s.id)
		if not ok then
			ui.notify("Session not deleted: " .. tostring(err), "warning")
			return false
		end
		ui.notify("Deleted session " .. string.sub(s.id or "?", 1, 8))
		return true
	end

	--- append an entry to a session that isn't open here (rename / unarchive from a picker),
	--- then catch its index row up: the session file stays the source of truth, so a session
	--- open in another process (its lock held) is refused — never an index-only edit
	local function annotate(path, entry)
		local okf, f = pcall(mare.store.open, path, { existing = true })
		if not okf then
			if tostring(f):find("session locked", 1, true) then
				return nil, "the session is open in another window"
			end
			return nil, tostring(f)
		end
		local ok, err = pcall(f.append, f, entry, { sync = true })
		pcall(f.close, f)
		if not ok then
			return nil, tostring(err)
		end
		local iok, ierr = pcall(mare.store.index_append, { path = path })
		if not iok then
			ctx:log("warn", "session index not updated: " .. tostring(ierr))
		end
		return true
	end

	local function rename_session(s, name)
		local ok, err = annotate(s.path, { type = "name", name = name })
		if not ok then
			ui.notify("Not renamed: " .. err, "warning")
		end
		return ok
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

	local PAGE = 100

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

	--- select items for picker rows: day headings (not selectable), then the sessions; a
	--- "load more" row past `limit` (the first page shows at once) or when the index holds
	--- `more` rows beyond the page
	local function picker_items(rows, show_cwd, limit, deleting, more)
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
			local indent = r.depth > 0 and (string.rep("  ", r.depth - 1) .. "  ↳ ") or "  "
			row({
				label = (deleting and "✕ " or "") .. indent .. mare.text.trunc_width(label, 62 - 2 * r.depth),
				detail = detail .. " · " .. string.sub(s.id or "?", 1, 8),
				preview = session_preview(s, false),
			}, { session = s })
		end
		if more and more > 0 and #rows <= limit then
			row({
				label = ("▼ %d more session%s — Enter to load"):format(more, more == 1 and "" or "s"),
			}, { more = true })
		end
		return items, map
	end

	--- archived sessions (`/archive`) of this project, or of all — from the index
	local function archived_list(all)
		refresh.catch_up()
		local rows = mare.store.index_read({ scope = all and "all" or "project", archived = true })
		local out = {}
		for _, e in ipairs(rows) do
			if mare.fs.exists(e.path) then
				out[#out + 1] = e
			end
		end
		return out
	end

	--- unarchive: an archive entry {archived = false} in the session, then its row
	local function unarchive(s)
		local ok, err = annotate(s.path, { type = "archive", archived = false, timestamp = mare.task.now() })
		if not ok then
			ui.notify("Not unarchived: " .. err, "warning")
			return
		end
		ui.notify("Unarchived " .. (s.title or s.preview or s.path))
	end

	local function pick_archived(all)
		local list = archived_list(all)
		if #list == 0 then
			ui.notify("No archived sessions")
			return
		end
		local items = {}
		for i, s in ipairs(list) do
			items[i] = {
				label = s.title or s.preview or (s.path:match("([^/\\]+)%.jsonl$") or s.path),
				detail = relative_time(s.archived_at or s.updated or 0) .. (all and s.cwd and (" · " .. s.cwd) or ""),
			}
		end
		local i = ui.select({ title = "Archived sessions — Enter unarchives", items = items })
		if i then
			unarchive(list[i])
		end
	end

	--- refuse a command that moves the session position while a turn runs (SPEC §5.3.2): the
	--- running turn would write its messages under the moved leaf
	local function refuse_busy(cmd)
		if ctx.agent:busy() then
			ui.notify(("A turn is running — interrupt it first (Esc), then %s"):format(cmd), "warning")
			return true
		end
		return false
	end

	--- /resume picker (Codex resume_picker.rs, pi session-selector.ts, Cursor): reads only the
	--- session index, never session files (the conversation tail of the highlighted row is
	--- read lazily). It opens at once on the index as it is; a background reconcile follows and,
	--- when it changed rows, the open picker is rebuilt in place keeping the highlighted session
	--- (SPEC §6.7). Tabs: this project │ all (←→, h/l); j/k with a count; typing searches
	--- (`re:` regex, `"exact phrase"`; `/` first for a query starting with j/k/h/l/g); Ctrl
	--- keys sort, filter to named sessions, rename, delete (asks first) and list the archive,
	--- so letters always search. `fixed` = rows to show instead (search hits); `search` = the
	--- text the search starts with (`-r <text>`, Claude Code): nothing matching shows
	--- "(no matches)", the first Esc clears it and shows the whole list.
	local function pick_session(all, opts)
		opts = opts or {}
		local st = {
			sort = "updated",
			named = false,
			filter = opts.search or "",
			prefill = opts.search ~= nil and opts.search ~= "",
			tab = all and 2 or 1,
			limit = PAGE,
			gen = 0,
		}
		local keys = {
			{ key = "ctrl+d", label = "delete (asks first)" },
			{ key = "ctrl+r", label = "rename" },
			{ key = "ctrl+s", label = "sort by created / updated" },
			{ key = "ctrl+n", label = "named only" },
			{ key = "ctrl+a", label = "archived" },
		}
		local cur = { maps = {} } -- the maps of the picker on screen (replaced by a refresh)

		--- the rows of both tabs, one page each (`limit`), and how many more the index holds
		local function read_lists()
			local lists, more = {}, {}
			if opts.fixed then
				lists[1], more[1] = opts.fixed, 0
			else
				for t, scope_all in ipairs({ false, true }) do
					local l, total = index_rows(scope_all, false, false, st.limit, true)
					lists[t], more[t] = l, math.max(0, total - st.limit)
				end
			end
			return lists, more
		end

		--- the select spec and the row actions for `lists`; nil when there is nothing to list
		local function build(lists, more)
			local tabs, maps, rowsets = {}, {}, {}
			for t, l in ipairs(lists) do
				local rows = picker_rows(l, st)
				rowsets[t] = rows
				local items, map = picker_items(rows, opts.fixed or t == 2, st.limit, false, more[t])
				maps[t] = map
				local sel = 1
				for i, a in pairs(map) do
					if a.session and st.sel_id and a.session.id == st.sel_id then
						sel = i
					end
				end
				tabs[t] = { name = t == 1 and "This project" or "All", items = items, selected = sel }
			end
			if #rowsets[1] == 0 and (not rowsets[2] or #rowsets[2] == 0) and not st.named then
				return nil
			end
			-- until the highlight is reported, the cursor is on the first session of the tab
			-- (the core skips the day heading): a refresh right away keeps that one
			if not st.sel_id then
				local first
				for i, a in pairs(maps[st.tab] or {}) do
					if a.session and (not first or i < first) then
						first, st.sel_id = i, a.session.id
					end
				end
			end
			local title = (opts.title or "Resume session")
				.. (st.named and " · named only" or "")
				.. (st.sort == "created" and " · by creation" or "")
			local spec = {
				title = title,
				-- a search that starts filled in takes letters as text (j/k/h/l move once it's gone)
				vim = not st.prefill,
				filter = st.filter,
				keys = keys,
				on_highlight = function(i, t)
					local a = cur.maps[t] and cur.maps[t][i]
					-- the row the user is on survives a refresh
					if a and a.session then
						st.sel_id, st.tab = a.session.id, t
					end
					return a and a.session and session_preview(a.session, true) or nil
				end,
			}
			if #tabs > 1 then
				spec.tabs, spec.tab = tabs, st.tab
			else
				spec.items, spec.selected = tabs[1].items, tabs[1].selected
			end
			return spec, maps
		end

		--- ui.select, plus the refresh: the background reconcile may put another picker in place
		--- of this one (calling `ui.select` again replaces the open one, and its call returns
		--- nil); the answer then arrives through `st.handoff`.
		local function show(spec, maps)
			cur.maps = maps
			st.in_select, st.gen = true, st.gen + 1
			local r = table.pack(ui.select(spec))
			while r[1] == nil and st.handoff do
				local rx = st.handoff
				st.handoff = nil
				r = table.pack(rx:recv())
			end
			st.in_select = false
			return table.unpack(r, 1, r.n)
		end

		--- the index changed under the picker: read it again and show a fresh picker in place.
		--- Only while the list itself is open — a dialog on top of it (delete, rename) or an
		--- action in progress keeps its screen, and the next list reads the fresh index anyway.
		local function refresh_open()
			if not st.in_select then
				st.stale = true
				return
			end
			local gen = st.gen
			local lists, more = read_lists()
			-- the user may have chosen something while the index was being read
			if not st.in_select or st.gen ~= gen then
				st.stale = true
				return
			end
			local spec, maps = build(lists, more)
			if not spec then
				return
			end
			cur.maps = maps
			local tx, rx = mare.task.channel()
			st.handoff = rx
			tx:send(table.pack(ui.select(spec)))
		end

		local seen = refresh.changes
		local watching = opts.fixed ~= nil
		local synced = watching
		while true do
			st.stale = false
			local lists, more = read_lists()
			local spec, maps = build(lists, more)
			if not spec and not synced then
				-- an index that knows no sessions at all may just not have caught up: with
				-- nothing to show yet, wait for the reconcile before saying "No sessions found"
				synced = true
				refresh.reconcile()
				seen = refresh.changes
				lists, more = read_lists()
				spec, maps = build(lists, more)
			end
			if not spec then
				ui.notify(opts.fixed and "No matching sessions" or "No sessions found")
				return
			end
			if not watching then
				watching = true
				refresh.watch(seen, refresh_open)
			end
			do
				local i, tab, key, filter = show(spec, maps)
				if not i and st.prefill then
					-- Esc on a search that started filled in: clear it, show the whole list
					st.prefill, st.filter = false, ""
					goto continue
				end
				if not i then
					return
				end
				st.prefill = false
				st.tab, st.filter = tab or 1, filter or ""
				local a = cur.maps[st.tab] and cur.maps[st.tab][i]
				if not a or a.header then
					return
				end
				st.sel_id = a.session and a.session.id or st.sel_id
				if a.more then
					st.limit = st.limit + PAGE
				elseif key == "ctrl+s" then
					st.sort = st.sort == "updated" and "created" or "updated"
				elseif key == "ctrl+n" then
					st.named = not st.named
				elseif key == "ctrl+a" then
					pick_archived(st.tab == 2)
				elseif key == "ctrl+d" and a.session then
					if delete_session(a.session) then
						tail_cache[a.session.path] = nil
						if opts.fixed then
							for k, s in ipairs(opts.fixed) do
								if s == a.session then
									table.remove(opts.fixed, k)
									break
								end
							end
						end
					end
				elseif key == "ctrl+r" and a.session then
					local name = ui.input({ title = "Rename session", placeholder = a.session.title or "" })
					if name and name ~= "" then
						if rename_session(a.session, name) and opts.fixed then
							a.session.title = name
						end
					end
				elseif a.session then
					if refuse_busy("/resume") then
						return
					end
					return after_pick(a.session, opts)
				end
			end
			::continue::
		end
	end

	--- /resume search <text>: streamed, cancellable (Esc) content search across sessions
	local function search_sessions(query)
		local list = index_list(true)
		local hits, cancelled = {}, false
		local off = ctx:on("key/interrupt", function()
			cancelled = true
		end)
		for i, s in ipairs(list) do
			if cancelled then
				break
			end
			local snip = mare.store.search(s.path, query)
			if snip then
				local h = table.copy(s)
				h.preview = snip -- the match in context, shown in the picker
				hits[#hits + 1] = h
			end
			mare.ui.working(
				("Searching sessions for %q"):format(query),
				("%d/%d · %d found · esc to stop"):format(i, #list, #hits)
			)
		end
		off()
		mare.ui.working(nil)
		pick_session(true, {
			fixed = hits,
			title = ("Sessions containing %q%s"):format(query, cancelled and " (stopped)" or ""),
		})
	end

	return {
		relative_time = relative_time,
		index_list = index_list,
		resolve_resume = resolve_resume,
		delete_files = delete_files,
		refuse_busy = refuse_busy,
		pick_session = pick_session,
		search_sessions = search_sessions,
	}
end
