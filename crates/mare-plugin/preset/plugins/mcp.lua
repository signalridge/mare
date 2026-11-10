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
-- call_timeout_ms. Strings expand `${VAR}`, `${env:VAR}` and `${VAR:-default}` (names A-Z 0-9 _).
--
-- Exposure tiers (SPEC §5.5; default `deferred`, after Claude Code's ToolSearch and pi
-- docs/mcp.md "Control tool exposure"):
--   direct   — connected in the background at startup, tools declared like built-ins; the first
--              request waits for it (at most `ready_timeout_ms`, 10 s, SPEC §3.6 part six)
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

-- `${VAR}`, `${env:VAR}`, `${VAR:-default}` (SPEC §5.2.1); unknown variables are collected
local function expand(s, missing)
	if type(s) ~= "string" then
		return s
	end
	return (
		s:gsub("%${([^}]*)}", function(inner)
			local body = inner:gsub("^env:", "")
			local name, default = body:match("^([A-Z0-9_]+):%-(.*)$")
			name = name or body:match("^([A-Z0-9_]+)$")
			if not name then
				return nil -- not a variable reference: keep as written
			end
			local v = mare.env.get(name)
			if v ~= nil and v ~= "" then
				return v
			end
			if default then
				return default
			end
			missing[name] = true
			return ""
		end)
	)
end

local function expand_tree(v, missing)
	if type(v) == "string" then
		return expand(v, missing)
	elseif type(v) == "table" then
		local out = {}
		for k, x in pairs(v) do
			out[k] = expand_tree(x, missing)
		end
		return out
	end
	return v
end

-- KEY=VALUE lines (`export`, quotes and `#` comments allowed)
local function parse_dotenv(text)
	local out = {}
	for raw in (text .. "\n"):gmatch("([^\n]*)\n") do
		local line = raw:gsub("\r$", "")
		local k, v = line:match("^%s*export%s+([%w_]+)%s*=%s*(.-)%s*$")
		if not k then
			k, v = line:match("^%s*([%w_]+)%s*=%s*(.-)%s*$")
		end
		if k then
			local q = v:sub(1, 1)
			if (q == '"' or q == "'") and v:sub(-1) == q and #v >= 2 then
				v = v:sub(2, -2)
			else
				v = v:gsub("%s+#.*$", "")
			end
			out[k] = v
		end
	end
	return out
end

