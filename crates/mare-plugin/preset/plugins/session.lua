-- session: session tree persisted as JSONL (every entry has id + parent). Resume, fork, clone,
-- tree navigation. Entries:
--   {type="session", version=2, id, cwd, created, parent_session?}                 header (first line)
--   {type="message", id, parent, message}
--   {type="compaction", id, parent, summary, first_kept, tokens_before, tokens_after?, method?,
--    range?={from, to}, preserved?={user messages kept verbatim}, remote?={provider, model, items}}
--      method = "local" (windowed summary) | "remote" (provider /responses/compact, SPEC §5.5.1)
--   {type="name", name}   {type="leaf", target}   {type="model", model, effort, at}
--   {type="branch_summary", id, parent, from_id, summary, files}         abandoned-branch summary (pi)
--   {type="custom", kind="agent/queue", data={steer, follow}}          queued inputs (dsh inbox)
--   {type="prune", targets={[entry id]=content}, method?, tokens_before?, tokens_after?}
--      method = "prune" (old tool outputs → head + tail, dsh tool-result pruner) | "offload"
--      (images → attachment files, dsh image-offload); originals stay in the log
--   {type="custom", kind, data}                                     plugin records (session:record)

return {
	name = "session",
	inject = { "agent" },
	optional = { "commands", "llm" },
	provide = { "session" },
	config = {
		branch_summary = true,
		transcript_poll_ms = 500, -- live refresh of an open sub-session transcript
		-- resuming a session recorded in another directory (Codex resume_cwd / cwd_prompt.rs):
		-- "ask" (TUI; headless uses the current one), "current", "session". "session" moves the
		-- shell there (bash commands run in it); file tools keep the launch directory
		resume_cwd = "ask",
	},
	apply = function(ctx, cfg)
		local S = {
			file = nil, -- store handle (created lazily on first message)
			path = nil,
			id = nil,
			entries = {}, -- id -> entry
			list = {}, -- append order
			leaf = nil,
			name = nil,
			ids = setmetatable({}, { __mode = "k" }), -- message table -> entry id
		}
		local disabled = mare.args and mare.args.no_session or mare.mode == "child"
		local dir = mare.store.dir(mare.cwd)
		local restoring_model = false -- resume sets the model: not a new model record

		local function new_id()
			-- 8 hex chars; retried on a collision with a loaded entry (pi generateId)
			for _ = 1, 16 do
				local id = string.sub(mare.crypto.random_hex(4), 1, 8)
				if not S.entries[id] then
					return id
				end
			end
			return mare.crypto.random_hex(8)
		end

		--- release the open session file now (lock + in-process registry: a second open of the same
		--- session in this process is refused while a handle is open — SPEC §3.6 part four)
		local function close_file()
			local f = S.file
			S.file = nil
			if f and f.close then
				pcall(f.close, f)
			end
		end
		ctx:on_dispose(close_file)

		local function reset()
			close_file()
			S.unstable = nil
			S.file, S.path, S.entries, S.list, S.leaf, S.name = nil, nil, {}, {}, nil, nil
			S.labels = {}
			S.tool_states = {}
			S.readonly = nil
			S.lenient = nil
			S.partial = false
			S.msg_count = 0
			S.preview = nil
			S.sandbox_mode = nil
			S.model_recs = {}
			S.prunes = {} -- entry id -> replacement content (pruned tool outputs)
			S.queue = nil
			S.pending_request = nil -- the last request marker without a reply (SPEC §3.6 part four)
			S.parent_session = nil
			S.id = mare.crypto.uuid()
			S.ids = setmetatable({}, { __mode = "k" })
			-- the file is created on the first write, but its path is fixed now so session events
			-- can report it (e.g. for terminal multiplexers that offer `mare -r <id>`)
			S.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(S.id, -8))
			ctx.agent:set_session_id(S.id)
		end

		--- session/changed {id, path, reason}: reason = "start"|"resume"|"new"|"fork"
		local function changed(reason)
			ctx:emit("session/changed", { id = S.id, path = S.path or S.planned, reason = reason })
		end

		local function ensure_file()
			if S.readonly then
				error("session is open read-only (another process is writing it)", 0)
			end
			if S.file or disabled then
				return
			end
			S.path = S.planned
			S.file = mare.store.open(S.path)
			S.file:append({
				type = "session",
				version = 2,
				id = S.id,
				cwd = mare.cwd,
				created = mare.task.now(),
				parent_session = S.parent_session,
			}, { sync = true })
			for _, e in ipairs(S.list) do
				S.file:append(e, { sync = e.type == "message" })
			end
		end

		--- add(entry, persist) -> true | nil, err. Each entry is written exactly once: the first
		--- write creates the file with the header + earlier (unpersisted) entries, then appends this one.
		-- file snapshots for /rewind "restore files and session": the content each file had
		-- before the first edit after a given user prompt (in memory, this process only)
		local turn_id = nil -- id of the latest user prompt
		local snapshots = {} -- { {turn = id, path = abs, content = string|false} } in order
		local snapped = {} -- turn .. "\0" .. path -> true

		local function add(entry, persist, sync)
			if entry.id then
				S.entries[entry.id] = entry
			end
			if entry.type == "message" and entry.message and entry.message.role == "user" then
				turn_id = entry.id
			end
			-- a failed write leaves no trace in memory either: the agent re-sends the record
			-- once writes work again (SPEC §3.6 part 4), so keeping it here would duplicate it
			local function forget()
				if entry.id and S.entries[entry.id] == entry then
					S.entries[entry.id] = nil
				end
			end
			if persist ~= false then
				local ok, err = pcall(ensure_file)
				if not ok then
					forget()
					return nil, err
				end
			end
			table.insert(S.list, entry)
			if persist ~= false and S.file then
				-- fsync at semantic boundaries (SPEC §3.6): messages are fsynced before the model
				-- request / tool run that follows them; leaf/model/name/label entries are plain
				-- writes, made durable by the next synced write or the close (no timer)
				local durable = entry.type == "message"
					or entry.type == "compaction"
					or (entry.type == "tool_state" and entry.state == "started")
					or sync == true
				local ok, err = pcall(S.file.append, S.file, entry, { sync = durable })
				if not ok then
					table.remove(S.list)
					forget()
					return nil, err
				end
			end
			return true
		end

		--- Path of entries from root to `leaf`.
		local function path_to(leaf)
			local out = {}
			local cur = leaf and S.entries[leaf]
			local guard = 0
			while cur and guard < 100000 do
				table.insert(out, 1, cur)
				cur = cur.parent and S.entries[cur.parent]
				guard = guard + 1
			end
			return out
		end

		--- Model context for a leaf: honours the latest compaction on the path.
		local function context_for(leaf)
			local path = path_to(leaf)
			local start, summary = 1, nil
			for i = #path, 1, -1 do
				if path[i].type == "compaction" then
					summary = path[i]
					-- keep from first_kept onward
					start = i + 1
					for j = 1, i do
						if path[j].id == summary.first_kept then
							start = j
							break
						end
					end
					break
				end
			end
			local msgs = {}
			if summary then
				-- recent user messages kept verbatim come first, the summary last (Codex
				-- build_compacted_history)
				for _, pm in ipairs(summary.preserved or {}) do
					local m = table.copy(pm)
					m.preserved = true
					msgs[#msgs + 1] = m
				end
				msgs[#msgs + 1] = {
					role = "user",
					content = {
						{
							type = "text",
							text = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
								.. summary.summary
								.. "\n</summary>",
						},
					},
					compaction = true,
					summary = summary.summary,
					details = summary.details,
					method = summary.method,
					-- provider-native compacted history (remote compaction): providers that
					-- understand it replay these items instead of the text above
					remote = summary.remote,
				}
			end
			for i = start, #path do
				local e = path[i]
				if e.type == "message" then
					local m = e.message
					local pruned = S.prunes[e.id]
					if pruned then
						m = table.copy(m)
						m.content = pruned
						m.pruned = true
					end
					S.ids[m] = e.id
					msgs[#msgs + 1] = m
				elseif e.type == "branch_summary" then
					local m = {
						role = "user",
						branch_summary = true,
						content = {
							{
								type = "text",
								text = "The user explored a different conversation branch before returning here. Summary of that branch:\n\n<summary>\n"
									.. tostring(e.summary)
									.. "\n</summary>",
							},
						},
						files = e.files, -- accumulated into the next branch summary (pi)
					}
					S.ids[m] = e.id
					msgs[#msgs + 1] = m
				end
			end
			return msgs
		end

		--- One line in the session index (what /resume reads; never the session files).
		local function index_update(extra)
			if disabled or not S.path then
				return
			end
			local labels = {}
			for _, l in pairs(S.labels) do
				labels[#labels + 1] = l
			end
			local e = {
				id = S.id,
				path = S.path,
				cwd = mare.cwd,
				title = S.name,
				preview = S.preview,
				updated = mare.task.now(),
				messages = S.msg_count,
				labels = #labels > 0 and labels or nil,
			}
			for k, v in pairs(extra or {}) do
				e[k] = v
			end
			ctx:spawn(function()
				pcall(mare.store.index_append, e)
			end)
		end

		local function apply_entries(entries)
			for _, e in ipairs(entries) do
				if e.type == "session" then
					S.id = e.id or S.id
					S.parent_session = e.parent_session
				elseif e.type == "label" then
					S.labels[e.target] = e.label ~= "" and e.label or nil
				elseif e.type == "name" then
					S.name = e.name
				elseif e.type == "leaf" then
					S.leaf = e.target
				elseif e.type == "custom" and e.kind == "sandbox/mode" then
					S.sandbox_mode = e.data
				elseif e.type == "custom" and e.kind == "agent/queue" then
					S.queue = e.data
				elseif e.type == "custom" and e.kind == "agent/request" then
					S.pending_request = e.data
				elseif e.type == "custom" and e.kind == "agent/request-end" then
					S.pending_request = nil
				elseif e.type == "model" then
					S.model_recs[#S.model_recs + 1] = e
				elseif e.type == "prune" then
					for id, c in pairs(e.targets or {}) do
						S.prunes[id] = c
					end
				elseif e.type == "tool_state" and e.call_id then
					S.tool_states[e.call_id] =
						{ state = e.state, side_effect = e.side_effect, idempotent = e.idempotent }
				elseif e.id then
					S.entries[e.id] = e
					S.leaf = e.id
					if e.type == "message" and e.message and e.message.role == "assistant" then
						S.pending_request = nil -- the request got its reply
					end
				end
				table.insert(S.list, e)
			end
		end

		--- Load the whole file (older history skipped by the tail read) — for /tree, /fork, /undo.
		local function ensure_full()
			if not S.partial or not S.path then
				return
			end
			local leaf = S.leaf
			S.entries, S.list = {}, {}
			apply_entries(mare.store.read(S.path, { lenient = S.lenient }))
			S.leaf = leaf
			S.partial = false
		end

		--- true when the loaded (partial) entries contain the leaf's whole context: walking
		--- parents from the leaf reaches a compaction whose first kept entry is present, without
		--- hitting a missing ancestor
		local function tail_covers_leaf()
			local cur = S.leaf and S.entries[S.leaf]
			local guard = 0
			while cur and guard < 1000000 do
				if cur.type == "compaction" then
					return cur.first_kept == nil or S.entries[cur.first_kept] ~= nil
				end
				if not cur.parent then
					return true -- reached the root
				end
				cur = S.entries[cur.parent]
				guard = guard + 1
			end
			return S.leaf == nil
		end

		-- Sandbox level per session (SPEC §5.9): a switch is written to the session log, applies
		-- from the next call and comes back on resume; a session without one uses the policy that
		-- was current before any session switched (the permissions plugin's default).
		local sandbox_base -- false = unconfined; nil = not captured yet
		local function sandbox_apply(mode)
			if sandbox_base == nil then
				sandbox_base = mare.proc.sandbox.current() or false
			end
			local target = mode or sandbox_base or nil
			local ok, pol = pcall(mare.proc.sandbox.set_current, target)
			if not ok then
				-- e.g. an extra root that no longer exists: fall back to the default, and say so
				ctx:log("warn", "sandbox mode not restored: " .. tostring(pol))
				pcall(mare.proc.sandbox.set_current, sandbox_base or nil)
				pol = mare.proc.sandbox.current()
			end
			ctx:emit("sandbox/changed", { policy = pol })
			return pol
		end

		local session_fork_all -- defined with the service below (fork of a locked session)
		local function load_file(path, known)
			-- one writer per session (SPEC §3.6): take the lock first — `open` validates the file,
			-- migrates an old format and repairs a torn tail under it — and only then read. A file
			-- locked elsewhere or damaged (a bad line that isn't a torn tail) is left untouched; the
			-- user chooses a read-only view or a fork.
			-- resuming the session that is open right now: release it first (a second open in this
			-- process is refused)
			if S.file and S.path == path then
				close_file()
			end
			local opened, f = pcall(mare.store.open, path)
			local fork_it, readonly, lenient = false, false, false
			if not opened then
				local msg = tostring(f)
				local here = msg:find("session is already open in this process", 1, true) ~= nil
				local locked = here or msg:find("session locked", 1, true) ~= nil
				local corrupt = msg:find("session file is corrupt", 1, true) ~= nil
				if not (locked or corrupt) then
					error(f, 0)
				end
				local hint = here and "this session is already open in this mare process (e.g. by a sub-agent)"
					or locked and "this session is open in another mare process"
					or ("this session file is damaged and was left untouched (" .. msg .. ")")
				if not mare.ui.connected() then
					error(hint .. ": fork it (/fork) or view it read-only from the TUI", 0)
				end
				local i = ui.select({
					title = hint,
					items = {
						{ label = "Fork into a new session", detail = "continue here with a copy" },
						{
							label = "View read-only",
							detail = corrupt and "unreadable lines are skipped; nothing is written"
								or "nothing is written; tools with side effects won't run",
						},
					},
				})
				if i == 1 then
					fork_it = true
				else
					readonly = true
				end
				lenient = corrupt
			end
			-- read backwards to the latest compaction only (SPEC §3.2.1): long sessions resume
			-- without parsing their whole history (a damaged file is read whole, leniently)
			local tail
			local skipped = 0
			-- lock-free reads (another writer, or a damaged file) are stat-checked: a file that keeps
			-- changing may still roll back its last batch (SPEC §3.6 part four)
			local stable = true
			if lenient then
				local all, nskipped, intact, st = mare.store.read(path, { lenient = true })
				skipped = nskipped or 0
				stable = st ~= false
				-- a fork copies only what comes before the first bad line (SPEC §3.6 part four)
				if fork_it and intact and intact < #all then
					all = table.move(all, 1, intact, 1, {})
				end
				local h = all[1]
				tail = { entries = all, partial = false, header = (h and h.type == "session") and h or nil }
			else
				tail = mare.store.read_from_compaction(path)
				stable = tail.stable ~= false
			end
			if not opened and not stable and fork_it then
				error(
					"this session is being written right now and its end may still change — fork it again in a moment",
					0
				)
			end
			local entries = tail.entries
			reset()
			S.path = path
			S.lenient = lenient or nil
			S.partial = tail.partial
			if tail.header and tail.header.id then
				S.id = tail.header.id
				S.parent_session = tail.header.parent_session
			end
			-- the session was recorded somewhere else (SPEC §3.6 part four): never switch silently;
			-- the recorded directory is kept in the file whatever is chosen
			local rec = tail.header and tail.header.cwd
			local last_to
			for _, e in ipairs(tail.entries or {}) do
				if e.type == "custom" and e.kind == "working-directory/change" and e.data then
					last_to = e.data.to
				end
			end
			S.resume_cwd = nil
			if type(rec) == "string" and rec ~= mare.cwd and not readonly then
				local st = mare.fs.stat(rec)
				local exists = st and st.kind == "dir"
				local mode = cfg.resume_cwd
				if mode == "ask" and mare.ui.connected() then
					local items = {}
					if exists then
						items[#items + 1] = { label = "Use the session's directory", detail = rec }
					end
					items[#items + 1] = { label = "Use the current directory", detail = mare.cwd }
					items[#items + 1] = { label = "View read-only", detail = "nothing is written" }
					local i = ui.select({
						title = exists and "This session was recorded in another directory"
							or ("This session's directory no longer exists: " .. rec),
						items = items,
					})
					local pick = items[i or #items].label
					if pick == "View read-only" then
						readonly = true
						if opened then
							S.file = nil
							opened = false
							pcall(function()
								f:close()
							end)
						end
					elseif pick == "Use the session's directory" then
						S.resume_cwd = rec
					end
				elseif mode == "session" and exists then
					S.resume_cwd = rec
				end
			end
			-- where the shell starts: the last recorded directory when resuming in the session's
			-- own directory (or when it was chosen), otherwise the launch directory
			S.shell_cwd = nil
			if rec == mare.cwd or S.resume_cwd then
				S.shell_cwd = last_to or S.resume_cwd
			end
			S.msg_count = known and known.messages or 0
			S.preview = known and known.preview or nil
			if not known then
				for _, e in ipairs(entries) do
					if e.type == "message" then
						S.msg_count = S.msg_count + 1
					end
				end
			end
			apply_entries(entries)
			-- The tail stops at the most recent compaction in *file order*, which need not be on
			-- the current leaf's path (e.g. a compaction on another branch). Check that the leaf's
			-- ancestry is complete back to a compaction on its own path (and that compaction's
			-- first kept entry); otherwise read the whole file.
			if S.partial and not tail_covers_leaf() then
				S.entries, S.list = {}, {}
				local all, _, _, st = mare.store.read(path)
				apply_entries(all)
				S.partial = false
				if st == false then
					stable = false
					if not opened and fork_it then
						error(
							"this session is being written right now and its end may still change — fork it again in a moment",
							0
						)
					end
				end
			end
			if not opened and not stable then
				-- the end still moved on the re-read: shown, but marked unstable (SPEC §3.6 part four)
				S.unstable = true
				if mare.ui.connected() then
					ui.notify(
						"Unstable: this session is being written right now — the read-only view may be incomplete",
						"warning"
					)
				end
			end
			if opened then
				S.file = f
			elseif readonly then
				S.readonly = true
			end
			ctx.agent:set_session_id(S.id)
			ctx.agent:set_tool_states(S.tool_states)
			if S.sandbox_mode or sandbox_base ~= nil then
				sandbox_apply(S.sandbox_mode)
			end
			-- the model / effort this branch last used (pi getSessionContextSettings): the latest model
			-- record made on the leaf's path. This session only — the saved default is untouched,
			-- and an explicit --model on the command line wins.
			if ctx.llm then
				local on_path = {}
				for _, e in ipairs(path_to(S.leaf)) do
					on_path[e.id] = true
				end
				local rec
				for i = #S.model_recs, 1, -1 do
					local m = S.model_recs[i]
					if m.at == nil or on_path[m.at] then
						rec = m
						break
					end
				end
				local src = mare.config_sources and (mare.config_sources() or {}).model
				if rec and not (src and src.layer == "cli") then
					restoring_model = true
					if rec.model then
						pcall(ctx.llm.set_model, ctx.llm, rec.model, { save = false })
					end
					if rec.effort then
						pcall(ctx.llm.set_effort, ctx.llm, rec.effort, { save = false })
					end
					restoring_model = false
				end
			end
			-- inputs queued when the process stopped (dsh inbox) run as follow-ups
			if S.queue and ((#(S.queue.steer or {}) + #(S.queue.follow or {})) > 0) then
				ctx.agent:set_queued(S.queue)
				if mare.ui.connected() then
					ui.notify("Restored queued messages from the last run — they run after your next prompt", "info")
				end
			end
			local msgs = context_for(S.leaf)
			ctx.agent:set_messages(msgs)
			-- a request that never got a reply (crash mid-request): the agent records `aborted`
			-- and retries it with the same request id (SPEC §3.6 part four)
			if S.pending_request and S.file and ctx.agent.set_pending_request then
				ctx.agent:set_pending_request(S.pending_request)
			end
			S.pending_request = nil
			changed("resume")
			ctx:emit("session/loaded", { messages = msgs, path = path, name = S.name, shell_cwd = S.shell_cwd })
			if ctx.agent:interrupted() and mare.ui.connected() then
				ui.notify("The last turn was interrupted — /continue resumes it from here", "warning")
			end
			-- never skip damaged records silently (unlike pi): say how many were left out
			if skipped > 0 then
				local what = fork_it and "the fork keeps only the history before the first damaged record"
					or "read-only view"
				if mare.ui.connected() then
					ui.notify(
						("Skipped %d damaged record%s — %s"):format(skipped, skipped == 1 and "" or "s", what),
						"warning"
					)
				end
				ctx:emit("session/damaged", { path = path, skipped = skipped, fork = fork_it })
			end
			if fork_it then
				return session_fork_all()
			end
			return msgs
		end

		local session = {}
		--- child(spec) -> handle: a sub-session (e.g. a sub-agent's conversation, SPEC §5.1/§5.12)
		--- stored as `<session dir>/agents/<run_id>/<seq>-<label>.jsonl` in the normal session
		--- format, written and locked through the same store. spec = {run_id, seq, label, meta?}.
		--- handle: {path, id, append(entry, opts), close()} — `append` takes ordinary entries
		--- (e.g. {type="message", message=...}); ids/parents are filled in.
		function session.child(_, caller, spec)
			assert(type(spec) == "table" and spec.run_id, "session:child needs run_id")
			local label = tostring(spec.label or "agent"):gsub("[^%w%-_.]", "-")
			local path = ("%s/agents/%s/%03d-%s.jsonl"):format(dir, spec.run_id, tonumber(spec.seq) or 0, label)
			local file = mare.store.open(path)
			local id = mare.crypto.uuid()
			file:append({
				type = "session",
				version = 2,
				id = id,
				cwd = mare.cwd,
				created = mare.task.now(),
				parent_session = S.id,
				run_id = spec.run_id,
				label = spec.label,
				meta = spec.meta,
			}, { sync = true })
			local last
			local h = { path = path, id = id }
			function h.append(entry, opts)
				entry.id = entry.id or mare.crypto.random_hex(8)
				entry.parent = entry.parent == nil and last or entry.parent
				entry.timestamp = entry.timestamp or mare.task.now()
				last = entry.id
				return file:append(entry, { sync = (opts and opts.sync) or entry.type == "message" })
			end
			function h.close()
				if file then
					file:flush()
					file = nil
				end
			end
			caller:on_dispose(h.close)
			return h
		end

		--- children(run_id?) -> { {path, run_id, name} } sub-session files (newest run first)
		function session.children(_, _, run_id)
			local out = {}
			local root = dir .. "/agents"
			local runs = run_id and { { name = run_id, kind = "dir" } } or mare.fs.list(root)
			for _, r in ipairs(runs or {}) do
				if r.kind == "dir" then
					for _, f in ipairs(mare.fs.list(root .. "/" .. r.name) or {}) do
						if f.name:match("%.jsonl$") then
							out[#out + 1] =
								{ path = root .. "/" .. r.name .. "/" .. f.name, run_id = r.name, name = f.name }
						end
					end
				end
			end
			table.sort(out, function(a, b)
				return a.path > b.path
			end)
			return out
		end

		-- render a session file's entries as one node (messages, tool calls with their results)
		local function transcript_node(entries)
			local items, results = {}, {}
			for _, e in ipairs(entries) do
				local m = e.type == "message" and e.message
				if m and m.role == "tool_result" then
					results[m.tool_call_id or ""] = m
				end
			end
			local function text_of(content)
				if type(content) == "string" then
					return content
				end
				local parts = {}
				for _, b in ipairs(content or {}) do
					if b.type == "text" then
						parts[#parts + 1] = b.text
					end
				end
				return table.concat(parts, "\n")
			end
			for _, e in ipairs(entries) do
				local m = e.type == "message" and e.message
				if m and m.role == "user" then
					items[#items + 1] = ui.UserMessage:render(text_of(m.content))
					items[#items + 1] = ui.Gap(1)
				elseif m and m.role == "assistant" then
					local t = text_of(m.content)
					if t ~= "" then
						items[#items + 1] = ui.Markdown(t)
						items[#items + 1] = ui.Gap(1)
					end
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" then
							local arg = ""
							for _, v in pairs(b.arguments or {}) do
								if type(v) == "string" then
									arg = v:gsub("\n.*", "…")
									break
								end
							end
							local r = results[b.id or ""]
							local state = r == nil and "running" or (r.is_error and "error" or "ok")
							items[#items + 1] = ui.ToolCall:header(b.name .. (arg ~= "" and (" " .. arg) or ""), state)
							if r then
								items[#items + 1] = ui.ToolCall:body(ui.Clip(ui.Paragraph(text_of(r.content)), 6, true))
							end
						end
					end
				elseif e.type == "compaction" then
					items[#items + 1] = ui.Notice:render("(earlier conversation compacted)", "info")
				end
			end
			if #items == 0 then
				items[1] = ui.Line({ ui.Span("(empty)"):hl("MareDim") })
			end
			return ui.Lines(items)
		end

		--- open_transcript(path, title?): show any session file — including one still being
		--- written (a running sub-agent) — in the full-screen transcript view, refreshed while open
		function session.open_transcript(_, _, path, title)
			title = title or (path:match("([^/]+)%.jsonl$") or path)
			local function show()
				-- a live file (a running sub-agent) may end in a half-written line; read-only view
				local ok, entries = pcall(mare.store.read, path, { lenient = true })
				ui.transcript(title, transcript_node(ok and entries or {}))
			end
			show()
			ctx:spawn(function()
				local last = mare.fs.stat(path)
				while true do
					mare.task.sleep(cfg.transcript_poll_ms)
					if ui.transcript_title() ~= title then
						return
					end
					local st = mare.fs.stat(path)
					if st and (not last or st.size ~= last.size or st.mtime ~= last.mtime) then
						last = st
						show()
					end
				end
			end)
		end

		function session.info(_, _)
			-- ephemeral (--no-session, SPEC §5.1): nothing is persisted, no crash recovery
			return {
				id = S.id,
				path = S.path,
				name = S.name,
				leaf = S.leaf,
				count = #S.list,
				ephemeral = (mare.args and mare.args.no_session) and true or nil,
				readonly = S.readonly or nil,
				-- read-only view of a file whose end still moved on the re-read (SPEC §3.6 part four)
				unstable = S.unstable or nil,
			}
		end
		--- files edited by tools in this session: { {path, old (string|false), new (string|false)} }
		--- old = content before the first edit, new = content now (Ctrl+R "session" scope)
		function session.file_changes(_, _)
			local out, seen = {}, {}
			for _, snap in ipairs(snapshots) do
				if not seen[snap.path] then
					seen[snap.path] = true
					local now = mare.fs.read(snap.path) or false
					if now ~= snap.content then
						out[#out + 1] = { path = snap.path, old = snap.content, new = now }
					end
				end
			end
			return out
		end
		function session.entries(_, _)
			ensure_full()
			return S.list
		end
		function session.path_to(_, _, leaf)
			ensure_full()
			return path_to(leaf or S.leaf)
		end
		function session.leaf(_, _)
			return S.leaf
		end
		function session.entry_id(_, _, msg)
			return S.ids[msg]
		end
		function session.load(_, _, path)
			return load_file(path)
		end
		function session.list(_, _, all)
			if all then
				local out = {}
				for _, d in ipairs(mare.fs.list(mare.store.root)) do
					if d.kind == "dir" then
						for _, s in ipairs(mare.store.list(mare.store.root .. "/" .. d.name)) do
							out[#out + 1] = s
						end
					end
				end
				table.sort(out, function(a, b)
					return a.mtime > b.mtime
				end)
				return out
			end
			return mare.store.list(dir)
		end
		function session.new(_, _)
			reset()
			if sandbox_base ~= nil then
				sandbox_apply(nil)
			end
			ctx.agent:set_messages({})
			changed("new")
			ctx:emit("session/new", { id = S.id, path = S.planned })
		end
		--- Move the leaf (tree navigation). Rebuilds the agent context.
		function session.set_leaf(_, _, id)
			S.leaf = id
			add({ type = "leaf", target = id })
			local msgs = context_for(id)
			ctx.agent:set_messages(msgs)
			ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name, navigated = true })
		end
		--- Every message of the live context is a session entry (so the context can be rebuilt from
		--- the log). Not true for messages a plugin or test put in with agent:set_messages.
		local function all_tracked(msgs)
			for _, m in ipairs(msgs) do
				if not S.ids[m] then
					return false
				end
			end
			return true
		end
		--- Record a compaction; returns the new context.
		--- append_compaction(...) -> new context | nil, err. The compaction is committed in memory
		--- (leaf moved) only after it was durably written.
		--- `extra` (SPEC §5.5.1 record): {method, range = {from_msg, to_msg}, tokens_after,
		--- preserved = {user messages kept verbatim}, remote = {provider, model, items}}
		function session.append_compaction(_, _, summary, first_kept_msg, tokens_before, details, extra)
			extra = extra or {}
			local live_msgs = ctx.agent:messages()
			local live_tracked = all_tracked(live_msgs)
			local id = new_id()
			local range = extra.range and { from = S.ids[extra.range[1]] or nil, to = S.ids[extra.range[2]] or nil }
				or nil
			local ok, err = add({
				type = "compaction",
				id = id,
				parent = S.leaf,
				summary = summary,
				details = details,
				first_kept = first_kept_msg and S.ids[first_kept_msg],
				tokens_before = tokens_before,
				tokens_after = extra.tokens_after,
				method = extra.method,
				range = range,
				preserved = extra.preserved,
				remote = extra.remote,
				timestamp = mare.task.now(),
			})
			if not ok then
				-- roll back: the entry is not on disk, so nothing may reference it
				S.entries[id] = nil
				for i = #S.list, 1, -1 do
					if S.list[i].id == id then
						table.remove(S.list, i)
						break
					end
				end
				return nil, "session write failed: " .. tostring(err)
			end
			S.leaf = id
			-- resume reads from the latest compaction: repeat the sandbox mode after it
			if S.sandbox_mode then
				add({ type = "custom", kind = "sandbox/mode", data = S.sandbox_mode, timestamp = mare.task.now() })
			end
			-- prunes of messages that are still in the context (kept after the cut)
			local live = {}
			local any = false
			for _, e in ipairs(path_to(id)) do
				if S.prunes[e.id] then
					live[e.id] = S.prunes[e.id]
					any = true
				end
			end
			if any then
				add({ type = "prune", targets = live, timestamp = mare.task.now() })
			end
			-- ... and the model / effort and the name, so a tail read still restores them
			local m = ctx.llm and ctx.llm:current()
			if m then
				add({ type = "model", model = m.ref, effort = ctx.llm:effort(), at = id })
			end
			if S.name then
				add({ type = "name", name = S.name })
			end
			-- integrity checkpoint (SPEC §3.6): the next open validates only what follows
			if S.file and S.file.checkpoint then
				local cok, cerr = pcall(S.file.checkpoint, S.file)
				if not cok then
					ctx:log("warn", "session checkpoint not recorded: " .. tostring(cerr))
				end
			end
			if live_tracked then
				return context_for(id)
			end
			-- the live context isn't all session entries: build it from what's there
			local new = context_for(id)
			local start
			for i, m in ipairs(live_msgs) do
				if m == first_kept_msg then
					start = i
					break
				end
			end
			if start then
				local head = {}
				for _, m in ipairs(new) do
					if m.compaction or m.preserved then
						head[#head + 1] = m
					end
				end
				for i = start, #live_msgs do
					head[#head + 1] = live_msgs[i]
				end
				new = head
			end
			return new
		end
		--- append_prune(map) -> new context | nil, err: replace the content of some messages (by
		--- message table) in the model's view, e.g. oversized old tool outputs cut to head/tail
		--- (dsh compaction-tool-result-pruner). Stored history is untouched; the prune entry is
		--- applied whenever the context is rebuilt.
		--- `meta` = {method = "prune"|"offload", tokens_before, tokens_after} (recorded with it)
		function session.append_prune(_, _, map, meta)
			meta = meta or {}
			local targets, n = {}, 0
			for msg, content in pairs(map) do
				local id = S.ids[msg]
				if id then
					targets[id] = content
					n = n + 1
				end
			end
			-- the replacement as seen live (also for messages that aren't session entries)
			local live = ctx.agent:messages()
			local function applied()
				local out = {}
				for _, m in ipairs(live) do
					local c = map[m]
					if c then
						local copy = table.copy(m)
						copy.content, copy.pruned = c, true
						S.ids[copy] = S.ids[m]
						out[#out + 1] = copy
					else
						out[#out + 1] = m
					end
				end
				return out
			end
			if n == 0 then
				return applied()
			end
			local ok, err = add({
				type = "prune",
				targets = targets,
				method = meta.method,
				tokens_before = meta.tokens_before,
				tokens_after = meta.tokens_after,
				timestamp = mare.task.now(),
			})
			if not ok then
				return nil, "session write failed: " .. tostring(err)
			end
			for id, c in pairs(targets) do
				S.prunes[id] = c
			end
			if all_tracked(live) then
				return context_for(S.leaf)
			end
			return applied()
		end
		--- id_of(msg) -> the session entry id of a message in the current context (nil when unknown)
		function session.id_of(_, _, msg)
			return S.ids[msg]
		end
		--- set_sandbox_mode(spec) -> policy | nil (unconfined): switch this session's sandbox policy
		--- (`mare.proc.sandbox.set_current` spec). Logged in the session, effective from the next
		--- call, restored on resume. Errors on an invalid spec (e.g. a bad extra root).
		function session.set_sandbox_mode(_, _, spec)
			if sandbox_base == nil then
				sandbox_base = mare.proc.sandbox.current() or false
			end
			local pol = mare.proc.sandbox.set_current(spec)
			S.sandbox_mode = pol or { level = "danger-full-access" }
			add(
				{ type = "custom", kind = "sandbox/mode", data = S.sandbox_mode, timestamp = mare.task.now() },
				S.file ~= nil
			)
			ctx:emit("sandbox/changed", { policy = pol })
			return pol
		end
		function session.set_name(_, _, name)
			S.name = name
			index_update({ title = name })
			add({ type = "name", name = name })
			ctx:emit("session/named", { name = name })
		end
		--- record(kind, data) -> true | nil, err: a plugin's own entry ({type="custom", kind, data}),
		--- outside the message tree (no id, the leaf does not move). Written only once the session
		--- file exists, so recording alone never creates a session.
		function session.record(_, _, kind, data)
			local e = { type = "custom", kind = kind, data = data, timestamp = mare.task.now() }
			return add(e, S.file ~= nil)
		end
		--- records(kind) -> data list of this kind among the loaded entries (file order)
		function session.records(_, _, kind)
			local out = {}
			for _, e in ipairs(S.list) do
				if e.type == "custom" and e.kind == kind then
					out[#out + 1] = e.data
				end
			end
			return out
		end
		--- Fork: new session containing the path up to (excluding) `before_id`.
		function session.fork(_, _, before_id, keep_all)
			ensure_full()
			local path = path_to(keep_all and S.leaf or (S.entries[before_id] and S.entries[before_id].parent))
			local old_name = S.name
			local parent_id = S.id
			reset()
			S.parent_session = parent_id
			for _, e in ipairs(path) do
				local c = table.copy(e)
				add(c, false)
				S.leaf = c.id
			end
			if old_name then
				S.name = old_name .. " (fork)"
				add({ type = "name", name = S.name }, false)
			end
			ensure_file()
			local msgs = context_for(S.leaf)
			ctx.agent:set_messages(msgs)
			changed("fork")
			ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name })
			return msgs
		end
		session_fork_all = function()
			return session.fork(session, ctx, nil, true)
		end

		-- persist every agent message on the current branch
		-- persistence barrier (SPEC §5.1): the agent asks before acting on a message (model
		-- request / tool run) and stops when the write fails — notifications can't fail
		ctx:on("agent/tool-state", function(ev)
			S.tool_states[ev.call_id] = { state = ev.state, side_effect = ev.side_effect, idempotent = ev.idempotent }
			local ok, err = add({
				type = "tool_state",
				call_id = ev.call_id,
				name = ev.name,
				state = ev.state,
				side_effect = ev.side_effect,
				idempotent = ev.idempotent,
				timestamp = mare.task.now(),
			}, nil, ev.durable)
			if not ok then
				return { error = "session write failed: " .. tostring(err) }
			end
			return true
		end)
		ctx:on("agent/persist", function(ev)
			local id = new_id()
			local e = { type = "message", id = id, parent = S.leaf, message = ev.message }
			S.ids[ev.message] = id
			local ok, err = add(e, nil, ev.durable)
			if not ok then
				return { error = "session write failed: " .. tostring(err) }
			end
			S.leaf = id
			S.msg_count = S.msg_count + 1
			if not S.preview and ev.message.role == "user" and not ev.message.compaction then
				for _, b in ipairs(ev.message.content or {}) do
					if b.type == "text" then
						S.preview = b.text
						break
					end
				end
			end
			-- the index follows the session from its first message (not only at agent/end), so a
			-- crash mid-run still leaves it resumable from /resume
			if ev.message.role == "user" and not ev.message.notification then
				index_update()
			end
			return true
		end)
		ctx:on("agent/end", function()
			index_update()
		end)
		-- request markers (SPEC §3.6 part four): written before every model request (durably), so a
		-- resume can tell a request that never got its reply; only markers, never partial replies
		for _, kind in ipairs({ "agent/request", "agent/request-end", "agent/request-aborted" }) do
			ctx:on(kind, function(ev)
				local data = { request_id = ev.request_id, attempt = ev.attempt }
				local ok, err = add(
					{ type = "custom", kind = kind, data = data, timestamp = mare.task.now() },
					S.file ~= nil,
					ev.durable
				)
				if not ok and S.file then
					return { error = "session write failed: " .. tostring(err) }
				end
				return true
			end)
		end
		-- queued inputs (steer / follow-up) are logged so a crash doesn't lose them (dsh inbox);
		-- written only once the session file exists
		ctx:on("agent/queue", function(q)
			S.queue = q
			add({ type = "custom", kind = "agent/queue", data = q, timestamp = mare.task.now() }, S.file ~= nil)
		end)
		ctx:on("llm/model-changed", function(ev)
			if S.file and ev.model and not restoring_model then
				add({ type = "model", model = ev.model.ref, effort = ev.effort, at = S.leaf })
			end
		end)

		ctx:provide("session", session)
		reset()

		local function resolve_resume(arg)
			if arg == "" then
				return nil
			end
			if mare.fs.exists(arg) then
				return mare.fs.resolve(arg)
			end
			for _, s in ipairs(mare.store.index_read()) do
				if s.id and string.sub(s.id, 1, #arg) == arg then
					return s.path
				end
				if s.path and string.find(s.path, arg, 1, true) then
					return s.path
				end
			end
			return nil
		end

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

		--- /resume picker: reads only the session index (one small file), never session files
		--- (SPEC §6.7; Codex rollout/list.rs idea without SQLite).
		local function index_list(all)
			local out = {}
			for _, e in ipairs(mare.store.index_read()) do
				if (all or e.cwd == mare.cwd) and e.path ~= S.path then
					out[#out + 1] = e
				end
			end
			return out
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

		local function delete_session(s)
			if
				not ui.confirm(
					("Delete session %q? This cannot be undone."):format(s.title or s.preview or s.id),
					false
				)
			then
				return
			end
			mare.fs.remove(s.path)
			-- sidecar: the session's lock file (SPEC §3.6)
			pcall(mare.fs.remove, s.path .. ".lock")
			mare.store.index_rebuild()
			ui.notify("Deleted session " .. string.sub(s.id or "?", -8))
		end

		--- the picker: grouped by day; the first rows toggle workspace/all and delete mode.
		--- `toggle` = function(all) re-opens with the other scope (nil: no toggle row).
		-- preview pane for a session row (multi-pane overlay, SPEC §6.3.1)
		local function session_preview(s)
			local meta = function(k, v)
				return ui.Line({ ui.Span(("%-9s"):format(k)):hl("MareDim"), ui.Span(tostring(v or "")) })
			end
			local items = {
				ui.Line({ ui.Span(s.title or s.preview or "(empty)"):hl("MareTitle") }),
				ui.Gap(1),
				meta("updated", relative_time(s.updated or 0)),
				meta("messages", s.messages or "?"),
				meta("id", string.sub(s.id or "?", -12)),
			}
			if s.cwd then
				items[#items + 1] = meta("cwd", s.cwd)
			end
			if s.labels then
				items[#items + 1] = meta("labels", table.concat(s.labels, ", "))
			end
			if s.preview and s.preview ~= s.title then
				items[#items + 1] = ui.Gap(1)
				items[#items + 1] = ui.Paragraph(ui.Line({ ui.Span(s.preview):hl("MareMuted") }))
			end
			return ui.Lines(items)
		end

		local function pick_from(list, title, all, toggle, deleting)
			-- one tab per scope (this workspace │ all) when the caller can switch scope
			local function build(l, show_cwd)
				local items, map = {}, {}
				local function row(item, action)
					items[#items + 1] = item
					map[#items] = action
				end
				if #l > 0 then
					row({
						label = deleting and "← Back to resuming" or "✕ Delete a session…",
						detail = deleting and "" or "pick one, then confirm",
					}, { delete_mode = true })
				end
				local group = nil
				for _, s in ipairs(l) do
					local g = day_group(s.updated or 0)
					if g ~= group then
						group = g
						row({ label = "── " .. g .. " ──" }, { header = true })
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
					if s.labels then
						detail = detail .. " · " .. table.concat(s.labels, ", ")
					end
					if show_cwd and s.cwd then
						detail = detail .. " · " .. s.cwd
					end
					row({
						label = (deleting and "✕ " or "  ") .. mare.text.trunc_width(label, 62),
						detail = detail .. " · " .. string.sub(s.id or "?", -8),
						preview = session_preview(s),
					}, { session = s })
				end
				return items, map
			end
			local maps, i, tab
			if toggle then
				local here = all and index_list(false) or list
				local everywhere = all and list or index_list(true)
				local hi, hm = build(here, false)
				local ai, am = build(everywhere, true)
				if #here == 0 and #everywhere == 0 then
					ui.notify("No sessions found")
					return
				end
				maps = { hm, am }
				i, tab = ui.select({
					title = deleting and (title .. " — choose one to delete") or title,
					tabs = {
						{ name = "This workspace", items = hi, selected = #hi > 1 and 3 or 1 },
						{ name = "All", items = ai, selected = #ai > 1 and 3 or 1 },
					},
					tab = all and 2 or 1,
				})
			else
				if #list == 0 then
					ui.notify("No sessions found")
					return
				end
				local items, map = build(list, all)
				maps = { map }
				i, tab = ui.select({
					title = deleting and (title .. " — choose one to delete") or title,
					items = items,
					selected = 3,
				})
			end
			local a = i and maps[tab or 1] and maps[tab or 1][i]
			local scope_all = toggle and tab == 2 or all
			if not a then
				return
			elseif a.header then
				return pick_from(
					scope_all and (toggle and index_list(true) or list) or list,
					title,
					scope_all,
					toggle,
					deleting
				)
			elseif a.delete_mode then
				if toggle then
					return pick_from(index_list(scope_all), title, scope_all, toggle, not deleting)
				end
				return pick_from(list, title, all, toggle, not deleting)
			elseif deleting then
				delete_session(a.session)
				if toggle then
					return toggle(scope_all)
				end
			else
				load_file(a.session.path, a.session)
			end
		end

		local function pick_session(all)
			pick_from(index_list(all), "Resume session (type to filter by name or first message)", all, pick_session)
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
			pick_from(hits, ("Sessions containing %q%s"):format(query, cancelled and " (stopped)" or ""), true)
		end

		--- paths a tool call may modify (edit / write / apply_patch / anything with a path arg)
		local function touched_paths(call)
			local a = call.arguments or {}
			local out = {}
			for _, k in ipairs({ "path", "file_path" }) do
				if type(a[k]) == "string" then
					out[#out + 1] = a[k]
				end
			end
			local patch = a.input or a.patch
			if type(patch) == "string" then
				for _, p in string.gmatch(patch, "%*%*%* (%a+) File: ([^\n]+)") do
					out[#out + 1] = (string.gsub(p, "%s+$", ""))
				end
				for p in string.gmatch(patch, "%*%*%* Move to: ([^\n]+)") do
					out[#out + 1] = (string.gsub(p, "%s+$", ""))
				end
			end
			return out
		end
		ctx:on("tool/before", function(call)
			if not turn_id or not call or call.name == "read" or call.name == "grep" or call.name == "ls" then
				return nil
			end
			for _, p in ipairs(touched_paths(call)) do
				local abs = mare.fs.resolve(p)
				local key = turn_id .. "\0" .. abs
				if not snapped[key] then
					snapped[key] = true
					local content = mare.fs.read(abs)
					snapshots[#snapshots + 1] = { turn = turn_id, path = abs, content = content or false }
				end
			end
			return nil
		end, { priority = 1000 })

		-- startup: --continue / --resume
		ctx:on("app/ready", function()
			local args = mare.args or {}
			if args.continue then
				local list = mare.store.list(dir)
				if list[1] then
					load_file(list[1].path)
				end
			elseif args.resume ~= nil then
				local p = resolve_resume(args.resume)
				if p then
					load_file(p)
				elseif ui.connected() then
					ctx:spawn(function()
						pick_session(false)
					end)
				end
			end
			ctx:emit("session/start", { id = S.id, path = S.path or S.planned, resumed = S.path ~= nil })
		end)

		if ctx.commands then
			local reg = function(n, d)
				ctx.commands:register(n, d)
			end
			local alias = function(n, target)
				if ctx.commands.alias then
					ctx.commands:alias(n, target)
				end
			end
			reg("new", {
				description = "Start a new session",
				run = function()
					if ctx.agent:busy() then
						ctx.agent:abort()
					end
					session.new(session, ctx)
					ui.clear()
				end,
			})
			reg("resume", {
				description = "Resume a session (/resume all · /resume search <text>)",
				run = function(args)
					ctx:spawn(function()
						local q = string.match(args, "^search%s+(.+)$")
						if q then
							search_sessions(q)
							return
						end
						if args ~= "" and args ~= "all" then
							local p = resolve_resume(args)
							if p then
								load_file(p)
							else
								ui.notify("No session matches " .. args, "warning")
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
				run = function()
					if ctx.agent:busy() then
						ui.notify("A turn is running — stop it first (Esc), then /retry", "warning")
						return
					end
					ensure_full()
					local last
					for _, e in ipairs(path_to(S.leaf)) do
						local m = e.type == "message" and e.message
						if
							m
							and m.role == "user"
							and not m.compaction
							and not m.turn_aborted
							and not m.notification
						then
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
					session.set_leaf(session, ctx, last.parent)
					ctx:emit("session/retry", { from = last.id })
					ctx:spawn(function()
						ctx.agent:prompt(table.concat(texts, "\n"), { images = #images > 0 and images or nil })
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
					session.set_name(session, ctx, args)
					ui.notify("Session named: " .. args)
				end,
			})

			local BRANCH_PROMPT = "The messages above are a branch of the conversation that the user is abandoning "
				.. "to continue from an earlier point. Summarize in a few bullet points what was tried, what was learned "
				.. "and what failed, so the new branch can benefit. Preserve exact file paths and error messages. Output only the summary."

			--- pi branch_summary: carry a short summary of the abandoned branch onto the new one.
			--- The summary goes through compact's windowed folding (same budget, nothing cut out of
			--- the middle, SPEC §5.5.1 part four) when the compact service is present.
			local function summarize_branch(msgs, from_id)
				if not ctx.llm then
					return
				end
				if mare.ui.connected() then
					mare.ui.working("Summarizing abandoned branch")
				end
				local okk, K = pcall(ctx.inject, ctx, "compact")
				local summary, ferr
				if okk and K and K.fold then
					summary, ferr = K:fold(msgs, {
						prompt = BRANCH_PROMPT,
						system = "You summarize coding session branches precisely.",
					})
				else
					local parts = {}
					for _, m in ipairs(msgs) do
						for _, b in ipairs(m.content or {}) do
							if b.type == "text" then
								parts[#parts + 1] = ("[%s]: %s"):format(m.role, b.text)
							elseif b.type == "tool_call" then
								parts[#parts + 1] = ("[%s tool call]: %s %s"):format(
									m.role,
									b.name,
									mare.json.encode(b.arguments or {})
								)
							end
						end
					end
					local res = ctx.llm:complete({
						system = "You summarize coding session branches precisely.",
						messages = {
							{
								role = "user",
								content = {
									{
										type = "text",
										text = "<conversation>\n"
											.. table.concat(parts, "\n\n")
											.. "\n</conversation>\n\n"
											.. BRANCH_PROMPT,
									},
								},
							},
						},
						tools = {},
						cache = false,
					})
					if res.stop_reason == "error" then
						ferr = tostring(res.error)
					else
						summary = ctx.llm:text_of(res)
					end
				end
				if mare.ui.connected() then
					mare.ui.working(nil)
				end
				if not summary then
					ui.notify("Branch summary failed: " .. tostring(ferr), "warning")
					return
				end
				if summary == "" then
					return
				end
				-- its own entry (pi branch_summary): where it came from and the files it touched,
				-- accumulated from earlier branch summaries on the abandoned path
				local files, seen = {}, {}
				for _, m in ipairs(msgs) do
					for _, f in ipairs(m.files or {}) do
						if not seen[f] then
							seen[f] = true
							files[#files + 1] = f
						end
					end
				end
				for _, m in ipairs(msgs) do
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" then
							for _, f in ipairs(touched_paths(b)) do
								if not seen[f] then
									seen[f] = true
									files[#files + 1] = f
								end
							end
						end
					end
				end
				local id = new_id()
				local ok, err = add({
					type = "branch_summary",
					id = id,
					parent = S.leaf,
					from_id = from_id,
					summary = summary,
					files = files,
					timestamp = mare.task.now(),
				})
				if not ok then
					S.entries[id] = nil
					ui.notify("Branch summary not saved: " .. tostring(err), "warning")
					return
				end
				S.leaf = id
				ctx.agent:set_messages(context_for(S.leaf))
			end

			local function user_text(m)
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" then
						return b.text
					end
				end
				return ""
			end

			-- all user messages across every branch, in file order
			local function user_entries()
				local out = {}
				for _, e in ipairs(S.list) do
					if e.type == "message" and e.message.role == "user" and not e.message.compaction then
						out[#out + 1] = e
					end
				end
				return out
			end

			local function depth(e)
				local d, cur = 0, e
				while cur and cur.parent do
					d = d + 1
					cur = S.entries[cur.parent]
				end
				return d
			end

			-- /undo [count] (alias /rewind): go back to before one of your recent prompts and put
			-- its text in the editor (Kimi /undo, Claude Code rewind / double-Esc). Files are not
			-- reverted. Prompts before the last compaction cannot be undone.
			--- restore files edited at or after prompt `e` to their content before that prompt
			local function restore_files(e)
				-- turns from e onwards on the current branch
				local after, seen = {}, false
				for _, x in ipairs(path_to(S.leaf)) do
					if x == e then
						seen = true
					end
					if seen and x.type == "message" and x.message.role == "user" then
						after[x.id] = true
					end
				end
				local restored, first = 0, {}
				for _, snap in ipairs(snapshots) do
					if after[snap.turn] and not first[snap.path] then
						first[snap.path] = true
						if snap.content == false then
							mare.fs.remove(snap.path)
						else
							mare.fs.write(snap.path, snap.content)
						end
						restored = restored + 1
					end
				end
				return restored
			end

			local function rewind_to(e)
				local mode = "session"
				local has_files = false
				for _, snap in ipairs(snapshots) do
					if snap.turn then
						has_files = true
						break
					end
				end
				if has_files then
					local i = ui.select({
						title = "Rewind",
						items = {
							{ label = "Restore files and session", detail = "undo file edits made since that prompt" },
							{ label = "Session only", detail = "keep files as they are" },
						},
					})
					if not i then
						return
					end
					mode = i == 1 and "files" or "session"
				end
				if mode == "files" then
					local n = restore_files(e)
					ui.notify(("Restored %d file%s"):format(n, n == 1 and "" or "s"))
				end
				session.set_leaf(session, ctx, e.parent)
				ui.set_editor(user_text(e.message))
			end
			reg("undo", {
				description = "Undo recent prompts (/undo [count]); the prompt goes back to the editor",
				run = function(args)
					ensure_full()
					ctx:spawn(function()
						if ctx.agent and ctx.agent:busy() then
							ui.notify("Wait for the current turn to finish (Esc to interrupt)", "warning")
							return
						end
						local list = {}
						for _, e in ipairs(path_to(S.leaf)) do
							if
								e.type == "message"
								and e.message.role == "user"
								and not e.message.compaction
								and not string.find(user_text(e.message), "^<bash command=")
							then
								list[#list + 1] = e
							elseif e.type == "compaction" then
								list = {}
							end
						end
						if #list == 0 then
							ui.notify("Nothing to undo")
							return
						end
						local n = tonumber(args)
						if n then
							rewind_to(list[math.max(1, #list - math.floor(n) + 1)])
							return
						end
						local items = {}
						for i = #list, 1, -1 do
							items[#items + 1] = {
								label = mare.text.trunc_width(
									(string.gsub(user_text(list[i].message), "%s+", " ")),
									70
								),
								detail = (#list - i + 1) .. " back",
							}
						end
						local i = ui.select({ title = "Undo to before which prompt?", items = items })
						if i then
							rewind_to(list[#list - i + 1])
						end
					end)
				end,
			})
			alias("rewind", "undo")

			reg("tree", {
				description = "Navigate the session tree (branch from any earlier message)",
				run = function()
					ensure_full()
					ctx:spawn(function()
						local list = user_entries()
						if #list == 0 then
							ui.notify("Nothing to navigate yet")
							return
						end
						local on_path = {}
						for _, e in ipairs(path_to(S.leaf)) do
							on_path[e.id] = true
						end
						local items = {}
						for i, e in ipairs(list) do
							local mark = on_path[e.id] and "● " or "○ "
							local indent = string.rep(" ", math.min(12, math.floor(depth(e) / 2)))
							local lab = S.labels[e.id] and ("  [" .. S.labels[e.id] .. "]") or ""
							items[i] = {
								label = indent .. mark .. mare.text.trunc_width(
									(string.gsub(user_text(e.message), "%s+", " ")),
									70
								) .. lab,
							}
						end
						local i = ui.select({
							title = "Session tree — pick a message to branch from (its text goes to the editor)",
							items = items,
							selected = #items,
						})
						if not i then
							return
						end
						local e = list[i]
						-- the part of the current branch we are leaving (not shared with the new position)
						local keep = {}
						for _, x in ipairs(path_to(e.parent)) do
							keep[x.id] = true
						end
						local abandoned = {}
						for _, x in ipairs(path_to(S.leaf)) do
							if not keep[x.id] and x.type == "message" then
								abandoned[#abandoned + 1] = x.message
							end
						end
						local from_leaf = S.leaf
						session.set_leaf(session, ctx, e.parent)
						ui.set_editor(user_text(e.message))
						if #abandoned > 0 and cfg.branch_summary ~= false then
							summarize_branch(abandoned, from_leaf)
						end
					end)
				end,
			})
			reg("fork", {
				description = "Fork into a new session from an earlier message",
				run = function()
					ensure_full()
					ctx:spawn(function()
						local path = path_to(S.leaf)
						local list = {}
						for _, e in ipairs(path) do
							if e.type == "message" and e.message.role == "user" then
								list[#list + 1] = e
							end
						end
						if #list == 0 then
							ui.notify("Nothing to fork yet")
							return
						end
						local items = {}
						for i, e in ipairs(list) do
							items[i] = mare.text.trunc_width((string.gsub(user_text(e.message), "%s+", " ")), 76)
						end
						local i = ui.select({ title = "Fork from message", items = items, selected = #items })
						if not i then
							return
						end
						session.fork(session, ctx, list[i].id)
						ui.set_editor(user_text(list[i].message))
						ui.notify("Forked to new session")
					end)
				end,
			})
			reg("clone", {
				description = "Duplicate this session into a new one",
				run = function()
					ensure_full()
					session.fork(session, ctx, nil, true)
					ui.notify("Cloned session")
				end,
			})
			reg("label", {
				description = "Label the current point in the session tree (/label <text>; empty clears)",
				run = function(args)
					if not S.leaf then
						ui.notify("Nothing to label yet")
						return
					end
					S.labels[S.leaf] = args ~= "" and args or nil
					add({ type = "label", target = S.leaf, label = args })
					index_update()
					ui.notify(args ~= "" and ("Labeled: " .. args) or "Label cleared")
				end,
			})
			reg("archive", {
				description = "Archive this session and start a new one",
				run = function()
					if not S.path or not mare.fs.exists(S.path) then
						ui.notify("Nothing saved to archive")
						return
					end
					local adir = dir .. "/archive"
					mare.fs.mkdir(adir)
					local name = string.match(S.path, "([^/]+)$")
					index_update({ deleted = true, archived = adir .. "/" .. name })
					mare.fs.rename(S.path, adir .. "/" .. name)
					if ctx.agent:busy() then
						ctx.agent:abort()
					end
					session.new(session, ctx)
					ui.clear()
					ui.notify("Archived " .. name)
				end,
			})
			reg("delete", {
				description = "Delete this session file and start a new one",
				run = function()
					ctx:spawn(function()
						if not S.path or not mare.fs.exists(S.path) then
							ui.notify("Nothing saved to delete")
							return
						end
						if not ui.confirm("Delete this session permanently?", false) then
							return
						end
						local p = S.path
						if ctx.agent:busy() then
							ctx.agent:abort()
						end
						index_update({ deleted = true })
						close_file()
						-- the session, its lock and its migration backup (SPEC §3.6 part four)
						for _, f in ipairs(mare.store.files(p)) do
							pcall(mare.fs.remove, f)
						end
						session.new(session, ctx)
						ui.clear()
						ui.notify("Deleted session")
					end)
				end,
			})
			reg("continue", {
				description = "Continue an interrupted turn (after a crash or kill)",
				run = function()
					ctx:spawn(function()
						local res = ctx.agent:continue()
						if res and res.error == "nothing to continue" then
							ui.notify("Nothing to continue: the last turn completed", "info")
						end
					end)
				end,
			})
			reg("session", {
				description = "Show session info",
				run = function()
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
	end,
}
