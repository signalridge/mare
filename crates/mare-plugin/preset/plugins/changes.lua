-- changes: per-turn file changes and /rewind (SPEC §5.4.1). Core keeps a snapshot journal
-- (`mare.snapshot`): before any tool writes, removes or renames a file, the original is saved —
-- whichever edit tool did it. This plugin points the journal at the session, starts a journal
-- turn per agent turn, and offers:
--   /diff            files changed in each turn (newest first), with diffs
--   /rewind [turn]   put files back to how they were before a turn (conversation rewind is
--                    /tree: fork from that turn, the old branch stays)
-- Restores never go through symlinks or hard links; a file changed outside mare since is listed
-- and only restored after confirming; a trimmed backup is reported as missing, never guessed;
-- shell commands' changes can't be snapshotted and the turn says so.
-- Events (emit): changes/rewound {turn, restored, conflicts, missing, refused, failed}

return {
	name = "changes",
	provide = { "changes" },
	inject = { "ui" },
	optional = { "session", "commands", "tools", "agent" },
	config = {
		-- cap for stored backups; the oldest turns' backups are trimmed first
		cap_bytes = 64 * 1024 * 1024,
	},
	apply = function(ctx, cfg)
		local turns_meta = {} -- turn id -> {text, shell = bool, n}
		local order = {} -- turn ids, oldest first
		local current

		local function journal_dir()
			local info = ctx.session and ctx.session:info() or {}
			if info.path then
				return info.path .. ".snapshots"
			end
			-- no session file (--no-session): a per-run directory under the state dir
			return ("%s/snapshots/run-%d"):format(mare.paths.state, mare.pid or 0)
		end
		local function configure()
			mare.snapshot.configure({ dir = journal_dir(), cap_bytes = cfg.cap_bytes })
			current = nil
		end
		configure()
		ctx:on("session/changed", configure)
		ctx:on("session/loaded", configure)
		ctx:on_dispose(function()
			mare.snapshot.configure(nil)
		end)

		ctx:on("agent/start", function(ev)
			if ev and (ev.continue or ev.notification) and current then
				return -- the same turn goes on
			end
			local id = (ev and ev.turn_id) and tostring(ev.turn_id)
				or tostring(mare.time.now_ms and mare.time.now_ms() or #order + 1)
			current = id
			order[#order + 1] = id
			turns_meta[id] = { text = ev and ev.text or nil, shell = false, n = #order }
			mare.snapshot.begin_turn(id)
		end)
		ctx:on("agent/tool-start", function(ev)
			local name = ev and ev.call and ev.call.name
			if current and (name == "bash" or name == "powershell" or name == "shell") then
				turns_meta[current].shell = true
			end
		end)

		local function rel(p)
			local cwd = mare.cwd .. "/"
			return string.sub(p, 1, #cwd) == cwd and string.sub(p, #cwd + 1) or p
		end

		local changes = {}
		--- turns() -> journal turns, oldest first: { {turn, label, shell, files = {{path, before, after, missing}}} }
		function changes.turns(_, _)
			local out = {}
			for _, t in ipairs(mare.snapshot.turns() or {}) do
				local m = turns_meta[t.turn] or {}
				if #t.files > 0 then
					out[#out + 1] = {
						turn = t.turn,
						label = m.text and (m.text:gsub("%s+", " "):sub(1, 60)) or ("turn " .. t.turn),
						shell = m.shell or false,
						files = t.files,
					}
				end
			end
			return out
		end

		--- rewind(turn, {force}) -> result table (restored, conflicts, missing, refused, failed)
		function changes.rewind(_, _, turn, opts)
			local r = mare.snapshot.restore(turn, opts or {})
			-- restored files changed under the agent: its read records are stale now (otherwise
			-- read-before-edit would judge against content that no longer exists)
			if ctx.tools and ctx.tools.observe then
				for _, p in ipairs(r.restored or {}) do
					pcall(ctx.tools.observe, ctx.tools, p)
				end
			end
			ctx:emit("changes/rewound", {
				turn = turn,
				restored = r.restored,
				conflicts = r.conflicts,
				missing = r.missing,
				refused = r.refused,
				failed = r.failed,
			})
			return r
		end
		ctx:provide("changes", changes)

		local function file_node(f)
			local old = f.before and mare.snapshot.content(f.before) or ""
			local now = mare.fs.read(f.path) or ""
			local head = ui.Line({ ui.Span(rel(f.path)):hl("MareHeading") })
			if f.missing then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (no backup: too large, a link, or trimmed)"):hl("MareDim") }),
				})
			end
			return ui.Lines({ head, ui.Diff({ old = old or "", new = now, path = rel(f.path) }), ui.Line({}) })
		end

		local function show_diff()
			local list = changes.turns(changes, ctx)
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

		local function rewind_ui(arg)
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
					title = "Rewind files to before which turn? (the conversation stays — /tree forks it)",
					items = items,
				})
				if not i then
					return
				end
				pick = items[i].turn
			end
			local r = changes.rewind(changes, ctx, pick.turn, {})
			if #(r.conflicts or {}) > 0 then
				local ok = ui.confirm({
					title = ("%d file%s changed outside mare since: %s — restore anyway?"):format(
						#r.conflicts,
						#r.conflicts == 1 and "" or "s",
						table.concat(r.conflicts, ", ")
					),
				})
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
		end

		if ctx.commands then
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
		end
	end,
}