-- canonical JSON (sorted keys) for the approval hash. Deliberately not mare.json.encode (which
-- sorts keys too nowadays): this hash is persisted in mcp-approvals.json, so its exact bytes
-- must never change. They differ at the edges (a table with both list items and keys is a list
-- here, a decoded empty JSON array is `{}` here but `[]` in encode, and encode reorders
-- `properties` next to an `x-mare-order` key); any difference would re-ask every approval.
local function canon(v)
	local t = type(v)
	if t == "table" then
		if #v > 0 or next(v) == nil then
			local parts = {}
			for i = 1, #v do
				parts[i] = canon(v[i])
			end
			if #v > 0 then
				return "[" .. table.concat(parts, ",") .. "]"
			end
		end
		local keys = {}
		for k in pairs(v) do
			keys[#keys + 1] = tostring(k)
		end
		table.sort(keys)
		local parts = {}
		for _, k in ipairs(keys) do
			parts[#parts + 1] = mare.json.encode(k) .. ":" .. canon(v[k])
		end
		return "{" .. table.concat(parts, ",") .. "}"
	end
	return mare.json.encode(v)
end

local function glob_match(pat, s)
	local p = "^" .. pat:gsub("[%^%$%(%)%%%.%[%]%+%-%?]", "%%%0"):gsub("%*", ".*") .. "$"
	return s:match(p) ~= nil
end

local function sanitize(s)
	return (tostring(s):gsub("[^%w_%-]", "_"))
end

return {
	name = "mcp",
	inject = { "tools" },
	optional = { "commands", "context", "codemode", "agent", "llm" },
	provide = { "mcp" },
	config = {
		-- name → { command, args?, env?, cwd? } | { url, headers?, bearer_token?, oauth? } plus
		-- the keys listed at the top of this file
		servers = {},
		tier = "deferred", -- default exposure tier for servers without their own
		startup_timeout_ms = 60000, -- initialize + the first listings (at most 300000)
		call_timeout_ms = 120000, -- one tools/call (progress notifications reset it)
		ready_timeout_ms = 10000, -- how long the first request waits for `direct` servers
		search_results = 5, -- tool_search default result count
		text_limit = 20 * 1024, -- longer text results are cut in the middle (pi mcp.md:234)
		files = true, -- read mcp.json / .mcp.json / .mare/mcp.json / $MARE_MCP_CONFIG
	},
	apply = function(ctx, cfg)
		local servers = {} -- name → entry (see new_entry)
		local owned = {} -- tool name → server, for every tool this plugin registered
		local config_errors = {}
		local codemode = ctx:inject("codemode")
		local state_dir = (mare.paths and mare.paths.state or ".")
		local cache_dir = state_dir .. "/mcp-tools"
		local approvals_path = state_dir .. "/mcp-approvals.json"
		local disabled_path = state_dir .. "/mcp-disabled.json"
		local startup_cap = 300000

		local function read_json(path)
			local ok, text = pcall(mare.fs.read, path)
			if not ok or type(text) ~= "string" then
				return nil
			end
			local dok, j = pcall(mare.json.decode, text)
			if not dok then
				return nil, ("%s: invalid JSON (%s)"):format(path, tostring(j))
			end
			return j
		end
		local function write_json(path, v)
			pcall(mare.fs.write, path, mare.json.encode(v), { atomic = true })
		end

		local function agent_notify(text)
			pcall(function()
				local agent = ctx:inject("agent")
				if agent then
					agent:notify(text)
				end
			end)
		end

		-- ---- persistent state: approvals and per-project enabled/disabled ------------------

		local function approvals()
			local j = read_json(approvals_path)
			return type(j) == "table" and type(j.approved) == "table" and j or { approved = {} }
		end
		local function disabled_map()
			local j = read_json(disabled_path)
			j = type(j) == "table" and j or {}
			j[mare.cwd] = type(j[mare.cwd]) == "table" and j[mare.cwd] or {}
			return j
		end

		-- ---- configuration -------------------------------------------------------------

		--- normalize one entry (Claude Code / pi camelCase spellings accepted)
		local function normalize(raw)
			local s = {}
			for k, v in pairs(raw) do
				s[k] = v
			end
			local alias = {
				enabledTools = "enabled_tools",
				disabledTools = "disabled_tools",
				exposure = "tier",
				toolExposure = "tools",
				bearerTokenEnvVar = "bearer_token_env_var",
				bearerToken = "bearer_token",
				envHttpHeaders = "env_http_headers",
				envFile = "env_file",
				envInclude = "env_include",
				envExclude = "env_exclude",
				startupTimeoutMs = "startup_timeout_ms",
				callTimeoutMs = "call_timeout_ms",
			}
			for from, to in pairs(alias) do
				if s[from] ~= nil and s[to] == nil then
					s[to] = s[from]
				end
				s[from] = nil
			end
			if type(s.tools) == "table" and #s.tools > 0 then
				s.tools = nil -- a list (some clients' allow-list) is not a tier map
			end
			return s
		end

		local OVERLAY = { "enabled", "tier", "tools", "enabled_tools", "disabled_tools", "description", "required" }
		local merged = {} -- name → { raw, source, file }
		local order = {}
		local function add_source(map, source, file)
			if type(map) ~= "table" then
				return
			end
			local names = {}
			for name in pairs(map) do
				names[#names + 1] = name
			end
			table.sort(names)
			for _, name in ipairs(names) do
				local raw = map[name]
				if type(name) ~= "string" or not name:match("^[%w_%-]+$") then
					config_errors[#config_errors + 1] = ("%s: invalid server name %q (letters, digits, _ and -)"):format(
						file,
						tostring(name)
					)
				elseif type(raw) ~= "table" then
					config_errors[#config_errors + 1] = ("%s: server %s is not an object"):format(file, name)
				else
					raw = normalize(raw)
					local prev = merged[name]
					if prev and raw.command == nil and raw.url == nil and raw.type == nil then
						-- an override of enabled / tier / tools only (pi project overrides)
						for _, k in ipairs(OVERLAY) do
							if raw[k] ~= nil then
								prev.raw[k] = raw[k]
							end
						end
					else
						if not prev then
							order[#order + 1] = name
						end
						merged[name] = { raw = raw, source = source, file = file }
					end
				end
			end
		end
		local function servers_of(j)
			return type(j) == "table" and (j.mcpServers or j.mcp_servers or j.servers) or nil
		end
		local function add_file(path, source)
			local j, err = read_json(path)
			if err then
				config_errors[#config_errors + 1] = err
			elseif j then
				add_source(servers_of(j), source, path)
			end
		end
		add_source(cfg.servers or {}, "config", "init.lua")
		if cfg.files ~= false then
			add_file(mare.paths.config .. "/mcp.json", "user")
			local envfile = mare.env.get("MARE_MCP_CONFIG")
			if envfile and envfile ~= "" then
				add_file(envfile, "env")
			end
			add_file(mare.cwd .. "/.mcp.json", "project")
			add_file(mare.cwd .. "/.mare/mcp.json", "project")
		end

		local function server_tier(name, srv)
			local t = srv.tier or cfg.tier or "deferred"
			if not TIERS[t] then
				mare.ui.notify(("mcp %s: unknown tier %q, using deferred"):format(name, tostring(t)), "warning")
				t = "deferred"
			end
			if t == "codemode" and not codemode then
				mare.ui.notify(
					("mcp %s: tier codemode needs a codemode plugin; using deferred"):format(name),
					"warning"
				)
				t = "deferred"
			end
			return t
		end

		--- the effective, expanded spec of an entry; fills e.missing
		local function resolve(e)
			local raw = e.raw
			local missing = {}
			local srv = expand_tree(raw, missing)
			-- env_file (relative to the server's cwd or the project), then env over it
			if type(srv.env_file) == "string" and srv.env_file ~= "" then
				local p = srv.env_file
				if not p:match("^/") and not p:match("^%a:[/\\]") then
					p = (srv.cwd or mare.cwd) .. "/" .. p
				end
				local ok, text = pcall(mare.fs.read, p)
				if ok and type(text) == "string" then
					local env = parse_dotenv(text)
					for k, v in pairs(type(srv.env) == "table" and srv.env or {}) do
						env[k] = v
					end
					srv.env = env
				else
					e.problem = "env_file not readable: " .. p
				end
			end
			if type(srv.bearer_token_env_var) == "string" then
				local v = mare.env.get(srv.bearer_token_env_var)
				if v and v ~= "" then
					srv.bearer_token = v
				else
					missing[srv.bearer_token_env_var] = true
				end
			end
			if type(srv.env_http_headers) == "table" then
				srv.headers = type(srv.headers) == "table" and srv.headers or {}
				for h, var in pairs(srv.env_http_headers) do
					local v = mare.env.get(tostring(var))
					if v and v ~= "" then
						srv.headers[h] = v
					else
						missing[tostring(var)] = true
					end
				end
			end
			if type(srv.cwd) == "string" and not srv.cwd:match("^/") and not srv.cwd:match("^%a:[/\\]") then
				srv.cwd = mare.cwd .. "/" .. srv.cwd
			end
			local list = {}
			for k in pairs(missing) do
				list[#list + 1] = k
			end
			table.sort(list)
			e.missing = list
			return srv
		end

		local function approval_key(e)
			local r = e.raw
			local identity = {
				command = r.command,
				args = r.args,
				env = r.env,
				env_file = r.env_file,
				cwd = r.cwd,
				url = r.url,
				headers = r.headers,
				type = r.type,
			}
			return e.name .. "|" .. mare.crypto.sha256(canon(identity)):sub(1, 16)
		end
		local function needs_approval(e)
			return e.source == "project" or e.source == "env"
		end
		local function approved(e)
			return not needs_approval(e) or approvals().approved[approval_key(e)] ~= nil
		end
		local function approve(e)
			local a = approvals()
			a.approved[approval_key(e)] = mare.task.now and mare.task.now() or true
			write_json(approvals_path, a)
		end
		local function enabled(e)
			local d = disabled_map()[mare.cwd][e.name]
			if d ~= nil then
				return d == false
			end
			return e.raw.enabled ~= false
		end
		local function set_enabled(e, on)
			local m = disabled_map()
			m[mare.cwd][e.name] = not on
			write_json(disabled_path, m)
		end

		--- why an entry can't start now, or nil
		local function blocked(e)
			if e.rejected then
				return "error", e.rejected
			elseif not enabled(e) then
				return "disabled", "disabled"
			elseif e.tier == "hidden" then
				return "disabled", "tier hidden"
			elseif not approved(e) then
				return "needs_approval",
					("%s server from %s — approve it with /mcp approve %s (headless: --approve-mcps)"):format(
						e.source,
						e.file,
						e.name
					)
			elseif e.source == "project" and e.srv.command and not mare.trusted then
				return "untrusted", "project stdio servers start only in a trusted project"
			end
			return nil
		end

		-- ---- tool names ---------------------------------------------------------------

		local function hashed(base, server, tool)
			local h = mare.crypto.sha256(server .. "/" .. tool):sub(1, 8)
			return base:sub(1, MAX_NAME - 9) .. "_" .. h
		end
		--- tool name → registered name for one server's list: a short hash suffix when longer
		--- than 64, when two of its tools sanitize alike, or when the name is taken by another
		--- server or a built-in
		local function name_tools(e, tools)
			local base, count = {}, {}
			for _, t in ipairs(tools) do
				local s = "mcp__" .. sanitize(e.name) .. "__" .. sanitize(t.name)
				base[t.name] = s
				count[s] = (count[s] or 0) + 1
			end
			local names = {}
			for _, t in ipairs(tools) do
				local s = base[t.name]
				local taken = (owned[s] and owned[s] ~= e.name) or (not owned[s] and ctx.tools:get(s) ~= nil)
				if #s > MAX_NAME or count[s] > 1 or taken then
					s = hashed(s, e.name, t.name)
				end
				names[t.name] = s
			end
			return names
		end

		local function tool_tier(e, tool)
			local map = type(e.srv.tools) == "table" and e.srv.tools or {}
			local t = map[tool]
			if not TIERS[t or ""] then
				for pat, tier in pairs(map) do
					if type(pat) == "string" and pat:find("*", 1, true) and glob_match(pat, tool) and TIERS[tier] then
						t = tier
						break
					end
				end
			end
			return TIERS[t or ""] and t or e.tier
		end
		--- a per-tool `direct` override on a server of another tier: those tools are declared from
		--- the start (from the cached list, or by connecting in the background)
		local function has_direct_tools(e)
			for _, t in pairs(type(e.srv.tools) == "table" and e.srv.tools or {}) do
				if t == "direct" then
					return true
				end
			end
			return false
		end
		--- connects at startup and is waited for by the first request
		local function eager(e)
			return e.tier == "direct" or e.srv.required == true or (has_direct_tools(e) and not e.cached)
		end
		--- enabled_tools / disabled_tools (`*` patterns; Codex mcp_types.rs:205, pi mcp.md:206)
		local function tool_allowed(e, tool)
			local function any(list)
				for _, p in ipairs(type(list) == "table" and list or {}) do
					if type(p) == "string" and glob_match(p, tool) then
						return true
					end
				end
				return false
			end
			if type(e.srv.enabled_tools) == "table" and not any(e.srv.enabled_tools) then
				return false
			end
			return not any(e.srv.disabled_tools)
		end
		local function filter_tools(e, tools)
			local out = {}
			for _, t in ipairs(type(tools) == "table" and tools or {}) do
				if type(t) == "table" and type(t.name) == "string" and tool_allowed(e, t.name) then
					out[#out + 1] = t
				end
			end
			return out
		end

		-- ---- results --------------------------------------------------------------------

		local function images_supported()
			local ok, model = pcall(function()
				local llm = ctx:inject("llm")
				return llm and llm:current()
			end)
			return not (ok and type(model) == "table" and model.images == false)
		end

		--- long text: middle cut, full text in a private file named in the result (pi mcp.md:234)
		local function limit_text(text)
			local limit = cfg.text_limit or 20480
			if #text <= limit then
				return text
			end
			local ok, path = pcall(mare.mcp.spill, text, "txt")
			if not ok or type(path) ~= "string" or path == "" then
				error("MCP result could not be saved; refusing to return a truncated result: " .. tostring(path))
			end
			local half = math.floor(limit / 2)
			-- both cuts land on UTF-8 boundaries
			local head = mare.text.cut(text, half)
			local tail = mare.text.cut(text, half, { keep = "tail" })
			local cut = #text - #head - #tail
			return ("%s\n…%d chars truncated%s…\n%s"):format(head, cut, "; the full result is in " .. path, tail)
		end

		local function content_of(server, result)
			local parts = {}
			local images = images_supported()
			for _, c in ipairs(type(result.content) == "table" and result.content or {}) do
				if c.type == "text" then
					parts[#parts + 1] = { type = "text", text = c.text or "" }
				elseif c.type == "image" and c.data then
					if images then
						parts[#parts + 1] = { type = "image", data = c.data, mime = c.mimeType }
					else
						parts[#parts + 1] = {
							type = "text",
							text = ("[image (%s) omitted: the current model doesn't accept images]"):format(
								tostring(c.mimeType or "image")
							),
						}
					end
				elseif c.type == "resource" and type(c.resource) == "table" then
					local r = c.resource
					parts[#parts + 1] = {
						type = "text",
						text = r.text or ("[binary resource %s (%s), %d bytes base64]"):format(
							tostring(r.uri),
							tostring(r.mimeType or "?"),
							#(r.blob or "")
						),
					}
				elseif c.type == "resource_link" then
					parts[#parts + 1] = {
						type = "text",
						text = ("[resource] %s — %s (read it with read_mcp_resource server=%q uri=%q)"):format(
							tostring(c.name or c.title or c.uri),
							tostring(c.uri),
							server,
							tostring(c.uri)
						),
					}
				elseif c.type == "audio" then
					parts[#parts + 1] = {
						type = "text",
						text = ("[audio (%s) returned by the server: mare can't pass audio to the model]"):format(
							tostring(c.mimeType or "audio")
						),
					}
				else
					parts[#parts + 1] =
						{ type = "text", text = ("[unsupported MCP content type %q]"):format(tostring(c.type)) }
				end
			end
			if result.structuredContent ~= nil then
				local s = mare.json.encode(result.structuredContent)
				parts[#parts + 1] = { type = "text", text = (#parts > 0 and "structuredContent: " or "") .. s }
			end
			for _, p in ipairs(parts) do
				if p.type == "text" then
					p.text = limit_text(p.text)
				end
			end
			return parts
		end

		-- ---- tool list cache (non-direct servers: tool_search works without connecting) ---

		local function cache_path(name)
			return ("%s/%s.json"):format(cache_dir, sanitize(name))
		end
		local function load_cache(name)
			local j = read_json(cache_path(name))
			return type(j) == "table" and type(j.tools) == "table" and j.tools or nil
		end
		-- written outside tool calls (a write from inside one goes through the sandbox and the
		-- snapshot): queued here, flushed before the next request and at dispose
		local pending_cache = {}
		local function flush_cache()
			for name, tools in pairs(pending_cache) do
				pending_cache[name] = nil
				pcall(mare.fs.write, cache_path(name), mare.json.encode({ tools = tools }), { atomic = true })
			end
		end
		ctx:on_dispose(flush_cache)

		-- ---- connecting ---------------------------------------------------------------

		local function spec_of(e)
			local srv = e.srv
			local oauth = nil
			if srv.oauth then
				oauth = type(srv.oauth) == "table" and table.copy(srv.oauth) or {}
				oauth.key = e.name
			end
			local timeout = math.min(srv.startup_timeout_ms or cfg.startup_timeout_ms or 60000, startup_cap)
			-- the same environment filter as bash (SPEC §3.6 part two.6): the tools plugin's
			-- policy, then the server's own env_include / env_exclude
			local include, exclude = {}, {}
			local pok, pol = pcall(function()
				return ctx.tools:env_policy()
			end)
			for _, src in ipairs({ pok and pol or {}, { env_include = srv.env_include, env_exclude = srv.env_exclude } }) do
				for _, n in ipairs(type(src.env_include) == "table" and src.env_include or {}) do
					include[#include + 1] = n
				end
				for _, n in ipairs(type(src.env_exclude) == "table" and src.env_exclude or {}) do
					exclude[#exclude + 1] = n
				end
			end
			return {
				name = e.name,
				type = srv.type,
				command = srv.command,
				args = srv.args,
				env = srv.env,
				env_include = include,
				env_exclude = exclude,
				cwd = srv.command and (srv.cwd or mare.cwd) or nil,
				roots = { mare.cwd },
				url = srv.url,
				headers = srv.headers,
				bearer_token = srv.bearer_token,
				oauth = oauth,
				tls = srv.tls,
				timeout_ms = timeout,
			}
		end

		local connect, apply_tools, apply_prompts, watch -- forward
		local in_turn = false
		local pending_tools = {}
		local function flush_tool_updates()
			-- apply_tools can yield: take the entries out first, so an update queued meanwhile
			-- isn't lost or applied by a table traversal that was modified underneath it
			local updates = {}
			for name, update in pairs(pending_tools) do
				updates[#updates + 1] = { name = name, update = update }
			end
			pending_tools = {}
			for _, u in ipairs(updates) do
				local e = servers[u.name]
				if e and e.client == u.update.client then
					apply_tools(e, u.update.tools)
					-- the deferred tools are registered now: listeners that saw a server ready
					-- with no tools (mcp/ready during a turn) learn about them
					ctx:emit("mcp/changed", { server = u.name })
				end
			end
		end
		ctx:on("agent/turn-start", function()
			in_turn = true
		end)
		ctx:on("agent/turn-end", function()
			in_turn = false
			flush_tool_updates()
		end)
		-- Failed or interrupted requests can exit without an agent/turn-end.
		ctx:on("agent/end", function()
			in_turn = false
			flush_tool_updates()
		end)

		local function fail(e, err, quiet)
			e.error = mare.mcp.redact(tostring(err))
			e.state = (e.error:find("not logged in", 1, true) or e.error:find("401", 1, true)) and "needs_login"
				or "error"
			ctx:emit("mcp/error", { server = e.name, error = e.error })
			mare.mcp.log(e.name, "error", e.error)
			if not quiet and not e.told then
				-- the model hears once that the server is gone (Claude Code changelog)
				e.told = true
				agent_notify(("MCP server %s is unavailable: %s"):format(e.name, e.error))
			end
		end

		--- the client of a server, connecting on first use (non-direct tiers)
		local function client_of(name)
			local e = servers[name]
			-- while connecting, `e.client` exists before its tools are registered: wait for it
			if e.client and not e.connecting then
				return e.client
			end
			local state, why = blocked(e)
			if state then
				error(("MCP %s: %s"):format(name, why))
			end
			connect(name, true)
			if not e.client or e.connecting then
				error(("MCP %s: %s"):format(name, e.error or "not connected"))
			end
			return e.client
		end

		--- register one tool of a server (declared from the next request on)
		local function register(e, t)
			local tname = e.names[t.name]
			if not tname or e.registered[tname] then
				return tname
			end
			owned[tname] = e.name
			local remove = ctx.tools:register(tname, {
				description = ("[MCP %s] %s"):format(e.name, t.description or t.name),
				parameters = type(t.inputSchema) == "table" and t.inputSchema or { type = "object" },
				unconfined = true,
				side_effect = (type(t.annotations) == "table" and t.annotations.readOnlyHint) and "read" or "external",
				summary = function()
					return ("%s:%s"):format(e.name, t.name)
				end,
				execute = function(a)
					local timeout = e.srv.call_timeout_ms or cfg.call_timeout_ms
					local cok, r = pcall(function()
						local client = client_of(e.name)
						return client:call(t.name, a or {}, { timeout_ms = timeout })
					end)
					if not cok then
						return { content = ("MCP %s: %s"):format(e.name, tostring(r)), is_error = true }
					end
					return { content = content_of(e.name, r), is_error = r.isError == true }
				end,
			})
			e.registered[tname] = type(remove) == "function" and remove or function() end
			-- Unlike the legacy approval hash, the definition fingerprint must preserve JSON
			-- array/object distinctions (including empty arrays in schema defaults and enums).
			e.registered_defs[tname] = mare.json.encode(t)
			return tname
		end
		local function unregister(e, tname)
			local remove = e.registered[tname]
			if remove then
				e.registered[tname] = nil
				e.registered_defs[tname] = nil
				owned[tname] = nil
				pcall(remove)
			end
		end

		--- a (new) tool list: add new tools, withdraw removed ones, refresh the cache
		apply_tools = function(e, tools)
			tools = filter_tools(e, tools)
			e.tools = tools
			e.names = name_tools(e, tools)
			local keep = {}
			for _, t in ipairs(tools) do
				keep[e.names[t.name]] = t
			end
			local replace = {}
			for tname in pairs(e.registered) do
				if not keep[tname] then
					unregister(e, tname)
				elseif e.registered_defs[tname] ~= mare.json.encode(keep[tname]) then
					-- The name survived, but its schema, description or safety hints changed.
					-- Re-register even a previously discovered deferred tool, so approval and
					-- validation use the new definition instead of stale readOnlyHint data.
					replace[#replace + 1] = tname
				end
			end
			for _, tname in ipairs(replace) do
				unregister(e, tname)
				register(e, keep[tname])
			end
			if e.tier ~= "direct" then
				pending_cache[e.name] = tools
			end
			local direct, cm = {}, {}
			for _, t in ipairs(tools) do
				local tt = tool_tier(e, t.name)
				if tt == "direct" then
					direct[#direct + 1] = register(e, t)
				elseif tt == "codemode" and codemode then
					cm[#cm + 1] = t
				end
			end
			if #cm > 0 then
				ctx:emit("mcp/codemode", { server = e.name, tools = cm })
			end
			return direct
		end

		-- ---- prompts as slash commands `/mcp__<server>__<prompt>` (Claude Code) ----------

		local function prompt_args(p, line)
			local decl = type(p.arguments) == "table" and p.arguments or {}
			local args, pos = {}, {}
			for tok in (line or ""):gmatch("%S+") do
				local k, v = tok:match("^([%w_%-]+)=(.*)$")
				if k then
					args[k] = v
				else
					pos[#pos + 1] = tok
				end
			end
			local free = {}
			for _, d in ipairs(decl) do
				if args[d.name] == nil then
					free[#free + 1] = d.name
				end
			end
			for i, v in ipairs(pos) do
				local slot = free[i]
				if not slot then
					if free[#free] then
						args[free[#free]] = args[free[#free]] .. " " .. v
					end
				else
					args[slot] = v
				end
			end
			for _, d in ipairs(decl) do
				if d.required and (args[d.name] == nil or args[d.name] == "") then
					local usage = {}
					for _, x in ipairs(decl) do
						usage[#usage + 1] = x.required and ("<%s>"):format(x.name) or ("[%s]"):format(x.name)
					end
					error(("missing argument %s — usage: %s"):format(d.name, table.concat(usage, " ")))
				end
			end
			return args
		end
		apply_prompts = function(e, prompts)
			e.prompts = {}
			if not ctx.commands then
				return
			end
			for _, p in ipairs(type(prompts) == "table" and prompts or {}) do
				if type(p) == "table" and type(p.name) == "string" then
					e.prompts[p.name] = p
					local cmd = "mcp__" .. sanitize(e.name) .. "__" .. sanitize(p.name)
					if not e.prompt_cmds[cmd] then
						e.prompt_cmds[cmd] = true
						local pname = p.name
						local args_doc = {}
						for _, a in ipairs(type(p.arguments) == "table" and p.arguments or {}) do
							args_doc[#args_doc + 1] = a.required and ("<%s>"):format(a.name) or ("[%s]"):format(a.name)
						end
						ctx.commands:register(cmd, {
							description = ("[MCP %s prompt] %s%s"):format(
								e.name,
								p.description or pname,
								#args_doc > 0 and (" — " .. table.concat(args_doc, " ")) or ""
							),
							run = function(line)
								local cur = e.prompts[pname]
								if not cur then
									error(("MCP %s no longer offers the prompt %s"):format(e.name, pname))
								end
								local args = prompt_args(cur, line)
								local client = client_of(e.name)
								local r = client:get_prompt(
									pname,
									args,
									{ timeout_ms = e.srv.call_timeout_ms or cfg.call_timeout_ms }
								)
								local texts = {}
								for _, m in ipairs(type(r.messages) == "table" and r.messages or {}) do
									local c = m.content
									if type(c) == "table" and c.type == "text" then
										texts[#texts + 1] = c.text
									elseif
										type(c) == "table"
										and c.type == "resource"
										and type(c.resource) == "table"
									then
										texts[#texts + 1] = c.resource.text
											or ("[resource " .. tostring(c.resource.uri) .. "]")
									elseif type(c) == "table" then
										texts[#texts + 1] = ("[%s content]"):format(tostring(c.type))
									end
								end
								ctx:emit("input/submit", { text = table.concat(texts, "\n\n") })
							end,
						})
					end
				end
			end
		end

		-- ---- elicitation: a form in the UI; headless always declines (Codex, Claude Code) --

		local function elicit(e, client, ev)
			local p = type(ev.params) == "table" and ev.params or {}
			local function answer(r)
				pcall(client.respond, client, ev.id, r)
			end
			if not mare.ui.connected() or p.mode == "url" then
				return answer({ action = "decline" })
			end
			local i = mare.ui.select({
				title = ("MCP %s asks for input"):format(e.name),
				body = tostring(p.message or ""),
				items = { "Answer", "Decline", "Cancel" },
			})
			if i ~= 1 then
				return answer({ action = i == 2 and "decline" or "cancel" })
			end
			local schema = type(p.requestedSchema) == "table" and p.requestedSchema or {}
			local props = type(schema.properties) == "table" and schema.properties or {}
			local names = {}
			for k in pairs(props) do
				names[#names + 1] = k
			end
			table.sort(names)
			local content = {}
			for _, k in ipairs(names) do
				local f = props[k]
				local title = ("%s%s"):format(f.title or k, f.description and (" — " .. f.description) or "")
				local enum = f.enum or (type(f.items) == "table" and f.items.enum)
				if f.type == "boolean" then
					local j = mare.ui.select({ title = title, items = { "yes", "no" } })
					if not j then
						return answer({ action = "cancel" })
					end
					content[k] = j == 1
				elseif type(enum) == "table" then
					local j = mare.ui.select({ title = title, items = enum })
					if not j then
						return answer({ action = "cancel" })
					end
					content[k] = enum[j]
				else
					local v = mare.ui.input({ title = title, placeholder = f.default and tostring(f.default) or "" })
					if v == nil then
						return answer({ action = "cancel" })
					end
					if f.type == "number" or f.type == "integer" then
						v = tonumber(v)
					end
					content[k] = v
				end
			end
			answer({ action = "accept", content = content })
		end

		--- server events: list_changed (debounced in the core), reconnects, elicitation
		watch = function(e, client)
			ctx:spawn(function()
				while true do
					local ok, ev = pcall(client.next_event, client)
					if not ok or ev == nil or e.client ~= client then
						break
					end
					if ev.type == "elicit" then
						ctx:spawn(elicit, e, client, ev)
					else
						local rok, err = true, nil
						if ev.type ~= "reconnected" then
							rok, err = pcall(client.refresh, client)
						end
						if rok then
							local tools = client:tools()
							if in_turn then
								pending_tools[e.name] = { client = client, tools = tools }
							else
								apply_tools(e, tools)
							end
							apply_prompts(e, client:prompts())
							e.resources = client:resources()
							e.templates = client:resource_templates()
							ctx:emit("mcp/changed", { server = e.name })
						else
							mare.mcp.log(e.name, "warn", "refresh after " .. ev.type .. ": " .. tostring(err))
						end
					end
				end
			end)
		end

		connect = function(name, quiet, defer_if_busy)
			local e = servers[name]
			if e.connecting then
				-- A client can exist while its tools are still being registered.
				local deadline = mare.task.clock() + spec_of(e).timeout_ms + 5000
				while e.connecting and mare.task.clock() < deadline do
					mare.task.sleep(20)
				end
				return e.client ~= nil and not e.connecting and e.state == "connected"
			end
			if e.client then
				return true
			end
			if blocked(e) then
				return false
			end
			if e.srv.oauth and e.srv.url and not mare.mcp.has_credentials(name, e.srv.url) then
				e.state, e.error = "needs_login", ("not logged in — run /mcp login %s"):format(name)
				return false
			end
			e.connecting, e.error, e.state = true, nil, "connecting"
			local ok, client = pcall(mare.mcp.connect, spec_of(e))
			if not ok then
				e.connecting = false
				fail(e, client, quiet)
				return false
			end
			-- A transport is not ready until its tools and prompts are available and registered.
			-- These operations may yield: retain `connecting` through the entire sequence.
			local previous = {}
			for name in pairs(e.registered) do
				previous[name] = true
			end
			local ready, direct = pcall(function()
				local iok, info = pcall(client.info, client)
				local resources = client:resources()
				local templates = client:resource_templates()
				local tools = client:tools()
				local prompts = client:prompts()
				e.client, e.info, e.resources, e.templates = client, iok and info or {}, resources, templates
				local declared = {}
				if in_turn and defer_if_busy then
					pending_tools[e.name] = { client = client, tools = tools }
				else
					declared = apply_tools(e, tools)
				end
				apply_prompts(e, prompts)
				watch(e, client)
				return declared
			end)
			if not ready then
				e.connecting, e.client = false, nil
				pending_tools[e.name] = nil
				for name in pairs(e.registered) do
					if not previous[name] then
						unregister(e, name)
					end
				end
				pcall(client.close, client)
				fail(e, direct, quiet)
				return false
			end
			ctx:on_dispose(function()
				pcall(client.close, client)
			end)
			e.connecting, e.state, e.told = false, "connected", nil
			ctx:emit("mcp/ready", { server = name, tools = direct })
			return true
		end

		local function disconnect(e)
			local c = e.client
			e.client = nil
			if c then
				pcall(c.close, c)
			end
		end

		-- ---- build the entries ------------------------------------------------------------

		local norm_owner = {}
		table.sort(order)
		for _, name in ipairs(order) do
			local m = merged[name]
			local e = {
				name = name,
				raw = m.raw,
				source = m.source,
				file = m.file,
				tools = {},
				names = {},
				registered = {},
				registered_defs = {},
				prompt_cmds = {},
				prompts = {},
				resources = {},
				templates = {},
				state = "idle",
			}
			e.srv = resolve(e)
			e.tier = server_tier(name, e.srv)
			-- names that differ only in - and _ sanitize alike: the second is rejected (pi)
			local key = name:gsub("%-", "_")
			if norm_owner[key] then
				e.rejected = ("server name %s collides with %s after sanitizing; rename one"):format(
					name,
					norm_owner[key]
				)
				config_errors[#config_errors + 1] = e.rejected
			else
				norm_owner[key] = name
			end
			if type(e.srv.type) == "string" and e.srv.type:lower() == "sse" then
				e.rejected = "the legacy SSE transport isn't supported; use the server's streamable HTTP endpoint "
					.. "(commonly /mcp instead of /sse)"
			elseif not (type(e.srv.command) == "string" or type(e.srv.url) == "string") then
				e.rejected = "needs `command` (stdio) or `url` (streamable HTTP)"
			end
			servers[name] = e
			local st, why = blocked(e)
			if st then
				e.state, e.error = st, (st ~= "disabled") and why or nil
			end
			if e.tier ~= "direct" then
				e.tools = filter_tools(e, load_cache(name) or {})
				e.names = name_tools(e, e.tools)
				e.cached = #e.tools > 0
			end
		end
		-- direct tools of a non-direct server, from its cached list: declared from the first
		-- request on (calling one connects the server)
		for _, name in ipairs(order) do
			local e = servers[name]
			if e.cached and not blocked(e) and has_direct_tools(e) then
				for _, t in ipairs(e.tools) do
					if tool_tier(e, t.name) == "direct" then
						register(e, t)
					end
				end
			end
		end
		for _, err in ipairs(config_errors) do
			mare.mcp.log("config", "error", err)
		end

		--- start the servers that connect at startup: `direct` and `required` ones
		local function start(e)
			if blocked(e) or e.client or e.connecting then
				return
			end
			if eager(e) then
				e.connecting = true -- the barrier waits from the start
				e.state = "connecting"
				ctx:spawn(function()
					e.connecting = false
					connect(e.name, false, true)
				end)
			end
		end
		for _, name in ipairs(order) do
			start(servers[name])
		end

		-- approvals at startup: `--approve-mcps` approves all; the TUI asks; headless says how
		local waiting = {}
		for _, name in ipairs(order) do
			if servers[name].state == "needs_approval" then
				waiting[#waiting + 1] = servers[name]
			end
		end
		local function after_approval(e)
			e.state, e.error = "idle", nil
			local st, why = blocked(e)
			if st then
				e.state, e.error = st, why
			end
			start(e)
		end
		if #waiting > 0 then
			if mare.args and mare.args.approve_mcps then
				for _, e in ipairs(waiting) do
					approve(e)
					after_approval(e)
				end
			else
				for _, e in ipairs(waiting) do
					e.approval_pending = true
				end
				ctx:spawn(function()
					for _ = 1, 150 do
						if mare.ui.connected() then
							break
						end
						mare.task.sleep(20)
					end
					if not mare.ui.connected() then
						for _, e in ipairs(waiting) do
							e.approval_pending = false
						end
						local names = {}
						for _, e in ipairs(waiting) do
							names[#names + 1] = e.name
						end
						mare.ui.notify(
							("MCP servers not approved yet (not started): %s — pass --approve-mcps or run /mcp approve <name>"):format(
								table.concat(names, ", ")
							),
							"warning"
						)
						return
					end
					for _, e in ipairs(waiting) do
						local what = e.srv.command
								and (e.srv.command .. " " .. table.concat(
									type(e.srv.args) == "table" and e.srv.args or {},
									" "
								))
							or tostring(e.srv.url)
						local ok, err = pcall(function()
							local i = mare.ui.select({
								title = ("Start the MCP server %s from %s?"):format(e.name, e.file),
								body = { what, "Approval is remembered until its configuration changes." },
								items = { "Approve and start", "Not now" },
							})
							if i == 1 then
								approve(e)
								after_approval(e)
							end
						end)
						e.approval_pending = false
						if not ok then
							fail(e, err, true)
						end
					end
				end)
			end
		end
		-- a project trusted mid-session: its approved stdio servers may start now
		ctx:on("trust/changed", function(ev)
			if type(ev) == "table" and ev.trusted then
				for _, name in ipairs(order) do
					local e = servers[name]
					if e.state == "untrusted" and mare.trusted then
						after_approval(e)
					end
				end
			end
		end)

		-- send-time readiness barrier (SPEC §3.2.1, §3.6 part six): the first request waits for
		-- `direct` servers still connecting, at most ready_timeout_ms; `required` servers are
		-- waited for until they connect or fail, and a failed one stops the request
		local waited = false
		ctx:on("request/prepare", function(event)
			flush_cache()
			if waited then
				return
			end
			local cancel = event and event.cancel
			local deadline = mare.task.clock() + (cfg.ready_timeout_ms or 10000)
			local function pending()
				local names, required, awaiting_approval = {}, false, false
				for _, n in ipairs(order) do
					local e = servers[n]
					local approval = e.srv.required and e.approval_pending and mare.ui.connected() and enabled(e)
					if (e.connecting and eager(e)) or approval then
						names[#names + 1] = n
						required = required or e.srv.required == true
						awaiting_approval = awaiting_approval or approval
					end
				end
				return names, required, awaiting_approval
			end
			local names, required, awaiting_approval = pending()
			local shown = false
			while #names > 0 and (required or mare.task.clock() < deadline) do
				shown = true
				local label = awaiting_approval and "Waiting for MCP approval: " or "Connecting MCP: "
				pcall(mare.ui.working, label .. table.concat(names, ", "))
				if not mare.task.sleep(25, cancel) then
					return
				end
				names, required, awaiting_approval = pending()
			end
			waited = true
			-- the turn is running (the ui plugin showed "Thinking" on agent/start): put that back
			-- after our own label, never clear it — clearing hid the running turn whenever the first
			-- request went out with nothing to wait for
			if shown then
				pcall(mare.ui.working, "Thinking")
			end
			if #names > 0 then
				mare.ui.notify(
					("MCP %s not ready after %ds; sending without %s tools"):format(
						table.concat(names, ", "),
						math.floor((cfg.ready_timeout_ms or 10000) / 1000),
						#names == 1 and "its" or "their"
					),
					"warning"
				)
			end
		end, { timeout_ms = false }) -- approvals may require human input; connection I/O has its own timeout

		-- Recheck on every prompt, including after the first failed or cancelled attempt.
		-- Unlike a normal event, a denial or listener error is propagated before provider I/O.
		ctx:on("request/ready", function()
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
		end)

		-- ---- tool_search (after Claude Code's ToolSearch) and the resource tools ----------

		local function has_tier(tier)
			for _, e in pairs(servers) do
				if not e.rejected and enabled(e) and e.tier ~= "hidden" then
					if e.tier == tier then
						return true
					end
					for _, t in pairs(type(e.srv.tools) == "table" and e.srv.tools or {}) do
						if t == tier then
							return true
						end
					end
				end
			end
			return false
		end

		local resource_defs = {} -- name → tool definition (registered directly or via tool_search)
		local function catalog()
			-- deferred servers without a cached tool list connect now (first use)
			for _, n in ipairs(order) do
				local e = servers[n]
				if e.tier == "deferred" and not e.client and not e.cached and not blocked(e) then
					if connect(n, true) then
						e.cached = true
					end
				end
			end
			local out = {}
			for _, n in ipairs(order) do
				local e = servers[n]
				if not blocked(e) then
					for _, t in ipairs(e.tools or {}) do
						if tool_tier(e, t.name) == "deferred" and e.names[t.name] then
							out[#out + 1] = { server = n, tool = t, name = e.names[t.name] }
						end
					end
				end
			end
			for rname, def in pairs(resource_defs) do
				if not ctx.tools:get(rname) then
					out[#out + 1] =
						{ resource = true, tool = { name = rname, description = def.description }, name = rname }
				end
			end
			table.sort(out, function(a, b)
				return a.name < b.name
			end)
			return out
		end
		local resources_registered = {}
		local function register_resource_tool(rname)
			if not resources_registered[rname] then
				resources_registered[rname] = true
				ctx.tools:register(rname, resource_defs[rname])
			end
		end

		if has_tier("deferred") then
			ctx.tools:register("tool_search", {
				description = "Find MCP tools that aren't loaded yet and load them. Query with keywords "
					.. '(e.g. "github issues"), or "select:<tool>,<tool>" for exact names. Loaded tools can '
					.. "be called from your next step.",
				parameters = {
					type = "object",
					properties = {
						query = { type = "string", description = 'Keywords, or "select:name1,name2"' },
						max_results = { type = "integer", description = "Maximum tools to load (default 5)" },
					},
					required = { "query" },
				},
				readonly = true,
				side_effect = "read",
				summary = function(a)
					return tostring(a.query or "")
				end,
				execute = function(a)
					local q = tostring(a.query or "")
					local limit = tonumber(a.max_results) or cfg.search_results or 5
					local all = catalog()
					local hits = {}
					local sel = q:match("^%s*select:(.+)$")
					if sel then
						for want in sel:gmatch("[^,%s]+") do
							for _, c in ipairs(all) do
								if c.name == want or c.tool.name == want then
									hits[#hits + 1] = c
								end
							end
						end
					else
						local words = {}
						for w in q:lower():gmatch("[%w_%-]+") do
							words[#words + 1] = w
						end
						local scored = {}
						for _, c in ipairs(all) do
							local e = c.server and servers[c.server]
							local name = ((c.server or "mcp") .. " " .. c.tool.name):lower()
							local desc = (tostring(c.tool.description or "") .. " " .. tostring(
								e and e.srv.description or ""
							)):lower()
							local score = 0
							for _, w in ipairs(words) do
								if name:find(w, 1, true) then
									score = score + 2
								end
								if desc:find(w, 1, true) then
									score = score + 1
								end
							end
							if score > 0 then
								scored[#scored + 1] = { c = c, score = score }
							end
						end
						table.sort(scored, function(x, y)
							return x.score > y.score or (x.score == y.score and x.c.name < y.c.name)
						end)
						for i = 1, math.min(limit, #scored) do
							hits[#hits + 1] = scored[i].c
						end
					end
					if #hits == 0 then
						return { content = ("No MCP tools match %q (%d deferred tools known)."):format(q, #all) }
					end
					local lines, loaded = {}, {}
					for _, c in ipairs(hits) do
						if c.resource then
							register_resource_tool(c.name)
						else
							register(servers[c.server], c.tool)
						end
						loaded[#loaded + 1] = c.name
						lines[#lines + 1] = ("- %s: %s"):format(c.name, c.tool.description or c.tool.name)
					end
					ctx:emit("mcp/loaded", { tools = loaded })
					return {
						content = "Loaded these tools; call them from your next step:\n" .. table.concat(lines, "\n"),
					}
				end,
			})
		end

		-- resources (pi mcp.md:240-250, Codex resource_client.rs): the widest tier among the
		-- servers decides whether they're declared or found with tool_search
		local function resource_servers(only)
			local out = {}
			for _, n in ipairs(order) do
				local e = servers[n]
				if (not only or only == n) and not blocked(e) and e.tier ~= "hidden" then
					out[#out + 1] = e
				end
			end
			return out
		end
		local function each_resource_server(server, fn)
			local list = resource_servers(server)
			if server and #list == 0 then
				error("no usable MCP server named " .. tostring(server))
			end
			for _, e in ipairs(list) do
				local ok = pcall(client_of, e.name)
				if ok then
					fn(e)
				end
			end
		end
		resource_defs.list_mcp_resources = {
			description = "List resources offered by MCP servers (JSON: server, uri, name, mimeType …). "
				.. "Without `server`, lists every server's resources.",
			parameters = {
				type = "object",
				properties = { server = { type = "string", description = "Only this MCP server" } },
			},
			readonly = true,
			side_effect = "read",
			unconfined = true,
			execute = function(a)
				local out = {}
				local ok, err = pcall(each_resource_server, a.server, function(e)
					for _, r in ipairs(e.resources or {}) do
						local x = table.copy(r)
						x.server = e.name
						x.icons = nil
						if not tostring(x.uri or ""):match("^ui://") then
							out[#out + 1] = x
						end
					end
				end)
				if not ok then
					return { content = tostring(err), is_error = true }
				end
				return { content = mare.json.encode({ server = a.server, resources = out }) }
			end,
		}
		resource_defs.list_mcp_resource_templates = {
			description = "List resource URI templates offered by MCP servers (JSON). Without `server`, lists "
				.. "every server's templates.",
			parameters = {
				type = "object",
				properties = { server = { type = "string", description = "Only this MCP server" } },
			},
			readonly = true,
			side_effect = "read",
			unconfined = true,
			execute = function(a)
				local out = {}
				local ok, err = pcall(each_resource_server, a.server, function(e)
					for _, r in ipairs(e.templates or {}) do
						local x = table.copy(r)
						x.server = e.name
						out[#out + 1] = x
					end
				end)
				if not ok then
					return { content = tostring(err), is_error = true }
				end
				return { content = mare.json.encode({ server = a.server, resourceTemplates = out }) }
			end,
		}
		resource_defs.read_mcp_resource = {
			description = "Read a resource from an MCP server by its URI.",
			parameters = {
				type = "object",
				properties = {
					server = { type = "string", description = "The MCP server" },
					uri = { type = "string", description = "The resource URI" },
				},
				required = { "server", "uri" },
			},
			readonly = true,
			side_effect = "read",
			unconfined = true,
			execute = function(a)
				local ok, r = pcall(function()
					if not servers[a.server] then
						error("no MCP server named " .. tostring(a.server))
					end
					local client = client_of(a.server)
					local e = servers[a.server]
					return client:read_resource(
						tostring(a.uri),
						{ timeout_ms = e.srv.call_timeout_ms or cfg.call_timeout_ms }
					)
				end)
				if not ok then
					return { content = ("MCP %s: %s"):format(tostring(a.server), tostring(r)), is_error = true }
				end
				local parts = {}
				for _, c in ipairs(type(r.contents) == "table" and r.contents or {}) do
					if c.text then
						parts[#parts + 1] = { type = "text", text = limit_text(c.text) }
					elseif c.blob and tostring(c.mimeType or ""):match("^image/") and images_supported() then
						parts[#parts + 1] = { type = "image", data = c.blob, mime = c.mimeType }
					elseif c.blob then
						local bok, bytes = pcall(mare.crypto.base64_decode, c.blob)
						local sok, path = false, nil
						if bok then
							sok, path = pcall(mare.mcp.spill, bytes, "bin")
						end
						parts[#parts + 1] = {
							type = "text",
							text = ("[binary resource %s (%s)%s]"):format(
								tostring(c.uri),
								tostring(c.mimeType or "?"),
								sok and (" saved to " .. path) or ""
							),
						}
					end
				end
				if #parts == 0 then
					parts[1] = { type = "text", text = "(empty resource)" }
				end
				return { content = parts }
			end,
		}
		if next(servers) then
			if has_tier("direct") then
				for rname in pairs(resource_defs) do
					register_resource_tool(rname)
				end
			end
		end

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
		if ctx.context then
			ctx.context:section({
				name = "mcp",
				order = 9500,
				text = function()
					local lines = {}
					for _, n in ipairs(order) do
						local e = servers[n]
						if not blocked(e) then
							local how = e.tier == "direct" and "tools listed below"
								or e.tier == "codemode" and "from codemode scripts"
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
		end

		-- ---- actions shared by /mcp, the CLI and doctor --------------------------------

		local function transport_of(e)
			if e.srv.command then
				return "stdio",
					table.concat(
						{ e.srv.command, table.concat(type(e.srv.args) == "table" and e.srv.args or {}, " ") },
						" "
					)
			end
			return "http", mare.mcp.redact(tostring(e.srv.url))
		end
		local function state_of(e)
			if e.client then
				local ok, st = pcall(e.client.status, e.client)
				if ok and st ~= "connected" then
					return "disconnected"
				end
				return "connected"
			end
			local st = blocked(e)
			return st or e.state or "idle"
		end
		local function sorted_entries()
			local list = {}
			for _, n in ipairs(order) do
				list[#list + 1] = servers[n]
			end
			table.sort(list, function(a, b)
				local ra, rb = SOURCE_RANK[a.source] or 9, SOURCE_RANK[b.source] or 9
				if ra ~= rb then
					return ra < rb
				end
				return a.name < b.name
			end)
			return list
		end
		local function summary_line(e)
			local st = state_of(e)
			local kind, where = transport_of(e)
			local count = #(e.tools or {})
			local extra = e.error and st ~= "connected" and ("  — " .. e.error) or ""
			if #(e.missing or {}) > 0 then
				extra = extra .. "  (missing variables: " .. table.concat(e.missing, ", ") .. ")"
			end
			return ("%-20s %-15s %-8s %-8s %s  %d tools%s"):format(
				e.name,
				st,
				e.source,
				e.tier,
				kind .. " " .. where,
				count,
				extra
			)
		end

		local function find(name)
			local e = servers[name or ""]
			if not e then
				error("no MCP server named " .. tostring(name))
			end
			return e
		end
		local actions = {}
		function actions.reconnect(name)
			local e = find(name)
			if e.client then
				local ok, err = pcall(e.client.reconnect, e.client)
				if not ok then
					fail(e, err, true)
					disconnect(e)
					return false, e.error
				end
				return true
			end
			e.error = nil
			return connect(name, true), e.error
		end
		function actions.enable(name)
			local e = find(name)
			set_enabled(e, true)
			if e.state == "disabled" then
				e.state, e.error = "idle", nil
			end
			after_approval(e)
			return true
		end
		function actions.disable(name)
			local e = find(name)
			set_enabled(e, false)
			disconnect(e)
			for tname in pairs(e.registered) do
				unregister(e, tname)
			end
			e.state, e.error = "disabled", nil
			return true
		end
		function actions.approve(name)
			local e = find(name)
			approve(e)
			after_approval(e)
			return true
		end
		--- OAuth login; `on_url(url)` shows the address. Only for servers with `oauth`.
		function actions.login(name, on_url)
			local e = servers[name or ""]
			if not e then
				error("no MCP server named " .. tostring(name))
			end
			if not (e.srv.url and e.srv.oauth) then
				error(
					("MCP server %s has no `oauth` configured — /mcp login only applies to OAuth servers"):format(
						name
					)
				)
			end
			local opts = type(e.srv.oauth) == "table" and e.srv.oauth or {}
			local login = mare.mcp.oauth_begin(e.srv.url, name, opts)
			pcall(mare.proc.open, login.url)
			on_url(login.url)
			-- the browser on another machine (SSH): paste the redirected address instead
			local ssh = (mare.env.get("SSH_CONNECTION") or mare.env.get("SSH_TTY") or "") ~= ""
			if ssh and mare.ui.connected() then
				ctx:spawn(function()
					local pasted = mare.ui.input({
						title = "Browser on another machine? Paste the address it was redirected to",
						placeholder = login.redirect .. "?code=…",
					})
					if pasted and pasted ~= "" then
						login:paste(pasted)
					end
				end)
			end
			login:finish()
			-- the old connection is closed before reconnecting with the new tokens
			disconnect(e)
			e.state, e.error, e.told = "idle", nil, nil
			if eager(e) then
				connect(name, true)
			end
			return true
		end
		function actions.logout(name)
			local e = servers[name or ""]
			if not e then
				error("no MCP server named " .. tostring(name))
			end
			local had = mare.mcp.logout(name, e.srv.url)
			disconnect(e)
			if e.srv.oauth then
				e.state = "needs_login"
			end
			return had
		end
		local function tools_lines(e)
			local lines = {}
			for _, t in ipairs(e.tools or {}) do
				lines[#lines + 1] = ("%s  [%s]"):format(e.names[t.name] or t.name, tool_tier(e, t.name))
				for l in tostring(t.description or ""):gmatch("[^\n]+") do
					lines[#lines + 1] = "  " .. l
				end
				lines[#lines + 1] = "  schema: " .. mare.json.encode(t.inputSchema or { type = "object" })
			end
			if #lines == 0 then
				lines[1] = "(no tools known yet)"
			end
			return lines
		end
		local function tools_text(e)
			return table.concat(tools_lines(e), "\n")
		end

		-- ---- /mcp ---------------------------------------------------------------------

		if ctx.commands then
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
		end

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
						if enabled(e) and st ~= "connected" and st ~= "disabled" then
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

		ctx:provide("mcp", {
			--- status() -> { servers = { … }, errors = { … } } (see the top of this file)
			status = function()
				local list = {}
				for _, e in ipairs(sorted_entries()) do
					local kind, where = transport_of(e)
					local st = state_of(e)
					list[#list + 1] = {
						name = e.name,
						state = st,
						source = e.source,
						tier = e.tier,
						transport = kind,
						target = where,
						tools = #(e.tools or {}),
						error = st ~= "connected" and e.error or nil,
						missing = #(e.missing or {}) > 0 and { table.unpack(e.missing) } or nil,
					}
				end
				return { servers = list, errors = { table.unpack(config_errors) } }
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
