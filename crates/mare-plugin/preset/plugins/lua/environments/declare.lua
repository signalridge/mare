-- environments.declare: declaration validation, project-config blocking, ssh/docker/command
-- lowering to argv[], and generation fingerprinting.
local RESERVED_IDS = { local_ = true, ["local"] = true, ["default"] = true }
RESERVED_IDS.local_ = nil

local DEFAULT_BIN = "~/.local/bin/mare"
local MAX_ID_LEN = 64

local function valid_id(id)
	if type(id) ~= "string" or #id == 0 or #id > MAX_ID_LEN then
		return false, "environment id must be 1..64 characters matching [a-z0-9][a-z0-9-]*"
	end
	if RESERVED_IDS[id] then
		return false, ("environment id %q is reserved"):format(id)
	end
	if not id:match("^[a-z0-9][a-z0-9-]*$") then
		return false, ("invalid environment id %q (must match [a-z0-9][a-z0-9-]*)"):format(id)
	end
	return true
end

local function is_abs_posix(p)
	return type(p) == "string" and p ~= "" and p:sub(1, 1) == "/" and not p:find("%z")
end

local function has_bad_chars(s)
	return s:find("[%z\1-\31\127%s]") ~= nil
end

local function posix_quote(s)
	if s == "" then
		return "''"
	end
	if not s:find("[^%w_@%%+=:,./%-]") then
		return s
	end
	return "'" .. s:gsub("'", "'\"'\"'") .. "'"
end

-- POSIX-quote `bin`, keeping a leading `~` or `~/` outside quotes so the remote shell expands it.
local function quote_bin(bin)
	if bin == "~" then
		return "~"
	end
	if bin:sub(1, 2) == "~/" then
		return "~/" .. posix_quote(bin:sub(3))
	end
	return posix_quote(bin)
end

local function has_exec_server_arg(argv)
	for _, a in ipairs(argv) do
		if a == "exec-server" then
			return true
		end
	end
	return false
end

local function copy_env(raw)
	if raw == nil then
		return {}
	end
	if type(raw) ~= "table" then
		return nil, "env must be a string-to-string table"
	end
	local out = {}
	for k, v in pairs(raw) do
		if type(k) ~= "string" or k == "" or k:find("[%z=]") then
			return nil, ("invalid environment variable name: %q"):format(tostring(k))
		end
		if type(v) ~= "string" or v:find("%z") then
			return nil, ("invalid value for environment variable %q: must be a string without NUL"):format(k)
		end
		out[k] = v
	end
	return out
end

-- Matches mare_exec::client::Launch::generation() exactly.
local function compute_generation(argv, cwd, sandbox, env)
	local hashed_env = {}
	for k, v in pairs(env or {}) do
		hashed_env[k] = mare.crypto.sha256(v)
	end
	local json = mare.json.encode_strict({
		argv = mare.json.array(argv),
		cwd = cwd,
		env = hashed_env,
		sandbox = sandbox,
	})
	return mare.crypto.sha256(json)
end

local function lower_ssh(host, bin)
	if type(host) ~= "string" or host == "" then
		return nil, "ssh host must be a non-empty string"
	end
	if host:sub(1, 1) == "-" then
		return nil, ("ssh host %q must not start with '-'"):format(host)
	end
	if has_bad_chars(host) then
		return nil, ("ssh host %q contains invalid whitespace or control characters"):format(host)
	end
	return {
		"ssh",
		"-T",
		"-o",
		"BatchMode=yes",
		"-o",
		"ConnectTimeout=10",
		"-o",
		"ServerAliveInterval=15",
		"-o",
		"ServerAliveCountMax=3",
		"-o",
		"StrictHostKeyChecking=accept-new",
		host,
		quote_bin(bin) .. " exec-server --stdio",
	}
end

