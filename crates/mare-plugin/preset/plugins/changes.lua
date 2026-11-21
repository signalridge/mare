-- changes: per-turn file changes and /rewind (SPEC §5.4.1). Core keeps a snapshot journal
-- (`mare.snapshot`): before any tool writes, removes or renames a file, the original is saved —
-- whichever edit tool did it. This plugin points the journal at the session, starts a journal
-- turn per agent turn, and offers:
--   /diff            files changed in each turn (newest first), with diffs
--   /rewind [turn]   put files back to how they were before a turn — optionally the
--                    conversation too (a /tree branch: the old one stays), or fold the
--                    conversation from that turn on into a summary (Claude Code's rewind menu)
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
		-- the optional services, read on each call (ck2-interface §14.4)
		local svc = require("mare_lib").followers(ctx, { "session", "tools", "agent" })
		local turns_meta = {} -- turn id -> {text, shell = bool, n}
		local order = {} -- turn ids, oldest first
		local current

		-- no session file (--no-session): a per-run directory under the state dir, removed when
		-- the run ends
		local run_dir = ("%s/snapshots/run-%d-%s"):format(mare.paths.state, mare.pid or 0, mare.crypto.uuid())
		local function journal_dir()
			local info = svc.session and svc.session:info() or {}
			-- a new session has no file until its first message, but its path is already fixed:
			-- the journal goes next to it from the start (deleted and resumed with it)
			local p = info.path or info.planned
			if p then
				return p .. ".snapshots"
			end
			return run_dir
		end
		local function configure()
			mare.snapshot.configure({ dir = journal_dir(), cap_bytes = cfg.cap_bytes })
			current = nil
			-- where each turn started in the conversation (for "files and conversation"),
			-- recorded in the session so a resumed session still knows
			if svc.session and svc.session.records then
				for _, r in ipairs(svc.session:records("changes/turn") or {}) do
					if type(r) == "table" and r.turn and not turns_meta[r.turn] then
						turns_meta[r.turn] = { text = r.text, before = r.before, shell = r.shell or false, n = 0 }
					end
				end
			end
		end
		configure()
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
				if mare.fs.exists(run_dir) then
					pcall(mare.fs.remove, run_dir, true)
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
			turns_meta[id] = { text = ev and ev.text or nil, shell = false, n = #order, before = before }
			if svc.session and svc.session.record then
				local text = ev and ev.text
				pcall(svc.session.record, svc.session, "changes/turn", {
					turn = id,
					before = before,
					text = type(text) == "string" and mare.text.cut(text, 2000) or nil,
				})
			end
			mare.snapshot.begin_turn(id)
		end)
		ctx:on("pipeline/tool-dispatching", function(ev)
			local name = ev and ev.call and ev.call.name
			if current and (name == "bash" or name == "powershell" or name == "shell") then
				turns_meta[current].shell = true
			end
		end)

		local rel = require("mare_lib").rel

		local changes = {}
		--- turns() -> journal turns, oldest first: { {turn, label, shell, files = {{path, before, after, missing}}} }
		function changes.turns(_, _)
			local out = {}
			for _, t in ipairs(mare.snapshot.turns() or {}) do
				local m = turns_meta[t.turn] or {}
				if #t.files > 0 then
					out[#out + 1] = {
						turn = t.turn,
						label = m.text and mare.text.trunc_width((m.text:gsub("%s+", " ")), 60) or ("turn " .. t.turn),
						shell = m.shell or false,
						files = t.files,
					}
				end
			end
			return out
		end

		--- diffs() -> turns() with each file's own change in that turn (oldest first): `old` = its
		--- backup at the turn's start, `new` = its backup at the next turn that touched it, else the
		--- file now; `adds` / `dels` counted; nothing loaded for `missing` files
		function changes.diffs(_, _)
			local list = changes.turns(changes, ctx)
			for i, t in ipairs(list) do
				for _, f in ipairs(t.files) do
					if not f.missing then
						f.old = f.before and mare.snapshot.content(f.before) or ""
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
							f.new = nxt.before and mare.snapshot.content(nxt.before) or ""
						else
							f.new = mare.fs.read(f.path) or ""
						end
						f.adds, f.dels = mare.text.diff_stats(f.old, f.new)
					end
				end
			end
			return list
		end

		--- rewind(turn, {force}) -> result table (restored, conflicts, missing, refused, failed)
		function changes.rewind(_, _, turn, opts)
			local r = mare.snapshot.restore(turn, opts or {})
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
				failed = r.failed,
			})
			return r
		end
		require("mare_lib").service(ctx, "changes", changes)

		--- one file's change within its turn (from diffs())
		local function file_node(f)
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
			return ui.Lines({ head, ui.Diff({ old = f.old or "", new = f.new or "", path = rel(f.path) }), ui.Line({}) })
		end

		local function show_diff()
			local list = changes.diffs(changes, ctx)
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
				for _, f in ipairs(t.files) do
					nodes[#nodes + 1] = file_node(f)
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
			if #(r.failed or {}) > 0 then
				local f = {}
				for _, x in ipairs(r.failed) do
					f[#f + 1] = x.path .. " (" .. x.error .. ")"
				end
				parts[#parts + 1] = "failed: " .. table.concat(f, ", ")
			end
			local bad = #(r.missing or {}) + #(r.refused or {}) + #(r.failed or {}) > 0
			ui.notify(table.concat(parts, "; "), bad and "warning" or "info")
		end

		--- the session position now: /rewind refuses when it moved while the picker was open
		local function session_stamp()
			local info = svc.session and svc.session:info() or {}
			return tostring(info.id) .. ":" .. tostring(info.leaf) .. ":" .. tostring(info.count)
		end

		local function rewind_ui(arg)
			local stamp = session_stamp()
			local list = changes.turns(changes, ctx)
			if #list == 0 then
				ui.notify("Nothing to rewind: no file changes by tools in this session")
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
				local items = {}
				for i = #list, 1, -1 do
					local t = list[i]
					items[#items + 1] = {
						label = t.label,
						detail = ("%d file%s%s"):format(
							#t.files,
							#t.files == 1 and "" or "s",
							t.shell and " · shell commands ran (may have unrecorded changes)" or ""
						),
						turn = t,
					}
				end
				local i = ui.select({
					title = "Rewind to before which turn? (next: files only, files and conversation, or a summary)",
					items = items,
				})
				if not i then
					return
				end
				pick = items[i].turn
			end
			-- what to rewind (Claude Code's rewind menu): files only, files and the conversation,
			-- or the conversation from here folded into a summary (files stay)
			local meta = turns_meta[pick.turn] or {}
			local can_talk = svc.session and svc.session.rewind_conversation and meta.before ~= nil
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
			if session_stamp() ~= stamp then
				ui.notify("The session changed while /rewind was open — open it again", "warning")
				return
			end
			if mode ~= "files" and svc.agent and svc.agent:activity().busy then
				ui.notify("A turn is running — interrupt it first (Esc), then /rewind", "warning")
				return
			end
			if mode == "summary" then
				local ok, err, detail = svc.session:rewind_conversation(meta.before, { summarize = true })
				if not ok and not (detail and detail.rewound) then
					ui.notify("Not rewound: " .. tostring(err), "warning")
				end
				return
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
				if ok then
					local r2 = changes.rewind(changes, ctx, pick.turn, { force = true })
					r.restored = r2.restored
					r.missing, r.refused, r.failed = r2.missing, r2.refused, r2.failed
				end
			end
			if pick.shell then
				ui.notify("This turn ran shell commands: changes they made may not have been recorded", "warning")
			end
			report(r, pick.label)
			if mode == "both" then
				local ok, err = svc.session:rewind_conversation(meta.before, { text = meta.text })
				if not ok then
					ui.notify("Files restored, conversation not rewound: " .. tostring(err), "warning")
				end
			end
		end

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("diff", {
				description = "File changes by turn",
				auto_execute = true,
				run = function()
					ctx:spawn(show_diff)
				end,
			})
			ctx.commands:register("rewind", {
				description = "Restore files to before a turn (/rewind [turn])",
				args = "[turn]",
				auto_execute = true,
				run = function(args)
					ctx:spawn(function()
						rewind_ui(args)
					end)
				end,
			})
		end)
	end,
}
