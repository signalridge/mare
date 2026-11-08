-- mcp: Model Context Protocol servers (built in, on by default, does nothing until a server is
-- configured; `mare.plugin("mcp", { enabled = false })` turns it off). The protocol and the
-- transports (stdio, streamable HTTP, OAuth) are the core primitive `mare.mcp` (official Rust
-- SDK rmcp, SPEC §2); this plugin only does configuration, tool registration and `/mcp`.
--
--   mare.plugin("mcp", { servers = {
--     github = { command = "npx", args = { "-y", "@modelcontextprotocol/server-github" },
--                env = { GITHUB_TOKEN = os.getenv("GITHUB_TOKEN") } },
--     docs   = { url = "https://example.com/mcp", headers = { ["x-team"] = "a" } },
--     linear = { url = "https://mcp.linear.app/mcp", oauth = true },   -- `/mcp login linear`
--   } })
--
-- stdio servers start from the scrubbed environment like every child process (SPEC §3.6 part
-- two.6); `env` is merged after the scrub, so forwarded credentials still work. Tools are
-- registered as `mcp__<server>__<tool>`; they run outside the local sandbox, so they're
-- `unconfined` and the permissions plugin asks before each call in read-only / auto.
--
-- Events (emit): mcp/ready {server, tools}, mcp/error {server, error}, mcp/exit {server}

return {
	name = "mcp",
	inject = { "tools" },
	optional = { "commands" },
	config = {
		-- name → { command, args?, env?, cwd? } | { url, headers?, bearer_token?, oauth? },
		-- plus enabled?, startup_timeout_ms?, call_timeout_ms?
		servers = {},
		startup_timeout_ms = 20000, -- initialize + tools/list
		call_timeout_ms = 120000, -- one tools/call
	},
	apply = function(ctx, cfg)
		local servers = {} -- name → { client, tools = {...}, error, spec }

		local function tool_name(server, tool)
			local s = (server .. "__" .. tool):gsub("[^%w_%-]", "_")
			return ("mcp__" .. s):sub(1, 64)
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

		local function spec_of(name, srv)
			local spec = {
				command = srv.command,
				args = srv.args,
				env = srv.env,
				cwd = srv.command and (srv.cwd or mare.cwd) or nil,
				url = srv.url,
				headers = srv.headers,
				bearer_token = srv.bearer_token,
				oauth = srv.oauth and name or nil,
				timeout_ms = srv.startup_timeout_ms or cfg.startup_timeout_ms,
			}
			return spec
		end

		local function start(name, srv)
			local entry = servers[name] or { tools = {} }
			servers[name] = entry
			entry.error, entry.srv = nil, srv
			local ok, client = pcall(mare.mcp.connect, spec_of(name, srv))
			if not ok then
				entry.error = tostring(client)
				ctx:emit("mcp/error", { server = name, error = entry.error })
				return
			end
			entry.client = client
			ctx:on_dispose(function()
				pcall(client.close, client)
			end)
			local ok2, tools = pcall(client.tools, client)
			if not ok2 then
				entry.error = "tools/list: " .. tostring(tools)
				ctx:emit("mcp/error", { server = name, error = entry.error })
				return
			end
			for _, t in ipairs(tools) do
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
						local cok, r = pcall(client.call, client, t.name, a or {}, { timeout_ms = timeout })
						if not cok then
							return { content = ("MCP %s: %s"):format(name, tostring(r)), is_error = true }
						end
						return { content = content_of(r), is_error = r.isError == true }
					end,
				})
			end
			ctx:emit("mcp/ready", { server = name, tools = entry.tools })
		end

		for name, srv in pairs(cfg.servers or {}) do
			if
				type(srv) == "table"
				and srv.enabled ~= false
				and (type(srv.command) == "string" or type(srv.url) == "string")
			then
				ctx:spawn(start, name, srv)
			end
		end

		-- `/mcp` lists servers; `/mcp login <name>` runs the OAuth browser flow for an HTTP server
		-- with `oauth = true`, `/mcp logout <name>` forgets its tokens
		if ctx.commands then
			ctx.commands:register("mcp", {
				description = "MCP servers (/mcp, /mcp login <server>, /mcp logout <server>)",
				run = function(args)
					local sub, name = (args or ""):match("^(%S*)%s*(.-)%s*$")
					if sub == "login" then
						local srv = (cfg.servers or {})[name]
						if not (type(srv) == "table" and srv.url) then
							error("no HTTP MCP server named " .. tostring(name))
						end
						ctx:spawn(function()
							local login = mare.mcp.oauth_begin(srv.url, name)
							pcall(mare.proc.open, login.url)
							mare.ui.notify("Opened the browser to log in to " .. name .. ": " .. login.url, "info")
							local ok, err = pcall(login.finish, login)
							if not ok then
								mare.ui.notify("MCP login failed: " .. tostring(err), "error")
								return
							end
							mare.ui.notify("Logged in to " .. name, "success")
							start(name, srv)
						end)
						return
					elseif sub == "logout" then
						mare.mcp.logout(name)
						mare.ui.notify("Forgot the MCP tokens for " .. name)
						return
					end
					local lines = {}
					for n, e in pairs(servers) do
						lines[#lines + 1] = ("%s  %s"):format(
							n,
							e.error and ("error: " .. e.error) or (#e.tools .. " tools")
						)
					end
					table.sort(lines)
					mare.ui.notify(#lines > 0 and table.concat(lines, "\n") or "No MCP servers configured")
				end,
			})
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
