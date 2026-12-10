-- session.commands: the session slash commands (/new /resume /retry /name /undo /tree
-- /fork /clone /label /archive /delete /continue /session);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply.
---@param D { ctx: mare.Ctx, cfg: table, S: table, session: table, store: table, history: table, pickers: table, follow: table, metadata: table, lifecycle: table, move_leaf: function, set_name: function, rewind: { build_editor_prompt: (fun(e: any): (string, {keep_draft?: boolean, prepend?: boolean, images?: table[], image_markers?: {text:string,offset:integer}[]})), build_branch_summary: function, user_text: function, when: function, rewind_to: function, undoable: function } }
return function(D)
	local ctx, cfg, S, session = D.ctx, D.cfg, D.S, D.session
	local add = D.store.add
	local function path_to(...)
		return D.history.path_to(...)
	end
	local function abandoned_messages(...)
		return D.history.abandoned_messages(...)
	end
	local function ensure_full(...)
		return D.history.ensure_full(...)
	end
	local function index_update(...)
		return D.history.index_update(...)
	end
	local function session_svc()
		return assert(ctx:get("session"), "session service unavailable")
	end
	local function own_prompt(...)
		return D.pickers.own_prompt(...)
	end
	local function refuse_busy(...)
		return D.pickers.refuse_busy(...)
	end
	local function search_sessions(...)
		return D.pickers.search_sessions(...)
	end
	local function resolve_resume(...)
		return D.pickers.resolve_resume(...)
	end
	local function pick_session(...)
		return D.pickers.pick_session(...)
	end
	local function build_branch_summary(...)
		return D.rewind.build_branch_summary(...)
	end
	local function move_leaf(...)
		return D.move_leaf(...)
	end
	local function user_text(...)
		return D.rewind.user_text(...)
	end
	local function when(...)
		return D.rewind.when(...)
	end
	local function rewind_to(...)
		return D.rewind.rewind_to(...)
	end
	local function undoable(...)
		return D.rewind.undoable(...)
	end

	local reg = function(n, d)
		ctx.commands:register(n, {
			acp_args = d.acp_args,
			alias_of = d.alias_of,
			args = d.args,
			auto_execute = d.auto_execute,
			availability = d.availability,
			description = d.description,
			local_only = d.local_only,
			replace = d.replace,
			submits_prompt = d.submits_prompt,
			complete = d.complete,
			run = d.run,
		})
	end
	local alias = function(n, target)
		ctx.commands:register(n, { alias_of = target })
	end
	local ended, new_pending = 0, false
	ctx:on("turn/completed", function()
		ended = ended + 1
	end)
	local function error_message(err)
		local err_msg = type(err) == "table" and (err --[[@as table]]).message
		return err_msg or tostring(err)
	end
	reg("new", {
		description = "Start a new session",
		run = function()
			if new_pending then
				ui.notify("A new session is already waiting for the current turn to stop", "warning")
				return
			end
			local was_busy = ctx.agent:activity().busy
			local turn_active = D.store.turn_active()
			if was_busy or turn_active then
				if not ui.connected() then
					local msg = "/new isn't available while a turn is running (Esc stops it)"
					ui.notify(msg, "warning")
					return false, msg
				end
				if not ui.confirm("A turn is running. Interrupt it and start a new session?", false) then
					return
				end
				if new_pending then
					ui.notify("A new session is already waiting for the current turn to stop", "warning")
					return
				end
				was_busy = ctx.agent:activity().busy
				turn_active = D.store.turn_active()
			end
			local side_pending = D.store.requests_pending(S.id)
			local write_active = D.store.has_active_writes and D.store.has_active_writes()
			if turn_active or side_pending or write_active then
				local old_id, old_end = S.id, ended
				new_pending = true
				local aborted, abort_err = true, nil
				if was_busy then
					aborted, abort_err = pcall(ctx.agent.cancel, ctx.agent)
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
						if D.store.drain_accepted_writes then
							D.store.drain_accepted_writes()
						end
						if S.id ~= old_id then
							return "Could not start a new session: the active session changed"
						end
						session_svc():create()
					end)
					new_pending = false
					if not ok then
						ui.notify(
							"Could not start a new session: " .. tostring(type(err) == "table" and err.message or err),
							"warning"
						)
					elseif err then
						ui.notify(err, "warning")
					end
				end)
				return
			end
			return session_svc():create()
		end,
	})
	local function resume_target(args)
		local p, known = resolve_resume(args, true)
		if not p then
			local msg = known or ("No session matches " .. args)
			ui.notify(msg, "warning")
			return false, msg
		end
		local svc = session_svc()
		local ok, res = pcall(svc.load, svc, { path = p })
		if not ok then
			local msg = error_message(res)
			ui.notify(msg, "warning")
			return false, msg
		end
		return true, res
	end
	reg("resume", {
		acp_args = false,
		args = "[id|all|search <text>]",
		auto_execute = true,
		description = "Resume a session (/resume all · /resume search <text>)",
		-- refused while a turn runs (commands availability; the check inside stays for
		-- callers of run() and for pickers that return after a turn started)
		availability = { "idle", "session" },
		run = function(args)
			local cmds = ctx:get("commands")
			local await_async = cmds ~= nil and cmds.awaiting_async ~= nil and cmds:awaiting_async() == true
			if refuse_busy("/resume") then
				if await_async then
					return false, "cannot run /resume while a turn or session switch is in progress"
				end
				return
			end
			if await_async and args ~= "" and args ~= "all" and not string.match(args, "^search%s+(.+)$") then
				local ok, res_or_msg = resume_target(args)
				if not ok then
					return false, res_or_msg
				end
				return res_or_msg
			end
			ctx:spawn(function()
				local q = string.match(args, "^search%s+(.+)$")
				if q then
					search_sessions(q)
					return
				end
				if args ~= "" and args ~= "all" then
					resume_target(args)
					return
				end
				pick_session(args == "all")
			end)
		end,
	})
	-- /retry: regenerate the last answer — branch the session tree at the last
	-- user message on the current path and send it again; the old answer stays on its
	-- branch (/tree). No reference has the command; it is the existing tree fork.
	reg("retry", {
		acp_args = false,
		description = "Regenerate the last answer (the old one stays on its branch: /tree)",
		availability = { "idle", "session" },
		run = function(_, input)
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
			local copy_deep = require("mare_lib").copy_deep
			---@type ({data?: string, duration_secs?: number, mime?: string, name?: string, path?: string, text?: string, transcription?: string, type: "text"|"image"|"file"|"audio"|"video"})[]
			local parts = {}
			for _, b in ipairs(last.message.content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = { type = "text", text = b.text }
				elseif b.type == "mention" then
					parts[#parts + 1] = {
						type = "file",
						path = b.path,
						mime = b.mime,
						name = b.name,
					}
				elseif b.type == "image" then
					parts[#parts + 1] = {
						type = "image",
						mime = b.mime,
						data = b.data,
						path = b.path,
					}
				elseif b.type == "audio" or b.type == "video" then
					parts[#parts + 1] = {
						type = b.type,
						mime = b.mime,
						data = b.data,
						duration_secs = b.duration_secs,
						transcription = b.type == "audio" and b.transcription or nil,
					}
				end
			end
			local moved, merr = session.set_leaf(session, ctx, last.parent_entry_id)
			if not moved then
				ui.notify("Not retried: " .. tostring(merr), "warning")
				return
			end
			ctx.bus:emit("session/retry", { from = last.entry_id })
			local input_tbl = type(input) == "table" and input --[[@as table]] or nil
			local last_msg = last.message --[[@as table]]
			local input_context = (input_tbl and input_tbl.input_context ~= nil) and input_tbl.input_context
				or last_msg.input_context
			local prompt_input = #parts > 0 and parts or ""
			---@type table?
			local copied_ctx = input_context ~= nil and copy_deep(input_context) or nil
			ctx:spawn(function()
				ctx.agent:prompt(prompt_input, {
					source = last.message.source or "untrusted",
					input_context = copied_ctx,
				})
			end)
		end,
	})
	alias("clear", "new")
	alias("sessions", "resume")
	alias("title", "name")
	alias("rename", "name")
	reg("name", {
		acp_args = "<title>",
		args = "[title]",
		auto_execute = true,
		description = "Name this session (/name <title>)",
		run = function(args)
			if args == "" then
				ui.notify("Session: " .. (S.name or "(unnamed)"))
				return
			end
			local ok, err = D.set_name(args)
			ui.notify(
				ok and ("Session named: " .. args) or ("Not named: " .. tostring(err)),
				ok and "info" or "warning"
			)
		end,
	})

	reg("undo", {
		args = "[N]",
		auto_execute = true,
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
					-- /undo N: fork at the Nth-last user message
					n = math.max(1, math.floor(n))
					if n > #list then
						ui.notify(("Only %d prompt%s to undo"):format(#list, #list == 1 and "" or "s"), "warning")
						return
					end
					rewind_to(list[#list - n + 1])
					return
				end
				-- no count: pick how far back, newest first
				---@type mare.SelectItem[]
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

	-- /tree: every node of the session tree — your messages, answers,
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
		acp_args = false,
		description = "Navigate the session tree (branch from any earlier point)",
		-- the view opens any time; its actions refuse while a turn runs (the session's own check)
		availability = "session",
		-- the tree view loads on first use
		run = function()
			return require("session.tree")({
				ctx = ctx,
				S = S,
				cfg = cfg,
				session = session,
				path_to = path_to,
				abandoned_messages = abandoned_messages,
				refuse_busy = refuse_busy,
				build_branch_summary = build_branch_summary,
				move_leaf = move_leaf,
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
	local function session_has_completed_turn()
		for _, entry in ipairs(S.list) do
			local d = entry.type == "custom" and entry.kind == "agent/run-end" and entry.data
			if
				type(d) == "table"
				and d.session_id == S.id
				and type(d.run_id) == "string"
				and type(d.leaf_entry_id) == "string"
			then
				return true
			end
		end
		return false
	end
	local function has_completed_turn_before(parent_entry_id)
		if not parent_entry_id then
			return false
		end
		local complete = {}
		for _, entry in ipairs(S.list) do
			local d = entry.type == "custom" and entry.kind == "agent/run-end" and entry.data
			if
				type(d) == "table"
				and d.session_id == S.id
				and type(d.run_id) == "string"
				and type(d.leaf_entry_id) == "string"
			then
				complete[d.leaf_entry_id] = true
			end
		end
		for _, entry in ipairs(path_to(parent_entry_id)) do
			if complete[entry.entry_id] then
				return true
			end
		end
		return false
	end
	--- fork at `e` (a message of yours): a new session holding what came before it, the message
	--- back in the input to send again or edit
	local function fork_at(e)
		if not has_completed_turn_before(e.parent_entry_id) then
			if session_has_completed_turn() then
				ui.notify("No earlier turn to fork before (use /clone to duplicate this session)", "info")
			else
				ui.notify("No earlier completed turn to fork before", "info")
			end
			return
		end
		---@type string, {keep_draft?: boolean, prepend?: boolean, images?: table[], image_markers?: {text:string,offset:integer}[]}
		local text, opts = D.rewind.build_editor_prompt(e)
		local created = session_svc():fork({ session_id = S.id, before_item_id = e.entry_id })
		ui.set_editor(text, opts)
		ui.notify("Forked to new session")
		return created
	end
	local function refuse_readonly_fork()
		if S.readonly and S.lenient and S.path then
			ui.notify("Cannot fork a damaged session safely; back up or repair the source first", "warning")
			return true
		end
		return false
	end

	reg("fork", {
		acp_args = false,
		description = "Fork into a new session from your latest message (/fork pick: choose one)",
		args = "[pick]",
		availability = { "idle", "session" },
		run = function(args)
			if refuse_busy("/fork") or refuse_readonly_fork() then
				return
			end
			-- no argument: the latest message of yours on this branch (the message comes back into
			-- the input)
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
					on_path[e.entry_id] = true
				end
				local list = {}
				for _, e in ipairs(S.list) do
					if e.type == "message" and e.entry_id and S.entries[e.entry_id] == e and own_prompt(e.message) then
						list[#list + 1] = e
					end
				end
				if #list == 0 then
					ui.notify("Nothing to fork yet")
					return
				end
				---@type mare.SelectItem[]
				local items = {}
				local sel = #list
				for i, e in ipairs(list) do
					items[i] = {
						label = (on_path[e.entry_id] and "● " or "○ ")
							.. mare.text.trunc_width((string.gsub(user_text(e.message), "%s+", " ")), 76),
						detail = (on_path[e.entry_id] and "" or "other branch · ") .. when(e),
					}
					if on_path[e.entry_id] then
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
			local svc = session_svc()
			local ok, cloned = pcall(svc.fork, svc, { session_id = S.id })
			if not ok then
				local msg = error_message(cloned)
				local err_code = type(cloned) == "table" and (cloned --[[@as table]]).code or nil
				local is_empty_refusal = (
					(err_code == nil or err_code == "invalid_arguments" or err_code == "internal")
					and msg == "Cannot fork: source has no recorded completed turn"
				)
					or (err_code == "internal" and (msg:match(
						"^session%.fork failed: source session `[^`\r\n]+` has no persisted file$"
					) ~= nil or msg:match("^source session `[^`\r\n]+` has no persisted file$") ~= nil or msg == "session.fork failed: Cannot fork: source has no recorded completed turn"))
					or (err_code == "unknown_session" and msg == "fork target session has no persisted file")
				if not is_empty_refusal and type(err_code) == "string" then
					ui.notify(msg, "warning")
					error(cloned, 0)
				end
				ui.notify(msg, "warning")
				return false, msg
			end
			ui.notify("Cloned session")
			return cloned
		end,
	})
	reg("label", {
		args = "[text]",
		auto_execute = false,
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
			local ok, err = add({
				type = "label",
				target_entry_id = S.leaf,
				label = args,
				created_at_ms = require("mare_lib").to_epoch_ms(mare.task.now()),
			})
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
		availability = "idle",
		run = function()
			if refuse_busy("/archive") then
				return
			end
			if not S.path or not mare.fs.exists(S.path) or not S.file then
				ui.notify("Nothing saved to archive")
				return
			end
			local name = S.name or string.match(S.path, "([^/\\]+)$")
			local prev_id, prev_generation, prev_path, prev_file = S.id, S.generation, S.path, S.file
			local ts = require("mare_lib").to_epoch_ms(mare.task.now())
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
					{ type = "archive", archived = true, created_at_ms = ts },
				},
			})
			if not switched then
				ui.notify("Not archived: " .. error_message(serr), "warning")
				return
			end
			local iok, ierr = pcall(mare.store.index_append, { path = prev_path })
			if not iok then
				mare.log("warn", "session index not updated: " .. tostring(ierr))
			end
			local failures = D.metadata.archive_children(prev_id, true, ts)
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
		acp_args = false,
		description = "Delete this session, or delete a session file by path",
		args = "[path]",
		run = function(args)
			local function rollback_delete(path, err)
				local msg = tostring(type(err) == "table" and err.message or err)
				local rok, rerr = pcall(D.lifecycle.load_file, path, nil, { skip_policy = true })
				if not rok then
					ui.notify(
						"Session not deleted: " .. msg .. " (rollback failed: " .. tostring(rerr) .. ")",
						"warning"
					)
				else
					ui.notify("Session not fully deleted: " .. msg, "warning")
				end
			end
			ctx:spawn(function()
				local requested = (args or ""):match("^%s*(.-)%s*$")
				if requested ~= "" then
					local ok, resolved = pcall(mare.fs.resolve, requested)
					local path = ok and resolved and mare.store.resolve_path(resolved) or nil
					if not path then
						ui.notify("Session file not found: " .. requested, "warning")
						return
					end
					local current = S.path and mare.store.resolve_path(mare.fs.resolve(S.path))
					if not current or mare.store.plain_path(path) ~= mare.store.plain_path(current) then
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
				local p, id = S.path, S.id
				local was_busy = ctx.agent:activity().busy or D.store.turn_active()
				if was_busy and not ui.connected() then
					refuse_busy("/delete")
					return
				end
				local prompt = was_busy and "A turn is running. Interrupt it and delete this session permanently?"
					or "Delete this session permanently?"
				if not ui.confirm(prompt, false) then
					return
				end
				local now_busy = ctx.agent:activity().busy or D.store.turn_active()
				if not was_busy and now_busy then
					refuse_busy("/delete")
					return
				end
				local pending_ok, pending_res = pcall(D.store.requests_pending, id)
				if not pending_ok then
					ui.notify("Session not deleted: " .. error_message(pending_res), "warning")
					return
				end
				if now_busy or pending_res or (D.store.has_active_writes and D.store.has_active_writes()) then
					if ctx.agent:activity().busy then
						local aborted, abort_err = pcall(ctx.agent.cancel, ctx.agent)
						if not aborted then
							ui.notify("Session not deleted: " .. error_message(abort_err), "warning")
							return
						end
					end
					local dok, drained, why = pcall(D.store.drain_side, function()
						return D.store.turn_active()
					end, id, false)
					if not dok then
						ui.notify("Session not deleted: " .. error_message(drained), "warning")
						return
					end
					if not drained then
						ui.notify("Session not deleted: " .. tostring(why), "warning")
						return
					end
					if D.store.drain_accepted_writes then
						D.store.drain_accepted_writes()
					end
					if S.id ~= id or S.path ~= p then
						ui.notify("Session not deleted: the active session changed", "warning")
						return
					end
					if D.store.turn_active() then
						ui.notify("Session not deleted: a turn is still running or ending", "warning")
						return
					end
				end
				local svc = session_svc()
				if ctx.kernel:session_capacity() == "multi" then
					-- In multi-runtime mode, `svc:close(id)` shuts down this host/VM, so require
					-- an idle session, arm the delete barrier while holding the switch lease, and
					-- remove the files while the VM is still alive. Failed deletes disarm the
					-- barrier and roll back cleanly without destroying the active runtime.
					local ok, err
					do
						local lease_ok, lease = pcall(D.store.begin_switch)
						if not lease_ok then
							ui.notify(
								"Session not deleted: " .. tostring(type(lease) == "table" and lease.message or lease),
								"warning"
							)
							return
						end
						local _lease_guard <close> = lease
						local prep_ok, prepared, prep_err = pcall(D.store.begin_delete, id)
						if not prep_ok or not prepared then
							local msg = not prep_ok and prepared or prep_err
							ui.notify(
								"Session not deleted: " .. tostring(type(msg) == "table" and msg.message or msg),
								"warning"
							)
							return
						end
						local del_ok, del_res, del_err = pcall(D.metadata.delete_and_emit, p, id)
						if del_ok and del_res then
							ok = true
						else
							ok = false
							err = not del_ok and del_res or del_err
						end
					end
					if ok then
						ui.clear()
						ui.notify("Deleted session")
						local close_ok, close_err = pcall(svc.close, svc, id)
						if not close_ok then
							ui.notify(
								"Deleted session, but failed to unload runtime: "
									.. tostring(type(close_err) == "table" and close_err.message or close_err),
								"warning"
							)
						end
					else
						D.store.cancel_delete()
						rollback_delete(p, err)
					end
					return
				end
				-- Explicitly close first via the session service / orchestrator: `session.delete`
				-- never switches implicitly and cannot remove an open session journal while this
				-- process holds its lock.
				local switched, serr = pcall(svc.close, svc, id)
				if not switched then
					ui.notify(
						"Session not deleted: " .. tostring(type(serr) == "table" and serr.message or serr),
						"warning"
					)
					return
				end
				local ok, err = pcall(session.delete, session, ctx, p or id)
				if ok then
					ui.notify("Deleted session")
				else
					-- Rollback bypasses `session/before-switch` policy (`skip_policy` is internal to
					-- the built-in session provider and intentionally not exposed on `session.load`).
					rollback_delete(p, err)
				end
			end)
		end,
	})
	reg("continue", {
		acp_args = false,
		description = "Continue an interrupted turn (after a crash or kill)",
		availability = { "idle", "session" },
		run = function()
			ctx:spawn(function()
				local ok, err = pcall(ctx.agent.continue, ctx.agent)
				local err_tbl = not ok and type(err) == "table" and err --[[@as table]] or nil
				if err_tbl and err_tbl.code == "agent.no_pending_work" then
					ui.notify("Nothing to continue: the last turn completed", "info")
				elseif not ok then
					ui.notify(tostring(err_tbl and err_tbl.message or err), "warning")
				end
			end)
		end,
	})

	reg("session", {
		acp_args = false,
		args = "[id]",
		auto_execute = true,
		description = "Show session info (/session id copies the id)",
		run = function(args)
			if args == "id" then
				local copy = ctx:get("copy")
				if copy and copy.text and type(S.id) == "string" and S.id ~= "" then
					ctx:spawn(function()
						pcall(copy.text, copy, S.id, "the session-id message")
					end)
				end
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
