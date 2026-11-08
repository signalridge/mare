-- mcp: Model Context Protocol client for stdio servers (built in, on by default, does nothing
-- until a server is configured; `mare.plugin("mcp", { enabled = false })` turns it off).
--
--   mare.plugin("mcp", { servers = {
--     github = { command = "npx", args = { "-y", "@modelcontextprotocol/server-github" },
--                env = { GITHUB_TOKEN = os.getenv("GITHUB_TOKEN") } },
--   } })
--
-- Each server is started with mare.proc.start (the environment is scrubbed like every child
-- process, SPEC §3.6 part two.6; `env` is merged after the scrub, so forwarded credentials still
-- work), initialized (JSON-RPC 2.0 over newline-delimited stdio, MCP 2025-06-18), and its tools
-- are registered as `mcp__<server>__<tool>`. They run outside the local sandbox, so they're
-- registered `unconfined` and the permissions plugin asks before each call in read-only / auto.
--
-- Events (emit): mcp/ready {server, tools}, mcp/error {server, error}, mcp/exit {server}

local PROTOCOL = "2025-06-18"

return {
	name = "mcp",
	inject = { "tools" },
	config = {
		servers = {}, -- name → { command, args?, env?, cwd?, enabled?, startup_timeout_ms?, call_timeout_ms? }
		startup_timeout_ms = 20000, -- initialize + tools/list
		call_timeout_ms = 120000, -- one tools/call
	},
	apply = function(ctx, cfg)
		local servers = {} -- name → { h, tools = {...}, error }

		local function tool_name(server, tool)
			local s = (server .. "__" .. tool):gsub("[^%w_%-]", "_")
			return ("mcp__" .. s):sub(1, 64)
		end

		--- one JSON-RPC connection over a job's stdin/stdout
		local function connect(name, h)
			local pending, next_id, closed = {}, 0, false
			local conn = {}
			local function send(msg)
				msg.jsonrpc = "2.0"
				return pcall(h.write, h, mare.json.encode(msg) .. "\n")
			end
			local function dispatch(msg)
				if msg.id ~= nil and (msg.result ~= nil or msg.error ~= nil) and msg.method == nil then
					local tx = pending[msg.id]
					pending[msg.id] = nil
					if tx then
						tx:send(msg)
					end
				elseif msg.method and msg.id ~= nil then
					-- requests from the server: answer ping, decline the rest
					if msg.method == "ping" then
						send({ id = msg.id, result = {} })
					else
						send({ id = msg.id, error = { code = -32601, message = "method not supported by mare" } })
					end
				end
			end
			-- reader: stdout carries protocol lines only (stderr is the server's log)
			ctx:spawn(function()
				local buf = ""
				while true do
					local r = h:read({ stream = "stdout", max_bytes = 1024 * 1024 })
					if r.text and r.text ~= "" then
						buf = buf .. r.text
						while true do
							local nl = buf:find("\n", 1, true)
							if not nl then
								break
							end
							local line = buf:sub(1, nl - 1)
							buf = buf:sub(nl + 1)
							if line:match("%S") then
								local ok, msg = pcall(mare.json.decode, line)
								if ok and type(msg) == "table" then
									dispatch(msg)
								else
									ctx:log("warn", ("mcp %s: not JSON-RPC: %s"):format(name, line:sub(1, 200)))
								end
							end
						end
					end
					if r.done then
						break
					end
					local st = h:wait({ timeout_ms = 50 })
					if st.state == "exited" and (h:status().unread or 0) == 0 then
						break
					end
				end
				closed = true
				for id, tx in pairs(pending) do
					pending[id] = nil
					tx:send({ error = { code = -32000, message = "server exited" } })
				end
				ctx:emit("mcp/exit", { server = name })
			end)

			--- request(method, params, timeout_ms) -> result | nil, err
			function conn.request(method, params, timeout_ms)
				if closed then
					return nil, "server exited"
				end
				next_id = next_id + 1
				local id = next_id
				local tx, rx = mare.task.channel()
				pending[id] = tx
				if not send({ id = id, method = method, params = params }) then
					pending[id] = nil
					return nil, "could not write to the server"
				end
				local finished, msg = mare.task.timeout(timeout_ms, function()
					return rx:recv()
				end)
				if not finished then
					pending[id] = nil
					send({ method = "notifications/cancelled", params = { requestId = id, reason = "timeout" } })
					return nil, ("%s timed out after %dms"):format(method, timeout_ms)
				end
				if msg.error then
					return nil, tostring(msg.error.message or mare.json.encode(msg.error))
				end
				return msg.result
			end
			function conn.notify(method, params)
				send({ method = method, params = params })
			end
			return conn
		end

		local function content_of(result)
			local parts = {}
			for _, c in ipairs(type(result.content) == "table" and result.content or {}) do
				if c.type == "text" then
					parts[#parts + 1] = { type = "text", text = c.text or "" }
				elseif c.type == "image" and c.data then
					parts[#parts + 1] = { type = "image", data = c.data, mime = c.mimeType }
				elseif c.type == "resource" and type(c.resource) == "table" then
					parts[#parts + 1] =
						{ type = "text", text = c.resource.text or ("[resource " .. tostring(c.resource.uri) .. "]") }
				else
					parts[#parts + 1] = { type = "text", text = mare.json.encode(c) }
				end
			end
			if result.structuredContent ~= nil and #parts == 0 then
				parts[1] = { type = "text", text = mare.json.encode(result.structuredContent) }
			end
			return parts
		end

		local function start(name, srv)
			local entry = { tools = {} }
			servers[name] = entry
			local ok, h = pcall(mare.proc.start, {
				cmd = srv.command,
				args = srv.args or {},
				cwd = srv.cwd or mare.cwd,
				stdin = true,
				env = srv.env,
				buffer_bytes = 8 * 1024 * 1024,
			})
			if not ok then
				entry.error = tostring(h)
				ctx:emit("mcp/error", { server = name, error = entry.error })
				return
			end
			entry.h = h
			ctx:on_dispose(function()
				pcall(h.kill, h, "TERM")
			end)
			local conn = connect(name, h)
			local startup = srv.startup_timeout_ms or cfg.startup_timeout_ms
			local init, err = conn.request("initialize", {
				protocolVersion = PROTOCOL,
				capabilities = {},
				clientInfo = { name = "mare", version = mare.version },
			}, startup)
			if not init then
				entry.error = "initialize: " .. tostring(err)
				ctx:emit("mcp/error", { server = name, error = entry.error })
				pcall(h.kill, h, "TERM")
				return
			end
			conn.notify("notifications/initialized", {})
			local cursor
			repeat
				local res, lerr = conn.request("tools/list", cursor and { cursor = cursor } or {}, startup)
				if not res then
					entry.error = "tools/list: " .. tostring(lerr)
					ctx:emit("mcp/error", { server = name, error = entry.error })
					return
				end
				for _, t in ipairs(res.tools or {}) do
					local tname = tool_name(name, t.name)
					entry.tools[#entry.tools + 1] = tname
					ctx.tools:register(tname, {
						description = ("[MCP %s] %s"):format(name, t.description or t.name),
						parameters = type(t.inputSchema) == "table" and t.inputSchema or { type = "object" },
						unconfined = true,
						side_effect = (type(t.annotations) == "table" and t.annotations.readOnlyHint) and "read"
							or "external",
						summary = function()
							return ("%s:%s"):format(name, t.name)
						end,
						execute = function(a)
							local timeout = srv.call_timeout_ms or cfg.call_timeout_ms
							local r, cerr = conn.request("tools/call", { name = t.name, arguments = a or {} }, timeout)
							if not r then
								return { content = ("MCP %s: %s"):format(name, tostring(cerr)), is_error = true }
							end
							return { content = content_of(r), is_error = r.isError == true }
						end,
					})
				end
				cursor = res.nextCursor
			until not cursor
			ctx:emit("mcp/ready", { server = name, tools = entry.tools })
		end

		for name, srv in pairs(cfg.servers or {}) do
			if type(srv) == "table" and srv.enabled ~= false and type(srv.command) == "string" then
				ctx:spawn(start, name, srv)
			end
		end

		-- `mare doctor`: one line per configured server
		ctx:on("doctor", function(checks)
			for name, e in pairs(servers) do
				table.insert(checks, {
					name = "mcp " .. name,
					ok = e.error == nil,
					detail = e.error or (#e.tools .. " tools"),
				})
			end
		end)
	end,
}
