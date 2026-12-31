-- Credential path reminders narrow the existing permission vote; they are not a sandbox.
return function(D)
	local cfg = D.cfg.sensitive or {}
	local off = {}
	for _, id in ipairs(cfg.disable or {}) do
		off[id] = true
	end
	for _, pattern in ipairs(cfg.patterns or {}) do
		local globs, err = D.rules.path_globs(pattern)
		assert(globs, "invalid sensitive pattern: " .. tostring(err))
	end
	local dirs = {
		{ "ssh_dir", ".ssh" },
		{ "aws_dir", ".aws" },
		{ "azure_dir", ".azure" },
		{ "gnupg_dir", ".gnupg" },
		{ "kube_dir", ".kube" },
		{ "docker_dir", ".docker" },
		{ "gcloud_dir", ".config/gcloud" },
		{ "gh_dir", ".config/gh" },
		{ "gcp_dir", ".gcp" },
	}
	local function equal(a, b, ci)
		if mare.fs.path_within(a, b, true) and mare.fs.path_within(b, a, true) then
			return true
		end
		if ci then
			local la, lb = a:lower(), b:lower()
			return mare.fs.path_within(la, lb, true) and mare.fs.path_within(lb, la, true)
		end
		return false
	end
	local function within(path, root, recursive, ci)
		if mare.fs.path_within(path, root, true) or (recursive and mare.fs.path_within(root, path, true)) then
			return true
		end
		if ci then
			local lp, lr = path:lower(), root:lower()
			return mare.fs.path_within(lp, lr, true) or (recursive and mare.fs.path_within(lr, lp, true))
		end
		return false
	end
	local function basename(path, ci)
		local name = path:match(mare.os == "windows" and "([^/\\]+)$" or "([^/]+)$") or path
		return (ci or mare.os == "windows" or mare.os == "macos") and name:lower() or name
	end
	local function basename_hit(name)
		if
			not off.env
			and (name == ".env" or name:match("^%.env%."))
			and name ~= ".env.example"
			and name ~= ".env.sample"
			and name ~= ".env.template"
		then
			return true
		end
		if not off.ssh_private_keys then
			for _, key in ipairs({ "id_rsa", "id_ed25519", "id_ecdsa" }) do
				if name ~= key .. ".pub" and (name == key or name:match("^" .. key .. "[-_%.]")) then
					return true
				end
			end
		end
		return (not off.netrc and name == ".netrc")
			or (not off.git_credentials and name == ".git-credentials")
			or (not off.npmrc and name == ".npmrc")
			or (not off.pypirc and name == ".pypirc")
	end
	local function dirname(p)
		if mare.os == "windows" then
			local d = p:match("^(.*)[/\\][^/\\]+$")
			if d and d:match("^%a:$") then
				return d .. "\\"
			end
			return d
		end
		local d = p:match("^(.*)/[^/]+$")
		if d == "" and p:sub(1, 1) == "/" then
			return "/"
		end
		return d
	end
	local function roots(path)
		if not path then
			return {}
		end
		local ok, resolved = pcall(mare.fs.resolve_path, path)
		if ok and type(resolved) == "table" then
			if resolved.logical == resolved.physical then
				return { resolved.logical }
			end
			return { resolved.logical, resolved.physical }
		end
		local logical = mare.fs.resolve(path)
		local out = { logical }
		local cur = dirname(logical)
		while cur and cur ~= "" do
			local pok, pres = pcall(mare.fs.resolve_path, cur)
			if pok and type(pres) == "table" then
				local tail = D.rules.path_suffix_after(logical, cur)
				if tail then
					local phys = pres.physical .. tail
					if phys ~= logical then
						out[#out + 1] = phys
					end
				end
				break
			end
			local parent = dirname(cur)
			if not parent or parent == cur then
				break
			end
			cur = parent
		end
		return out
	end
	local function hit(path, recursive, rctx, ci)
		if basename_hit(basename(path, ci)) then
			return true
		end
		local where = rctx.where
		local rel_tilde
		if where.remote and not where.home then
			rel_tilde = path:match("^~/(.*)$")
		end
		for _, home_root in ipairs(rctx.home or {}) do
			for _, dir in ipairs(dirs) do
				if not off[dir[1]] and within(path, home_root .. "/" .. dir[2], recursive, ci) then
					return true
				end
			end
		end
		if rel_tilde then
			for _, dir in ipairs(dirs) do
				if not off[dir[1]] and within(rel_tilde, dir[2], recursive, ci) then
					return true
				end
			end
			if
				not off.mare_auth
				and (
					equal(rel_tilde, ".config/mare/auth.json", ci) or equal(rel_tilde, ".config/mare/auth.json.bak", ci)
				)
			then
				return true
			end
			if not off.mare_mcp_oauth and within(rel_tilde, ".local/state/mare/mcp-oauth", recursive, ci) then
				return true
			end
			if not off.mare_host_token then
				local name = basename(rel_tilde, ci)
				if
					equal(rel_tilde, ".local/state/mare/host/token", ci)
					or equal(rel_tilde, ".local/state/mare/host/token.bak", ci)
					or (within(rel_tilde, ".local/state/mare/host", false, ci) and name:match("^%.token%..*%.tmp$"))
				then
					return true
				end
			end
		end
		for _, auth_path in ipairs(rctx.auth or {}) do
			if not off.mare_auth and (equal(path, auth_path, ci) or equal(path, auth_path .. ".bak", ci)) then
				return true
			end
		end
		for _, state_root in ipairs(rctx.state or {}) do
			if not off.mare_mcp_oauth and within(path, state_root .. "/mcp-oauth", recursive, ci) then
				return true
			end
			if not off.mare_host_token then
				local host = state_root .. "/host"
				local name = basename(path, ci)
				if
					equal(path, host .. "/token", ci)
					or equal(path, host .. "/token.bak", ci)
					or (within(path, host, false, ci) and name:match("^%.token%..*%.tmp$"))
				then
					return true
				end
			end
		end
		for _, pattern in ipairs(cfg.patterns or {}) do
			local globs = D.rules.path_globs(pattern, where)
			if not globs then
				return true
			end
			for _, glob in ipairs(globs) do
				if
					(recursive and glob:overlaps(path))
					or (not recursive and (glob:matches(path, true) or (ci and glob:matches(path:lower(), true))))
				then
					return true
				end
			end
		end
		return false
	end
	local function is_abs_path(p)
		if p:sub(1, 1) == "/" then
			return true
		end
		if mare.os == "windows" then
			return p:match("^%a:[/\\]") ~= nil or p:sub(1, 2) == "\\\\" or p:sub(1, 2) == "//"
		end
		return false
	end
	local function lexical_normalize(p)
		local sep = mare.os == "windows" and "\\" or "/"
		local prefix = ""
		local rest = p
		if mare.os == "windows" then
			local drive = p:match("^(%a:[/\\])")
			if drive then
				prefix = drive
				rest = p:sub(#drive + 1)
			elseif p:sub(1, 2) == "\\\\" or p:sub(1, 2) == "//" then
				prefix = p:sub(1, 2)
				rest = p:sub(3)
			elseif p:sub(1, 1) == "/" or p:sub(1, 1) == "\\" then
				prefix = p:sub(1, 1)
				rest = p:sub(2)
			end
		elseif p:sub(1, 1) == "/" then
			prefix = "/"
			rest = p:sub(2)
		end
		local parts = {}
		local pat = mare.os == "windows" and "[^/\\]+" or "[^/]+"
		for seg in rest:gmatch(pat) do
			if seg == "." or seg == "" then
			elseif seg == ".." then
				if #parts > 0 and parts[#parts] ~= ".." then
					parts[#parts] = nil
				elseif prefix == "" then
					parts[#parts + 1] = ".."
				end
			else
				parts[#parts + 1] = seg
			end
		end
		if prefix ~= "" then
			return prefix .. table.concat(parts, sep)
		end
		return #parts > 0 and table.concat(parts, sep) or "."
	end
	local function join_paths(base, rel)
		if base == "" or base == nil then
			return rel
		end
		local tail = base:sub(-1)
		local sep = (tail == "/" or (mare.os == "windows" and tail == "\\")) and ""
			or (mare.os == "windows" and "\\" or "/")
		return base .. sep .. rel
	end
	local function split_tilde(p)
		if type(p) ~= "string" or p:sub(1, 1) ~= "~" then
			return nil
		end
		local sep_pos = p:find("/", 2, true)
		if mare.os == "windows" then
			local bpos = p:find("\\", 2, true)
			if bpos and (not sep_pos or bpos < sep_pos) then
				sep_pos = bpos
			end
		end
		local prefix = sep_pos and p:sub(2, sep_pos - 1) or p:sub(2)
		local tail = sep_pos and p:sub(sep_pos + 1) or nil
		return prefix, tail
	end
	local function expand_tilde_target(p, cur_cwd, where)
		local prefix, tail = split_tilde(p)
		if prefix == nil then
			return p, nil
		end
		if prefix == "" then
			local h
			if where and where.remote then
				h = where.home
			else
				h = mare.fs.home or cur_cwd
			end
			if not h or h == "" then
				return p, nil
			end
			return tail and join_paths(h, tail) or h, nil
		end
		if prefix == "+" then
			return tail and join_paths(cur_cwd, tail) or cur_cwd, nil
		end
		if prefix == "-" then
			return p, nil
		end
		if prefix:match("^[A-Za-z0-9._-]+$") then
			return p, { user = prefix, tail = tail }
		end
		return p, nil
	end
	local function lexical_join_norm(p, cur_cwd, where)
		local expanded, user_tilde = expand_tilde_target(p, cur_cwd, where)
		if user_tilde then
			return lexical_normalize(expanded), user_tilde
		end
		if is_abs_path(expanded) then
			return lexical_normalize(expanded), nil
		end
		if where and where.remote and not where.home and split_tilde(expanded) == "" then
			return expanded, nil
		end
		return lexical_normalize(join_paths(cur_cwd, expanded)), nil
	end
	local function is_security_resolution_err(err)
		local msg = tostring(err or ""):lower()
		return msg:find("path metadata is denied", 1, true) ~= nil
			or msg:find("permission denied", 1, true) ~= nil
			or msg:find("operation not permitted", 1, true) ~= nil
			or msg:find("too many symbolic links", 1, true) ~= nil
	end
	local function explicit_sensitive_enabled()
		if cfg.enabled ~= true then
			return false
		end
		local sources = mare.config_sources and mare.config_sources()
		local src = type(sources) == "table" and sources["plugins.permissions.sensitive.enabled"] or nil
		return type(src) == "table" and src.layer ~= "default"
	end
	local function collect(call, info, repr, parsed)
		local where = require("permissions.rule_env").where_of(info, call.cwd)
		if
			cfg.enabled == false
			or (info.unconfined and not where.remote)
			or (D.presets.LIKE[D.P.preset] or D.P.preset) == "full-access"
		then
			return nil
		end
		local local_ctx = {
			where = { remote = false },
			home = roots(mare.fs.home),
			state = roots(mare.paths.state),
			auth = roots(mare.paths.auth),
		}
		local remote_home_roots, remote_state, remote_auth = {}, {}, {}
		if where.home then
			remote_home_roots[#remote_home_roots + 1] = where.home
		end
		if where.real_home and where.real_home ~= where.home then
			remote_home_roots[#remote_home_roots + 1] = where.real_home
		end
		for _, rh in ipairs(remote_home_roots) do
			remote_state[#remote_state + 1] = join_paths(rh, ".local/state/mare")
			remote_auth[#remote_auth + 1] = join_paths(rh, ".config/mare/auth.json")
		end
		local remote_ctx = { where = where, home = remote_home_roots, state = remote_state, auth = remote_auth }
		local found = {}
		local function consider(item, unresolved)
			local is_remote = item.target ~= nil or where.remote
			local rctx = is_remote and remote_ctx or local_ctx
			local ci_logical = item.case_insensitive == true
			local ci_physical = item.case_insensitive == true
			if not is_remote and item.case_insensitive == nil and mare.os ~= "windows" and mare.os ~= "macos" then
				local ok_l, rl = pcall(mare.fs.resolve_path, item.logical)
				if ok_l and type(rl) == "table" and rl.case_insensitive == true then
					ci_logical = true
				end
				if item.physical == item.logical then
					ci_physical = ci_logical
				elseif item.physical ~= nil then
					local ok_p, rp = pcall(mare.fs.resolve_path, item.physical)
					if ok_p and type(rp) == "table" and rp.case_insensitive == true then
						ci_physical = true
					end
				end
			end
			local sensitive = unresolved
				or hit(item.logical, item.recursive, rctx, ci_logical)
				or (item.physical ~= nil and hit(item.physical, item.recursive, rctx, ci_physical))
			if not sensitive and item.user_tilde and rctx.home and rctx.home[1] then
				local synth = item.user_tilde.tail and join_paths(rctx.home[1], item.user_tilde.tail) or rctx.home[1]
				synth = lexical_normalize(synth)
				sensitive = hit(synth, item.recursive, rctx, ci_logical)
			end
			if sensitive and (unresolved or not D.rules.sensitive_exempt(call, item, rctx.where)) then
				found[#found + 1] = item
			end
		end
		if info.access_state == "declared" and type(info.access) == "table" then
			for _, item in ipairs(info.access) do
				consider(item, false)
			end
		end
		-- These are advisory argv candidates, never an access declaration or a path-rule allow.
		if info.command_tool and not is_remote and repr and (repr.text or repr.argv) then
			local initial_cwd = call.cwd or mare.cwd
			if not (type(parsed) == "table" and parsed.literal_paths ~= nil) then
				local input = repr.kind == "argv" and repr.argv or repr.text
				parsed = mare.text.shell_parse(input, {
					shell = repr.shell or "bash",
					cwd = initial_cwd,
					home = where.remote and (where.home or "") or nil,
				})
			end
			for _, entry in ipairs(parsed.literal_paths or {}) do
				local candidate = type(entry) == "table" and entry.path or entry
				local eff_cwd = (type(entry) == "table" and entry.cwd) or initial_cwd
				local target, user_tilde = expand_tilde_target(candidate, eff_cwd, where)
				local ok, path
				if not where.remote then
					ok, path = pcall(mare.fs.resolve_path, target, eff_cwd)
				end
				local lex_logical, lex_user_tilde = lexical_join_norm(target, eff_cwd, where)
				local unresolved = not where.remote and not ok and is_security_resolution_err(path)
				local item = {
					shell = true,
					op = nil,
					path = candidate,
					recursive = false,
					target = where.remote and info.environment or nil,
					logical = (not where.remote and ok and path.logical) or lex_logical,
					physical = (not where.remote and ok and path.physical) or lex_logical,
					case_insensitive = (not where.remote and ok and path.case_insensitive == true) or false,
					user_tilde = user_tilde or lex_user_tilde,
				}
				consider(item, unresolved)
			end
		end
		if #found == 0 then
			return nil
		end
		local like = D.presets.LIKE[D.P.preset] or D.P.preset
		if
			D.child
			and like == "read-only"
			and not explicit_sensitive_enabled()
			and mare.subagent
			and mare.subagent.sensitive_suppressed
			and mare.subagent.sensitive_suppressed()
		then
			return nil
		end
		return found
	end
	return { collect = collect }
end
