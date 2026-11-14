-- terminal: owner-bound PTY sessions (`terminal.open/send/read/signal/resize/close/list`).
local MAX_SESSIONS_PER_OWNER = 16
local DEFAULT_COLS = 80
local DEFAULT_ROWS = 24
local DEFAULT_BUFFER_BYTES = 4 * 1024 * 1024
local DEFAULT_MAX_BYTES = 256 * 1024
local MAX_WAIT_MS = 60000

---@param caller any
---@return integer
local function require_owner(caller)
	assert(type(caller) == "userdata" and type(caller.id) == "number", "terminal handle requires an owner context")
	return caller.id
end

---@param s string
---@param max_bytes integer
---@return string, boolean
local function cap_utf8_prefix(s, max_bytes)
	if #s <= max_bytes then
		return s, false
	end
	if max_bytes <= 0 then
		return "", #s > 0
	end
	local cut = max_bytes
	while cut > 0 and (string.byte(s, cut + 1) or 0) >= 0x80 and (string.byte(s, cut + 1) or 0) < 0xc0 do
		cut = cut - 1
	end
	if cut == 0 then
		-- First character is wider than max_bytes: advance by one UTF-8 character so pagination never stalls.
		cut = 1
		while cut < #s and (string.byte(s, cut + 1) or 0) >= 0x80 and (string.byte(s, cut + 1) or 0) < 0xc0 do
			cut = cut + 1
		end
	end
	return s:sub(1, cut), cut < #s
end

