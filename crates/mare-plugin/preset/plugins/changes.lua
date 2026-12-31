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
		local svc = require("mare_lib").followers(ctx, { "session", "tools", "agent", "environments" })
		local _rchange
		local function rchange()
			if not _rchange then
				_rchange = require("changes.remote")
			end
			return _rchange
		end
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
			local now = rchange().read_local_only(f)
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
										if rchange().file_key(g) == rchange().file_key(f) then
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
									local cur_body = rchange().read_local_only(f)
									if cur_body == nil and f.env then
										f.unavailable = true
									else
										f.new = cur_body or ""
									end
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
			local raw_turns = mare.snapshot.turns() or {}
			local targets = rchange().restore_targets(svc.environments)
			local r = mare.snapshot.restore(turn, { force = opts.force, targets = targets })
			-- When !force finds conflicts, snapshot.restore writes nothing (preflight only).
			if not opts.force and #(r.conflicts or {}) > 0 then
				return r
			end
			-- restored files changed under the agent: its read records are stale now (otherwise
			-- read-before-edit would judge against content that no longer exists)
			rchange().invalidate_observations(svc.tools, r, raw_turns, targets)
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

		local changes_ui
		local function get_ui()
			if not changes_ui then
				changes_ui = require("changes.ui")({
					ctx = ctx,
					svc = svc,
					rel = rel,
					project_turns = project_turns,
					populate_diffs = populate_diffs,
					changes = changes,
					read_turn_records = read_turn_records,
					turns_meta = function()
						return turns_meta
					end,
					journal_dir = journal_dir,
					rchange = rchange,
				})
			end
			return changes_ui
		end

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("diff", {
				acp_args = false,
				description = "File changes by turn",
				auto_execute = true,
				run = function()
					ctx:spawn(function()
						get_ui().show_diff()
					end)
				end,
			})
			ctx.commands:register("rewind", {
				acp_args = false,
				description = "Restore files to before a turn (/rewind [turn])",
				args = "[turn]",
				auto_execute = true,
				run = function(args)
					return get_ui().rewind_ui(args)
				end,
			})
		end)
	end,
}
