-- session.store: the JSONL writer — entry ids, open / close / reset of the session file,
-- image attachments and `add` (each entry written exactly once);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, disabled, dir = D.ctx, D.S, D.disabled, D.dir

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

	-- busy can turn false before agent/end listeners finish; track the whole event dispatch.
	local turns_in_flight = ctx.agent:busy() and 1 or 0
	ctx:on("agent/start", function()
		turns_in_flight = turns_in_flight + 1
	end, { priority = math.maxinteger })
	ctx:on("agent/end", function()
		turns_in_flight = math.max(0, turns_in_flight - 1)
	end, { priority = math.mininteger })
	local function turn_active()
		return turns_in_flight > 0 or ctx.agent:busy()
	end
	-- All public session switches share this guard, including RPC and plugin callers.
	local function require_idle()
		if turn_active() then
			error("Cannot switch sessions while a turn is running or ending", 0)
		end
	end

	-- A switch must not close the writer while an auxiliary request can still
	-- report usage. Non-yieldable callers fail rather than switch unsafely.
	local function requests_pending(owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		return (llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner))
			or (compact and type(compact.busy) == "function" and compact:busy())
	end

	local function drain_side(wait_turn, expected_owner)
		local llm = ctx.llm
		local compact = ctx:inject("compact")
		local owner = expected_owner or S.id
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		local function side_pending()
			return llm and type(llm.side_requests_pending) == "function" and llm:side_requests_pending(owner)
		end
		if side_pending() then
			if type(llm.cancel_side_requests) ~= "function" then
				return nil, "Cannot switch sessions: side requests cannot be cancelled"
			end
			llm:cancel_side_requests(owner)
		end
		if compact and type(compact.busy) == "function" and compact:busy() then
			if type(compact.abort) ~= "function" then
				return nil, "Cannot switch sessions: compaction cannot be cancelled"
			end
			compact:abort()
		end
		local function pending()
			return (wait_turn and wait_turn()) or requests_pending(owner)
		end
		if not pending() then
			return true
		end
		if not coroutine.isyieldable() then
			return nil, "Cannot switch sessions: requests are still stopping; try again"
		end
		local deadline = mare.task.clock() + 1000
		while pending() do
			if S.id ~= owner then
				return nil, "Could not start a new session: the active session changed"
			end
			if mare.task.clock() >= deadline then
				if wait_turn and wait_turn() then
					return nil, "Could not start a new session: the previous turn did not stop in time"
				end
				return nil, "Cannot switch sessions: side requests did not stop in time"
			end
			mare.task.sleep(10)
		end
		if S.id ~= owner then
			return nil, "Could not start a new session: the active session changed"
		end
		return true
	end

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
		S.generation = mare.crypto.uuid()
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
		local active, activation_error = pcall(f.activate, f)
		if not active then
			S.path = nil
			pcall(f.close, f)
			error(activation_error, 0)
		end
		S.file = f
	end

	-- pasted images live in `<session>.attachments/` next to the session file, referenced by
	-- path from the JSONL instead of inlined, and are deleted with the session (SPEC §3.3.1)
	local IMG_EXT = { ["image/png"] = "png", ["image/jpeg"] = "jpg", ["image/gif"] = "gif", ["image/webp"] = "webp" }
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

	--- add(entry, persist) -> true | nil, err. Each entry is written exactly once: the first
	--- write creates the file with the header + earlier (unpersisted) entries, then appends this one.
	local function add(entry, persist, sync)
		if entry.id then
			S.entries[entry.id] = entry
		end
		if entry.type == "message" and entry.message and entry.message.role == "user" then
			S.turn_id = entry.id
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
			-- a `started` record is the call's durable start: `ack` lets the host admit that
			-- call into execution once it is fsynced (SPEC §3.6, mare.exec.run)
			local ack = entry.type == "tool_state" and entry.state == "started" and entry.call_id or nil
			local ok, err = pcall(S.file.append, S.file, stored_form(entry), { sync = durable, ack = ack })
			if not ok then
				table.remove(S.list)
				forget()
				return nil, err
			end
		end
		return true
	end

	-- Session-owned file operations sometimes originate in a sandboxed tool (for example a
	-- shell cwd change). This private worker starts with the plugin, outside tool context; it
	-- accepts only closures constructed by session's own modules, never a public escape API.
	if mare.exec.current() then
		error("session writer cannot initialize inside a tool context", 0)
	end
	local writer_tx, writer_rx = mare.task.channel()
	local pending, writer_closed = {}, false
	ctx:on_dispose(function()
		writer_closed = true
		for req in pairs(pending) do
			req.reply:send(table.pack(false, "session writer was disposed"))
		end
	end)
	ctx:spawn(function()
		while true do
			local req = writer_rx:recv()
			if not req then
				return
			end
			if not writer_closed and pending[req] then
				local result
				if req.owner and req.owner ~= S.id then
					result = table.pack(true, nil, "the originating session changed before the record was saved")
				else
					result = table.pack(pcall(req.run))
				end
				pending[req] = nil
				req.reply:send(result)
			end
		end
	end)
	local function run_host(fn, owner)
		if not mare.exec.current() then
			if owner and owner ~= S.id then
				return nil, "the originating session changed before the record was saved"
			end
			return fn()
		end
		if writer_closed or not coroutine.isyieldable() then
			return nil, "session writer is unavailable in this tool context"
		end
		local tx, rx = mare.task.channel()
		local req = { run = fn, owner = owner, reply = tx }
		pending[req] = true
		if not writer_tx:send(req) then
			pending[req] = nil
			return nil, "session writer is unavailable"
		end
		local result = rx:recv()
		pending[req] = nil
		if not result then
			return nil, "session writer stopped before responding"
		end
		if not result[1] then
			error(result[2], 0)
		end
		return table.unpack(result, 2, result.n)
	end

	-- Do not let a caller-supplied metatable run later in the host worker.
	local function copy_from_tool(value)
		if mare.exec.current() then
			return mare.json.decode(mare.json.encode(value))
		end
		return value
	end

	return {
		drain_side = drain_side,
		require_idle = require_idle,
		turn_active = turn_active,
		requests_pending = requests_pending,
		new_id = new_id,
		close_file = close_file,
		reset = reset,
		changed = changed,
		ensure_file = ensure_file,
		hydrate = hydrate,
		add = add,
		run_host = run_host,
		copy_from_tool = copy_from_tool,
	}
end