local function lower_docker(container, docker_context, bin)
	if type(container) ~= "string" or container == "" then
		return nil, "docker container must be a non-empty string"
	end
	if container:sub(1, 1) == "-" then
		return nil, ("docker container %q must not start with '-'"):format(container)
	end
	if has_bad_chars(container) then
		return nil, ("docker container %q contains invalid whitespace or control characters"):format(container)
	end
	local argv = { "docker" }
	if docker_context ~= nil then
		if type(docker_context) ~= "string" or docker_context == "" then
			return nil, "docker_context must be a non-empty string"
		end
		if docker_context:sub(1, 1) == "-" then
			return nil, ("docker_context %q must not start with '-'"):format(docker_context)
		end
		if has_bad_chars(docker_context) then
			return nil, ("docker_context %q contains invalid whitespace or control characters"):format(docker_context)
		end
		argv[#argv + 1] = "--context"
		argv[#argv + 1] = docker_context
	end
	argv[#argv + 1] = "exec"
	argv[#argv + 1] = "-i"
	argv[#argv + 1] = container
	argv[#argv + 1] = "sh"
	argv[#argv + 1] = "-c"
	argv[#argv + 1] = "exec " .. quote_bin(bin) .. " exec-server --stdio"
	return argv
end

local function lower_command(cmd, args, bin)
	local argv = {}
	if type(cmd) == "string" then
		if cmd == "" or cmd:find("%z") then
			return nil, "command must be a non-empty string"
		end
		argv[1] = cmd
	elseif type(cmd) == "table" then
		if #cmd == 0 then
			return nil, "command array must not be empty"
		end
		for i, v in ipairs(cmd) do
			if type(v) ~= "string" or v == "" or v:find("%z") then
				return nil, ("command[%d] must be a non-empty string"):format(i)
			end
			argv[#argv + 1] = v
		end
	else
		return nil, "command must be a string or string array"
	end
	if args ~= nil then
		if type(args) ~= "table" then
			return nil, "args must be a string array"
		end
		for i, v in ipairs(args) do
			if type(v) ~= "string" or v:find("%z") then
				return nil, ("args[%d] must be a string without NUL"):format(i)
			end
			argv[#argv + 1] = v
		end
	end
	local appended = false
	if not has_exec_server_arg(argv) then
		argv[#argv + 1] = bin
		argv[#argv + 1] = "exec-server"
		argv[#argv + 1] = "--stdio"
		appended = true
	end
	return argv, nil, appended
end

local function normalize_decl(id, raw, source)
	local ok, err = valid_id(id)
	if not ok then
		return nil, err
	end
	if type(raw) ~= "table" then
		return nil, ("environment %q declaration must be a table"):format(id)
	end
	if not is_abs_posix(raw.cwd) then
		return nil, ("environment %q: cwd must be an absolute POSIX path"):format(id)
	end
	local sandbox = raw.sandbox
	if sandbox == nil then
		sandbox = "inherit"
	elseif sandbox ~= "inherit" and sandbox ~= "none" then
		return nil, ('environment %q: invalid sandbox %q (expected "inherit" or "none")'):format(id, tostring(sandbox))
	end
	local bin = raw.bin
	if bin == nil then
		bin = DEFAULT_BIN
	elseif type(bin) ~= "string" or bin == "" or bin:find("%z") then
		return nil, ("environment %q: bin must be a non-empty string"):format(id)
	end
	local env, eerr = copy_env(raw.env)
	if not env then
		return nil, ("environment %q: %s"):format(id, eerr)
	end
	local kinds = 0
	if raw.ssh ~= nil then
		kinds = kinds + 1
	end
	if raw.docker ~= nil then
		kinds = kinds + 1
	end
	if raw.command ~= nil then
		kinds = kinds + 1
	end
	if kinds ~= 1 then
		return nil, ("environment %q: declare exactly one of ssh, docker, or command"):format(id)
	end
	local kind, argv, lerr, appended
	if raw.ssh ~= nil then
		kind = "ssh"
		argv, lerr = lower_ssh(raw.ssh, bin)
		appended = true
	elseif raw.docker ~= nil then
		kind = "docker"
		argv, lerr = lower_docker(raw.docker, raw.docker_context, bin)
		appended = true
	else
		kind = "command"
		argv, lerr, appended = lower_command(raw.command, raw.args, bin)
	end
	if not argv then
		return nil, ("environment %q: %s"):format(id, lerr)
	end
	local generation = compute_generation(argv, raw.cwd, sandbox, env)
	return {
		id = id,
		kind = kind,
		argv = argv,
		cwd = raw.cwd,
		bin = appended and bin or nil,
		sandbox = sandbox,
		env = env,
		generation = generation,
		source = source or "user",
	}
end

-- Identify which `plugins.environments.*` keys came from project config (never allowed).
local function project_blocked_keys()
	local blocked = {
		root = false,
		default = false,
		connect_timeout_ms = false,
		bound = false,
		list_all = false,
		list_ids = {},
	}
	local sources = mare.config_sources and mare.config_sources()
	if type(sources) ~= "table" then
		return blocked
	end
	local prefix = "plugins.environments"
	for k, src in pairs(sources) do
		if type(src) == "table" and src.layer == "project" then
			if k == prefix then
				blocked.root = true
			elseif k:sub(1, #prefix + 1) == prefix .. "." then
				local rest = k:sub(#prefix + 2)
				if rest == "default" or rest:sub(1, 8) == "default." then
					blocked.default = true
				elseif rest == "connect_timeout_ms" or rest:sub(1, 19) == "connect_timeout_ms." then
					blocked.connect_timeout_ms = true
				elseif rest == "bound" or rest:sub(1, 6) == "bound." then
					blocked.bound = true
				elseif rest == "list" then
					blocked.list_all = true
				elseif rest:sub(1, 5) == "list." then
					local id = rest:sub(6):match("^([^.]+)")
					if id and id ~= "" then
						blocked.list_ids[id] = true
					end
				else
					blocked.root = true
				end
			end
		end
	end
	return blocked
end

return function(state)
	local warnings = {}
	local function add_warning(msg)
		warnings[#warnings + 1] = msg
		mare.log("warn", "environments: " .. msg)
	end

	local function flush_warnings()
		state.warnings = warnings
		if mare.config_set_warnings then
			mare.config_set_warnings("environments", #warnings > 0 and warnings or nil)
		end
		if #warnings > 0 and mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.notify then
			for _, msg in ipairs(warnings) do
				pcall(mare.ui.notify, msg, "warning")
			end
		end
	end

	local function load_config()
		if state.config_loaded then
			return state.decls
		end
		state.config_loaded = true
		state.decls = {}
		warnings = {}

		local blocked = project_blocked_keys()
		if blocked.root or blocked.list_all then
			add_warning("plugins.environments is user-scoped and was ignored because it was set in project config")
		end
		if blocked.default then
			add_warning(
				"plugins.environments.default is user-scoped and was ignored because it was set in project config"
			)
		end
		if blocked.connect_timeout_ms then
			add_warning(
				"plugins.environments.connect_timeout_ms is user-scoped and was ignored because it was set in project config"
			)
		end
		if blocked.bound then
			add_warning("plugins.environments.bound is internal and was ignored because it was set in project config")
		end

		state.effective_default = (not blocked.root and not blocked.default) and state.cfg.default or nil
		state.effective_timeout_ms = (not blocked.root and not blocked.connect_timeout_ms)
				and (tonumber(state.cfg.connect_timeout_ms) or 30000)
			or 30000
		state.effective_bound = (not blocked.root and not blocked.bound) and state.cfg.bound or nil

		local raw_list = (not blocked.root and not blocked.list_all and type(state.cfg.list) == "table")
				and state.cfg.list
			or {}
		local ids = {}
		for id in pairs(raw_list) do
			ids[#ids + 1] = id
		end
		table.sort(ids)
		for _, id in ipairs(ids) do
			if blocked.list_ids[id] then
				add_warning(
					("plugins.environments.list.%s is user-scoped and was ignored because it was set in project config"):format(
						tostring(id)
					)
				)
			elseif state.plugin_decls[id] then
				add_warning(("duplicate environment id %q ignored"):format(tostring(id)))
			else
				local decl, err = normalize_decl(id, raw_list[id], "user")
				if decl then
					state.decls[id] = decl
				else
					add_warning(err)
				end
			end
		end

		for id, decl in pairs(state.plugin_decls) do
			if not state.decls[id] then
				state.decls[id] = decl
			end
		end

		flush_warnings()
		return state.decls
	end

	local function get(id)
		local decls = load_config()
		return decls[id]
	end

	local function all()
		return load_config()
	end

	local function register_plugin(id, raw, caller)
		local decls = load_config()
		local source = require("mare_lib").caller_name(caller) or "plugin"
		local decl, err = normalize_decl(id, raw, source)
		if not decl then
			error(err, 0)
		end
		if decls[id] then
			error(("duplicate environment id %q"):format(id), 0)
		end
		decls[id] = decl
		state.plugin_decls[id] = decl
		if state.ensure_binding then
			state.ensure_binding().on_decl_changed(id, "added")
		end
		return function()
			if state.plugin_decls[id] == decl then
				state.plugin_decls[id] = nil
			end
			if state.decls and state.decls[id] == decl then
				state.decls[id] = nil
			end
			if state.ensure_binding then
				state.ensure_binding().on_decl_changed(id, "removed")
			end
		end
	end

	return {
		load_config = load_config,
		get = get,
		all = all,
		register_plugin = register_plugin,
		valid_id = valid_id,
		is_abs_posix = is_abs_posix,
		lower_ssh = lower_ssh,
		lower_docker = lower_docker,
		lower_command = lower_command,
		posix_quote = posix_quote,
		quote_bin = quote_bin,
		normalize_decl = normalize_decl,
		compute_generation = compute_generation,
	}
end
