-- permissions.argv: argv normalization (executable key, wrappers) and argv / cwd rule matching;
-- part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply.
return function(D)
	---------------------------------------------------------------------------
	-- rules
	---------------------------------------------------------------------------
	-- The execution directory is passed per call, never shared across concurrent votes.
	local function glob_ok(pattern, cwd, conservative, is_remote, remote_home)
		if not pattern then
			return true
		end
		local here = cwd or mare.cwd
		local globs = D.rules.path_globs(pattern, nil, is_remote, remote_home)
		if not globs then
			return conservative == true
		end
		for _, glob in ipairs(globs) do
			local literal = glob:literal()
			if literal then
				if mare.fs.path_within(here, literal, conservative == true) then
					return true
				end
			elseif glob:matches(here, conservative == true) or glob:covers_recursive(here, conservative == true) then
				return true
			end
		end
		return false
	end
	-- Executable key: basename and platform case normalization.
	-- Only deny/prompt matching may use the core's unwrapped command; allow rules and session
	-- approvals keep path separators so a path-named program (`./git`) never borrows a bare-name
	-- allow rule (`git`).
	local FOLD = mare.os == "macos" or mare.os == "windows"
	local WIN = mare.os == "windows"
	local function is_win_path(w)
		return w:match("^[/\\]") or w:match("^%.%.?[/\\]") or w:match("^%a:[/\\]")
	end
	local function exe_norm(w, strip_dir, shell)
		w = tostring(w or "")
		if shell == "powershell" or (WIN and is_win_path(w)) then
			w = w:gsub("\\", "/")
		else
			w = w:gsub("\\", "")
		end
		if strip_dir then
			w = w:match("([^/]+)$") or w
		end
		if WIN then
			w = w:gsub("%.[eE][xX][eE]$", "")
		end
		return FOLD and w:lower() or w
	end
	local function exe_key(w, shell)
		return exe_norm(w, true, shell)
	end
	-- Allow rules and session approvals keep the original execution argv.
	local function norm_argv(argv, strip_dir, shell)
		local out = {}
		for i, word in ipairs(argv) do
			out[i] = i == 1 and exe_norm(word, strip_dir, shell) or word
		end
		return out
	end
	local RM_LONG = {
		"force",
		"interactive",
		"one-file-system",
		"no-preserve-root",
		"preserve-root",
		"recursive",
		"dir",
		"verbose",
		"help",
		"version",
	}
	local function resolve_rm_long(spelled)
		for _, opt in ipairs(RM_LONG) do
			if opt == spelled then
				return opt
			end
		end
		if spelled == "" then
			return nil
		end
		local hit
		for _, opt in ipairs(RM_LONG) do
			if string.sub(opt, 1, #spelled) == spelled then
				if hit then
					return nil
				end
				hit = opt
			end
		end
		return hit
	end
	local function parse_rm_args(list)
		local flags = {}
		local pos = {}
		local seen_dd = false
		for i = 2, #list do
			local tok = list[i]
			if not seen_dd and tok == "--" then
				seen_dd = true
			elseif not seen_dd and string.sub(tok, 1, 2) == "--" then
				local spelled = string.match(string.sub(tok, 3), "^([^=]*)")
				local resolved = resolve_rm_long(spelled) or spelled
				if resolved == "force" then
					flags.f = true
				elseif resolved == "recursive" then
					flags.r = true
				else
					flags["--" .. resolved] = true
				end
			elseif not seen_dd and string.sub(tok, 1, 1) == "-" and #tok > 1 then
				for j = 2, #tok do
					local ch = string.sub(tok, j, j)
					if ch == "r" or ch == "R" then
						flags.r = true
					elseif ch == "f" then
						flags.f = true
					else
						flags[ch] = true
					end
				end
			else
				pos[#pos + 1] = tok
			end
		end
		return flags, pos
	end
	local function rm_canonical_match(rule_argv, cmd_argv)
		local r_flags, r_pos = parse_rm_args(rule_argv)
		if not next(r_flags) then
			return false
		end
		local c_flags, c_pos = parse_rm_args(cmd_argv)
		for k, v in pairs(r_flags) do
			if v and not c_flags[k] then
				return false
			end
		end
		if #c_pos < #r_pos then
			return false
		end
		for i, w in ipairs(r_pos) do
			if c_pos[i] ~= w then
				return false
			end
		end
		return true
	end
	local function argv_match(rule, argv, unwrapped, cwd, shell)
		if type(rule.argv) ~= "table" or #rule.argv == 0 then
			return false
		end
		local strip_dir = rule.decision ~= "allow"
		argv = norm_argv(strip_dir and unwrapped or argv, strip_dir, shell)
		local matched = #argv >= #rule.argv
		if matched then
			for i, w in ipairs(rule.argv) do
				if argv[i] ~= (i == 1 and exe_norm(w, strip_dir, shell) or w) then
					matched = false
					break
				end
			end
		end
		if
			not matched
			and strip_dir
			and #rule.argv >= 2
			and exe_norm(rule.argv[1], true, shell) == "rm"
			and argv[1] == "rm"
		then
			matched = rm_canonical_match(rule.argv, argv)
		end
		if not matched then
			return false
		end
		for _, d in ipairs(rule.deny_args or {}) do
			for j = #rule.argv + 1, #argv do
				local a = argv[j]
				if a == d or string.sub(a, 1, #d + 1) == d .. "=" or (#d == 2 and string.sub(a, 1, 2) == d) then
					return false
				end
			end
		end
		return glob_ok(rule.cwd, cwd, rule.decision ~= "allow")
	end

	return { norm_argv = norm_argv, argv_match = argv_match, exe_key = exe_key, cwd_ok = glob_ok }
end
