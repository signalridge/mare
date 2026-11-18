-- mcp.config: configuration sources merged, `${VAR}` expansion, tiers, resolve and blocked;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local cfg = D.cfg
	local config_errors, codemode, read_json, TIERS = D.config_errors, D.codemode, D.read_json, D.TIERS
	local enabled, approved = D.approvals.enabled, D.approvals.approved
	local lib = require("mare_lib")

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
	local merged = {} -- name → { raw, source, file, overlays }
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
					local changed = false
					for _, k in ipairs(OVERLAY) do
						if raw[k] ~= nil then
							prev.raw[k] = raw[k]
							changed = true
						end
					end
					if changed then
						prev.source = source
						prev.file = file
						prev.overlays = prev.overlays or {}
						prev.overlays[#prev.overlays + 1] = { source = source, file = file }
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
		local root_mcp = lib.project_file(".mcp.json")
		if root_mcp then
			add_file(root_mcp, "project")
		end
		local dot_mcp = lib.project_file(".mare/mcp.json")
		if dot_mcp then
			add_file(dot_mcp, "project")
		end
	end

	local function server_tier(name, srv)
		local t = srv.tier or cfg.tier or "deferred"
		if not TIERS[t] then
			mare.ui.notify(("mcp %s: unknown tier %q, using deferred"):format(name, tostring(t)), "warning")
			t = "deferred"
		end
		if t == "codemode" and not codemode() then
			mare.ui.notify(
				("mcp %s: no registered executor for codemode exposure; using deferred discovery"):format(name),
				"warning"
			)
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
	--- why an entry can't start now, or nil
	local function blocked(e)
		if e.rejected then
			return "error", e.rejected
		end
		local is_enabled, enabled_err = enabled(e)
		if enabled_err then
			return "error", enabled_err
		elseif not is_enabled then
			return "disabled", "disabled"
		elseif e.tier == "hidden" then
			return "disabled", "tier hidden"
		end
		local is_approved, approved_err = approved(e)
		if approved_err then
			return "error", approved_err
		elseif not is_approved then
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

	return {
		merged = merged,
		order = order,
		resolve = resolve,
		server_tier = server_tier,
		blocked = blocked,
	}
end
