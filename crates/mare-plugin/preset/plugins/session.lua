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
--   {type="state", state="running"|"closed"}   written when a writer opens / cleanly closes the
--      file: a resume that finds no "closed" after the last "running" follows a crash (SPEC §3.6
--      part four; pi counts only real crashes, never a clean shutdown — no pid check, pids recycle)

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
			-- 16 hex chars (64 bits), retried on a collision with a loaded entry (pi generateId).
			-- A resumed session may have loaded only its tail, so the check can't see older
			-- entries: the id space has to make a collision (and the parent cycle it could
			-- create) negligible on its own
			for _ = 1, 16 do
				local id = mare.crypto.random_hex(8)
				if not S.entries[id] then
					return id
				end
			end
			return mare.crypto.random_hex(16)
		end

		--- release the open session file now (lock + in-process registry: a second open of the same
		--- session in this process is refused while a handle is open — SPEC §3.6 part four)
		local function close_file()
			local f = S.file
			S.file = nil
			if f and f.close then
				-- a clean close (SPEC §3.6 part four): a resume tells it from a crash
				pcall(f.append, f, { type = "state", state = "closed", timestamp = mare.task.now() }, { sync = true })
				pcall(f.close, f)
			end
		end
		ctx:on_dispose(close_file)

		local function reset()
			close_file()
			S.unstable = nil
			-- a new or loaded session ends a startup -c / --resume failure (the TUI unblocks)
			S.resume_error = nil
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
			S.last_state = nil -- the last {type="state"} record read: "running" | "closed"
			S.crashed = nil -- the run that wrote this session last ended without a clean close
			S.parent_session = nil
			S.created = mare.task.now()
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

		local stored_form -- below: the entry as written (images moved to attachment files)
		local function ensure_file()
			if S.readonly then
				error("session is open read-only (another process is writing it)", 0)
			end
			if S.file or disabled then
				return
			end
			local f = mare.store.open(S.planned)
			-- the header and the entries so far go in as one synced batch; if that fails the
			-- handle (and its lock) is released at once and nothing refers to the file
			local batch = {
				{
					type = "session",
					version = 2,
					id = S.id,
					cwd = mare.cwd,
					created = S.created or mare.task.now(),
					parent_session = S.parent_session,
				},
			}
			S.path = S.planned -- attachments of copied (forked) entries go next to it
			for _, e in ipairs(S.list) do
				batch[#batch + 1] = stored_form(e)
			end
			batch[#batch + 1] = { type = "state", state = "running", timestamp = mare.task.now() }
			local ok, err = pcall(f.append_batch, f, batch, { sync = true })
			if not ok then
				S.path = nil
				pcall(f.close, f)
				error(err, 0)
			end
			S.file = f
		end

		--- add(entry, persist) -> true | nil, err. Each entry is written exactly once: the first
		--- write creates the file with the header + earlier (unpersisted) entries, then appends this one.
		-- in-memory record of each file's content before this session first edited it (the
		-- "session" scope of the Ctrl+R review page); /rewind uses core's snapshot journal instead
		local turn_id = nil -- id of the latest user prompt
		local snapshots = {} -- { {turn = id, path = abs, content = string|false} } in order
		local snapped = {} -- turn .. "\0" .. path -> true

		-- pasted images live in `<session>.attachments/` next to the session file, referenced by
		-- path from the JSONL instead of inlined, and are deleted with the session (SPEC §3.3.1)
		local IMG_EXT =
			{ ["image/png"] = "png", ["image/jpeg"] = "jpg", ["image/gif"] = "gif", ["image/webp"] = "webp" }
		local function attachments_dir()
			return S.path and ((S.path:gsub("%.jsonl$", "")) .. ".attachments") or nil
		end
		--- the entry as written: user-message image data moved to attachment files (the in-memory
		--- entry keeps its data); unchanged when there's nothing to move or no session file
		stored_form = function(entry)
			local m = entry.type == "message" and entry.message
			if not (m and m.role == "user" and type(m.content) == "table") then
				return entry
			end
			local dir = attachments_dir()
			if not dir then
				return entry
			end
			local content, moved = {}, false
			for i, b in ipairs(m.content) do
				content[i] = b
				if b.type == "image" and type(b.data) == "string" and b.data ~= "" then
					local bytes = mare.crypto.base64_decode(b.data)
					local name = mare.crypto.sha256(bytes):sub(1, 16) .. "." .. (IMG_EXT[b.mime or ""] or "bin")
					local path = dir .. "/" .. name
					if mare.fs.exists(path) or mare.fs.write(path, bytes, { mode = 384 }) then
						local c = {}
						for k, v in pairs(b) do
							c[k] = v
						end
						c.data, c.attachment = nil, name
						content[i], moved = c, true
					end
				end
			end
			if not moved then
				return entry
			end
			local msg = {}
			for k, v in pairs(m) do
				msg[k] = v
			end
			msg.content = content
			local e = {}
			for k, v in pairs(entry) do
				e[k] = v
			end
			e.message = msg
			return e
		end
		--- an entry read back: attachment references get their image data again
		local function hydrate(entry)
			local m = entry.type == "message" and entry.message
			if not (m and type(m.content) == "table") then
				return
			end
			local dir = attachments_dir()
			for _, b in ipairs(m.content) do
				if b.type == "image" and b.attachment and not b.data and dir then
					local bytes = mare.fs.read(dir .. "/" .. b.attachment)
					if bytes then
						b.data = mare.crypto.base64_encode(bytes)
					else
						-- the file is gone: say so instead of sending an empty image
						b.type, b.text = "text", "[image attachment missing: " .. b.attachment .. "]"
					end
				end
			end
		end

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
			-- a read-only view keeps what happens in memory only (/fork carries it into a new
			-- session): nothing is written, and no write error per record either
			if S.readonly then
				table.insert(S.list, entry)
				return true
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
				local ok, err = pcall(S.file.append, S.file, stored_form(entry), { sync = durable })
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
			local rev = {}
			local seen = {}
			local cur = leaf and S.entries[leaf]
			while cur do
				if seen[cur] then
					-- a parent cycle (e.g. an id collision in an old 8-hex-char session): stop
					-- here and say so instead of looping or silently cutting the path
					ctx:log("warn", "session tree has a parent cycle at entry " .. tostring(cur.id))
					break
				end
				seen[cur] = true
				rev[#rev + 1] = cur
				cur = cur.parent and S.entries[cur.parent]
			end
			local out = {}
			for i = #rev, 1, -1 do
				out[#out + 1] = rev[i]
			end
			return out
		end

		local function branch_summary_message(e)
			return {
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
				files = e.files,
			}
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
					local m = branch_summary_message(e)
					S.ids[m] = e.id
					msgs[#msgs + 1] = m
				end
			end
			return msgs
		end

		--- Messages and earlier branch summaries left behind when moving to another leaf.
		local function abandoned_messages(target)
			local keep = {}
			for _, e in ipairs(path_to(target)) do
				keep[e.id] = true
			end
			local messages = {}
			for _, e in ipairs(path_to(S.leaf)) do
				if not keep[e.id] then
					if e.type == "message" then
						messages[#messages + 1] = e.message
					elseif e.type == "branch_summary" then
						messages[#messages + 1] = branch_summary_message(e)
					end
				end
			end
			return messages
		end

		--- Bring the session's index row up to date (what /resume reads; never the session
		--- files). Called after appending: every field comes from the file itself (SPEC §6.7),
		--- the row only records where this process runs. A failure is logged, never fatal:
		--- the next reconcile repairs the row from the file.
		local function index_update()
			if disabled or not S.path or S.readonly then
				return
			end
			local e = { id = S.id, path = S.path, cwd = mare.cwd }
			ctx:spawn(function()
				local ok, err = pcall(mare.store.index_append, e)
				if not ok then
					ctx:log("warn", "session index not updated: " .. tostring(err))
				end
			end)
		end

		local function apply_entries(entries)
			for _, e in ipairs(entries) do
				hydrate(e)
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
				elseif e.type == "state" then
					-- open / clean-close markers: never part of the tree or copied into a fork
					S.last_state = e.state
					goto next_entry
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
				::next_entry::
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
		local load_opened -- the rest of load_file, once the open was tried
		local function load_file(path, known)
			-- one writer per session (SPEC §3.6): take the lock first — `open` validates the file,
			-- migrates an old format and repairs a torn tail under it — and only then read. A file
			-- locked elsewhere or damaged (a bad line that isn't a torn tail) is left untouched; the
			-- user chooses a read-only view or a fork.
			-- --no-session (and a child agent) persist nothing (SPEC §5.1): `open` would take the
			-- lock, repair or migrate the file and the session would then append to it — refused
			-- before anything touches the file
			if disabled then
				error(
					mare.mode == "child" and "a child agent doesn't resume sessions"
						or "--no-session: sessions are neither resumed nor written",
					0
				)
			end
			-- resuming the session that is open right now: release it first (a second open in this
			-- process is refused)
			if S.file and S.path == path then
				close_file()
			end
			-- `existing`: a path that no longer exists is an error, never a new headerless session
			local opened, f = pcall(mare.store.open, path, { existing = true })
			-- anything failing between taking the lock and handing the handle to S.file releases
			-- it now, not whenever the GC collects it (dsh lease.ts)
			local res = table.pack(pcall(load_opened, path, known, opened, f))
			if not res[1] then
				if opened and f and S.file ~= f then
					pcall(f.close, f)
				end
				error(res[2], 0)
			end
			return table.unpack(res, 2, res.n)
		end
		load_opened = function(path, known, opened, f)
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
				S.created = tail.header.created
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
				if not exists and not S.resume_cwd and not readonly then
					-- never fall back silently (pi session-cwd.ts): say where it runs instead
					local note = ("the session's directory %s no longer exists; continuing in %s"):format(rec, mare.cwd)
					ctx:log("warn", note)
					if not mare.ui.connected() then
						io.stderr:write("mare: " .. note .. "\n")
					end
				end
			end
			-- where the shell starts: the last recorded directory when resuming in the session's
			-- own directory (or when it was chosen), otherwise the launch directory — and only
			-- while that directory still exists
			S.shell_cwd = nil
			if rec == mare.cwd or S.resume_cwd then
				S.shell_cwd = last_to or S.resume_cwd
				local st = S.shell_cwd and mare.fs.stat(S.shell_cwd)
				if S.shell_cwd and not (st and st.kind == "dir") then
					local note = ("the shell's last directory %s no longer exists; it starts in %s"):format(
						S.shell_cwd,
						S.resume_cwd or mare.cwd
					)
					ctx:log("warn", note)
					if not mare.ui.connected() then
						io.stderr:write("mare: " .. note .. "\n")
					end
					S.shell_cwd = S.resume_cwd
				end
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
				-- no clean close after the last open: that run crashed or was killed (an older
				-- file without markers counts as one too — it can't prove otherwise)
				S.crashed = S.last_state ~= "closed" or nil
				local okm, merr = pcall(f.append, f, { type = "state", state = "running", timestamp = mare.task.now() })
				if not okm then
					ctx:log("warn", "session open marker not written: " .. tostring(merr))
				end
			elseif readonly then
				S.readonly = true
				if mare.ui.connected() then
					ui.notify(require("session.readonly")().notice, "info")
				end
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
				-- after a clean close the request was stopped, not crashed: it isn't counted
				ctx.agent:set_pending_request(S.pending_request, { clean = not S.crashed })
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
				-- release the lock and the in-process registry entry now (flush + checkpoint), not
				-- when the GC collects the handle
				local f = file
				file = nil
				if f then
					pcall(f.close, f)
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
				-- where the file is (or will be, from the first message on): fixed per session,
				-- so files kept next to it (snapshot journal) can be placed before it exists
				planned = (not disabled) and (S.path or S.planned) or nil,
				name = S.name,
				leaf = S.leaf,
				count = #S.list,
				ephemeral = (mare.args and mare.args.no_session) and true or nil,
				readonly = S.readonly or nil,
				-- read-only view of a file whose end still moved on the re-read (SPEC §3.6 part four)
				unstable = S.unstable or nil,
				-- the run that last wrote this (resumed) session ended without a clean close
				crashed = S.crashed,
				-- why -c / --resume found nothing to resume (headless exits 1 on it, SPEC §5.3.2)
				resume_error = S.resume_error,
			}
		end
		--- available() -> true | false, why: whether the session store can be used now (the
		--- commands' "session" availability). Not under --no-session (nothing is persisted or
		--- resumed, SPEC §5.1), not in a child agent (its sub-session belongs to the parent run)
		--- and not while session writes are failing (switching would drop the records still
		--- waiting to be written, SPEC §3.6 part four)
		function session.available(_, _)
			if mare.mode == "child" then
				return false, "in a child agent"
			end
			if disabled then
				return false, "without a saved session (--no-session)"
			end
			local ok, err = pcall(ctx.agent.persist_error, ctx.agent)
			if ok and err then
				return false, "while session writes are failing"
			end
			return true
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
		--- set_leaf(id) -> new context | nil, err. `id` must be an entry of this session (nil: the
		--- root, before the first message); the leaf moves only once the move is written (pi
		--- branch() throws on an unknown id).
		function session.set_leaf(_, _, id)
			if id ~= nil and not S.entries[id] then
				ensure_full()
			end
			if id ~= nil and not S.entries[id] then
				return nil, "no such session entry: " .. tostring(id)
			end
			local ok, err = add({ type = "leaf", target = id })
			if not ok then
				return nil, "session write failed: " .. tostring(err)
			end
			S.leaf = id
			local msgs = context_for(id)
			ctx.agent:set_messages(msgs)
			ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name, navigated = true })
			return msgs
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
		--- set_name(name) -> true | nil, err. Written before it takes effect; a session without a
		--- file yet keeps it for the first write (naming alone never creates a session).
		function session.set_name(_, _, name)
			local ok, err = add({ type = "name", name = name }, S.file ~= nil)
			if not ok then
				return nil, "session write failed: " .. tostring(err)
			end
			S.name = name
			index_update()
			ctx:emit("session/named", { name = name })
			return true
		end
		--- record(kind, data) -> true | nil, err: a plugin's own entry ({type="custom", kind, data}),
		--- outside the message tree (no id, the leaf does not move). Written only once the session
		--- file exists, so recording alone never creates a session.
		function session.record(_, _, kind, data)
			-- approval records pass the unified redactor before they're written (SPEC §3.3.1)
			if type(kind) == "string" and (kind:find("^permission/") or kind:find("^approval/")) then
				data = mare.text.redact(data)
			end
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
		--- What belongs to the copied entries goes with them (pi createBranchedSession,
		--- labels.test.ts): their labels, prunes (a pruned output stays pruned), the model record
		--- of the path and the sandbox mode; the message count and preview follow the copy.
		function session.fork(_, _, before_id, keep_all, opts)
			opts = opts or {}
			if
				opts.id
				and not (type(opts.id) == "string" and opts.id:match("^[%w%-_]+$") and #opts.id >= 8 and #opts.id <= 64)
			then
				error(("session id %q: use 8-64 letters, digits, - or _"):format(tostring(opts.id)), 0)
			end
			ensure_full()
			local path = path_to(keep_all and S.leaf or (S.entries[before_id] and S.entries[before_id].parent))
			local old_name = S.name
			local parent_id = S.id
			local on_path = {}
			for _, e in ipairs(path) do
				on_path[e.id] = true
			end
			local labels, prunes, any_prune = {}, {}, false
			for id, l in pairs(S.labels) do
				if on_path[id] then
					labels[id] = l
				end
			end
			for id, c in pairs(S.prunes) do
				if on_path[id] then
					prunes[id], any_prune = c, true
				end
			end
			local model_rec
			for i = #S.model_recs, 1, -1 do
				local m = S.model_recs[i]
				if m.at == nil or on_path[m.at] then
					model_rec = m
					break
				end
			end
			local sandbox = S.sandbox_mode
			reset()
			if opts.id then
				S.id = opts.id
				S.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(S.id, -8))
				ctx.agent:set_session_id(S.id)
			end
			S.parent_session = parent_id
			local count, preview = 0, nil
			for _, e in ipairs(path) do
				local c = table.copy(e)
				add(c, false)
				S.leaf = c.id
				local m = c.type == "message" and c.message
				if m then
					count = count + 1
					if not preview and m.role == "user" and not m.compaction and not m.notification then
						for _, b in ipairs(m.content or {}) do
							if b.type == "text" then
								preview = b.text
								break
							end
						end
					end
				end
			end
			local now = mare.task.now()
			for id, l in pairs(labels) do
				S.labels[id] = l
				add({ type = "label", target = id, label = l, timestamp = now }, false)
			end
			if any_prune then
				for id, c in pairs(prunes) do
					S.prunes[id] = c
				end
				add({ type = "prune", targets = prunes, timestamp = now }, false)
			end
			if model_rec then
				local m = table.copy(model_rec)
				S.model_recs[1] = m
				add(m, false)
			end
			if sandbox then
				S.sandbox_mode = sandbox
				add({ type = "custom", kind = "sandbox/mode", data = sandbox, timestamp = now }, false)
			end
			S.msg_count, S.preview = count, preview
			local name = opts.name or (old_name and (old_name .. " (fork)"))
			if name then
				S.name = name
				add({ type = "name", name = S.name }, false)
			end
			ensure_file()
			index_update()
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
			local e = { type = "message", id = id, parent = S.leaf, message = ev.message, timestamp = mare.task.now() }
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
				local ok, err = add({ type = "model", model = ev.model.ref, effort = ev.effort, at = S.leaf })
				if not ok then
					-- not fatal (the next resume picks the default model), but never silent
					ctx:log("warn", "model switch not recorded in the session: " .. tostring(err))
				end
			end
		end)

		ctx:provide("session", session)
		reset()

		--- first text block of a message
		local function msg_text(m)
			if type(m.content) == "string" then
				return m.content
			end
			for _, b in ipairs(m.content or {}) do
				if b.type == "text" then
					return b.text
				end
			end
			return ""
		end

		--- user entries that aren't the user's own prompts: `!` shell commands, notifications,
		--- interrupt markers, compaction summaries (hidden from /tree, /fork, /undo)
		local function own_prompt(m)
			return m.role == "user"
				and not m.compaction
				and not m.notification
				and not m.turn_aborted
				and not m.branch_summary
				and not string.find(msg_text(m), "^<bash command=")
		end

		local after_pick -- set below; the browser can only call it after startup completes
		local browser
		local refresher -- the index/file reconcile, shared by startup and the pickers
		local function index_refresh()
			refresher = refresher or require("session.refresh")(ctx)
			return refresher
		end
		local function session_browser()
			if not browser then
				browser = require("session.browser")({
					ctx = ctx,
					refresh = index_refresh(),
					state = S,
					dir = dir,
					msg_text = msg_text,
					own_prompt = own_prompt,
					after_pick = function(...)
						return after_pick(...)
					end,
				})
			end
			return browser
		end
		local function relative_time(...)
			return session_browser().relative_time(...)
		end
		local function index_list(...)
			return session_browser().index_list(...)
		end
		local function resolve_resume(...)
			return session_browser().resolve_resume(...)
		end
		local function delete_files(...)
			return session_browser().delete_files(...)
		end
		local function refuse_busy(...)
			return session_browser().refuse_busy(...)
		end
		local function pick_session(...)
			return session_browser().pick_session(...)
		end
		local function search_sessions(...)
			return session_browser().search_sessions(...)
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
		-- a read-only view refuses tools with side effects (they'd change files or the world while
		-- nothing records that they ran); read-only tools still run
		ctx:on("tool/before", function(_, info)
			if S.readonly then
				return require("session.readonly")().vote(info)
			end
			return nil
		end)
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

		after_pick = function(s, opts)
			load_file(s.path, s)
			-- --fork-session: continue in a copy (a session that had to be forked anyway already is)
			if opts and opts.fork and S.path == s.path then
				session.fork(session, ctx, nil, true, opts.fork)
			end
		end

		--- start a new session with a given id (--session-id); refused when one exists
		local function use_id(id)
			if type(id) ~= "string" or not id:match("^[%w%-_]+$") or #id < 8 or #id > 64 then
				return nil, ("--session-id %q: use 8-64 letters, digits, - or _ (e.g. a UUID)"):format(tostring(id))
			end
			if #mare.store.index_read({ id = id, kind = "any", archived = "any" }) > 0 then
				return nil, ("a session with id %s already exists — resume it with --resume %s"):format(id, id)
			end
			S.id = id
			S.planned = ("%s/%s_%s.jsonl"):format(dir, mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(S.id, -8))
			ctx.agent:set_session_id(S.id)
			return true
		end

		-- startup: --continue / --resume (-r <id|name|-N>, -r alone opens the picker), with
		-- --fork-session (continue in a copy), --session-id and --name. Without a terminal a
		-- session that can't be found is an error (headless exits 1), never a silent new one.
		ctx:on("app/ready", function()
			local args = mare.args or {}
			-- the index follows the session files (SPEC §6.7): catch up whatever changed while
			-- no mare was indexing it (a crash, an older mare), in the background — listings
			-- read the index meanwhile and are never blocked by it
			if not disabled then
				ctx:spawn(function()
					index_refresh().reconcile()
				end)
			end
			-- `mare session new`: an empty session (header only), indexed so --resume <id> finds it
			if args.session_new then
				if pcall(ensure_file) and S.path then
					if args.name then
						session.set_name(session, ctx, args.name)
					end
					pcall(mare.store.index_append, { id = S.id, path = S.path, cwd = mare.cwd })
				end
				return
			end
			local interactive = ui.connected()
			local fork = args.fork_session and { id = args.session_id, name = args.name } or nil
			local target, known, err
			if disabled and (args.continue or args.resume ~= nil) then
				-- nothing is opened (SPEC §5.1: --no-session can't resume)
				err = "--no-session: sessions are neither resumed nor written (drop -c / --resume or --no-session)"
			elseif args.continue then
				-- the latest few: rows whose file is gone are skipped
				local list = index_list(args.all, nil, nil, 20)
				if not list[1] then
					-- not indexed yet (the index line is written in the background): the newest
					-- session file here that has more than its header
					for _, f in ipairs(mare.store.list(dir)) do
						if f.header and f.size > 0 and f.path ~= S.path then
							local ok, tail = pcall(mare.store.read_tail, f.path, 2)
							if ok and #tail > 1 then
								list[1] = { path = f.path }
								break
							end
						end
					end
				end
				if list[1] then
					target, known = list[1].path, list[1].id and list[1] or nil
				else
					err = args.all and "no session to continue"
						or "no session to continue in this directory (-c --all looks in every directory)"
				end
			elseif args.resume ~= nil and args.resume ~= "" then
				local search
				target, known, search = resolve_resume(args.resume, args.all, interactive)
				if search then
					-- not a full id (Claude Code `-r <text>`): the picker opens with it as the
					-- search text — "(no matches)" when nothing fits, Esc shows the whole list
					pick_session(args.all, { fork = fork, search = args.resume })
				elseif not target then
					err = known
					known = nil
				end
			elseif args.resume == "" then
				if interactive then
					-- app/ready is the startup barrier: finish the picker before queued input runs.
					-- A cancelled picker (or none to pick) starts a new session, as without -r:
					-- an error here would block the TUI's input behind a failed startup.
					pick_session(args.all, { fork = fork })
				else
					err = "--resume without a session needs the interactive picker; give an id, a name or -N"
				end
			elseif args.fork_session then
				err = "--fork-session goes with -c or --resume"
			end
			local named_by_fork = false
			if target then
				local ok, lerr = pcall(load_file, target, type(known) == "table" and known or nil)
				if not ok then
					err = tostring(lerr)
				elseif fork and S.path == target then
					local fok, ferr = pcall(session.fork, session, ctx, nil, true, fork)
					if not fok then
						err = "--fork-session: " .. tostring(ferr)
					end
					named_by_fork = true
				end
			elseif args.session_id and not err and not fork then
				local ok, ierr = use_id(args.session_id)
				if not ok then
					err = ierr
				end
			end
			if args.name and not err and not named_by_fork then
				session.set_name(session, ctx, args.name)
			end
			if err then
				S.resume_error = err
				-- the TUI reports it itself, as the startup block (`resume_error`): one message,
				-- not a second warning toast with the same text
				if interactive and mare.mode ~= "tui" then
					ui.notify(err, "warning")
				else
					ctx:log("warn", err)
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
								load_file(p, type(known) == "table" and known or nil)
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
					local moved, merr = session.set_leaf(session, ctx, last.parent)
					if not moved then
						ui.notify("Not retried: " .. tostring(merr), "warning")
						return
					end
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
					local ok, err = session.set_name(session, ctx, args)
					ui.notify(
						ok and ("Session named: " .. args) or ("Not named: " .. tostring(err)),
						ok and "info" or "warning"
					)
				end,
			})

			local BRANCH_PROMPT = "The messages above are a branch of the conversation that the user is abandoning "
				.. "to continue from an earlier point. Summarize in a few bullet points what was tried, what was learned "
				.. "and what failed, so the new branch can benefit. Preserve exact file paths and error messages. Output only the summary."

			--- pi branch_summary: carry a short summary of the abandoned branch onto the new one.
			--- The summary goes through the compact service (`run` with `summarize_only`: the same
			--- budget and oldest-first protocol-unit dropping, SPEC §5.5.1 part four) when present.
			--- opts: {instructions = extra text for the prompt (the "custom prompt" choice),
			--- cancelled = fun(): true once the user pressed Esc — the summary is then dropped}
			local function summarize_branch(msgs, from_id, opts)
				opts = opts or {}
				if not ctx.llm then
					return
				end
				local prompt = BRANCH_PROMPT
				if opts.instructions and opts.instructions ~= "" then
					prompt = prompt .. "\n\nAdditional instructions from the user: " .. opts.instructions
				end
				if mare.ui.connected() then
					mare.ui.working("Summarizing abandoned branch")
				end
				local okk, K = pcall(ctx.inject, ctx, "compact")
				local summary, ferr
				if okk and K and K.run then
					-- the compact service's budget and oldest-first protocol-unit dropping
					local info
					summary, info = K:run(prompt, { summarize_only = true, messages = msgs })
					if summary and type(info) == "table" and (info.dropped or 0) > 0 then
						summary = summary
							.. ("\n\n_Note: the oldest %d message unit(s) did not fit in this summary; the originals are in the session log and can be recovered with /tree (source branch: %s)._"):format(
								info.dropped,
								tostring(from_id)
							)
						if mare.ui.connected() then
							ui.notify(
								("Branch summary: the %d oldest message unit(s) didn't fit the summary budget"):format(
									info.dropped
								),
								"info"
							)
						end
					elseif not summary then
						ferr = info
					end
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
						purpose = "branch_summary",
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
											.. prompt,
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
				if opts.cancelled and opts.cancelled() then
					return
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

			local user_text = msg_text

			--- when an entry was written (older entries may have no time)
			local function when(e)
				local t = e.timestamp or (e.message and e.message.timestamp)
				return type(t) == "number" and relative_time(t) or ""
			end

			-- /undo [count]: rewind the conversation — go back to before one of your recent prompts
			-- (a /tree branch: the original messages stay in the tree) and put its text back in the
			-- editor unless a draft is there (Kimi /undo, Codex Esc-Esc backtrack). Files are not
			-- touched: /rewind (the `changes` plugin) restores files. Prompts before the last
			-- compaction can't be undone.
			local function rewind_to(e)
				local ok, err = session.set_leaf(session, ctx, e.parent)
				if not ok then
					ui.notify("Not rewound: " .. tostring(err), "warning")
					return false
				end
				ui.set_editor(user_text(e.message), { keep_draft = true })
				return true
			end
			--- your prompts on the current path since the last compaction (oldest first)
			local function undoable()
				local list = {}
				for _, e in ipairs(path_to(S.leaf)) do
					if e.type == "message" and own_prompt(e.message) then
						list[#list + 1] = e
					elseif e.type == "compaction" then
						list = {}
					end
				end
				return list
			end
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
								ui.notify(
									("Only %d prompt%s to undo"):format(#list, #list == 1 and "" or "s"),
									"warning"
								)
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
			--- rewind_conversation(before, {text?, summarize?}) -> true | nil, err: move the leaf back
			--- to `before` (an entry id, false = the start), put `text` in the input unless a draft
			--- is there, and with `summarize` carry a summary of what was left onto the new
			--- position — /rewind's "files and conversation" and "summarize from here"
			--- (Claude Code). Refused while a turn runs.
			function session.rewind_conversation(_, _, before, opts)
				opts = opts or {}
				if ctx.agent:busy() then
					return nil, "a turn is running — interrupt it first"
				end
				ensure_full()
				local target = before or nil
				local abandoned = abandoned_messages(target)
				local from_leaf = S.leaf
				if target ~= S.leaf then
					local ok, err = session.set_leaf(session, ctx, target)
					if not ok then
						return nil, err
					end
				end
				if opts.text then
					ui.set_editor(opts.text, { keep_draft = true })
				end
				if opts.summarize and #abandoned > 0 then
					summarize_branch(abandoned, from_leaf, {})
				end
				return true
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
					})
				end,
			})
			reg("fork", {
				description = "Fork into a new session from an earlier message",
				availability = { "idle", "session" },
				run = function()
					if refuse_busy("/fork") then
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
						session.fork(session, ctx, list[i].id)
						ui.set_editor(user_text(list[i].message), { keep_draft = true })
						ui.notify("Forked to new session")
					end)
				end,
			})
			reg("clone", {
				description = "Duplicate this session into a new one",
				availability = { "idle", "session" },
				run = function()
					if refuse_busy("/clone") then
						return
					end
					ensure_full()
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
					-- an archive entry in the session itself (the index is rebuilt from it); the
					-- file stays where it is
					local ok, err = add({ type = "archive", archived = true, timestamp = mare.task.now() }, true, true)
					if not ok then
						ui.notify("Not archived: " .. tostring(err), "warning")
						return
					end
					index_update()
					local name = S.name or string.match(S.path, "([^/\\]+)$")
					session.new(session, ctx)
					ui.clear()
					ui.notify("Archived " .. name .. " (/resume, Ctrl+A lists archived sessions)")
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
						local p, id = S.path, S.id
						if ctx.agent:busy() then
							ctx.agent:abort()
						end
						-- switch first: nothing may write the old file while it is being deleted
						session.new(session, ctx)
						ui.clear()
						-- the session and everything that belongs to it (SPEC §3.6 part four)
						local ok, err = delete_files(p, id)
						if ok then
							ui.notify("Deleted session")
						else
							ui.notify("Session not fully deleted: " .. tostring(err), "warning")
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
					if not ctx.llm then
						ui.notify("No model available", "warning")
						return
					end
					ctx:spawn(function()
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
							convo = "…" .. string.sub(convo, -60000)
						end
						mare.ui.working("Answering the side question", "not added to the conversation")
						local ok, res = pcall(ctx.llm.complete, ctx.llm, {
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
						if not ok or res.stop_reason == "error" then
							ui.notify("Side question failed: " .. tostring(ok and res.error or res), "warning")
							return
						end
						ui.overlay("btw: " .. mare.text.trunc_width(args, 50), ui.Markdown(ctx.llm:text_of(res)))
					end)
				end,
			})
			reg("session", {
				description = "Show session info (/session id copies the id)",
				run = function(args)
					if args == "id" then
						ctx:emit("copy/request", { text = S.id, kind = "session-id", from = "session" })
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
	end,
}
