-- permissions.argv: argv normalization (executable key, wrappers) and argv / cwd rule matching;
-- part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local P = D.P

	---------------------------------------------------------------------------
	-- rules
	---------------------------------------------------------------------------
	-- the directory the call runs in (bash: the carried-over shell directory, SPEC §8.1 part
	-- three); set by the tool/before listener for the call being judged
	-- kept in P.call_cwd (written by the tool/before listener and the service's rule_verdict)
	local function glob_ok(pattern)
		if not pattern then
			return true
		end
		local here = P.call_cwd or mare.cwd
		local p = mare.fs.resolve((pattern:gsub("/%*%*$", "")))
		return here == p or string.sub(here, 1, #p + 1) == p .. "/"
	end
	-- argv[0] as rules see it (Codex execpolicy policy.rs:24-31, :137 and
	-- is_dangerous_command.rs executable_name_lookup_key): basename, no backslash escapes,
	-- case-folded where the file system is case-insensitive; known wrappers are peeled off so
	-- `/usr/bin/git push`, `env git push`, `sudo -u x git push`, `command git push`, `g\it push`
	-- and (macOS/Windows) `Git push` all match a `git push` rule
	local FOLD = mare.os == "macos" or mare.os == "windows"
	local function exe_key(w)
		w = tostring(w or ""):gsub("\\", "")
		w = w:match("([^/]+)$") or w
		if mare.os == "windows" then
			w = w:gsub("%.[eE][xX][eE]$", "")
		end
		return FOLD and w:lower() or w
	end
	-- wrappers and how many of their own operands to skip (flags taking a value)
	local WRAP_OPTS = {
		env = { ["-u"] = 1, ["--unset"] = 1, ["-C"] = 1, ["--chdir"] = 1, ["-S"] = 1, ["--split-string"] = 1 },
		sudo = {
			["-u"] = 1,
			["-g"] = 1,
			["-U"] = 1,
			["-C"] = 1,
			["-D"] = 1,
			["-h"] = 1,
			["-p"] = 1,
			["-r"] = 1,
			["-t"] = 1,
		},
		doas = { ["-u"] = 1, ["-C"] = 1 },
		nice = { ["-n"] = 1, ["--adjustment"] = 1 },
		timeout = { ["-s"] = 1, ["--signal"] = 1, ["-k"] = 1, ["--kill-after"] = 1 },
		xargs = { ["-I"] = 1, ["-L"] = 1, ["-n"] = 1, ["-P"] = 1, ["-s"] = 1, ["-d"] = 1, ["-E"] = 1, ["-a"] = 1 },
		command = {},
		exec = { ["-a"] = 1 },
		nohup = {},
		time = {},
		stdbuf = {},
		chronic = {},
	}
	local function norm_argv(argv)
		local i, n = 1, #argv
		for _ = 1, 8 do
			local w = exe_key(argv[i])
			local opts = WRAP_OPTS[w]
			if not opts or i >= n then
				break
			end
			i = i + 1
			while i <= n do
				local a = tostring(argv[i])
				if opts[a] then
					i = i + 2
				elseif a == "--" then
					i = i + 1
					break
				elseif a:match("^%-") or (w == "env" and a:match("^[%w_]+=")) then
					i = i + 1
				elseif w == "timeout" and a:match("^[%d%.]+[smhd]?$") then
					i = i + 1 -- the duration
					break
				else
					break
				end
			end
		end
		local out = {}
		for j = i, n do
			out[#out + 1] = argv[j]
		end
		if out[1] then
			out[1] = exe_key(out[1])
		end
		return out
	end
	local function argv_match(rule, argv)
		if type(rule.argv) ~= "table" or #rule.argv == 0 then
			return false
		end
		argv = norm_argv(argv)
		if #argv < #rule.argv then
			return false
		end
		for i, w in ipairs(rule.argv) do
			if argv[i] ~= (i == 1 and exe_key(w) or w) then
				return false
			end
		end
		for _, d in ipairs(rule.deny_args or {}) do
			for j = #rule.argv + 1, #argv do
				local a = argv[j]
				if a == d or string.sub(a, 1, #d + 1) == d .. "=" or (#d == 2 and string.sub(a, 1, 2) == d) then
					return false
				end
			end
		end
		return glob_ok(rule.cwd)
	end

	return { norm_argv = norm_argv, argv_match = argv_match }
end
