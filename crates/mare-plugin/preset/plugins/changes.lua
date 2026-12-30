-- changes: per-turn file changes and /rewind. Core keeps a snapshot journal
-- (`mare.snapshot`): before any tool writes, removes or renames a file, the original is saved —
-- whichever edit tool did it. This plugin points the journal at the session, starts a journal
-- turn per agent turn, and offers:
--   /diff files changed in each turn (newest first), with diffs
--   /rewind [turn] put files back to how they were before a turn — optionally the
--                    conversation too (a /tree branch: the old one stays), or fold the
--                    conversation from that turn on into a summary
-- Restores never go through symlinks or hard links; a file changed outside mare since is listed
-- and only restored after confirming; a trimmed backup is reported as missing, never guessed;
-- shell commands' changes can't be snapshotted and the turn says so.
-- Events (emit): changes/rewound {turn, restored, conflicts, missing, refused, failed}

return {
	name = "changes",
	provide = { "changes" },
	inject = { "ui", "bus", "task" },
	config_schema = {
		cap_bytes = {
			type = "integer",
			default = 64 * 1024 * 1024,
			desc = "Cap for stored backups; the oldest turns' backups are trimmed first.",
		},
	},
	apply = function(ctx, cfg)
		ctx:on("pipeline/tool-dispatching", function(ev)
			local name = ev and ev.call and ev.call.name
			if (name == "bash" or name == "powershell" or name == "shell") and ev.call.target == nil then
				mare.snapshot.mark_shell()
			end
		end)
		-- Subagents share the parent session's SnapshotJournal; only forward shell usage and
		-- never reconfigure, rotate turns, or clear the parent journal from a child VM.
		if mare.mode == "child" then
			return
		end
		-- the optional services, read on each call
		local svc = require("mare_lib").followers(ctx, { "session", "tools", "agent" })
		local turns_meta = {} -- turn id -> {text, shell = bool, n}
		local order = {} -- turn ids, oldest first
		local current
		local configured_dir
		local configured_session_id
		local ephemeral_dirs = {}
		local current_ephemeral_dir
		local lib = require("mare_lib")

		-- no session file (--no-session): a fresh per-session directory under the state dir,
		-- isolated across session transitions and removed when superseded or when the run ends
		local function new_ephemeral_dir()
			local d = ("%s/snapshots/run-%d-%s"):format(mare.paths.state, mare.pid or 0, mare.crypto.uuid())
			ephemeral_dirs[d] = true
			return d
		end
		local function remove_ephemeral_dir(dir)
			if dir and ephemeral_dirs[dir] then
				local ok, err = true, nil
				if mare.fs.exists(dir) then
					ok, err = pcall(mare.fs.remove, dir, true)
					if not ok then
						mare.log(
							"warn",
							"Failed to remove ephemeral snapshot directory " .. tostring(dir) .. ": " .. tostring(err)
						)
					end
				end
				if ok or not mare.fs.exists(dir) then
					ephemeral_dirs[dir] = nil
				end
			end
		end
		local function journal_dir(force_new_ephemeral)
			local info = svc.session and svc.session:info() or {}
			-- a new session has no file until its first message, but its path is already fixed:
			-- the journal goes next to it from the start (deleted and resumed with it)
			local p = info.path or info.planned
			if p then
				current_ephemeral_dir = nil
				return p .. ".snapshots"
			end
			local sid = info.session_id
			if force_new_ephemeral or not current_ephemeral_dir or sid ~= configured_session_id then
				current_ephemeral_dir = new_ephemeral_dir()
			end
			return current_ephemeral_dir
		end
		local function read_turn_records()
			if not (svc.session and svc.session.list_records) then
				return {}
			end
			local recs, rec_err = lib.all_records(svc.session, "changes/turn")
			if not recs then
				mare.log("warn", "Failed to read changes/turn records from session: " .. tostring(rec_err))
				return nil, rec_err
			end
			return recs
		end
		local function apply_dir_config(ev)
			local info = svc.session and svc.session:info() or {}
			local sid = info.session_id
			local force_new = type(ev) == "table" and (ev.reason == "new" or ev.reason == "fork")
			local dir = journal_dir(force_new)
			if dir ~= configured_dir or sid ~= configured_session_id then
				turns_meta = {}
				order = {}
				configured_dir = dir
				configured_session_id = sid
			end
			mare.snapshot.configure({ dir = dir, cap_bytes = cfg.cap_bytes })
			current = nil
			-- where each turn started in the conversation (for "files and conversation"),
			-- recorded in the session so a resumed session still knows
			local recs = read_turn_records()
			if recs then
				for _, r in ipairs(recs) do
					if type(r) == "table" and r.turn then
						local prev = turns_meta[r.turn]
						if not prev then
							turns_meta[r.turn] = { text = r.text, before = r.before, shell = r.shell == true, n = 0 }
						else
							if r.text ~= nil then
								prev.text = r.text
							end
							if r.before ~= nil and prev.before == nil then
								prev.before = r.before
							end
							if r.shell == true then
								prev.shell = true
							end
						end
					end
				end
			end
			return dir
		end
		local function configure(ev)
			local prev_dir = configured_dir
			local dir = apply_dir_config(ev)
			if prev_dir and prev_dir ~= dir then
				remove_ephemeral_dir(prev_dir)
			end
		end
		apply_dir_config()
		-- the optional session service may come up after this plugin (cordis tree): point the
		-- journal at its file then
		ctx:inject({ "session" }, function()
			configure()
		end)
		ctx:on("session/changed", configure)
		ctx:on("session/loaded", configure)
		ctx:effect(function()
			return function()
				mare.snapshot.configure(nil)
				for dir in pairs(ephemeral_dirs) do
					remove_ephemeral_dir(dir)
				end
			end
		end, "cleanup")

		ctx:on("turn/started", function(ev)
			if ev and (ev.trigger == "continue" or ev.trigger == "notification") and current then
				return -- the same turn goes on
			end
			local id = (ev and ev.turn_id) and tostring(ev.turn_id) or tostring(mare.task.now())
			current = id
			order[#order + 1] = id
			-- the conversation point before this turn's prompt (agent/start comes before the
			-- prompt is written): false = the start of the session
			local before = svc.session and svc.session:leaf() or false
			local from_queue = ev ~= nil and ev.text == nil and ev.trigger == "queued"
			turns_meta[id] = { text = ev and ev.text or nil, n = #order, before = before, from_queue = from_queue }
			if svc.session and svc.session.add_record then
				local text = ev and ev.text
				pcall(svc.session.add_record, svc.session, "changes/turn", {
					turn = id,
					before = before,
					text = type(text) == "string" and text or nil,
				})
			end
			mare.snapshot.begin_turn(id)
		end)

		local queued_texts = {}
		local function record_queue_items(items, action)
			if type(items) ~= "table" then
				return
			end
			local live = {}
			for _, it in ipairs(items) do
				if type(it) == "table" and type(it.input_id) == "string" and it.input_id ~= "" then
					live[it.input_id] = true
					queued_texts[it.input_id] = type(it.text) == "string" and it.text or nil
				end
			end
			if action ~= "consumed" then
				for id in pairs(queued_texts) do
					if not live[id] then
						queued_texts[id] = nil
					end
				end
			end
		end
		if svc.agent and svc.agent.list_queue then
			local ok_q, q = pcall(svc.agent.list_queue, svc.agent)
			if ok_q and type(q) == "table" then
				record_queue_items(q.data, "init")
			end
		end
		ctx:on("queue/changed", function(ev)
			if type(ev) == "table" then
				record_queue_items(ev.items, ev.action)
			end
		end)
		ctx:on("session/changed", function()
			queued_texts = {}
			if svc.agent and svc.agent.list_queue then
				local ok_q, q = pcall(svc.agent.list_queue, svc.agent)
				if ok_q and type(q) == "table" then
					record_queue_items(q.data, "init")
				end
			end
		end)

		ctx:on("item/completed", function(ev)
			local item = type(ev) == "table" and ev.item or nil
			local msg = item and item.type == "user_message" and item.message or nil
			if not msg or msg.role ~= "user" or msg.notification then
				return
			end
			local id = (ev.turn_id and tostring(ev.turn_id)) or (msg.turn_id and tostring(msg.turn_id)) or current
			local meta = id and turns_meta[id] or nil
			if not meta or not meta.from_queue then
				return
			end
			local input_id = type(msg.input_id) == "string" and msg.input_id ~= "" and msg.input_id or nil
			local text = input_id and queued_texts[input_id] or nil
			if input_id then
				queued_texts[input_id] = nil
			end
			if not text or text == "" then
				return
			end
			meta.text = meta.text and (meta.text .. "\n" .. text) or text
			if svc.session and svc.session.add_record then
				pcall(svc.session.add_record, svc.session, "changes/turn", {
					turn = id,
					before = meta.before,
					text = meta.text,
				})
			end
		end)

		local rel = require("mare_lib").rel

		local changes = {}
		local function project_turns(raw_turns, include_shell_only)
			local out = {}
			for _, t in ipairs(raw_turns or {}) do
				local m = turns_meta[t.turn] or {}
				local shell = m.shell or t.shell or false
				if #t.files > 0 or (include_shell_only and shell) then
					out[#out + 1] = {
						turn = t.turn,
						label = m.text and mare.text.trunc_width((m.text:gsub("%s+", " ")), 60) or ("turn " .. t.turn),
						shell = shell,
						files = t.files,
					}
				end
			end
			return out
		end

		--- turns() -> journal turns, oldest first: { {turn, label, shell, files = {{path, before, after, missing}}} }
		function changes.turns(_, _)
			return project_turns(mare.snapshot.turns() or {})
		end

		--- what a turn's last write left behind, when that content can still be produced: its
		--- backup, or the file itself when it still has that exact content
		local function after_content(f)
			if f.after == nil then
				return nil
			end
			local body = mare.snapshot.content(f.after)
			if body ~= nil then
				return body
			end
			local now = mare.fs.read(f.path)
			if now ~= nil and mare.crypto.sha256(now) == f.after then
				return now
			end
			return nil
		end

		--- diffs() -> turns() with each file's own change in that turn (oldest first): `old` = its
		--- backup at the turn's start, `new` = what that turn's last write left behind (its
		--- recorded result); `adds` / `dels` counted; nothing loaded for `missing` files, and an
		--- `unavailable` result (its backup was trimmed) is marked rather than substituted
		local function populate_diffs(list)
			for i, t in ipairs(list) do
				for _, f in ipairs(t.files) do
					if not f.missing then
						-- the turn's own baseline must still be readable; a trimmed backup is
						-- reported, never shown as an empty file (a whole-file addition)
						if type(f.before) == "string" then
							local before = mare.snapshot.content(f.before)
							if before == nil then
								f.unavailable = true
							else
								f.old = before
							end
						else
							f.old = ""
						end
						if not f.unavailable then
							-- what this turn's writes left behind: a subagent writes under the
							-- turn that started it even after a later turn touched the file, so
							-- the next turn's baseline is not necessarily this turn's result
							if f.deleted then
								f.new = ""
							elseif f.after ~= nil then
								local own = after_content(f)
								if own == nil then
									-- recorded but trimmed or unreadable: say so instead of
									-- showing another turn's content
									f.unavailable = true
								else
									f.new = own
								end
							else
								-- no completed write was recorded: the next turn's baseline,
								-- else the file as it is now
								local nxt
								for j = i + 1, #list do
									for _, g in ipairs(list[j].files) do
										if g.path == f.path then
											nxt = g
											break
										end
									end
									if nxt then
										break
									end
								end
								if nxt then
									if type(nxt.before) == "string" then
										local before = mare.snapshot.content(nxt.before)
										if before == nil then
											f.unavailable = true
										else
											f.new = before
										end
									else
										f.new = ""
									end
								else
									f.new = mare.fs.read(f.path) or ""
								end
							end
						end
						if not f.unavailable then
							f.adds, f.dels = mare.text.diff_stats(f.old, f.new)
						end
					end
				end
			end
			return list
		end

		function changes.diffs(_, _)
			return populate_diffs(changes.turns(changes, ctx))
		end

		--- rewind(turn, {force}) -> result table (restored, conflicts, missing, refused, failed)
		---@param opts? mare.SnapshotRestoreOpts
		function changes.rewind(_, _, turn, opts)
			opts = opts or {}
			local r = mare.snapshot.restore(turn, opts)
			-- When !force finds conflicts, snapshot.restore writes nothing (preflight only).
			if not opts.force and #(r.conflicts or {}) > 0 then
				return r
			end
			-- restored files changed under the agent: its read records are stale now (otherwise
			-- read-before-edit would judge against content that no longer exists)
			if svc.tools and svc.tools.observe then
				for _, p in ipairs(r.restored or {}) do
					pcall(svc.tools.observe, svc.tools, p)
				end
			end
			ctx.bus:emit("changes/rewound", {
				turn = turn,
				restored = r.restored,
				conflicts = r.conflicts,
				missing = r.missing,
				refused = r.refused,
				interleaved = r.interleaved,
				failed = r.failed,
			})
			return r
		end
		require("mare_lib").service(ctx, "changes", changes)

		--- one file's change within its turn (from diffs())
		local function file_node(f)
			local title = ui.Line({ ui.Span(rel(f.path)):hl("MareHeading") })
			local head = ui.Line({
				ui.Span(rel(f.path)):hl("MareHeading"),
				ui.Span(("  +%d"):format(f.adds or 0)):hl("MareDiffAddText"),
				ui.Span((" −%d"):format(f.dels or 0)):hl("MareDiffDeleteText"),
			})
			if f.missing then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (no backup: too large, a link, or trimmed)"):hl("MareDim") }),
				})
			end
			if f.unavailable then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (result unavailable: its backup was trimmed)"):hl("MareDim") }),
				})
			end
			return ui.Lines({
				title,
				ui.Diff({ old = f.old or "", new = f.new or "", path = rel(f.path) }),
				ui.Line({}),
			})
		end

		local function show_diff()
			local list = populate_diffs(project_turns(mare.snapshot.turns() or {}, true))
			if #list == 0 then
				ui.notify("No file changes by tools in this session yet")
				return
			end
			local nodes = {}
			for i = #list, 1, -1 do
				local t = list[i]
				nodes[#nodes + 1] = ui.Line({
					ui.Span(("Turn: %s"):format(t.label)):hl("MareAccent"),
					ui.Span(("  %d file%s"):format(#t.files, #t.files == 1 and "" or "s")):hl("MareDim"),
					t.shell and ui.Span("  · ran shell commands: other changes may not be recorded"):hl("MareWarning")
						or ui.Span(""),
				})
				if #t.files == 0 and t.shell then
					nodes[#nodes + 1] = ui.Line({
						ui.Span("  (shell commands only — file changes by shell tools are not snapshotted)")
							:hl("MareDim"),
					})
					nodes[#nodes + 1] = ui.Line({})
				else
					for _, f in ipairs(t.files) do
						nodes[#nodes + 1] = file_node(f)
					end
				end
			end
			mare.ui.overlay("Changes by turn", ui.Lines(nodes))
		end

		local function report(r, label)
			local parts = { ("Rewound files to before “%s”: %d restored"):format(label, #(r.restored or {})) }
			if #(r.missing or {}) > 0 then
				parts[#parts + 1] = ("%d without a backup (not restored): %s"):format(
					#r.missing,
					table.concat(r.missing, ", ")
				)
			end
			if #(r.refused or {}) > 0 then
				parts[#parts + 1] = ("%d refused (now a link): %s"):format(#r.refused, table.concat(r.refused, ", "))
			end
			if #(r.interleaved or {}) > 0 then
				parts[#parts + 1] = ("%d changed by another turn in between (not restored): %s"):format(
					#r.interleaved,
					table.concat(r.interleaved, ", ")
				)
			end
			if #(r.failed or {}) > 0 then
				local f = {}
				for _, x in ipairs(r.failed) do
					f[#f + 1] = x.path .. " (" .. x.error .. ")"
				end
				parts[#parts + 1] = "failed: " .. table.concat(f, ", ")
			end
			local bad = #(r.missing or {}) + #(r.refused or {}) + #(r.interleaved or {}) + #(r.failed or {}) > 0
			ui.notify(table.concat(parts, "; "), bad and "warning" or "info")
		end

		local function current_leaf()
			if svc.session and svc.session.leaf then
				return svc.session:leaf()
			end
			local info = svc.session and svc.session:info() or {}
			return info.leaf_entry_id
		end

		local function journal_sig(raw_turns)
			local turns = raw_turns or mare.snapshot.turns() or {}
			local parts = { journal_dir(), tostring(#turns) }
			for _, t in ipairs(turns) do
				local fp = { tostring(t.turn), tostring(t.shell == true), tostring(#(t.files or {})) }
				for _, f in ipairs(t.files or {}) do
					fp[#fp + 1] = tostring(f.path)
						.. "="
						.. tostring(f.before)
						.. ":"
						.. tostring(f.after)
						.. ":"
						.. tostring(f.missing)
				end
				parts[#parts + 1] = table.concat(fp, ",")
			end
			return table.concat(parts, "|")
		end

		--- the session position and snapshot state now: /rewind refuses when anything moved while
		--- a picker or confirmation dialog was open
		local function session_stamp(raw_turns)
			local info = svc.session and svc.session:info() or {}
			return table.concat({
				tostring(info.session_id),
				tostring(info.session_epoch),
				tostring(current_leaf()),
				tostring(info.leaf_entry_id),
				tostring(info.count),
				journal_sig(raw_turns),
			}, "\0")
		end

		local function fresh_turn_meta(turn_id)
			local mem = turns_meta[turn_id]
			local recs = read_turn_records()
			if recs then
				local merged
				for _, r in ipairs(recs) do
					if type(r) == "table" and r.turn == turn_id then
						if not merged then
							merged = {
								text = r.text,
								before = r.before,
								shell = (mem and mem.shell) or r.shell == true,
								n = mem and mem.n or 0,
							}
						else
							if r.text ~= nil then
								merged.text = r.text
							end
							if r.before ~= nil and merged.before == nil then
								merged.before = r.before
							end
							if r.shell == true then
								merged.shell = true
							end
						end
					end
				end
				if merged then
					if mem and type(mem.text) == "string" and #mem.text > #(merged.text or "") then
						merged.text = mem.text
					end
					return merged
				end
			end
			return mem or {}
		end

		local function turn_still_present(turn_id)
			for _, t in ipairs(project_turns(mare.snapshot.turns() or {}, true)) do
				if t.turn == turn_id then
					return true
				end
			end
			return false
		end

		local function suffix_shell_map(raw_turns)
			local out = {}
			local seen_shell = false
			for i = #(raw_turns or {}), 1, -1 do
				local t = raw_turns[i]
				local m = turns_meta[t.turn] or {}
				if t.shell or m.shell then
					seen_shell = true
				end
				out[t.turn] = seen_shell
			end
			return out
		end

		local function rewind_ui(arg)
			local raw_turns = mare.snapshot.turns() or {}
			local stamp = session_stamp(raw_turns)
			local leaf_at_open = current_leaf()
			local suffix_shell_by_turn = suffix_shell_map(raw_turns)
			local list = project_turns(raw_turns, true)
			if #list == 0 then
				local has_shell = false
				for _, t in ipairs(raw_turns) do
					local m = turns_meta[t.turn] or {}
					if t.shell or m.shell then
						has_shell = true
						break
					end
				end
				if has_shell then
					ui.notify(
						"Nothing to rewind: only shell commands ran (shell side effects are not snapshotted; use /undo for conversation)",
						"warning"
					)
				else
					ui.notify("Nothing to rewind: no file changes by tools in this session")
				end
				return
			end
			local pick
			if arg and arg ~= "" then
				for _, t in ipairs(list) do
					if t.turn == arg then
						pick = t
					end
				end
				if not pick then
					ui.notify("No such turn: " .. arg, "warning")
					return
				end
			else
				---@type mare.SelectItem[]
				local items = {}
				local turns = {}
				for i = #list, 1, -1 do
					local t = list[i]
					items[#items + 1] = {
						label = t.label,
						detail = #t.files > 0 and ("%d file%s%s"):format(
							#t.files,
							#t.files == 1 and "" or "s",
							t.shell and " · shell commands ran (may have unrecorded changes)" or ""
						) or "shell commands only (shell side effects are not rolled back)",
					}
					turns[#turns + 1] = t
				end
				local i = ui.select({
					title = "Rewind to before which turn? (next: files only, files and conversation, or a summary)",
					items = items,
				})
				if not i then
					return
				end
				pick = turns[i]
			end
			local suffix_shell = pick.shell or suffix_shell_by_turn[pick.turn] == true
			-- what to rewind: files only, files and the conversation,
			-- or the conversation from here folded into a summary (files stay)
			local meta = fresh_turn_meta(pick.turn)
			local can_talk = svc.session and svc.session.rewind and meta.before ~= nil
			local mode = "files"
			if can_talk then
				local c = ui.select({
					title = ("Rewind to before “%s”"):format(pick.label),
					items = {
						{ label = "Restore files", detail = "the conversation stays" },
						{
							label = "Restore files and the conversation",
							detail = "back to before this turn; its prompt goes to the input",
						},
						{
							label = "Summarize from here",
							detail = "replace this turn and later ones with a summary; files stay",
						},
					},
				})
				if not c then
					return
				end
				mode = ({ "files", "both", "summary" })[c]
			end
			local function ensure_fresh()
				if session_stamp() ~= stamp or current_leaf() ~= leaf_at_open or not turn_still_present(pick.turn) then
					ui.notify("The session changed while /rewind was open — open it again", "warning")
					return false
				end
				if svc.agent and svc.agent:activity().busy then
					ui.notify("A turn is running — interrupt it first (Esc), then /rewind", "warning")
					return false
				end
				return true
			end
			if not ensure_fresh() then
				return
			end
			meta = fresh_turn_meta(pick.turn)
			if mode ~= "files" and meta.before == nil then
				ui.notify("The session changed while /rewind was open — open it again", "warning")
				return
			end
			local function resolve_before_item(target_meta)
				if not (svc.session and svc.session.entries) then
					return nil, "session service unavailable"
				end
				local target_before = target_meta and target_meta.before
				if target_before == nil then
					return nil, "turn metadata no longer in session"
				end
				local entries = svc.session:entries() or {}
				local by_id = {}
				for _, e in ipairs(entries) do
					if type(e) == "table" and type(e.entry_id) == "string" then
						by_id[e.entry_id] = e
					end
				end
				local leaf = svc.session:leaf()
				local chain, cur, seen = {}, leaf, {}
				while type(cur) == "string" and cur ~= "" and not seen[cur] do
					if cur == target_before then
						break
					end
					seen[cur] = true
					local entry = by_id[cur]
					if not entry then
						break
					end
					chain[#chain + 1] = entry
					cur = entry.parent_entry_id
				end
				if target_before ~= false and cur ~= target_before then
					return nil, "turn boundary is no longer on the active branch"
				end
				for i = #chain, 1, -1 do
					local entry = chain[i]
					if
						entry.type == "message"
						and type(entry.message) == "table"
						and entry.message.role ~= "tool_result"
						and type(entry.entry_id) == "string"
					then
						return entry.entry_id, nil
					end
				end
				if target_before == false then
					return nil, nil
				end
				return nil, "no rewindable conversation item found for this turn"
			end
			if mode == "summary" then
				local target_item_id, resolve_err = resolve_before_item(meta)
				if resolve_err then
					ui.notify("Not rewound: " .. tostring(resolve_err), "warning")
					return
				end
				local ok, err = pcall(svc.session.rewind, svc.session, {
					session_id = svc.session:info().session_id,
					before_item_id = target_item_id,
					summarize = true,
				})
				local detail = type(err) == "table" and err.data or nil
				if not ok and not (detail and detail.rewound) then
					ui.notify("Not rewound: " .. tostring(type(err) == "table" and err.message or err), "warning")
				end
				return
			end
			local target_item_id
			if mode == "both" then
				if svc.session:info().readonly then
					ui.notify("Not rewound: session is read-only", "warning")
					return
				end
				local resolve_err
				target_item_id, resolve_err = resolve_before_item(meta)
				if resolve_err then
					ui.notify("Not rewound: " .. tostring(resolve_err), "warning")
					return
				end
			end
			if suffix_shell then
				local shell_warn = pick.shell
						and "This turn ran shell commands: unrecorded shell modifications may remain on disk — restore tracked files anyway?"
					or "A later turn in the rewind range ran shell commands: unrecorded shell modifications may remain on disk — restore tracked files anyway?"
				local ok = ui.confirm(shell_warn)
				if not ok then
					ui.notify("Rewind cancelled: no files were changed", "info")
					return
				end
				if not ensure_fresh() then
					return
				end
				if mode == "both" then
					meta = fresh_turn_meta(pick.turn)
					if meta.before == nil then
						ui.notify("The session changed while /rewind was open — open it again", "warning")
						return
					end
					local resolve_err
					target_item_id, resolve_err = resolve_before_item(meta)
					if resolve_err then
						ui.notify("Not rewound: " .. tostring(resolve_err), "warning")
						return
					end
				end
			end
			local r = changes.rewind(changes, ctx, pick.turn, {})
			if #(r.conflicts or {}) > 0 then
				local ok = ui.confirm(
					("%d file%s changed outside mare since: %s — restore anyway?"):format(
						#r.conflicts,
						#r.conflicts == 1 and "" or "s",
						table.concat(r.conflicts, ", ")
					)
				)
				if not ok then
					ui.notify("Rewind cancelled: no files were changed", "info")
					return
				end
				if not ensure_fresh() then
					return
				end
				if mode == "both" then
					meta = fresh_turn_meta(pick.turn)
					if meta.before == nil then
						ui.notify("The session changed while /rewind was open — open it again", "warning")
						return
					end
					local resolve_err
					target_item_id, resolve_err = resolve_before_item(meta)
					if resolve_err then
						ui.notify("Not rewound: " .. tostring(resolve_err), "warning")
						return
					end
				end
				local confirmed_conflicts = {}
				for _, path in ipairs(r.conflicts or {}) do
					confirmed_conflicts[path] = true
				end
				local recheck = changes.rewind(changes, ctx, pick.turn, {})
				local extra_conflicts = {}
				for _, path in ipairs(recheck.conflicts or {}) do
					if not confirmed_conflicts[path] then
						extra_conflicts[#extra_conflicts + 1] = path
					end
				end
				if #extra_conflicts > 0 then
					ui.notify(
						("Not rewound: additional files changed outside mare while confirming (%s) — open /rewind again"):format(
							table.concat(extra_conflicts, ", ")
						),
						"warning"
					)
					return
				end
				r = changes.rewind(changes, ctx, pick.turn, { force = true })
			end
			if pick.shell then
				ui.notify("This turn ran shell commands: changes they made may not have been recorded", "warning")
			end
			if mode == "both" then
				meta = fresh_turn_meta(pick.turn)
				if meta.before == nil then
					report(r, pick.label)
					ui.notify("Files restored, conversation not rewound: turn metadata no longer in session", "warning")
					return
				end
				local ok, err = pcall(svc.session.rewind, svc.session, {
					session_id = svc.session:info().session_id,
					before_item_id = target_item_id,
					text = meta.text,
				})
				report(r, pick.label)
				if not ok then
					ui.notify(
						"Files restored, conversation not rewound: "
							.. tostring(type(err) == "table" and err.message or err),
						"warning"
					)
				end
			else
				report(r, pick.label)
			end
		end

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("diff", {
				acp_args = false,
				description = "File changes by turn",
				auto_execute = true,
				run = function()
					ctx:spawn(show_diff)
				end,
			})
			ctx.commands:register("rewind", {
				acp_args = false,
				description = "Restore files to before a turn (/rewind [turn])",
				args = "[turn]",
				auto_execute = true,
				run = function(args)
					return rewind_ui(args)
				end,
			})
		end)
	end,
}
