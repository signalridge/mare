-- session.commands: the session slash commands (/new /resume /retry /name /undo /tree
-- /fork /clone /label /archive /delete /continue /btw /session);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, S, session = D.ctx, D.cfg, D.S, D.session
	local add = D.store.add
	local path_to, abandoned_messages, ensure_full, index_update =
		D.history.path_to, D.history.abandoned_messages, D.history.ensure_full, D.history.index_update
	local load_file = D.lifecycle.load_file
	local own_prompt, refuse_busy, search_sessions, resolve_resume, pick_session, delete_files =
		D.pickers.own_prompt,
		D.pickers.refuse_busy,
		D.pickers.search_sessions,
		D.pickers.resolve_resume,
		D.pickers.pick_session,
		D.pickers.delete_files
	local summarize_branch, user_text, when, rewind_to, undoable =
		D.rewind.summarize_branch, D.rewind.user_text, D.rewind.when, D.rewind.rewind_to, D.rewind.undoable

	local reg = function(n, d)
		ctx.commands:register(n, d)
	end
	local alias = function(n, target)
		if ctx.commands.alias then
			ctx.commands:alias(n, target)
		end
	end
	local ended, new_pending = 0, false
	ctx:on("agent/end", function()
		ended = ended + 1
	end)
	reg("new", {
		description = "Start a new session",
		run = function()
			if new_pending then
				ui.notify("A new session is already waiting for the current turn to stop", "warning")
				return
			end
			local was_busy = ctx.agent:busy()
			local turn_active = D.store.turn_active()
			local side_pending = D.store.requests_pending(S.id)
			if turn_active or side_pending then
				local old_id, old_end = S.id, ended
				new_pending = true
				local aborted, abort_err = true, nil
				if was_busy then
					aborted, abort_err = pcall(ctx.agent.abort, ctx.agent)
				end
				if not aborted then
					new_pending = false
					ui.notify("Could not cancel the previous turn: " .. tostring(abort_err), "warning")
					return
				end
				ctx:spawn(function()
					local ok, err = pcall(function()
						local drained, why = D.store.drain_side(function()
							return (was_busy and ended == old_end) or D.store.turn_active()
						end, old_id)
						if not drained then
							return why
						end
						session.new(session, ctx)
						ui.clear()
					end)
					new_pending = false
					if not ok then
						ui.notify("Could not start a new session: " .. tostring(err), "warning")
					elseif err then
						ui.notify(err, "warning")
					end
				end)
				return
			end
			session.new(session, ctx)
			ui.clear()
		end,
	})
	reg("resume", {
		description = "Resume a session (/resume all · /resume search <text>)",
		-- refused while a turn runs (commands availability; the check inside stays for
		-- callers of run() and for pickers that return after a turn started)
		availability = { "idle", "session" },
		run = function(args)
			if refuse_busy("/resume") then
				return
			end
			ctx:spawn(function()
				local q = string.match(args, "^search%s+(.+)$")
				if q then
					search_sessions(q)
					return
				end
				if args ~= "" and args ~= "all" then
					local p, known = resolve_resume(args, true)
					if p then
						local ok, err = pcall(load_file, p, type(known) == "table" and known or nil)
						if not ok then
							ui.notify(type(err) == "table" and err.message or tostring(err), "warning")
						end
					else
						ui.notify(known or ("No session matches " .. args), "warning")
					end
					return
				end
				pick_session(args == "all")
			end)
		end,
	})
	-- /retry (SPEC §5.1): regenerate the last answer — branch the session tree at the last
	-- user message on the current path and send it again; the old answer stays on its
	-- branch (/tree). No reference has the command; it is the existing tree fork.
	reg("retry", {
		description = "Regenerate the last answer (the old one stays on its branch: /tree)",
		availability = { "idle", "session" },
		run = function()
			if refuse_busy("/retry") then
				return
			end
			ensure_full()
			local last
			for _, e in ipairs(path_to(S.leaf)) do
				local m = e.type == "message" and e.message
				if m and m.role == "user" and not m.compaction and not m.turn_aborted and not m.notification then
					last = e
				end
			end
			if not last then
				ui.notify("Nothing to retry")
				return
			end
			local texts, images = {}, {}
			for _, b in ipairs(last.message.content or {}) do
				if b.type == "text" then
					texts[#texts + 1] = b.text
				elseif b.type == "image" then
					images[#images + 1] = b
				end
			end
			local moved, merr = session.set_leaf(session, ctx, last.parent)
			if not moved then
				ui.notify("Not retried: " .. tostring(merr), "warning")
				return
			end
			ctx.bus:emit("session/retry", { from = last.id })
			ctx:spawn(function()
				ctx.agent:prompt(
					table.concat(texts, "\n"),
					{ images = #images > 0 and images or nil, source = last.message.source or "untrusted" }
				)
			end)
		end,
	})
	alias("clear", "new") -- Claude Code /clear, Kimi /new (alias /clear)
	alias("sessions", "resume") -- Kimi /sessions
	alias("title", "name") -- Kimi /title
	alias("rename", "name") -- Claude Code / Kimi /rename
	reg("name", {
		description = "Name this session (/name <title>)",
		run = function(args)
			if args == "" then
				ui.notify("Session: " .. (S.name or "(unnamed)"))
				return
			end
			local ok, err = session.set_name(session, ctx, args)
			ui.notify(
				ok and ("Session named: " .. args) or ("Not named: " .. tostring(err)),
				ok and "info" or "warning"
			)
		end,
	})

	reg("undo", {
		description = "Rewind the conversation to before a prompt (/undo picks one; /undo N: the Nth-last); files stay — /rewind restores them",
		availability = { "idle", "session" },
		run = function(args)
			if refuse_busy("/undo") then
				return
			end
			ctx:spawn(function()
				ensure_full()
				local list = undoable()
				if #list == 0 then
					ui.notify("Nothing to undo")
					return
				end
				local n = tonumber(args)
				if not n and not ui.connected() then
					n = 1 -- no picker without a UI (headless / RPC): one step back
				end
				if n then
					-- /undo N: fork at the Nth-last user message (SPEC §5.4.1)
					n = math.max(1, math.floor(n))
					if n > #list then
						ui.notify(("Only %d prompt%s to undo"):format(#list, #list == 1 and "" or "s"), "warning")
						return
					end
					rewind_to(list[#list - n + 1])
					return
				end
				-- no count: pick how far back (Kimi undo selector), newest first
				local items = {}
				for i = #list, 1, -1 do
					local e = list[i]
					items[#items + 1] = {
						label = mare.text.trunc_width((string.gsub(user_text(e.message), "%s+", " ")), 76),
						detail = (#list - i + 1 == 1 and "last prompt" or (#list - i + 1) .. " back")
							.. (when(e) ~= "" and (" · " .. when(e)) or ""),
					}
				end
				local i = ui.select({
					title = "Rewind the conversation to before which prompt? (files stay — /rewind)",
					items = items,
				})
				if i and not refuse_busy("/undo") then
					rewind_to(list[#list - i + 1])
				end
			end)
		end,
	})

	-- /tree (pi tree-selector.ts): every node of the session tree — your messages, answers,
	-- tool calls and results, compactions, branch summaries — drawn as the real tree (a
	-- chain stays flat; branches get connectors), foldable, with filters, labels and times
	local function tool_names(m)
		local names = {}
		for _, b in ipairs(m.content or {}) do
			if b.type == "tool_call" then
				names[#names + 1] = b.name
			end
		end
		return names
	end

	reg("tree", {
		description = "Navigate the session tree (branch from any earlier point)",
		-- the view opens any time; its actions refuse while a turn runs (the session's own check)
		availability = "session",
		-- the tree view loads on first use (SPEC §3.2.1: entry layer + lua/)
		run = function()
			return require("session.tree")({
				ctx = ctx,
				S = S,
				cfg = cfg,
				session = session,
				path_to = path_to,
				abandoned_messages = abandoned_messages,
				refuse_busy = refuse_busy,
				summarize_branch = summarize_branch,
				ensure_full = ensure_full,
				when = when,
				own_prompt = own_prompt,
				user_text = user_text,
				add = add,
				index_update = index_update,
				tool_names = tool_names,
				-- the optional services session follows (llm for the branch summary)
				follow = D.follow,
			})
		end,
	})
	--- fork at `e` (a message of yours): a new session holding what came before it, the message
	--- back in the input to send again or edit (pi's /fork)
	local function fork_at(e)
		session.fork(session, ctx, e.id)
		ui.set_editor(user_text(e.message), { keep_draft = true })
		ui.notify("Forked to new session")
	end
	local function refuse_readonly_fork()
		if S.readonly and S.lenient and S.path then
			ui.notify("Cannot fork a damaged session safely; back up or repair the source first", "warning")
			return true
		end
		return false
	end

	reg("fork", {
		description = "Fork into a new session from your latest message (/fork pick: choose one)",
		args = "[pick]",
		availability = { "idle", "session" },
		run = function(args)
			if refuse_busy("/fork") or refuse_readonly_fork() then
				return
			end
			-- no argument: the latest message of yours on this branch (Codex /fork forks the
			-- conversation as it stands; the message comes back into the input)
			if args == nil or args == "" then
				ensure_full()
				local path = path_to(S.leaf)
				for k = #path, 1, -1 do
					local e = path[k]
					if e.type == "message" and own_prompt(e.message) then
						return fork_at(e)
					end
				end
				ui.notify("Nothing to fork yet")
				return
			elseif args ~= "pick" then
				ui.notify("Usage: /fork (from your latest message) or /fork pick", "warning")
				return
			end
			ctx:spawn(function()
				ensure_full()
				-- every message of yours in the tree, not just the current branch
				local on_path = {}
				for _, e in ipairs(path_to(S.leaf)) do
					on_path[e.id] = true
				end
				local list = {}
				for _, e in ipairs(S.list) do
					if e.type == "message" and e.id and S.entries[e.id] == e and own_prompt(e.message) then
						list[#list + 1] = e
					end
				end
				if #list == 0 then
					ui.notify("Nothing to fork yet")
					return
				end
				local items, sel = {}, #list
				for i, e in ipairs(list) do
					items[i] = {
						label = (on_path[e.id] and "● " or "○ ")
							.. mare.text.trunc_width((string.gsub(user_text(e.message), "%s+", " ")), 76),
						detail = (on_path[e.id] and "" or "other branch · ") .. when(e),
					}
					if on_path[e.id] then
						sel = i
					end
				end
				local i = ui.select({
					title = "Fork from message (● this branch, ○ another)",
					items = items,
					selected = sel,
				})
				if not i or refuse_busy("/fork") then
					return
				end
				fork_at(list[i])
			end)
		end,
	})
	reg("clone", {
		description = "Duplicate this session into a new one",
		availability = { "idle", "session" },
		run = function()
			if refuse_busy("/clone") or refuse_readonly_fork() then
				return
			end
			session.fork(session, ctx, nil, true)
			ui.notify("Cloned session")
		end,
	})
	reg("label", {
		description = "Label the current point in the session tree (/label <text>; empty clears)",
		availability = { "idle", "session" },
		run = function(args)
			if refuse_busy("/label") then
				return
			end
			if not S.leaf then
				ui.notify("Nothing to label yet")
				return
			end
			local ok, err = add({ type = "label", target = S.leaf, label = args, timestamp = mare.task.now() })
			if not ok then
				ui.notify("Label not saved: " .. tostring(err), "warning")
				return
			end
			S.labels[S.leaf] = args ~= "" and args or nil
			index_update()
			ui.notify(args ~= "" and ("Labeled: " .. args) or "Label cleared")
		end,
	})
	reg("archive", {
		description = "Archive this session and start a new one",
		run = function()
			if not S.path or not mare.fs.exists(S.path) or not S.file then
				ui.notify("Nothing saved to archive")
				return
			end
			if ctx.agent:busy() then
				ctx.agent:abort()
			end
			local name = S.name or string.match(S.path, "([^/\\]+)$")
			local prev_id, prev_generation, prev_path, prev_file = S.id, S.generation, S.path, S.file
			local ts = mare.task.now()
			-- Explicitly switch away under the same lock (`close_entries` writes archive before release)
			-- since `session.archive` is a host index operation with no implicit switch.
			local switched, serr = pcall(D.lifecycle.new_session, {
				expected_session = {
					id = prev_id,
					generation = prev_generation,
					path = prev_path,
					file = prev_file,
				},
				close_entries = {
					{ type = "archive", archived = true, timestamp = ts },
				},
			})
			if not switched then
				ui.notify("Not archived: " .. tostring(serr), "warning")
				return
			end
			local iok, ierr = pcall(mare.store.index_append, { path = prev_path })
			if not iok then
				mare.log("warn", "session index not updated: " .. tostring(ierr))
			end
			local failures = D.metadata.archive_children(prev_id, true, ts)
			ui.clear()
			if #failures > 0 then
				ui.notify(
					"Archived " .. name .. " (" .. D.metadata.format_child_failures(failures, "archived") .. ")",
					"warning"
				)
			else
				ui.notify("Archived " .. name .. " (/resume, Ctrl+A lists archived sessions)")
			end
		end,
	})
	reg("delete", {
		description = "Delete this session, or delete a session file by path",
		args = "[path]",
		run = function(args)
			ctx:spawn(function()
				local requested = (args or ""):match("^%s*(.-)%s*$")
				if requested ~= "" then
					local ok, path = pcall(mare.fs.resolve, requested)
					if not ok or not path or not mare.fs.exists(path) then
						ui.notify("Session file not found: " .. requested, "warning")
						return
					end
					local current = S.path and mare.fs.exists(S.path) and mare.fs.resolve(S.path)
					if path ~= current then
						if not ui.confirm(("Delete session file %q permanently?"):format(path), false) then
							return
						end
						local deleted, err = pcall(session.delete, session, ctx, path)
						if deleted then
							ui.notify("Deleted session file " .. path)
						else
							ui.notify(
								"Session not fully deleted: " .. tostring(type(err) == "table" and err.message or err),
								"warning"
							)
						end
						return
					end
				end
				if not S.path or not mare.fs.exists(S.path) then
					ui.notify("Nothing saved to delete")
					return
				end
				if not ui.confirm("Delete this session permanently?", false) then
					return
				end
				local p, id = S.path, S.id
				if ctx.agent:busy() then
					ctx.agent:abort()
				end
				-- Explicitly switch first: `session.delete` never switches implicitly and cannot remove
				-- an open session journal while this process holds its lock.
				local switched, serr = pcall(session.new, session, ctx)
				if not switched then
					ui.notify("Session not deleted: " .. tostring(serr), "warning")
					return
				end
				local ok, err = pcall(session.delete, session, ctx, id or p)
				if ok then
					ui.clear()
					ui.notify("Deleted session")
				else
					local msg = tostring(type(err) == "table" and err.message or err)
					local rok, rerr = pcall(D.lifecycle.load_file, p, nil, { skip_policy = true })
					if not rok then
						ui.notify(
							"Session not deleted: " .. msg .. " (rollback failed: " .. tostring(rerr) .. ")",
							"warning"
						)
					else
						ui.notify("Session not fully deleted: " .. msg, "warning")
					end
				end
			end)
		end,
	})
	reg("continue", {
		description = "Continue an interrupted turn (after a crash or kill)",
		availability = { "idle", "session" },
		run = function()
			ctx:spawn(function()
				local res = ctx.agent:continue()
				if res and res.error == "nothing to continue" then
					ui.notify("Nothing to continue: the last turn completed", "info")
				end
			end)
		end,
	})
	-- /btw <question>: a side question about the conversation, answered in a popup and
	-- never added to the session (Claude Code / Cursor /btw)
	reg("btw", {
		description = "Ask a side question (/btw <question>; the answer isn't added to the conversation)",
		args = "<question>",
		run = function(args)
			if args == "" then
				ui.notify("Usage: /btw <question>", "warning")
				return
			end
			if not D.follow.llm() then
				ui.notify("No model available", "warning")
				return
			end
			local owner = S.id
			ctx:spawn(function()
				if S.id ~= owner then
					return
				end
				-- the conversation as plain text (newest kept when long): no tool
				-- declarations, so any provider accepts it
				local parts = {}
				for _, m in ipairs(ctx.agent:messages() or {}) do
					local t = user_text(m)
					if t ~= "" then
						parts[#parts + 1] = ("[%s]: %s"):format(m.role, t)
					end
					for _, name in ipairs(tool_names(m)) do
						parts[#parts + 1] = ("[%s tool call]: %s"):format(m.role, name)
					end
				end
				local convo = table.concat(parts, "\n\n")
				if #convo > 60000 then
					convo = "…" .. mare.text.cut(convo, 60000, { keep = "tail" })
				end
				mare.ui.working("Answering the side question", "not added to the conversation")
				local ok, res = pcall(D.follow.llm().complete, D.follow.llm(), {
					purpose = "btw",
					system = "Answer the user's side question briefly, using the conversation for context.",
					messages = {
						{
							role = "user",
							content = {
								{
									type = "text",
									text = "<conversation>\n"
										.. convo
										.. "\n</conversation>\n\nSide question: "
										.. args,
								},
							},
						},
					},
					tools = {},
					cache = false,
				})
				mare.ui.working(nil)
				if S.id ~= owner or (ok and res.stop_reason == "aborted") then
					return
				end
				if not ok or res.stop_reason == "error" then
					ui.notify("Side question failed: " .. tostring(ok and res.error or res), "warning")
					return
				end
				ui.overlay("btw: " .. mare.text.trunc_width(args, 50), ui.Markdown(D.follow.llm():text_of(res)))
			end)
		end,
	})
	reg("session", {
		description = "Show session info (/session id copies the id)",
		run = function(args)
			if args == "id" then
				ctx.bus:emit("copy/request", { text = S.id, kind = "session-id", from = "session" })
				ui.notify("Session id: " .. tostring(S.id))
				return
			end
			local lines = {
				ui.Line({ ui.Span("id      "):hl("MareMuted"), S.id or "" }),
				ui.Line({ ui.Span("name    "):hl("MareMuted"), S.name or "(unnamed)" }),
				ui.Line({ ui.Span("file    "):hl("MareMuted"), S.path or "(not saved yet)" }),
				ui.Line({ ui.Span("entries "):hl("MareMuted"), tostring(#S.list) }),
			}
			ui.overlay("Session", ui.Lines(lines))
		end,
	})
end
