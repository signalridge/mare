-- Session index, resume picker and search. Constructed on first use after the entry has
-- registered its services and commands. The session state remains owned by the entry.
return function(deps)
	local ctx, S, dir = deps.ctx, deps.state, deps.dir
	local msg_text, own_prompt, after_pick = deps.msg_text, deps.own_prompt, deps.after_pick
	local refresh = deps.refresh
	local cfg = deps.cfg or {}
	local R = require("session.picker_rows")({ msg_text = msg_text, own_prompt = own_prompt })
	local relative_time, session_preview = R.relative_time, R.session_preview
	local short_id -- (below) the git-style short id of a session
	local picker_rows, picker_items, tail_cache = R.picker_rows, R.picker_items, R.tail_cache
	local project_root -- initialized below; also used to scope unsupported paths to this project

	local function unsupported_in_scope(paths, all, project)
		if all then
			return paths
		end
		local cwd = project and project_root() or dir
		local session_dir = mare.store.dir(cwd)
		local sessions_root = session_dir:match("^(.*)[/\\][^/\\]+$")
		local root_slug = session_dir:match("([^/\\]+)$")
		if not sessions_root or not root_slug then
			return {}
		end
		local sep = session_dir:find("\\", 1, true) and "\\" or "/"
		local prefix = sessions_root .. sep
		local project_prefix = root_slug:sub(1, -3) .. "-"
		local out = {}
		for _, path in ipairs(paths or {}) do
			if path:sub(1, #prefix) == prefix then
				local slug = path:sub(#prefix + 1):match("^([^/\\]+)")
				if slug and (slug == root_slug or (project and slug:sub(1, #project_prefix) == project_prefix)) then
					out[#out + 1] = path
				end
			end
		end
		return out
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
		local rows, total, unsupported = mare.store.index_read({
			scope = all and "all" or (project and "project" or "cwd"),
			archived = any and "any" or false,
			nonempty = not any,
			limit = limit,
		})
		refresh.warn_unsupported(unsupported)
		local out = {}
		for _, e in ipairs(rows) do
			if (include_current or e.id ~= S.id) and mare.fs.exists(e.path) then
				out[#out + 1] = e
			end
		end
		local invalid = {}
		for _, path in ipairs(unsupported_in_scope(unsupported, all, project)) do
			if mare.fs.exists(path) then
				invalid[#invalid + 1] = path
			end
		end
		return out, total or #out, invalid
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
					short_id(s.id)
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
					short_id(s.id)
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
		ui.notify("Deleted session " .. (short_id(s.id) or "?"))
		return true
	end

	--- append an entry to a session that isn't open here (rename / unarchive from a picker),
	--- then catch its index row up: the session file stays the source of truth, so a session
	--- open in another process (its lock held) is refused — never an index-only edit
	local function annotate(path, entry)
		local okf, f = pcall(mare.store.open, path, { existing = true, auxiliary = true })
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

	local PAGE = 100

	-- the /resume look (picker_rows' looks): `picker_style` to start with, Ctrl+L steps through
	-- them for this process
	local view = { style = cfg.picker_style or "comfortable" }

	-- short ids: the shortest prefix (8+) unique among the sessions `-r` resolves (sessions and
	-- forks, archived too), read from the index again when a reconcile changed it or an id isn't
	-- known yet (a new session) — at most every 2 s
	local shorts = { map = {}, changes = -1, at = 0 }
	local function short_map()
		local now = mare.task.now()
		if shorts.changes ~= refresh.changes or (shorts.miss and now - shorts.at > 2000) then
			local ok, rows = pcall(mare.store.index_read, { scope = "all", archived = "any" })
			local ids = {}
			for _, e in ipairs(ok and rows or {}) do
				ids[#ids + 1] = e.id
			end
			if S.id then
				ids[#ids + 1] = S.id
			end
			shorts.map, shorts.changes, shorts.at, shorts.miss = R.short_ids(ids), refresh.changes, now, false
		end
		return shorts.map
	end
	--- the short id of session `id` (git-style shortest unique prefix, 8+ characters)
	function short_id(id)
		if type(id) ~= "string" then
			return nil
		end
		local s = short_map()[id]
		if not s then
			shorts.miss = true
			s = short_map()[id]
		end
		return s or id:sub(1, 8)
	end

	--- the sessions open in other processes: their peer registry entries (`plugins.session`,
	--- published by this plugin there), id -> the process's peer name
	local function open_elsewhere()
		local out = {}
		local ok, list = pcall(function()
			return mare.peers and mare.peers.list() or {}
		end)
		local me = mare.peers and mare.peers.self()
		for _, p in ipairs(ok and list or {}) do
			local sess = type(p.plugins) == "table" and p.plugins.session
			if type(sess) == "table" and type(sess.id) == "string" and not (me and me.pid == p.pid) then
				out[sess.id] = tostring(p.name or p.pid)
			end
		end
		return out
	end

	-- crash marks (the resume's rule, SPEC §3.6 part four: no `closed` marker after the last
	-- `running` one), by path, for the `updated` time they were read at: the end of the file is
	-- read in the background once the picker is open, never before it shows. The last 3 entries
	-- hold `closed` after a clean exit (a rename or archive from a picker may follow it); else
	-- the last 64 are searched for the latest marker. No marker there: no mark — a file from
	-- before the markers, or a run longer than that, isn't called a crash on a guess.
	local crash_cache = {}
	local function crashed_marks()
		local out = {}
		for path, c in pairs(crash_cache) do
			if c.crashed then
				out[path] = true
			end
		end
		return out
	end
	--- read the ends of `rows` not known yet (skipping `skip` ids); true when one is a crash
	local function scan_crashes(rows, skip)
		local found = false
		for _, s in ipairs(rows) do
			local c = crash_cache[s.path]
			if s.path and not skip[s.id or ""] and not (c and c.updated == s.updated) then
				local last
				for _, n in ipairs({ 3, 64 }) do
					local ok, tail = pcall(mare.store.read_tail, s.path, n)
					for _, e in ipairs(ok and tail or {}) do
						if e.type == "state" then
							last = e.state
						end
					end
					if last == "closed" or n == 64 or not ok then
						break
					end
					last = nil
				end
				crash_cache[s.path] = { updated = s.updated, crashed = last == "running" }
				found = found or last == "running"
			end
		end
		return found
	end

	--- the root of this project (the nearest ancestor holding `.git`, else the directory itself —
	--- the index's `project_root` rule): "This project" rows show only where they differ from it
	local root_cache
	project_root = function()
		if root_cache == nil then
			local d = mare.cwd
			root_cache = d
			while d and d ~= "" do
				if mare.fs.exists(d .. "/.git") then
					root_cache = d
					break
				end
				local up = d:match("^(.*)[/\\][^/\\]+$")
				if not up or up == d then
					break
				end
				d = up ~= "" and up or nil
			end
		end
		return root_cache
	end

	--- the columns a row has in the list (the select popup's rule: 2/5 of a wide popup next to
	--- the preview by default, the picker's `split` here; less the borders and padding)
	local function list_width()
		local w = ui.width() or 80
		local split = cfg.picker_split or { ratio = 0.5, min = 76 }
		if w >= 84 then
			local pop = math.max(20, math.min(140, w - 2))
			local lw = math.max(math.floor(pop * (split.ratio or 0.4)), split.min or 24)
			return math.max(24, math.min(lw, pop - 21)) - 4
		end
		return math.max(20, math.min(96, w - 4)) - 4
	end

	--- `[updated] created · [all] named` — the sort and the filter (Codex
	--- resume_picker.rs:1939-2025: the current value in brackets; without its `Sort:` / `Filter:`
	--- labels so both fit an 80-column top border), at the right end of the picker's top border
	local function options_line(st)
		local spans = {}
		local function opt(name, on)
			spans[#spans + 1] = on and ui.Span("[" .. name .. "]"):hl("MareAccent") or ui.Span(name):hl("MareDim")
		end
		opt("updated", st.sort ~= "created")
		spans[#spans + 1] = ui.Span(" ")
		opt("created", st.sort == "created")
		spans[#spans + 1] = ui.Span(" · "):hl("MareSubtle")
		opt("all", not st.named)
		spans[#spans + 1] = ui.Span(" ")
		opt("named", st.named)
		return ui.Line(spans)
	end

	--- archive a session other than this one from the picker: an archive entry in its file (the
	--- same as /archive; refused while another process has it open), then its index row
	local function archive_session(s)
		if s.id == S.id then
			ui.notify("This is the current session — /archive archives it and starts a new one")
			return false
		end
		if
			not ui.confirm(
				("Archive session %q? Ctrl+A lists archived sessions; Enter there brings it back."):format(
					s.title or s.preview or s.id
				),
				true
			)
		then
			return false
		end
		local ok, err = annotate(s.path, { type = "archive", archived = true, timestamp = mare.task.now() })
		if not ok then
			ui.notify("Not archived: " .. err, "warning")
			return false
		end
		ui.notify("Archived " .. (s.title or s.preview or short_id(s.id) or "?"))
		return true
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
	--- when it changed rows, the open picker's items are replaced in place keeping the highlighted session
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
			{ key = "ctrl+x", label = "archive (asks first)" },
			{ key = "ctrl+e", label = "expand" },
			{ key = "ctrl+t", label = "transcript" },
			{ key = "ctrl+l", label = "layout" },
			{ key = "ctrl+g", label = "agents" },
		}
		local cur = { maps = {} } -- the maps (and select handle) of the picker on screen

		--- the rows of both tabs, one page each (`limit`), and how many more the index holds
		local function read_lists()
			local lists, more, unsupported = {}, {}, {}
			if opts.fixed then
				lists[1], more[1], unsupported[1] = opts.fixed, 0, {}
			else
				for t, scope_all in ipairs({ false, true }) do
					local l, total, invalid = index_rows(scope_all, true, false, st.limit, true)
					lists[t], more[t], unsupported[t] = l, math.max(0, total - st.limit), invalid
				end
			end
			return lists, more, unsupported
		end

		--- the select spec and the row actions for `lists`; nil when there is nothing to list
		local function build(lists, more, unsupported)
			local tabs, maps, rowsets = {}, {}, {}
			st.open = st.open or open_elsewhere()
			local look = {
				rows = R.look(view.style, cfg),
				wide = (ui.width() or 0) >= 84,
				width = list_width(),
				base = project_root(),
				segments = cfg.picker_segments,
				expanded = st.expanded,
				short = short_map(),
				marks = { current = S.id, open = st.open, crashed = crashed_marks() },
			}
			for t, l in ipairs(lists) do
				local rows = picker_rows(l, st)
				rowsets[t] = rows
				local items, map =
					picker_items(rows, opts.fixed or t == 2, st.limit, false, more[t], look, unsupported[t])
				maps[t] = map
				local sel = 1
				for i, a in pairs(map) do
					if a.session and st.sel_id and a.session.id == st.sel_id then
						sel = i
					end
				end
				tabs[t] = { name = t == 1 and "This project" or "All", items = items, selected = sel }
			end
			if
				#rowsets[1] == 0
				and #(unsupported[1] or {}) == 0
				and (not rowsets[2] or #rowsets[2] == 0)
				and #(unsupported[2] or {}) == 0
				and not st.named
			then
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
			local spec = {
				title = opts.title or "Resume session",
				title_right = options_line(st),
				-- list and preview share a wide popup about evenly; the list never narrower than a
				-- row's title, time and mark plus the border options (data: `picker_split`)
				split = cfg.picker_split or { ratio = 0.5, min = 76 },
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
					-- below 84 columns the rows carry it: no preview stacked under the list
					if not a or not a.session or (ui.width() or 0) < 84 then
						return nil
					end
					return session_preview(a.session, true, short_id(a.session.id))
				end,
			}
			if #tabs > 1 then
				spec.tabs, spec.tab = tabs, st.tab
			else
				spec.items, spec.selected = tabs[1].items, tabs[1].selected
			end
			return spec, maps
		end

		local refresh_open -- (below) replace the open picker's items in place

		--- ui.select, keeping the handle of the open one (`on_open`) so a refresh can replace its
		--- items in place (`sel:update`)
		local function show(spec, maps)
			cur.maps = maps
			st.in_select, st.gen = true, st.gen + 1
			spec.on_open = function(sel)
				cur.sel = sel
				-- the crash marks of the rows on screen, read after the picker shows
				local gen, rows = st.gen, {}
				for _, l in ipairs(cur.lists or {}) do
					for _, s in ipairs(l) do
						rows[#rows + 1] = s
					end
				end
				local skip = table.copy(st.open or {})
				skip[S.id or ""] = true
				ctx:spawn(function()
					if scan_crashes(rows, skip) and st.gen == gen then
						refresh_open()
					end
				end)
			end
			local r = table.pack(ui.select(spec))
			cur.sel = nil
			st.in_select = false
			return table.unpack(r, 1, r.n)
		end

		--- the index changed under the picker: read it again and replace the items of the open
		--- one in place. The search text, the searching state and the highlighted session (by id)
		--- stay as they are, and keys typed meanwhile are not lost — the picker is never closed
		--- and opened again. Only while the list itself is open — a dialog on top of it (delete,
		--- rename) or an action in progress keeps its screen, and the next list reads the fresh
		--- index anyway.
		function refresh_open()
			if not (st.in_select and cur.sel) then
				st.stale = true
				return
			end
			local gen, sel = st.gen, cur.sel
			local lists, more, unsupported = read_lists()
			-- the user may have chosen something while the index was being read
			if not st.in_select or st.gen ~= gen then
				st.stale = true
				return
			end
			local spec, maps = build(lists, more, unsupported)
			if not spec then
				return
			end
			cur.lists = lists
			cur.maps = maps -- the indices the picker answers with refer to the new items
			sel:update(spec.tabs and { tabs = spec.tabs } or { items = spec.items })
		end

		local seen = refresh.changes
		local watching = opts.fixed ~= nil
		local synced = watching
		while true do
			st.stale = false
			st.open = nil -- read the peer registry again for each list
			local lists, more, unsupported = read_lists()
			local spec, maps = build(lists, more, unsupported)
			if not spec and not synced then
				-- an index that knows no sessions at all may just not have caught up: with
				-- nothing to show yet, wait for the reconcile before saying "No sessions found"
				synced = true
				refresh.reconcile()
				seen = refresh.changes
				lists, more, unsupported = read_lists()
				spec, maps = build(lists, more, unsupported)
			end
			if not spec then
				ui.notify(opts.fixed and "No matching sessions" or "No sessions found")
				return
			end
			cur.lists = lists
			if not watching then
				watching = true
				refresh.watch(seen, refresh_open)
			end
			do
				local i, tab, key, filter = show(spec, maps)
				if not i then
					return
				end
				st.prefill = false
				st.tab, st.filter = tab or 1, filter or ""
				local a = cur.maps[st.tab] and cur.maps[st.tab][i]
				if not a or a.header then
					return
				end
				-- Only session rows perform a resume action (Codex
				-- codex-rs/tui/src/resume_picker.rs:1139-1165). If a host does not honor `disabled`,
				-- choosing a diagnostic just reopens the picker with its path still visible.
				st.sel_id = a.session and a.session.id or st.sel_id
				if a.more then
					st.limit = st.limit + PAGE
				elseif key == "ctrl+s" then
					st.sort = st.sort == "updated" and "created" or "updated"
				elseif key == "ctrl+n" then
					st.named = not st.named
				elseif key == "ctrl+a" then
					pick_archived(st.tab == 2)
				elseif key == "ctrl+e" and a.session then
					-- open the highlighted session up in place, or close it (Codex ctrl+e)
					st.expanded = st.expanded ~= a.session.id and a.session.id or nil
				elseif key == "ctrl+l" then
					local order = R.LOOK_ORDER
					local at = 1
					for k, n in ipairs(order) do
						if n == view.style then
							at = k
						end
					end
					view.style = order[at % #order + 1]
				elseif key == "ctrl+t" and a.session then
					-- the whole conversation, read-only (Codex ctrl+t; Claude Code's preview)
					return deps.open_transcript(a.session.path, a.session.title or a.session.preview or a.session.id)
				elseif key == "ctrl+g" then
					-- the other screen (agents-ui: two screens, cross-linked)
					if not (ctx.commands and ctx.commands:run("/agents")) then
						ui.notify("/agents needs the agents plugin", "warning")
					end
					return
				elseif key == "ctrl+x" and a.session then
					if archive_session(a.session) and opts.fixed then
						for k, s in ipairs(opts.fixed) do
							if s == a.session then
								table.remove(opts.fixed, k)
								break
							end
						end
					end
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
				elseif a.current then
					ui.notify("Already in this session")
					return
				elseif a.session then
					if refuse_busy("/resume") then
						return
					end
					return after_pick(a.session, opts)
				end
			end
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
		short_id = short_id,
	}
end