return {
	name = "terminal",
	provide = { "terminal" },
	apply = function(ctx)
		local owners = {}
		local next_id = 0

		local function refresh_exit(session)
			if session.exit_code ~= nil or session.exit_signal ~= nil then
				return
			end
			local ok, st = pcall(session.pty.exit_status, session.pty)
			if ok and type(st) == "table" then
				session.status = "exited"
				session.exit_code = st.code
				session.exit_signal = st.signal
			end
		end

		local function notify_waiters(session)
			local waiters = session.waiters
			if not next(waiters) then
				return
			end
			session.waiters = {}
			for tx in pairs(waiters) do
				pcall(tx.send, tx, true)
			end
		end

		local function append_stream(session, chunk)
			session.chunks[#session.chunks + 1] = chunk
			session.chunk_bytes = session.chunk_bytes + #chunk
			session.cursor = session.cursor + #chunk
			while session.chunk_bytes > session.log_limit and #session.chunks > 0 do
				local excess = session.chunk_bytes - session.log_limit
				local head = session.chunks[1]
				if excess >= #head then
					table.remove(session.chunks, 1)
					session.chunk_bytes = session.chunk_bytes - #head
					session.base_offset = session.base_offset + #head
				else
					local drop = excess
					while drop < #head do
						local b = string.byte(head, drop + 1) or 0
						if b < 0x80 or b >= 0xc0 then
							break
						end
						drop = drop + 1
					end
					if drop >= #head then
						table.remove(session.chunks, 1)
						session.chunk_bytes = session.chunk_bytes - #head
						session.base_offset = session.base_offset + #head
					else
						session.chunks[1] = head:sub(drop + 1)
						session.chunk_bytes = session.chunk_bytes - drop
						session.base_offset = session.base_offset + drop
					end
				end
				session.truncated = true
			end
		end

		local function slice_stream(session, from_cursor, max_bytes)
			local wanted = math.max(0, math.floor(from_cursor or 0))
			local dropped = wanted < session.base_offset
			local start = math.max(wanted, session.base_offset)
			if start >= session.cursor then
				return "", session.cursor, dropped
			end
			local parts, pos = {}, session.base_offset
			for _, chunk in ipairs(session.chunks) do
				local chunk_end = pos + #chunk
				if chunk_end > start then
					local s = start > pos and (start - pos + 1) or 1
					parts[#parts + 1] = chunk:sub(s)
				end
				pos = chunk_end
			end
			local text = table.concat(parts)
			local capped, cut = cap_utf8_prefix(text, max_bytes)
			return capped, start + #capped, dropped or cut
		end

		local function snapshot(session, opts)
			refresh_exit(session)
			local out = {
				session_id = session.id,
				name = session.name,
				pid = session.pid,
				cols = session.cols,
				rows = session.rows,
				status = session.status,
				exit_code = session.exit_code,
				exit_signal = session.exit_signal,
				cursor = session.cursor,
				truncated = session.truncated,
			}
			if session.emulate then
				local include_screen = opts and opts.screen == true or false
				local ok, view = pcall(session.pty.view, session.pty, {
					screen = include_screen,
					max_bytes = opts and opts.max_bytes or DEFAULT_MAX_BYTES,
				})
				if ok and type(view) == "table" then
					out.screen = view.screen
					out.view_truncated = view.view_truncated
					out.alternate_screen = view.alternate_screen
					out.prompt_generation = view.prompt_generation
					out.command_exit_code = view.command_exit_code
				end
			end
			return out
		end

		local function wait_for(session, wait_ms, done_fn)
			local ms = math.max(0, math.min(MAX_WAIT_MS, math.floor(wait_ms or 0)))
			if ms == 0 or done_fn() then
				return false
			end
			local tx, rx = mare.task.channel()
			session.waiters[tx] = true
			local finished = mare.task.timeout(ms, function()
				while not done_fn() do
					session.waiters[tx] = true
					rx:recv()
				end
			end)
			session.waiters[tx] = nil
			return not finished
		end

		local function close_session(bucket, session, grace_ms)
			bucket.sessions[session.id] = nil
			if session.name and bucket.by_name[session.name] == session.id then
				bucket.by_name[session.name] = nil
			end
			local res = session.pty:stop({ grace_ms = grace_ms })
			refresh_exit(session)
			session.status = "exited"
			notify_waiters(session)
			if session.reader and not session.reader:done() then
				session.reader:abort()
			end
			return {
				session_id = session.id,
				stopped = res.stopped,
				stop_unconfirmed = res.stop_unconfirmed,
				exit_code = session.exit_code,
				exit_signal = session.exit_signal,
			}
		end

		local function close_owner(owner_id)
			local bucket = owners[owner_id]
			if not bucket then
				return
			end
			owners[owner_id] = nil
			local list = {}
			for _, session in pairs(bucket.sessions) do
				list[#list + 1] = session
			end
			for _, session in ipairs(list) do
				pcall(close_session, bucket, session, 0)
			end
		end

		local function owner_bucket(caller, create)
			local owner_id = require_owner(caller)
			local bucket = owners[owner_id]
			if not bucket and create then
				bucket = { sessions = {}, by_name = {}, count = 0 }
				owners[owner_id] = bucket
				caller:on_dispose(function()
					close_owner(owner_id)
				end)
			end
			return bucket, owner_id
		end

		local function expect_owned(caller, session_id)
			assert(type(session_id) == "string" and session_id ~= "", "terminal session_id is required")
			local bucket = owner_bucket(caller, false)
			local session = bucket and bucket.sessions[session_id]
			assert(session ~= nil, "unknown terminal session: " .. session_id)
			return bucket, session
		end

		local service = {}

		function service.open(_, caller, opts)
			mare.exec.check_mutation("terminal.open")
			opts = opts or {}
			assert(type(opts) == "table", "terminal.open expects an options table")
			local bucket = owner_bucket(caller, true)
			local count = 0
			for _ in pairs(bucket.sessions) do
				count = count + 1
			end
			assert(count < MAX_SESSIONS_PER_OWNER, "terminal session limit reached")
			local name = opts.name
			if name ~= nil then
				assert(type(name) == "string" and #name > 0 and #name <= 128, "invalid terminal session name")
				assert(bucket.by_name[name] == nil, "terminal session name already exists: " .. name)
			end
			local cmd = opts.cmd or mare.env.get("SHELL") or (mare.env.os == "windows" and "cmd.exe" or "sh")
			local cols = opts.cols or DEFAULT_COLS
			local rows = opts.rows or DEFAULT_ROWS
			local emulate = opts.emulate ~= false
			local log_limit =
				math.max(1024, math.min(DEFAULT_BUFFER_BYTES, math.floor(opts.buffer_bytes or DEFAULT_BUFFER_BYTES)))
			local pty = mare.pty.spawn({
				cmd = cmd,
				args = opts.args,
				cwd = opts.cwd or mare.cwd,
				env = opts.env,
				cols = cols,
				rows = rows,
				buffer_bytes = opts.buffer_bytes,
				scrollback_lines = opts.scrollback_lines,
				emulate = emulate,
			})
			next_id = next_id + 1
			local id = "term-" .. tostring(next_id)
			local session = {
				id = id,
				name = name,
				pty = pty,
				pid = pty:pid(),
				cols = cols,
				rows = rows,
				emulate = emulate,
				log_limit = log_limit,
				chunks = {},
				chunk_bytes = 0,
				base_offset = 0,
				cursor = 0,
				truncated = false,
				status = "running",
				waiters = {},
			}
			session.reader = ctx:spawn(function()
				while true do
					local ok, chunk = pcall(pty.read_text, pty)
					if not ok or chunk == nil then
						break
					end
					if #chunk > 0 then
						append_stream(session, chunk)
						notify_waiters(session)
					end
				end
				refresh_exit(session)
				if session.status ~= "exited" then
					for _ = 1, 20 do
						mare.task.sleep(10)
						refresh_exit(session)
						if session.status == "exited" then
							break
						end
					end
				end
				session.status = "exited"
				notify_waiters(session)
			end)
			bucket.sessions[id] = session
			if name then
				bucket.by_name[name] = id
			end
			return snapshot(session, { screen = false })
		end

		function service.send(_, caller, opts)
			mare.exec.check_mutation("terminal.send")
			assert(type(opts) == "table", "terminal.send expects an options table")
			local _, session = expect_owned(caller, opts.session_id)
			local text = opts.text or ""
			assert(type(text) == "string", "terminal.send text must be a string")
			if opts.submit == true then
				text = text .. "\n"
			end
			local start_cursor = session.cursor
			local start_prompt = snapshot(session, { screen = false }).prompt_generation or 0
			if #text > 0 then
				session.pty:write(text)
			end
			local max_bytes = math.max(1, math.floor(opts.max_bytes or DEFAULT_MAX_BYTES))
			local timed_out = wait_for(session, opts.wait_ms or 0, function()
				refresh_exit(session)
				if session.status == "exited" then
					return true
				end
				if (session.cursor - start_cursor) >= max_bytes then
					return true
				end
				if session.emulate then
					local cur_prompt = snapshot(session, { screen = false }).prompt_generation or 0
					if cur_prompt > start_prompt then
						return true
					end
				end
				return false
			end)
			local output, next_cursor, sliced_trunc = slice_stream(session, start_cursor, max_bytes)
			local res = snapshot(session, { screen = opts.screen == true, max_bytes = max_bytes })
			res.output = output
			res.next_cursor = next_cursor
			res.timed_out = timed_out
			res.truncated = res.truncated or sliced_trunc
			return res
		end

		function service.read(_, caller, opts)
			assert(type(opts) == "table", "terminal.read expects an options table")
			local _, session = expect_owned(caller, opts.session_id)
			local max_bytes = math.max(1, math.floor(opts.max_bytes or DEFAULT_MAX_BYTES))
			if (opts.wait_ms or 0) > 0 then
				local target_cursor = opts.cursor or session.cursor
				wait_for(session, opts.wait_ms, function()
					refresh_exit(session)
					return session.status == "exited" or session.cursor > target_cursor
				end)
			end
			local res = snapshot(session, { screen = opts.screen == true, max_bytes = max_bytes })
			if opts.cursor ~= nil then
				local text, next_cursor, sliced_trunc = slice_stream(session, opts.cursor, max_bytes)
				res.text = text
				res.total_lines = 0
				res.line_begin = 0
				res.line_end = 0
				res.next_cursor = next_cursor
				res.truncated = res.truncated or sliced_trunc
				return res
			end
			if session.emulate then
				local page = session.pty:page({
					offset = opts.offset,
					count = opts.count,
					max_bytes = max_bytes,
				})
				res.text = page.text
				res.total_lines = page.total_lines
				res.line_begin = page.line_begin
				res.line_end = page.line_end
				res.next_cursor = session.cursor
				res.truncated = res.truncated or page.truncated
				return res
			end
			local text, next_cursor, sliced_trunc = slice_stream(session, 0, max_bytes)
			res.text = text
			res.total_lines = 0
			res.line_begin = 0
			res.line_end = 0
			res.next_cursor = next_cursor
			res.truncated = res.truncated or sliced_trunc
			return res
		end

		function service.signal(_, caller, opts)
			mare.exec.check_mutation("terminal.signal")
			assert(type(opts) == "table", "terminal.signal expects an options table")
			local _, session = expect_owned(caller, opts.session_id)
			assert(type(opts.signal) == "string", "terminal.signal requires signal")
			local pgid = session.pty:signal(opts.signal)
			return {
				session_id = session.id,
				signal = opts.signal,
				target_pgid = pgid,
				delivered = true,
			}
		end

		function service.resize(_, caller, opts)
			mare.exec.check_mutation("terminal.resize")
			assert(type(opts) == "table", "terminal.resize expects an options table")
			local _, session = expect_owned(caller, opts.session_id)
			assert(type(opts.cols) == "number" and type(opts.rows) == "number", "cols and rows are required")
			session.pty:resize(opts.cols, opts.rows)
			session.cols = opts.cols
			session.rows = opts.rows
			return {
				session_id = session.id,
				cols = session.cols,
				rows = session.rows,
				ok = true,
			}
		end

		function service.close(_, caller, opts)
			mare.exec.check_mutation("terminal.close")
			assert(type(opts) == "table", "terminal.close expects an options table")
			local bucket, session = expect_owned(caller, opts.session_id)
			return close_session(bucket, session, opts.grace_ms)
		end

		function service.list(_, caller)
			local bucket = owner_bucket(caller, false)
			local list = {}
			if not bucket then
				return list
			end
			for _, session in pairs(bucket.sessions) do
				list[#list + 1] = snapshot(session, { screen = false })
			end
			table.sort(list, function(a, b)
				return a.session_id < b.session_id
			end)
			return list
		end

		ctx:on_dispose(function()
			local ids = {}
			for id in pairs(owners) do
				ids[#ids + 1] = id
			end
			for _, id in ipairs(ids) do
				close_owner(id)
			end
		end)

		ctx:provide("terminal", service)
	end,
}
