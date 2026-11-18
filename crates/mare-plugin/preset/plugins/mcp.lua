-- mcp: Model Context Protocol servers (built in, on by default, does nothing until a server is
-- configured; `mare.plugin("mcp", { enabled = false })` turns it off). The protocol and the
-- transports (stdio, streamable HTTP, OAuth) are the core primitive `mare.mcp` (official Rust
-- SDK rmcp, SPEC §2); this plugin does configuration, exposure tiers, tool registration, prompts,
-- resources, elicitation and `/mcp` (SPEC §5.2.1).
--
--   mare.plugin("mcp", { servers = {
--     github = { command = "npx", args = { "-y", "@modelcontextprotocol/server-github" },
--                env = { GITHUB_TOKEN = "${GITHUB_TOKEN}" }, tier = "direct" },
--     docs   = { url = "https://example.com/mcp", headers = { ["x-team"] = "a" } },
--     linear = { url = "https://mcp.linear.app/mcp", oauth = true,      -- `/mcp login linear`
--                tools = { delete_issue = "hidden" } },                 -- per-tool tier
--   } })
--
-- Configuration sources, later ones override earlier ones (Claude Code / pi / Kimi): `servers`
-- above, `~/.config/mare/mcp.json`, the file named by `$MARE_MCP_CONFIG`, then the project's
-- `.mcp.json` and `.mare/mcp.json` (`{"mcpServers": {...}}`). A project entry without
-- `command`/`url`/`type` only overrides enabled / tier / tools / enabled_tools / disabled_tools /
-- description of the server with the same name. Project and `$MARE_MCP_CONFIG` servers start only
-- once approved (keyed by name + a hash of their configuration, `<state>/mcp-approvals.json`;
-- headless: `--approve-mcps`), and project stdio servers only in a trusted project. `/mcp enable`
-- / `disable` are remembered per project in `<state>/mcp-disabled.json`, never written back to a
-- config file (after Cursor's `mcp-disabled.json`).
--
-- Per-server keys: command, args, env, env_file, cwd, env_include, env_exclude | url, headers,
-- env_http_headers, bearer_token, bearer_token_env_var, oauth = true | { scopes, client_id,
-- client_secret, client_name, callback_port, auth_server_metadata_url }, tls = { ca_bundle };
-- plus type, enabled, required, tier, tools = { [tool] = tier }, enabled_tools, disabled_tools
-- (`*` patterns), description, startup_timeout_ms (default 60 s, at most 300 s),
-- call_timeout_ms. `required = true` (Codex `required`): a request waits for this server, with no
-- time cap, until it is connected or failed; a failure denies the request with the reason.
-- Strings expand `${VAR}`, `${env:VAR}` and `${VAR:-default}` (names A-Z 0-9 _).
--
-- Exposure tiers (SPEC §5.5; default `deferred`, after Claude Code's ToolSearch and pi
-- docs/mcp.md "Control tool exposure"):
--   direct   — connected in the background at startup, tools declared like built-ins; a request
--              never waits for it: while it is still connecting its tools join from the next turn
--              (only `required = true` servers are waited for, with no time cap, SPEC §3.2.1)
--   deferred — not declared and not connected at startup; the model finds tools with
--              `tool_search`, the found ones are declared from the next request on, and the
--              server connects on first use (its tool list is cached on disk for searching)
--   codemode — only callable from a codemode script; needs a codemode plugin (otherwise deferred)
--   hidden   — not available
-- Tool declarations change only between requests (SPEC §5.5 "对缓存友好"); the system prompt
-- gets one line per server. Tool names are `mcp__<server>__<tool>`, with a short hash suffix when
-- longer than 64 characters or colliding (Codex `codex-mcp/src/tools.rs`); two servers whose
-- names sanitize alike are an error, never a silent override.
--
-- Events (emit): mcp/ready {server, tools}, mcp/error {server, error}, mcp/loaded {tools},
-- mcp/codemode {server, tools}, mcp/changed {server}. Listens: mcp/cli {action, server, lines,
-- code} (`mare mcp …`), doctor.
--
-- Service `mcp`: status() -> { servers = { { name, state, source, tier, transport, target,
-- tools, error?, missing? }, … }, errors = { config error, … } }, sorted like `/mcp`. A read-only
-- snapshot: it never connects a server (state is what `/mcp` and `mare doctor` show).

local TIERS = { direct = true, deferred = true, codemode = true, hidden = true }
local SOURCE_RANK = { project = 1, env = 2, user = 3, config = 4 }
local MAX_NAME = 64

local function glob_match(pat, s)
	local p = "^" .. pat:gsub("[%^%$%(%)%%%.%[%]%+%-%?]", "%%%0"):gsub("%*", ".*") .. "$"
	return s:match(p) ~= nil
end

local function sanitize(s)
	return (tostring(s):gsub("[^%w_%-]", "_"))
end

return {
	name = "mcp",
	cordis = true,
	inject = { "tools", "bus", "task" },
	provide = { "mcp" },
	config_schema = {
		-- name → { command, args?, env?, cwd? } | { url, headers?, bearer_token?, oauth? } plus
		-- the keys listed at the top of this file
		servers = { type = "map", default = {}, desc = "MCP servers by name." },
		tier = { type = "string", default = "deferred", desc = "Default exposure tier for servers without their own." },
		startup_timeout_ms = {
			type = "integer",
			default = 60000,
			desc = "Initialize plus the first listings (at most 300000).",
		},
		call_timeout_ms = {
			type = "integer",
			default = 120000,
			desc = "One tools/call (progress notifications reset it).",
		},
		search_results = { type = "integer", default = 5, desc = "Default result count of tool_search." },
		text_limit = {
			type = "integer",
			default = 20 * 1024,
			desc = "Longer text results are cut in the middle (pi mcp.md:234).",
		},
		files = {
			type = "boolean",
			default = true,
			desc = "Read mcp.json / .mcp.json / .mare/mcp.json / $MARE_MCP_CONFIG.",
		},
	},
	apply = function(ctx, cfg)
		-- the optional services, read on each call (ck2-interface §14.4)
		local svc = require("mare_lib").followers(ctx, { "agent", "llm", "approvals", "commands" })
		local servers = {} -- name → entry (see new_entry)
		local owned = {} -- tool name → server, for every tool this plugin registered
		local loaded_deferred = {} -- tool name → true once found by tool_search
		local config_errors = {}
		local codemode = function()
			return ctx.tools:executor("codemode") ~= nil
		end
		local state_dir = (mare.paths and mare.paths.state or ".")
		local cache_dir = state_dir .. "/mcp-tools"
		local approvals_path = state_dir .. "/mcp-approvals.json"
		local disabled_path = state_dir .. "/mcp-disabled.json"
		local startup_cap = 300000

		local function read_json(path)
			if not mare.fs.exists(path) then
				return nil
			end
			local ok, text, rerr = pcall(mare.fs.read, path)
			if not ok then
				return nil, ("%s: %s"):format(path, tostring(text))
			end
			if type(text) ~= "string" then
				return nil, ("%s: %s"):format(path, tostring(rerr or "read failed"))
			end
			local dok, j, derr = pcall(mare.json.decode, text)
			if not dok then
				return nil, ("%s: invalid JSON (%s)"):format(path, tostring(j))
			end
			if j == nil then
				return nil, ("%s: invalid JSON (%s)"):format(path, tostring(derr or "null"))
			end
			return j
		end
		local function write_json(path, v)
			local ok, w, err = pcall(mare.fs.write, path, mare.json.encode(v), { atomic = true, mode = 384 })
			if not ok then
				return nil, ("%s: %s"):format(path, tostring(w))
			end
			if not w then
				return nil, ("%s: %s"):format(path, tostring(err or "write failed"))
			end
			return true
		end

		local function agent_notify(text)
			pcall(function()
				local agent = svc.agent
				if agent then
					agent:notify(text)
				end
			end)
		end

		-- structural submodules (plugins/lua/mcp/), loaded in dependency order; the tool list cache,
		-- the readiness step and the system prompt section stay here between them, so
		-- every apply-time registration keeps its place
		local D = {
			ctx = ctx,
			svc = svc,
			cfg = cfg,
			servers = servers,
			owned = owned,
			loaded_deferred = loaded_deferred,
			config_errors = config_errors,
			codemode = codemode,
			approvals_path = approvals_path,
			disabled_path = disabled_path,
			startup_cap = startup_cap,
			read_json = read_json,
			write_json = write_json,
			agent_notify = agent_notify,
			TIERS = TIERS,
			SOURCE_RANK = SOURCE_RANK,
			MAX_NAME = MAX_NAME,
			glob_match = glob_match,
			sanitize = sanitize,
		}
		D.approvals = require("mcp.approvals")(D)
		D.config = require("mcp.config")(D)
		D.exposure = require("mcp.exposure")(D)
		D.results = require("mcp.results")(D)
		local enabled = D.approvals.enabled
		local order, blocked = D.config.order, D.config.blocked
		local eager = D.exposure.eager

		-- ---- tool list cache (non-direct servers: tool_search works without connecting) ---

		local function cache_path(name)
			return ("%s/%s.json"):format(cache_dir, sanitize(name))
		end
		local function load_cache(name)
			local ok, text = pcall(mare.fs.read, cache_path(name))
			if not ok or type(text) ~= "string" then
				return nil
			end
			local decoded, j = pcall(mare.json.decode_lossless, text)
			return decoded and type(j) == "table" and j.version == 2 and type(j.tools) == "table" and j.tools or nil
		end
		-- written outside tool calls (a write from inside one goes through the sandbox and the
		-- snapshot): queued here, flushed before the next request and at dispose
		local pending_cache = {}
		local function flush_cache()
			for name, tools in pairs(pending_cache) do
				pending_cache[name] = nil
				pcall(
					mare.fs.write,
					cache_path(name),
					mare.json.encode_strict({ version = 2, tools = tools }),
					{ atomic = true }
				)
			end
		end
		ctx:effect(function()
			return flush_cache
		end, "cleanup")

		D.load_cache, D.pending_cache = load_cache, pending_cache
		D.elicit = require("mcp.elicit")
		D.prompts = require("mcp.prompts")(D)
		D.connection = require("mcp.connection")(D)
		D.startup = require("mcp.startup")(D)
		local connect = D.connection.connect

		-- send-time wait (SPEC §3.2.1): only `required` servers are waited for — until they connect
		-- or fail, no time cap — and a failed one stops the request in the ready step below. Other
		-- servers (`direct` included) never delay a prompt: one still connecting contributes its
		-- tools from the next turn on (a connect that finishes mid-turn is queued by in_turn) and
		-- /mcp shows it as "connecting" (Claude Code does the same)
		ctx:inject({ "llm" }, function(sub)
			-- send-time readiness, one step of llm's ordered chain (handoff cke-interface "Ordered
			-- chains"): withdrawn with llm, registered again for a new provider. No time cap
			-- (approvals may need a human; connection I/O has its own timeout)
			sub.llm:readiness("mcp", {
				order = require("mare_lib").READY_ORDER.mcp,
				prepare = function(event)
					flush_cache()
					local cancel = event and event.cancel
					local function pending()
						local names, awaiting_approval = {}, false
						for _, n in ipairs(order) do
							local e = servers[n]
							if e.srv.required then
								local approval = e.approval_pending and mare.ui.connected() and enabled(e)
								if (e.connecting and eager(e)) or approval then
									names[#names + 1] = n
									awaiting_approval = awaiting_approval or approval
								end
							end
						end
						return names, awaiting_approval
					end
					local names, awaiting_approval = pending()
					local shown = false
					while #names > 0 do
						shown = true
						local label = awaiting_approval and "Waiting for MCP approval: " or "Connecting MCP: "
						pcall(mare.ui.working, label .. table.concat(names, ", "))
						if not mare.task.sleep(25, cancel) then
							return
						end
						names, awaiting_approval = pending()
					end
					-- the turn is running (the ui plugin showed "Thinking" on agent/start): put that back
					-- after our own label, never clear it
					if shown then
						pcall(mare.ui.working, "Thinking")
					end
				end,
				-- recheck on every prompt, including after a failed or cancelled attempt: a denial
				-- stops the request before provider I/O
				ready = function()
					for _, n in ipairs(order) do
						local e = servers[n]
						if e.srv.required and enabled(e) then
							local reason = e.error or e.state
							local ready = e.client and not e.connecting and e.state == "connected"
							if ready then
								local ok, status = pcall(function()
									return e.client:status()
								end)
								ready = ok and status == "connected"
								if not ready then
									reason = ok and tostring(status) or mare.mcp.redact(tostring(status))
								end
							end
							if not ready then
								return {
									decision = "deny",
									reason = ("required MCP server %s is not available: %s"):format(n, reason),
								}
							end
						end
					end
				end,
			})
		end)

		D.search = require("mcp.search")(D)
		require("mcp.resources")(D)

		-- ---- system prompt: one line per server (pi docs/mcp.md) -----------------------

		local function description_of(e)
			if type(e.srv.description) == "string" and e.srv.description ~= "" then
				return e.srv.description
			end
			local ins = type(e.info) == "table" and e.info.instructions
			if type(ins) == "string" then
				local first = ins:match("^%s*([^\n]+)")
				if first then
					return first
				end
			end
			return nil
		end
		-- registered while the optional `context` service is up (a child fiber on the cordis tree)
		ctx:inject({ "context" }, function(ctx)
			ctx.context:section({
				name = "mcp",
				order = 9500,
				interpolate = false, -- server names and descriptions: third-party text, verbatim
				text = function()
					local lines = {}
					for _, n in ipairs(order) do
						local e = servers[n]
						if not blocked(e) then
							local effective_tier = D.exposure.resolve_tier(e.tier)
							local how = effective_tier == "direct" and "tools listed below"
								or effective_tier == "codemode" and "from codemode scripts"
								or "find its tools with tool_search"
							local d = description_of(e)
							lines[#lines + 1] = ("- %s%s (%s)"):format(n, d and (": " .. d) or "", how)
						end
					end
					if #lines == 0 then
						return nil
					end
					return "MCP servers:\n" .. table.concat(lines, "\n")
				end,
			})
		end)

		local A = require("mcp.actions")(D)
		local actions, find, state_of, transport_of = A.actions, A.find, A.state_of, A.transport_of
		local sorted_entries, summary_line, tools_lines, tools_text =
			A.sorted_entries, A.summary_line, A.tools_lines, A.tools_text

		-- ---- /mcp ---------------------------------------------------------------------

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("mcp", {
				description = "MCP servers (/mcp [filter], /mcp reconnect|enable|disable|approve|login|logout|tools <server>)",
				-- the panel and the subcommands load on first use (SPEC §3.2.1: entry layer + lua/)
				run = function(args)
					return require("mcp.command")({
						ctx = ctx,
						servers = servers,
						actions = actions,
						config_errors = config_errors,
						state_of = state_of,
						transport_of = transport_of,
						sorted_entries = sorted_entries,
						summary_line = summary_line,
						tools_lines = tools_lines,
						tools_text = tools_text,
					}, args)
				end,
			})
		end)

		-- ---- `mare mcp list | list-tools | enable | disable | login` ---------------------

		ctx:on("mcp/cli", function(req)
			local out = req.lines
			local function say(s)
				out[#out + 1] = s
			end
			local ok, err = pcall(function()
				if req.action == "list" then
					for _, err in ipairs(config_errors) do
						say("config error: " .. err)
						req.code = 1
					end
					for _, e in ipairs(sorted_entries()) do
						if not blocked(e) and not e.client then
							connect(e.name, true)
						end
						local st = state_of(e)
						if (enabled(e) or st == "error") and st ~= "connected" and st ~= "disabled" then
							req.code = 1
						end
						say(summary_line(e))
					end
					if #order == 0 then
						say("No MCP servers configured")
					end
				elseif req.action == "list-tools" then
					local e = find(req.server)
					if not blocked(e) then
						connect(e.name, true)
					end
					if not e.client and e.error then
						say(("%s: %s"):format(e.name, e.error))
						req.code = 1
					end
					say(tools_text(e))
				elseif req.action == "enable" or req.action == "disable" then
					find(req.server)
					actions[req.action](req.server)
					say(("%s %sd for %s"):format(req.server, req.action, mare.cwd))
				elseif req.action == "login" then
					actions.login(req.server, function(url)
						say("Open this address to log in: " .. url)
						io.stderr:write("Open this address to log in: " .. url .. "\n")
					end)
					say("Logged in to " .. req.server)
				else
					error("unknown action " .. tostring(req.action))
				end
			end)
			if not ok then
				say("error: " .. tostring(err))
				req.code = 1
			end
		end)

		local mcp_service = A.service
		ctx:on("tools/executors-changed", function()
			for _, entry in pairs(servers) do
				for _, tool in ipairs(entry.tools or {}) do
					if D.exposure.requested_tier(entry, tool.name) == "codemode" then
						local name = entry.names[tool.name]
						if name then
							D.connection.unregister(entry, name)
						end
					end
				end
			end
		end)
		local public_catalog = require("mcp.catalog")(D)
		require("mare_lib").service(ctx, "mcp", {
			catalog = function(_, _, tier)
				return public_catalog.catalog(tier)
			end,
			--- status() -> { servers = { … }, errors = { … } } (see the top of this file)
			status = function()
				return mcp_service.status()
			end,
			list = function(_, _, opts)
				return mcp_service.list(opts)
			end,
			connect = function(_, _, name)
				return mcp_service.connect(name)
			end,
			reconnect = function(_, _, name)
				return mcp_service.reconnect(name)
			end,
			resources = function(_, _, opts)
				return mcp_service.resources(opts)
			end,
			read = function(_, _, server, uri)
				return mcp_service.read(server, uri)
			end,
			prompts = function(_, _, opts)
				return mcp_service.prompts(opts)
			end,
			get = function(_, _, server, name, arguments)
				return mcp_service.get(server, name, arguments)
			end,
		})

		-- `mare doctor`: one line per configured server
		ctx:on("doctor", function(checks)
			for _, err in ipairs(config_errors) do
				table.insert(checks, { name = "mcp config", ok = false, detail = err })
			end
			for _, n in ipairs(order) do
				local e = servers[n]
				local st = state_of(e)
				table.insert(checks, {
					name = "mcp " .. n,
					ok = e.error == nil or st == "connected",
					detail = e.error and st ~= "connected" and e.error
						or ("%s, %s, %s"):format(e.tier, st, e.client and (#e.tools .. " tools") or "not connected"),
				})
			end
		end)
	end,
}
