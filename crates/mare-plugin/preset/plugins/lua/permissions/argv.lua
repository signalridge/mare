-- permissions.argv: argv normalization (executable key, wrappers) and argv / cwd rule matching;
-- part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	---------------------------------------------------------------------------
	-- rules
	---------------------------------------------------------------------------
	-- The execution directory is passed per call, never shared across concurrent votes.
	local function glob_ok(pattern, cwd)
		if not pattern then
			return true
		end
		local here = cwd or mare.cwd
		local p = mare.fs.resolve((pattern:gsub("/%*%*$", "")))
		return here == p or string.sub(here, 1, #p + 1) == p .. "/"
	end
	-- Executable key (Codex execpolicy): basename and platform case normalization.
	-- Only deny/prompt matching may use the core's unwrapped command.
	local FOLD = mare.os == "macos" or mare.os == "windows"
	local function exe_key(w)
		w = tostring(w or ""):gsub("\\", "")
		w = w:match("([^/]+)$") or w
		if mare.os == "windows" then
			w = w:gsub("%.[eE][xX][eE]$", "")
		end
		return FOLD and w:lower() or w
	end
	-- Allow rules and session approvals keep the original execution argv.
	local function norm_argv(argv)
		local out = {}
		for i, word in ipairs(argv) do
			out[i] = i == 1 and exe_key(word) or word
		end
		return out
	end
	local function argv_match(rule, argv, unwrapped, cwd)
		if type(rule.argv) ~= "table" or #rule.argv == 0 then
			return false
		end
		argv = norm_argv(rule.decision ~= "allow" and unwrapped or argv)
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
		return glob_ok(rule.cwd, cwd)
	end

	return { norm_argv = norm_argv, argv_match = argv_match, exe_key = exe_key, cwd_ok = glob_ok }
end
