-- permissions.rules: rule lookup (strictest wins), permission/parse tightening, the shell
-- verdict and the prefixes offered for "always allow"; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local copy, all_rules = D.copy, D.all_rules
	local norm_argv, argv_match, exe_key, cwd_ok = D.argv.norm_argv, D.argv.argv_match, D.argv.exe_key, D.argv.cwd_ok

	-- Validate the original rule from every source before matching it. In particular, a
	-- condition this version cannot evaluate must never turn into a tool-only allow.
	local FIELDS = {
		decision = true,
		argv = true,
		tool = true,
		tool_version = true,
		cwd = true,
		deny_args = true,
		scope = true,
		justification = true,
		description = true,
		name = true,
		expires = true,
		path = true,
		op = true,
	}
	local SEVERITY = { forbidden = 3, prompt = 2, allow = 1 }
	local OP = { read = true, write = true, create = true, delete = true }
	local glob_revision, glob_cache
	local function dedup_push(list, value)
		if type(value) ~= "string" or value == "" then
			return
		end
		if table.find(list, value) ~= nil then
			return
		end
		list[#list + 1] = value
	end
	local function path_suffix_after(path, root)
		if path == root then
			return ""
		end
		local n = #root
		local next_ch = path:sub(n + 1, n + 1)
		if path:sub(1, n) == root and (next_ch == "/" or (mare.os == "windows" and next_ch == "\\")) then
			return path:sub(n + 1)
		end
		return nil
	end
	local function anchor_roots_for_project(proj)
		local roots = {}
		local ok_p, proj_res = pcall(mare.fs.resolve_path, proj)
		local proj_phys
		if ok_p and type(proj_res) == "table" then
			dedup_push(roots, proj_res.logical)
			dedup_push(roots, proj_res.physical)
			proj_phys = proj_res.physical
		else
			dedup_push(roots, proj)
			proj_phys = mare.fs.resolve(proj)
		end
		-- `mare.fs.project_root()` canonicalizes `cwd` when `.mare/` exists; recover the
		-- logical symlink root from `mare.cwd` so relative rules match both spellings.
		local ok_c, cwd_res = pcall(mare.fs.resolve_path, mare.cwd)
		if ok_c and type(cwd_res) == "table" and cwd_res.logical ~= cwd_res.physical then
			local suffix = path_suffix_after(cwd_res.physical, proj_phys)
			if suffix == "" then
				dedup_push(roots, cwd_res.logical)
			elseif suffix and cwd_res.logical:sub(-#suffix) == suffix then
				local cand = cwd_res.logical:sub(1, #cwd_res.logical - #suffix)
				local ok_cand, cand_res = pcall(mare.fs.resolve_path, cand)
				if cand ~= "" and ok_cand and type(cand_res) == "table" and cand_res.physical == proj_phys then
					dedup_push(roots, cand_res.logical)
				end
			end
		end
		return roots
	end
	local function anchor_roots_for_home()
		local home = mare.fs.home
		local roots = {}
		if type(home) == "string" and home ~= "" then
			local ok, res = pcall(mare.fs.resolve_path, home)
			if ok and type(res) == "table" then
				dedup_push(roots, res.logical)
				dedup_push(roots, res.physical)
			else
				dedup_push(roots, home)
			end
		end
		return roots
	end
	local function path_globs(pattern)
		if type(pattern) ~= "string" or pattern == "" then
			return nil, "invalid path pattern"
		end
		local revision = D.policy_revision()
		if glob_revision ~= revision then
			glob_revision, glob_cache = revision, {}
		end
		local proj = mare.fs.project_root()
		local is_home = pattern == "~"
			or pattern:sub(1, 2) == "~/"
			or (mare.os == "windows" and pattern:sub(1, 2) == "~\\")
		local roots
		if is_home then
			roots = anchor_roots_for_home()
		elseif D.lib.is_project_relative(pattern) then
			roots = anchor_roots_for_project(proj)
		end
		if not roots or #roots == 0 then
			local key = proj .. "\0\2" .. pattern
			if not glob_cache[key] then
				local glob, err = mare.fs.compile_path_glob(pattern, proj)
				if not glob then
					return nil, err
				end
				glob_cache[key] = { glob }
			end
			return glob_cache[key]
		end
		local key = proj .. "\0" .. table.concat(roots, "\1") .. "\0" .. pattern
		if not glob_cache[key] then
			local compiled = {}
			for _, anchor in ipairs(roots) do
				local p = is_home and (pattern == "~" and anchor or (anchor .. pattern:sub(2))) or pattern
				local glob, err = mare.fs.compile_path_glob(p, anchor)
				if not glob then
					return nil, err
				end
				compiled[#compiled + 1] = glob
			end
			glob_cache[key] = compiled
		end
		return glob_cache[key]
	end
	local function string_list(value, nonempty)
		local dense, count = D.lib.is_dense_list(value)
		if not dense or (nonempty and count == 0) then
			return false
		end
		for _, v in ipairs(value) do
			if type(v) ~= "string" or v == "" then
				return false
			end
		end
		return true
	end
	local function validate_rule(r)
		if type(r) ~= "table" then
			return "rule must be an object"
		end
		-- Unknown decisions have no meaning and never match.
		if not SEVERITY[r.decision] then
			return nil, true
		end
		for k in pairs(r) do
			if not FIELDS[k] then
				return "unknown rule field " .. tostring(k)
			end
		end
		for _, k in ipairs({ "tool", "tool_version", "cwd", "scope", "justification", "description", "name", "expires" }) do
			if r[k] ~= nil and (type(r[k]) ~= "string" or r[k] == "") then
				return "invalid rule field " .. k
			end
		end
		if r.argv ~= nil and not string_list(r.argv, true) then
			return "argv must be a non-empty dense string list"
		end
		if r.deny_args ~= nil and (not r.argv or not string_list(r.deny_args, false)) then
			return "deny_args requires a dense string list and an argv rule"
		end
		if not r.tool and not r.argv and not r.path and not r.op then
			return "rule requires a tool, argv, path or op"
		end
		if r.tool and r.argv then
			return "combining tool and argv is not supported"
		end
		if r.tool_version and not r.tool then
			return "tool_version requires a tool"
		end
		if r.expires and r.expires ~= "session" and r.expires ~= "never" then
			return "invalid rule expiry"
		end
		if r.cwd then
			local globs, err = path_globs(r.cwd)
			if not globs then
				return "invalid cwd pattern: " .. tostring(err)
			end
		end
		if
			r.scope
			and not (
				r.scope == "all"
				or r.scope == "danger-full-access"
				or r.scope == "network"
				or r.scope == "workspace-write"
				or r.scope:match("^network:.+$")
				or r.scope:match("^write:.+$")
			)
		then
			return "invalid rule scope"
		end
		if r.argv and (r.path ~= nil or r.op ~= nil) then
			return "path/op cannot be combined with an argv rule"
		end
		if r.path ~= nil then
			if type(r.path) ~= "string" or r.path == "" then
				return "invalid path pattern"
			end
			local globs, err = path_globs(r.path)
			if not globs then
				return "invalid path pattern: " .. tostring(err)
			end
		end
		if r.op ~= nil and not OP[r.op] then
			return "invalid file operation"
		end
	end
	local function validate_source(src)
		local dense, count = D.lib.is_dense_list(src)
		if not dense then
			return nil, "rules must be a dense list"
		end
		for i = 1, count do
			local err, ignored = validate_rule(src[i])
			if ignored then
				return nil, ("rule %d: invalid rule decision"):format(i)
			end
			if err then
				return nil, ("rule %d: %s"):format(i, err)
			end
		end
		return true
	end
	local function invalid_deny(call)
		if D.shared.error then
			return "permission rules file is invalid: " .. D.shared.error
		end
		for i, r in ipairs(all_rules()) do
			local err, ignored = validate_rule(r)
			if err and not ignored then
				local decision = type(r) == "table" and r.decision or nil
				local tool = type(r) == "table" and r.tool or nil
				if decision ~= "allow" and (type(tool) ~= "string" or tool == "" or tool == call.name) then
					return ("invalid permission rule %d: %s"):format(i, err)
				end
			end
		end
	end

	--- the first argv rule matching one segment's argv
	-- several rules can match one command: the strictest wins, whatever their order or
	-- specificity — forbidden > prompt > allow
	local function strictest(pred)
		local best
		for _, r in ipairs(all_rules()) do
			local err, ignored = validate_rule(r)
			if not err and not ignored and pred(r) and (not best or SEVERITY[r.decision] > SEVERITY[best.decision]) then
				best = r
			end
		end
		return best
	end
	local tighten_parse
	local function rule_for(seg, nested_shell, cwd, shell)
		return strictest(function(r)
			if not r.argv or r.path or r.op or (nested_shell and r.decision == "allow") then
				return false
			end
			if r.decision == "allow" then
				return argv_match(r, seg.argv, seg.argv, cwd, shell)
			end
			return argv_match(r, seg.argv, seg.argv, cwd, shell)
				or argv_match(r, seg.argv, seg.unwrapped or seg.argv, cwd, shell)
		end)
	end
	--- tool-level rule (unconfined tools allow-listed by name; session rules bind to tool_version)
	local function tool_rule(call, info)
		local ver = tostring(info and info.tool_version or "")
		return strictest(function(r)
			return r.tool
				and not r.path
				and not r.op
				and r.tool == call.name
				and (r.tool_version == nil or r.tool_version == ver)
				and cwd_ok(r.cwd, call.cwd, r.decision ~= "allow")
		end)
	end
	local function operation_matches(rule, op)
		return rule.op == nil or rule.op == op or (rule.op == "write" and (op == "create" or op == "delete"))
	end
	local function scope_covers(rule, item)
		local scope = rule.scope
		return not scope
			or scope == "all"
			or scope == "danger-full-access"
			or (scope == "workspace-write" and mare.proc.sandbox.within(item.physical, { mare.cwd }))
			or (scope:match("^write:(.+)$") and mare.proc.sandbox.within(item.physical, { scope:sub(7) }))
	end
	local function sensitive_exempt(call, item, tool_version)
		if item.recursive then
			return false
		end
		for _, r in ipairs(all_rules()) do
			local err, ignored = validate_rule(r)
			if
				not err
				and not ignored
				and r.decision == "allow"
				and r.tool == call.name
				and r.path
				and not r.argv
				and operation_matches(r, item.op)
				and scope_covers(r, item)
				and (not r.tool_version or r.tool_version == tostring(tool_version or ""))
				and cwd_ok(r.cwd, call.cwd, false)
			then
				local globs = path_globs(r.path)
				if globs then
					local logical_hit, physical_hit = false, false
					for _, glob in ipairs(globs) do
						if glob:literal() then
							logical_hit = logical_hit or glob:matches(item.logical)
							physical_hit = physical_hit or glob:matches(item.physical)
						end
					end
					if logical_hit and physical_hit then
						return true
					end
				end
			end
		end
		return false
	end
	local function path_verdict(call, info)
		local candidates = {}
		for _, r in ipairs(all_rules()) do
			local err, ignored = validate_rule(r)
			if
				not err
				and not ignored
				and (r.path or r.op)
				and not r.argv
				and (not r.tool or r.tool == call.name)
				and (not r.tool_version or r.tool_version == tostring(info.tool_version or ""))
				and cwd_ok(r.cwd, call.cwd, r.decision ~= "allow")
			then
				candidates[#candidates + 1] = r
			end
		end
		if #candidates == 0 then
			return nil
		end
		if info.access_state ~= "declared" or type(info.access) ~= "table" then
			for _, r in ipairs(candidates) do
				if r.decision ~= "allow" then
					return { decision = "forbidden", justification = "tool access declaration is required" }
				end
			end
			return nil
		end
		if #info.access == 0 then
			return nil
		end
		local all_allowed, prompt, has_write, matched_rules = true, nil, false, {}
		local scope, scope_seen, scope_ok = nil, false, true
		for _, item in ipairs(info.access) do
			local logical_allowed, physical_allowed = false, false
			for _, r in ipairs(candidates) do
				if operation_matches(r, item.op) then
					local globs = r.path and path_globs(r.path) or nil
					if r.path and not globs then
						return { decision = "forbidden", justification = "path pattern could not be evaluated" }
					end
					local function hit(path)
						if not globs then
							return not item.recursive or r.decision ~= "allow"
						end
						for _, glob in ipairs(globs) do
							if item.recursive then
								if r.decision == "allow" then
									if glob:covers_recursive(path) then
										return true
									end
								elseif glob:overlaps(path) then
									return true
								end
							elseif glob:matches(path, r.decision ~= "allow") then
								return true
							end
						end
						return false
					end
					local logical, physical = hit(item.logical), hit(item.physical)
					if (logical or physical) and r.decision == "forbidden" then
						return r
					end
					if (logical or physical) and r.decision == "prompt" then
						prompt = r
					end
					if r.decision == "allow" then
						if scope_covers(r, item) then
							logical_allowed = logical_allowed or logical
							physical_allowed = physical_allowed or physical
							if logical or physical then
								matched_rules[#matched_rules + 1] = r
								if not scope_seen then
									scope, scope_seen = r.scope, true
								elseif r.scope ~= scope then
									scope_ok = false
								end
							end
						end
					end
				end
			end
			all_allowed = all_allowed and logical_allowed and physical_allowed
			if item.op ~= "read" then
				has_write = true
			end
		end
		if prompt then
			return prompt
		end
		if all_allowed and not info.unconfined then
			return {
				decision = "allow",
				path_rule = true,
				has_write = has_write,
				scope = scope_ok and scope or nil,
				rules = matched_rules,
			}
		end
	end
	--- permission/parse: listeners see a copy of the authoritative parse; only tightening
	--- survives (analyzable → not, a segment → unanalyzable, deny reasons, notes)
	function tighten_parse(parsed, command, tool, shell, arguments)
		local wf = ctx.bus:waterfall("permission/parse", {
			parsed = copy(parsed),
			command = command,
			tool = tool,
			shell = shell,
			arguments = type(arguments) == "table" and copy(arguments) or nil,
		})
		local got = (type(wf) == "table" and type(wf.parsed) == "table" and wf.parsed) or wf
		if type(got) ~= "table" then
			return parsed
		end
		local out = copy(parsed)
		out.notes = {}
		if type(got.notes) == "table" then
			for _, n in ipairs(got.notes) do
				out.notes[#out.notes + 1] = tostring(n)
			end
		end
		if type(got.deny_reasons) == "table" and #got.deny_reasons > 0 then
			out.deny_reasons = {}
			for _, d in ipairs(got.deny_reasons) do
				out.deny_reasons[#out.deny_reasons + 1] = tostring(d)
			end
		end
		if parsed.analyzable and got.analyzable == false then
			out.analyzable = false
			out.reason = tostring(got.reason or "marked not analyzable by a plugin")
			out.segments = {}
			return out
		end
		if out.analyzable and type(got.segments) == "table" then
			for i, seg in ipairs(out.segments) do
				local g = got.segments[i]
				if type(g) == "table" then
					if g.unanalyzable == true then
						seg.unanalyzable = true
					end
					if g.note ~= nil then
						seg.note = tostring(g.note)
					end
				end
			end
		end
		return out
	end
	local function bin_name(w)
		return type(w) == "string" and w:match("[^/\\]+$") or nil
	end
	local BASH_BINS = { bash = true, sh = true, zsh = true, dash = true, ksh = true, ash = true }
	local PS_BINS = { pwsh = true, powershell = true, cmd = true }
	local SETARCH_EXACT = {
		uname26 = true,
		linux32 = true,
		linux64 = true,
		i386 = true,
		i486 = true,
		i586 = true,
		i686 = true,
		athlon = true,
		x86_64 = true,
		x86 = true,
		ia64 = true,
		m68k = true,
		generic = true,
		["32bit"] = true,
	}
	local SETARCH_PREFIXES = {
		"arm",
		"aarch64",
		"ppc",
		"powerpc",
		"s390",
		"mips",
		"sparc",
		"riscv",
		"loongarch",
		"alpha",
		"parisc",
		"hppa",
		"tile",
	}
	local function is_setarch_arch(tok)
		if type(tok) ~= "string" then
			return false
		end
		if SETARCH_EXACT[tok] then
			return true
		end
		for _, p in ipairs(SETARCH_PREFIXES) do
			if tok:sub(1, #p) == p then
				return true
			end
		end
		return tok:match("^sh%d") ~= nil
	end
	local WRAPPER_SPECS = {
		sudo = {
			val_short = { u = 1, g = 1, U = 1, C = 1, D = 1, h = 1, p = 1, r = 1, t = 1, T = 1, R = 1, c = 1 },
			val_long = {
				user = 1,
				group = 1,
				["other-user"] = 1,
				["close-from"] = 1,
				chdir = 1,
				host = 1,
				prompt = 1,
				role = 1,
				type = 1,
				["command-timeout"] = 1,
				chroot = 1,
				["login-class"] = 1,
			},
			bool_short = {
				A = 1,
				b = 1,
				B = 1,
				E = 1,
				e = 1,
				H = 1,
				h = 1,
				i = 1,
				k = 1,
				K = 1,
				l = 1,
				n = 1,
				P = 1,
				S = 1,
				s = 1,
				V = 1,
				v = 1,
			},
			bool_long = {
				askpass = 1,
				background = 1,
				bell = 1,
				edit = 1,
				help = 1,
				list = 1,
				login = 1,
				["non-interactive"] = 1,
				["preserve-env"] = 1,
				["preserve-groups"] = 1,
				["remove-timestamp"] = 1,
				["reset-timestamp"] = 1,
				["set-home"] = 1,
				shell = 1,
				stdin = 1,
				validate = 1,
				version = 1,
			},
			env_assign = true,
		},
		doas = { val_short = { u = 1, C = 1 }, bool_short = { L = 1, n = 1, s = 1 } },
		su = {
			val_short = { c = 1, g = 1, G = 1, s = 1, w = 1 },
			val_long = {
				command = 1,
				group = 1,
				["supp-group"] = 1,
				shell = 1,
				["whitelist-environment"] = 1,
				["session-command"] = 1,
			},
			bool_short = { f = 1, h = 1, l = 1, m = 1, p = 1, P = 1, V = 1 },
			bool_long = {
				fast = 1,
				help = 1,
				login = 1,
				["preserve-environment"] = 1,
				pty = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1, ["session-command"] = 1 },
			abort_strict = true,
			allow_bare_dash = true,
		},
		env = {
			val_short = { u = 1, C = 1, P = 1, a = 1 },
			val_long = { unset = 1, chdir = 1, argv0 = 1 },
			bool_short = { i = 1, ["0"] = 1, v = 1 },
			bool_long = {
				["ignore-environment"] = 1,
				null = 1,
				["split-string"] = 1,
				["block-signal"] = 1,
				["default-signal"] = 1,
				["ignore-signal"] = 1,
				["list-signal-handling"] = 1,
				debug = 1,
				help = 1,
				version = 1,
			},
			env_assign = true,
			allow_bare_dash = true,
		},
		nice = {
			val_short = { n = 1 },
			val_long = { adjustment = 1 },
			bool_long = { help = 1, version = 1 },
		},
		timeout = {
			val_short = { k = 1, s = 1 },
			val_long = { signal = 1, ["kill-after"] = 1 },
			bool_short = { v = 1 },
			bool_long = { ["preserve-status"] = 1, foreground = 1, verbose = 1, help = 1, version = 1 },
			pos_skip = 1,
		},
		chroot = {
			val_long = { userspec = 1, groups = 1 },
			bool_long = { ["skip-chdir"] = 1, help = 1, version = 1 },
			pos_skip = 1,
		},
		flock = {
			val_short = { c = 1, E = 1, w = 1 },
			val_long = { command = 1, ["conflict-exit-code"] = 1, timeout = 1 },
			bool_short = { n = 1, s = 1, x = 1, e = 1, u = 1, o = 1, F = 1, h = 1, V = 1 },
			bool_long = {
				nonblock = 1,
				shared = 1,
				exclusive = 1,
				unlock = 1,
				close = 1,
				["no-fork"] = 1,
				verbose = 1,
				help = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1 },
			pos_skip = 1,
		},
		xargs = {
			val_short = { I = 1, L = 1, n = 1, P = 1, s = 1, d = 1, E = 1, a = 1 },
			val_long = {
				["arg-file"] = 1,
				delimiter = 1,
				["max-args"] = 1,
				["max-chars"] = 1,
				["max-lines"] = 1,
				["max-procs"] = 1,
				["process-slot-var"] = 1,
			},
			bool_short = { ["0"] = 1, e = 1, h = 1, i = 1, l = 1, o = 1, p = 1, r = 1, t = 1, V = 1, x = 1 },
			bool_long = {
				eof = 1,
				exit = 1,
				help = 1,
				interactive = 1,
				["no-run-if-empty"] = 1,
				null = 1,
				["open-tty"] = 1,
				replace = 1,
				["show-limits"] = 1,
				verbose = 1,
				version = 1,
			},
		},
		exec = { val_short = { a = 1 }, bool_short = { c = 1, l = 1 } },
		stdbuf = {
			val_short = { i = 1, o = 1, e = 1 },
			val_long = { input = 1, output = 1, error = 1 },
			bool_long = { help = 1, version = 1 },
		},
		ionice = {
			val_short = { c = 1, n = 1, p = 1, P = 1, u = 1 },
			val_long = { class = 1, classdata = 1, pid = 1, pgid = 1, uid = 1 },
			bool_short = { t = 1, h = 1, V = 1 },
			bool_long = { ignore = 1, help = 1, version = 1 },
			abort_short = { p = 1, P = 1, u = 1 },
			abort_long = { pid = 1, pgid = 1, uid = 1 },
		},
		taskset = {
			bool_short = { a = 1, c = 1, h = 1, V = 1 },
			bool_long = { ["all-tasks"] = 1, ["cpu-list"] = 1, pid = 1, raw = 1, help = 1, version = 1 },
			abort_short = { p = 1 },
			abort_long = { pid = 1 },
			pos_skip = 1,
		},
		chrt = {
			val_short = { T = 1, P = 1, D = 1 },
			val_long = { ["sched-runtime"] = 1, ["sched-period"] = 1, ["sched-deadline"] = 1 },
			bool_short = { a = 1, b = 1, d = 1, f = 1, h = 1, i = 1, m = 1, o = 1, p = 1, r = 1, R = 1, v = 1, V = 1 },
			bool_long = {
				["all-tasks"] = 1,
				batch = 1,
				deadline = 1,
				fifo = 1,
				help = 1,
				idle = 1,
				max = 1,
				other = 1,
				pid = 1,
				["reset-on-fork"] = 1,
				rr = 1,
				verbose = 1,
				version = 1,
			},
			abort_short = { p = 1, m = 1 },
			abort_long = { pid = 1, max = 1 },
			pos_skip = 1,
		},
		setsid = {
			bool_short = { c = 1, f = 1, h = 1, V = 1, w = 1 },
			bool_long = { ctty = 1, fork = 1, help = 1, version = 1, wait = 1 },
		},
		watch = {
			val_short = { n = 1 },
			val_long = { interval = 1 },
			bool_short = { b = 1, c = 1, d = 1, e = 1, g = 1, h = 1, p = 1, t = 1, v = 1, w = 1, x = 1 },
			bool_long = {
				beep = 1,
				chgexit = 1,
				color = 1,
				differences = 1,
				errexit = 1,
				exec = 1,
				help = 1,
				["no-title"] = 1,
				["no-wrap"] = 1,
				precise = 1,
				version = 1,
			},
		},
		unshare = {
			val_short = { R = 1, w = 1, S = 1, G = 1 },
			val_long = {
				boottime = 1,
				["map-group"] = 1,
				["map-user"] = 1,
				monotonic = 1,
				propagation = 1,
				root = 1,
				setgid = 1,
				setgroups = 1,
				setuid = 1,
				wd = 1,
			},
			bool_short = { m = 1, u = 1, i = 1, n = 1, p = 1, U = 1, C = 1, T = 1, f = 1, r = 1, c = 1, h = 1, V = 1 },
			bool_long = {
				cgroup = 1,
				fork = 1,
				help = 1,
				ipc = 1,
				["keep-caps"] = 1,
				["kill-child"] = 1,
				["map-current-user"] = 1,
				["map-root-user"] = 1,
				mount = 1,
				["mount-proc"] = 1,
				net = 1,
				pid = 1,
				time = 1,
				user = 1,
				uts = 1,
				version = 1,
			},
		},
		["systemd-run"] = {
			val_short = { H = 1, M = 1, u = 1, p = 1, E = 1 },
			val_long = {
				description = 1,
				gid = 1,
				host = 1,
				machine = 1,
				nice = 1,
				["on-active"] = 1,
				["on-boot"] = 1,
				["on-calendar"] = 1,
				["on-startup"] = 1,
				["on-unit-active"] = 1,
				["on-unit-inactive"] = 1,
				["path-property"] = 1,
				property = 1,
				["service-type"] = 1,
				setenv = 1,
				slice = 1,
				["socket-property"] = 1,
				["timer-property"] = 1,
				uid = 1,
				unit = 1,
				["working-directory"] = 1,
			},
			bool_short = { d = 1, G = 1, h = 1, P = 1, q = 1, r = 1, S = 1, t = 1 },
			bool_long = {
				collect = 1,
				help = 1,
				["no-ask-password"] = 1,
				["no-block"] = 1,
				["on-clock-change"] = 1,
				["on-timezone-change"] = 1,
				pipe = 1,
				pty = 1,
				quiet = 1,
				["remain-after-exit"] = 1,
				["same-dir"] = 1,
				scope = 1,
				["send-sighup"] = 1,
				shell = 1,
				["slice-inherit"] = 1,
				system = 1,
				user = 1,
				version = 1,
				wait = 1,
			},
		},
		parallel = {
			val_short = { j = 1, P = 1, n = 1, N = 1, L = 1, I = 1, J = 1, E = 1, S = 1, C = 1, d = 1, a = 1 },
			val_long = {
				jobs = 1,
				["max-procs"] = 1,
				["max-args"] = 1,
				["max-lines"] = 1,
				sshlogin = 1,
				sshloginfile = 1,
				slf = 1,
				workdir = 1,
				wd = 1,
				results = 1,
				res = 1,
				tagstring = 1,
				colsep = 1,
				delimiter = 1,
				tmux = 1,
				eta = 1,
				joblog = 1,
				retries = 1,
				delay = 1,
				timeout = 1,
				memfree = 1,
				limit = 1,
				load = 1,
				noswap = 1,
				nice = 1,
				["arg-file"] = 1,
				basefile = 1,
				bf = 1,
				transferfile = 1,
				tf = 1,
				["return"] = 1,
				cleanup = 1,
				env = 1,
				filter = 1,
				header = 1,
				pipepart = 1,
				block = 1,
				blocksize = 1,
				recstart = 1,
				recend = 1,
				rpl = 1,
			},
			bool_long = {
				bar = 1,
				bibtex = 1,
				citation = 1,
				["dry-run"] = 1,
				gnu = 1,
				group = 1,
				halt = 1,
				["halt-on-error"] = 1,
				help = 1,
				["keep-order"] = 1,
				["line-buffer"] = 1,
				linebuffer = 1,
				["no-run-if-empty"] = 1,
				null = 1,
				pipe = 1,
				progress = 1,
				quiet = 1,
				quote = 1,
				silent = 1,
				tag = 1,
				tollefson = 1,
				tty = 1,
				ungroup = 1,
				["use-cpus-instead-of-cores"] = 1,
				verbose = 1,
				version = 1,
				["will-cite"] = 1,
				xapply = 1,
				xargs = 1,
			},
			stop_tokens = { [":::"] = 1, ["::::"] = 1 },
		},
		script = {
			val_short = { I = 1, O = 1, B = 1, T = 1, m = 1, E = 1, o = 1, c = 1 },
			val_long = {
				["log-in"] = 1,
				["log-out"] = 1,
				["log-io"] = 1,
				["log-timing"] = 1,
				["logging-format"] = 1,
				echo = 1,
				["output-limit"] = 1,
				command = 1,
			},
			bool_short = { a = 1, e = 1, f = 1, h = 1, q = 1, t = 1, V = 1 },
			bool_long = {
				append = 1,
				flush = 1,
				force = 1,
				help = 1,
				quiet = 1,
				["return"] = 1,
				timing = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1 },
			pos_skip = 1,
		},
		command = { bool_short = { p = 1, v = 1, V = 1 } },
		time = {
			val_short = { f = 1, o = 1 },
			val_long = { format = 1, output = 1 },
			bool_short = { a = 1, h = 1, p = 1, q = 1, v = 1, V = 1 },
			bool_long = { append = 1, help = 1, portability = 1, quiet = 1, verbose = 1, version = 1 },
		},
		nohup = { bool_long = { help = 1, version = 1 } },
		chronic = {},
		busybox = {},
		builtin = {},
		coproc = {},
		eatmydata = {},
		strace = {
			val_short = {
				a = 1,
				b = 1,
				e = 1,
				E = 1,
				I = 1,
				O = 1,
				o = 1,
				p = 1,
				P = 1,
				s = 1,
				S = 1,
				u = 1,
				U = 1,
				X = 1,
			},
			val_long = {
				attach = 1,
				columns = 1,
				["const-print-style"] = 1,
				["detach-on"] = 1,
				env = 1,
				fault = 1,
				inject = 1,
				interruptible = 1,
				output = 1,
				signal = 1,
				status = 1,
				["string-limit"] = 1,
				["summary-columns"] = 1,
				["summary-sort-by"] = 1,
				["summary-syscall-overhead"] = 1,
				trace = 1,
				["trace-path"] = 1,
				user = 1,
			},
			bool_short = {
				A = 1,
				c = 1,
				C = 1,
				d = 1,
				D = 1,
				f = 1,
				h = 1,
				i = 1,
				k = 1,
				n = 1,
				q = 1,
				r = 1,
				t = 1,
				T = 1,
				v = 1,
				V = 1,
				w = 1,
				x = 1,
				y = 1,
				Y = 1,
				z = 1,
				Z = 1,
			},
			bool_long = {
				["absolute-timestamps"] = 1,
				daemonize = 1,
				debug = 1,
				["decode-fds"] = 1,
				["decode-pids"] = 1,
				["failed-only"] = 1,
				["follow-forks"] = 1,
				help = 1,
				["instruction-pointer"] = 1,
				["no-abbrev"] = 1,
				["output-append-mode"] = 1,
				["output-separately"] = 1,
				quiet = 1,
				["relative-timestamps"] = 1,
				["seccomp-bpf"] = 1,
				["stack-traces"] = 1,
				["strings-in-hex"] = 1,
				["successful-only"] = 1,
				summary = 1,
				["summary-only"] = 1,
				["summary-wall-clock"] = 1,
				["syscall-number"] = 1,
				["syscall-times"] = 1,
				version = 1,
			},
		},
		ltrace = {
			val_short = { a = 1, A = 1, D = 1, e = 1, F = 1, l = 1, n = 1, o = 1, p = 1, s = 1, u = 1, w = 1, x = 1 },
			val_long = {
				align = 1,
				arraylen = 1,
				config = 1,
				debug = 1,
				expr = 1,
				filter = 1,
				indent = 1,
				library = 1,
				output = 1,
				pid = 1,
				strsize = 1,
				username = 1,
				where = 1,
			},
			bool_short = { b = 1, c = 1, C = 1, f = 1, h = 1, i = 1, L = 1, r = 1, S = 1, t = 1, T = 1, V = 1 },
			bool_long = {
				demangle = 1,
				help = 1,
				["instruction-pointer"] = 1,
				["no-signals"] = 1,
				syscalls = 1,
				version = 1,
			},
		},
		nsenter = {
			val_short = { t = 1, S = 1, G = 1 },
			opt_val_short = { m = 1, u = 1, i = 1, n = 1, p = 1, C = 1, U = 1, T = 1, r = 1, w = 1 },
			val_long = { target = 1, setuid = 1, setgid = 1 },
			bool_short = {
				a = 1,
				m = 1,
				u = 1,
				i = 1,
				n = 1,
				p = 1,
				C = 1,
				U = 1,
				T = 1,
				r = 1,
				w = 1,
				F = 1,
				Z = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				all = 1,
				cgroup = 1,
				["follow-context"] = 1,
				help = 1,
				ipc = 1,
				mount = 1,
				net = 1,
				["no-fork"] = 1,
				pid = 1,
				["preserve-credentials"] = 1,
				root = 1,
				time = 1,
				user = 1,
				uts = 1,
				version = 1,
				wd = 1,
			},
		},
		rlwrap = {
			val_short = {
				b = 1,
				C = 1,
				D = 1,
				f = 1,
				g = 1,
				H = 1,
				l = 1,
				M = 1,
				O = 1,
				P = 1,
				q = 1,
				s = 1,
				S = 1,
				t = 1,
				w = 1,
				z = 1,
			},
			val_long = {
				["break-chars"] = 1,
				["command-name"] = 1,
				file = 1,
				filter = 1,
				["forget-matching"] = 1,
				histsize = 1,
				["history-filename"] = 1,
				["history-no-dupes"] = 1,
				logfile = 1,
				["multi-line-ext"] = 1,
				["only-cook"] = 1,
				["pre-given"] = 1,
				["prompt-colour"] = 1,
				["quote-characters"] = 1,
				["set-term-name"] = 1,
				["substitute-prompt"] = 1,
				["wait-before-prompt"] = 1,
			},
			bool_short = {
				a = 1,
				A = 1,
				c = 1,
				h = 1,
				i = 1,
				I = 1,
				m = 1,
				n = 1,
				N = 1,
				o = 1,
				p = 1,
				r = 1,
				R = 1,
				v = 1,
				W = 1,
			},
			bool_long = {
				["always-readline"] = 1,
				["ansi-color-aware"] = 1,
				["case-insensitive"] = 1,
				["complete-filenames"] = 1,
				help = 1,
				["multi-line"] = 1,
				["no-children"] = 1,
				["no-warnings"] = 1,
				["one-shot"] = 1,
				["pass-sigint-as-sigterm"] = 1,
				polling = 1,
				remember = 1,
				renice = 1,
				version = 1,
			},
		},
		prlimit = {
			val_short = { p = 1, o = 1 },
			opt_val_short = {
				c = 1,
				d = 1,
				e = 1,
				f = 1,
				i = 1,
				l = 1,
				m = 1,
				n = 1,
				q = 1,
				r = 1,
				s = 1,
				t = 1,
				u = 1,
				v = 1,
				x = 1,
				y = 1,
			},
			val_long = { pid = 1, output = 1 },
			bool_short = {
				c = 1,
				d = 1,
				e = 1,
				f = 1,
				i = 1,
				l = 1,
				m = 1,
				n = 1,
				q = 1,
				r = 1,
				s = 1,
				t = 1,
				u = 1,
				v = 1,
				x = 1,
				y = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				as = 1,
				core = 1,
				cpu = 1,
				data = 1,
				fsize = 1,
				help = 1,
				locks = 1,
				memlock = 1,
				msgqueue = 1,
				nice = 1,
				nofile = 1,
				noheadings = 1,
				nproc = 1,
				raw = 1,
				rss = 1,
				rtprio = 1,
				rttime = 1,
				sigpending = 1,
				stack = 1,
				verbose = 1,
				version = 1,
			},
			abort_short = { p = 1 },
			abort_long = { pid = 1 },
		},
		setarch = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
			pos_skip = 1,
			pos_skip_pred = is_setarch_arch,
		},
		linux64 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		linux32 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		x86_64 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		i386 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		i686 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		uname26 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		setpriv = {
			val_long = {
				["ambient-caps"] = 1,
				["apparmor-profile"] = 1,
				["bounding-set"] = 1,
				egid = 1,
				euid = 1,
				groups = 1,
				["inh-caps"] = 1,
				pdeathsig = 1,
				regid = 1,
				reuid = 1,
				rgid = 1,
				ruid = 1,
				securebits = 1,
				["selinux-label"] = 1,
			},
			bool_short = { d = 1, h = 1, V = 1 },
			bool_long = {
				["clear-groups"] = 1,
				dump = 1,
				help = 1,
				["init-groups"] = 1,
				["keep-groups"] = 1,
				nnp = 1,
				["no-new-privs"] = 1,
				["reset-env"] = 1,
				version = 1,
			},
			abort_short = { d = 1 },
			abort_long = { dump = 1 },
		},
		runuser = {
			val_short = { c = 1, g = 1, G = 1, s = 1, u = 1, w = 1 },
			val_long = {
				command = 1,
				group = 1,
				["session-command"] = 1,
				shell = 1,
				["supp-group"] = 1,
				user = 1,
				["whitelist-environment"] = 1,
			},
			bool_short = { f = 1, h = 1, l = 1, m = 1, p = 1, P = 1, V = 1 },
			bool_long = {
				fast = 1,
				help = 1,
				login = 1,
				["preserve-environment"] = 1,
				pty = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1, ["session-command"] = 1 },
			abort_strict = true,
			allow_bare_dash = true,
		},
		pkexec = {
			val_long = { user = 1 },
			bool_short = { h = 1 },
			bool_long = { ["disable-internal-agent"] = 1, help = 1, ["keep-cwd"] = 1, version = 1 },
		},
		sg = {
			val_short = { c = 1 },
			abort_short = { c = 1 },
			abort_strict = true,
			allow_bare_dash = true,
			pos_skip = 1,
		},
		firejail = {
			bool_long = {
				["allow-debuggers"] = 1,
				allusers = 1,
				apparmor = 1,
				caps = 1,
				["dbus-system"] = 1,
				["dbus-user"] = 1,
				debug = 1,
				["deterministic-exit-code"] = 1,
				["disable-mnt"] = 1,
				help = 1,
				ignore = 1,
				["ipc-namespace"] = 1,
				["machine-id"] = 1,
				["memory-deny-write-execute"] = 1,
				netfilter = 1,
				no3d = 1,
				noblacklist = 1,
				nodbus = 1,
				nodvd = 1,
				nogroups = 1,
				nonewprivs = 1,
				noprofile = 1,
				noroot = 1,
				nosound = 1,
				notv = 1,
				nou2f = 1,
				novideo = 1,
				nowheel = 1,
				overlay = 1,
				["overlay-tmpfs"] = 1,
				private = 1,
				["private-bin"] = 1,
				["private-cwd"] = 1,
				["private-dev"] = 1,
				["private-etc"] = 1,
				["private-home"] = 1,
				["private-lib"] = 1,
				["private-opt"] = 1,
				["private-srv"] = 1,
				["private-tmp"] = 1,
				quiet = 1,
				["read-only"] = 1,
				["read-write"] = 1,
				seccomp = 1,
				shell = 1,
				tracelog = 1,
				version = 1,
				["writable-etc"] = 1,
				["writable-run-user"] = 1,
				["writable-var"] = 1,
				["writable-var-log"] = 1,
				x11 = 1,
			},
		},
		bwrap = {
			val_long = {
				["add-seccomp"] = 1,
				args = 1,
				["block-fd"] = 1,
				["cap-add"] = 1,
				["cap-drop"] = 1,
				chdir = 1,
				dev = 1,
				dir = 1,
				["exec-label"] = 1,
				["file-label"] = 1,
				gid = 1,
				hostname = 1,
				["info-fd"] = 1,
				["json-status-fd"] = 1,
				["lock-file"] = 1,
				mqueue = 1,
				["overlay-src"] = 1,
				perms = 1,
				pidns = 1,
				proc = 1,
				["remount-ro"] = 1,
				["ro-overlay"] = 1,
				seccomp = 1,
				size = 1,
				["sync-fd"] = 1,
				["tmp-overlay"] = 1,
				tmpfs = 1,
				uid = 1,
				unsetenv = 1,
				userns = 1,
				["userns-block-fd"] = 1,
				userns2 = 1,
			},
			val2_long = {
				bind = 1,
				["bind-data"] = 1,
				["bind-fd"] = 1,
				["bind-try"] = 1,
				chmod = 1,
				["dev-bind"] = 1,
				["dev-bind-try"] = 1,
				file = 1,
				["ro-bind"] = 1,
				["ro-bind-data"] = 1,
				["ro-bind-fd"] = 1,
				["ro-bind-try"] = 1,
				setenv = 1,
				symlink = 1,
			},
			val3_long = {
				overlay = 1,
			},
			bool_long = {
				["as-pid-1"] = 1,
				["assert-userns-disabled"] = 1,
				clearenv = 1,
				["die-with-parent"] = 1,
				["disable-userns"] = 1,
				help = 1,
				["level-prefix"] = 1,
				["new-session"] = 1,
				["share-net"] = 1,
				["unshare-all"] = 1,
				["unshare-cgroup"] = 1,
				["unshare-cgroup-try"] = 1,
				["unshare-ipc"] = 1,
				["unshare-net"] = 1,
				["unshare-pid"] = 1,
				["unshare-user"] = 1,
				["unshare-user-try"] = 1,
				["unshare-uts"] = 1,
				version = 1,
			},
		},
		numactl = {
			val_short = { C = 1, N = 1, i = 1, m = 1, p = 1 },
			val_long = {
				cpunodebind = 1,
				file = 1,
				interleave = 1,
				length = 1,
				membind = 1,
				offset = 1,
				physcpubind = 1,
				preferred = 1,
				shm = 1,
			},
			bool_short = { a = 1, H = 1, l = 1, s = 1, h = 1, V = 1 },
			bool_long = {
				all = 1,
				balancing = 1,
				dump = 1,
				["dump-nodes"] = 1,
				hardware = 1,
				help = 1,
				huge = 1,
				localalloc = 1,
				show = 1,
				strict = 1,
				touch = 1,
				verify = 1,
				version = 1,
			},
			abort_short = { H = 1, s = 1 },
			abort_long = { hardware = 1, show = 1 },
		},
		fakeroot = {
			val_short = { l = 1, f = 1, i = 1, s = 1, b = 1 },
			val_long = { faked = 1, ["fd-base"] = 1, lib = 1 },
			bool_short = { u = 1, h = 1, v = 1 },
			bool_long = { help = 1, ["unknown-is-real"] = 1, version = 1 },
		},
		["dbus-run-session"] = {
			val_long = { ["config-file"] = 1, ["dbus-daemon"] = 1 },
			bool_long = { help = 1, version = 1 },
		},
		["xvfb-run"] = {
			val_short = { e = 1, f = 1, n = 1, p = 1, s = 1, w = 1 },
			val_long = {
				["auth-file"] = 1,
				["error-file"] = 1,
				["server-args"] = 1,
				["server-num"] = 1,
				wait = 1,
				["xauth-protocol"] = 1,
			},
			bool_short = { a = 1, d = 1, h = 1, l = 1 },
			bool_long = { ["auto-display"] = 1, ["auto-servernum"] = 1, help = 1, ["listen-tcp"] = 1 },
		},
		caffeinate = {
			val_short = { t = 1, w = 1 },
			bool_short = { d = 1, i = 1, m = 1, s = 1, u = 1 },
		},
		cpulimit = {
			val_short = { l = 1, p = 1, e = 1, P = 1, c = 1 },
			val_long = { cpu = 1, exe = 1, limit = 1, path = 1, pid = 1 },
			bool_short = { v = 1, z = 1, q = 1, b = 1, i = 1, m = 1, h = 1 },
			bool_long = {
				background = 1,
				help = 1,
				["include-children"] = 1,
				lazy = 1,
				["monitor-forks"] = 1,
				quiet = 1,
				verbose = 1,
			},
			abort_short = { p = 1, e = 1, P = 1 },
			abort_long = { exe = 1, path = 1, pid = 1 },
		},
		faketime = {
			bool_short = { f = 1, m = 1, v = 1 },
			bool_long = {
				["exclude-monotonic"] = 1,
				["follow-clock"] = 1,
				help = 1,
				multithreading = 1,
				verbose = 1,
				version = 1,
			},
			pos_skip = 1,
		},
		proxychains = { val_short = { f = 1 }, bool_short = { q = 1 } },
		proxychains4 = { val_short = { f = 1 }, bool_short = { q = 1 } },
		torsocks = {
			val_short = { u = 1, p = 1, a = 1, P = 1, c = 1 },
			val_long = { address = 1, config = 1, pass = 1, port = 1, user = 1 },
			bool_short = { h = 1, d = 1, i = 1 },
			bool_long = { debug = 1, help = 1, isolate = 1, shell = 1, version = 1 },
		},
		valgrind = {
			bool_short = { h = 1, v = 1, q = 1, d = 1, s = 1 },
			bool_long = {
				["error-exitcode"] = 1,
				["fair-sched"] = 1,
				help = 1,
				["help-debug"] = 1,
				["help-dyn-options"] = 1,
				["leak-check"] = 1,
				quiet = 1,
				["show-leak-kinds"] = 1,
				["time-stamp"] = 1,
				["trace-children"] = 1,
				["track-fds"] = 1,
				["track-origins"] = 1,
				["undef-value-errors"] = 1,
				verbose = 1,
				version = 1,
			},
		},
		cgexec = {
			val_short = { g = 1 },
			bool_short = { h = 1 },
			bool_long = { ["cancel-sticky"] = 1, help = 1, sticky = 1 },
		},
		["systemd-inhibit"] = {
			val_long = { what = 1, who = 1, why = 1, mode = 1 },
			bool_short = { h = 1, V = 1 },
			bool_long = {
				help = 1,
				list = 1,
				["no-legend"] = 1,
				["no-pager"] = 1,
				version = 1,
			},
			abort_long = { list = 1 },
		},
		chpst = {
			val_short = {
				u = 1,
				U = 1,
				b = 1,
				e = 1,
				m = 1,
				d = 1,
				o = 1,
				p = 1,
				f = 1,
				c = 1,
				t = 1,
				n = 1,
				["/"] = 1,
				C = 1,
				l = 1,
				L = 1,
			},
			bool_short = { v = 1, P = 1, ["0"] = 1, ["1"] = 1, ["2"] = 1, V = 1 },
		},
		setuidgid = { pos_skip = 1 },
		["flatpak-spawn"] = {
			val_long = {
				directory = 1,
				env = 1,
				["env-fd"] = 1,
				["unset-env"] = 1,
				["forward-fd"] = 1,
				["sandbox-expose"] = 1,
				["sandbox-expose-ro"] = 1,
				["sandbox-expose-path"] = 1,
				["sandbox-expose-path-ro"] = 1,
				["sandbox-a11y-own-name"] = 1,
				["sandbox-flag"] = 1,
			},
			bool_short = { v = 1, h = 1 },
			bool_long = {
				host = 1,
				["clear-env"] = 1,
				["watch-bus"] = 1,
				sandbox = 1,
				["no-network"] = 1,
				["latest-version"] = 1,
				verbose = 1,
				help = 1,
			},
		},
		unbuffer = { bool_short = { p = 1 } },
		ip = {},
		direnv = {},
		mise = {},
		gdb = {},
	}
	local WRAPPER_BINS = {}
	for k in pairs(WRAPPER_SPECS) do
		WRAPPER_BINS[k] = true
	end
	local function starts_with(full, prefix)
		return prefix ~= "" and full:sub(1, #prefix) == prefix
	end
	local function ip_flag_kind(flag)
		if flag == "" then
			return nil
		end
		if flag == "4" or flag == "6" or flag == "M" or flag == "B" or flag == "0" then
			return "bool", false
		end
		if starts_with("all", flag) then
			return "bool", true
		end
		if
			starts_with("netns", flag)
			or starts_with("family", flag)
			or starts_with("batch", flag)
			or starts_with("loops", flag)
		then
			return "valued", false
		end
		if #flag >= 2 and starts_with("rcvbuf", flag) then
			return "valued", false
		end
		if
			starts_with("force", flag)
			or starts_with("brief", flag)
			or starts_with("resolve", flag)
			or (#flag >= 2 and starts_with("tshort", flag))
			or starts_with("timestamp", flag)
			or starts_with("Version", flag)
			or starts_with("statistics", flag)
			or starts_with("stats", flag)
			or starts_with("details", flag)
			or starts_with("human-readable", flag)
			or starts_with("iec", flag)
			or starts_with("json", flag)
			or starts_with("pretty", flag)
			or starts_with("oneline", flag)
			or starts_with("Numeric", flag)
			or starts_with("color", flag)
		then
			return "bool", false
		end
		return nil
	end
	local IP_NETNS_OBJS = { ne = true, net = true, netn = true, netns = true }
	local IP_EXEC_CMDS = { e = true, ex = true, exe = true, exec = true }
	local function advance_ip_netns_exec(argv, start_idx)
		local i = start_idx
		local all_ns = false
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			local raw = tok:match("^%-%-(.+)$") or tok:match("^%-(.+)$")
			if not raw then
				break
			end
			local flag, eq = raw:match("^([^=]+)=(.*)$")
			flag = flag or raw
			local kind, is_all = ip_flag_kind(flag)
			if kind == "valued" then
				i = i + (eq ~= nil and 1 or 2)
			elseif kind == "bool" then
				if is_all then
					all_ns = true
				end
				i = i + 1
			else
				return nil, true
			end
		end
		if IP_NETNS_OBJS[argv[i]] and IP_EXEC_CMDS[argv[i + 1]] then
			local cmd_idx = all_ns and (i + 2) or (i + 3)
			if (all_ns or type(argv[i + 2]) == "string") and argv[cmd_idx] ~= nil then
				return cmd_idx, false
			end
		end
		return nil, false
	end
	local function advance_direnv_exec(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			if tok:sub(1, 1) == "-" and #tok > 1 then
				return nil, true
			end
			break
		end
		if argv[i] == "exec" and type(argv[i + 1]) == "string" and argv[i + 2] ~= nil then
			return i + 2, false
		end
		return nil, false
	end
	local MISE_GLOBAL_VAL_LONG = { cd = true, env = true, jobs = true }
	local MISE_GLOBAL_BOOL_LONG = {
		quiet = true,
		verbose = true,
		yes = true,
		["no-config"] = true,
		["no-env"] = true,
		["no-hooks"] = true,
		raw = true,
		locked = true,
		silent = true,
		help = true,
	}
	local MISE_EXEC_VAL_LONG = {
		cd = true,
		env = true,
		jobs = true,
		["allow-env"] = true,
		["allow-net"] = true,
		["allow-connect-port"] = true,
		["allow-read"] = true,
		["allow-write"] = true,
		["allow-unix"] = true,
		secrets = true,
	}
	local MISE_EXEC_BOOL_LONG = {
		["deny-all"] = true,
		["deny-env"] = true,
		["deny-net"] = true,
		["deny-read"] = true,
		["deny-write"] = true,
		["deny-unix"] = true,
		["fresh-env"] = true,
		["no-deps"] = true,
		raw = true,
		["secrets-all"] = true,
		quiet = true,
		verbose = true,
		yes = true,
		["no-config"] = true,
		["no-env"] = true,
		["no-hooks"] = true,
		locked = true,
		silent = true,
		help = true,
	}
	local MISE_VAL_SHORT = { C = true, E = true, j = true }
	local MISE_BOOL_SHORT = { q = true, v = true, y = true, h = true }
	local function scan_mise_short(short, allow_cmd)
		local step = 1
		for idx = 1, #short do
			local ch = short:sub(idx, idx)
			if allow_cmd and ch == "c" then
				return nil, true
			end
			if MISE_VAL_SHORT[ch] then
				step = (idx < #short) and 1 or 2
				break
			elseif not MISE_BOOL_SHORT[ch] then
				return nil, true
			end
		end
		return step, false
	end
	local function advance_mise_exec(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			if tok:sub(1, 2) == "--" then
				local raw = tok:sub(3)
				local flag, eq = raw:match("^([^=]+)=(.*)$")
				flag = flag or raw
				if MISE_GLOBAL_VAL_LONG[flag] then
					i = i + (eq ~= nil and 1 or 2)
				elseif MISE_GLOBAL_BOOL_LONG[flag] then
					i = i + 1
				else
					return nil, true
				end
			elseif tok:sub(1, 1) == "-" and #tok > 1 then
				local step, uncertain = scan_mise_short(tok:sub(2), false)
				if uncertain then
					return nil, true
				end
				i = i + step
			else
				break
			end
		end
		local sub = argv[i]
		if sub ~= "exec" and sub ~= "x" then
			return nil, false
		end
		i = i + 1
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				if argv[i + 1] ~= nil then
					return i + 1, false
				end
				return nil, false
			end
			if tok:sub(1, 2) == "--" then
				local raw = tok:sub(3)
				local flag, eq = raw:match("^([^=]+)=(.*)$")
				flag = flag or raw
				if flag == "command" then
					return nil, true
				elseif MISE_EXEC_VAL_LONG[flag] then
					i = i + (eq ~= nil and 1 or 2)
				elseif MISE_EXEC_BOOL_LONG[flag] then
					i = i + 1
				else
					return nil, true
				end
			elseif tok:sub(1, 1) == "-" and #tok > 1 then
				local step, uncertain = scan_mise_short(tok:sub(2), true)
				if uncertain then
					return nil, true
				end
				i = i + step
			else
				i = i + 1
			end
		end
		return nil, false
	end
	local GDB_VAL_LONG = {
		core = true,
		exec = true,
		pid = true,
		directory = true,
		se = true,
		symbols = true,
		command = true,
		["init-command"] = true,
		["eval-command"] = true,
		["init-eval-command"] = true,
		interpreter = true,
		tty = true,
		cd = true,
		["data-directory"] = true,
		ex = true,
		ix = true,
		iex = true,
		x = true,
	}
	local GDB_BOOL_LONG = {
		nh = true,
		nx = true,
		fullname = true,
		nw = true,
		tui = true,
		dbx = true,
		q = true,
		quiet = true,
		silent = true,
		batch = true,
		["batch-silent"] = true,
		["return-child-result"] = true,
		configuration = true,
		help = true,
		version = true,
		readnow = true,
		readnever = true,
		write = true,
	}
	local GDB_SINGLE_VAL = { ex = true, ix = true, iex = true, cd = true, se = true }
	local GDB_SINGLE_BOOL = {
		nh = true,
		nx = true,
		nw = true,
		tui = true,
		dbx = true,
		quiet = true,
		silent = true,
		batch = true,
		["batch-silent"] = true,
		fullname = true,
		write = true,
		readnow = true,
		readnever = true,
		["return-child-result"] = true,
		configuration = true,
		help = true,
		version = true,
	}
	local GDB_VAL_SHORT = { c = true, e = true, p = true, d = true, s = true, x = true, b = true, l = true, D = true }
	local GDB_BOOL_SHORT = { q = true, w = true, h = true, v = true }
	local function advance_gdb_args(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--args" or tok == "-args" then
				if argv[i + 1] ~= nil then
					return i + 1, false
				end
				return nil, false
			end
			if tok == "--" then
				break
			end
			if tok:sub(1, 2) == "--" then
				local raw = tok:sub(3)
				local flag, eq = raw:match("^([^=]+)=(.*)$")
				flag = flag or raw
				if GDB_VAL_LONG[flag] then
					i = i + (eq ~= nil and 1 or 2)
				elseif GDB_BOOL_LONG[flag] then
					i = i + 1
				else
					return nil, true
				end
			elseif tok:sub(1, 1) == "-" and #tok > 1 then
				local short = tok:sub(2)
				if GDB_SINGLE_VAL[short] then
					i = i + 2
				elseif GDB_SINGLE_BOOL[short] then
					i = i + 1
				else
					local step = 1
					for idx = 1, #short do
						local ch = short:sub(idx, idx)
						if GDB_VAL_SHORT[ch] then
							step = (idx < #short) and 1 or 2
							break
						elseif not GDB_BOOL_SHORT[ch] then
							return nil, true
						end
					end
					i = i + step
				end
			else
				break
			end
		end
		return nil, false
	end
	local CUSTOM_ADVANCE = {
		ip = advance_ip_netns_exec,
		direnv = advance_direnv_exec,
		mise = advance_mise_exec,
		gdb = advance_gdb_args,
	}
	local AST_GREP_SUBCMDS = {
		run = true,
		scan = true,
		test = true,
		new = true,
		lsp = true,
		outline = true,
		completions = true,
		help = true,
	}
	local AST_GREP_LONG_FLAGS = {
		pattern = true,
		selector = true,
		strictness = true,
		kind = true,
		rewrite = true,
		lang = true,
		["debug-query"] = true,
		config = true,
		follow = true,
		["custom-languages"] = true,
		["no-ignore"] = true,
		stdin = true,
		globs = true,
		json = true,
		heading = true,
		color = true,
		format = true,
		["report-style"] = true,
		rule = true,
		["inline-rules"] = true,
		filter = true,
		interactive = true,
		["update-all"] = true,
		context = true,
		before = true,
		after = true,
		threads = true,
		files = true,
		["skip-snapshot-tests"] = true,
		["snapshot-dir"] = true,
		["include-metadata"] = true,
		inspect = true,
		help = true,
		version = true,
	}
	local AST_GREP_SHORT_FLAGS = {
		p = true,
		l = true,
		r = true,
		k = true,
		i = true,
		U = true,
		A = true,
		B = true,
		C = true,
		h = true,
		V = true,
	}
	local function is_ast_grep_flag(tok)
		if type(tok) ~= "string" then
			return false
		end
		if tok:sub(1, 2) == "--" then
			local name = tok:sub(3):match("^([^=]+)")
			return name ~= nil and AST_GREP_LONG_FLAGS[name] == true
		end
		if tok:sub(1, 1) == "-" and #tok > 1 then
			return AST_GREP_SHORT_FLAGS[tok:sub(2, 2)] == true
		end
		return false
	end
	local function is_ast_grep_invocation(argv, start_idx)
		local first = argv[start_idx]
		if type(first) ~= "string" then
			return false
		end
		if AST_GREP_SUBCMDS[first] or is_ast_grep_flag(first) then
			return true
		end
		if first:sub(1, 1) ~= "-" and is_ast_grep_flag(argv[start_idx + 1]) then
			return true
		end
		return false
	end
	local function gnu_long_resolve(spec, spelled)
		if not spelled or spelled == "" then
			return nil
		end
		if
			(spec.val_long and spec.val_long[spelled])
			or (spec.val2_long and spec.val2_long[spelled])
			or (spec.val3_long and spec.val3_long[spelled])
			or (spec.bool_long and spec.bool_long[spelled])
		then
			return spelled
		end
		local hit, count = nil, 0
		for _, tbl in ipairs({ spec.val_long, spec.val2_long, spec.val3_long, spec.bool_long }) do
			if tbl then
				for k in pairs(tbl) do
					if k:sub(1, #spelled) == spelled then
						hit = k
						count = count + 1
						if count > 1 then
							return nil
						end
					end
				end
			end
		end
		return count == 1 and hit or nil
	end
	local function env_long_flag_matches(flag, full)
		return flag:sub(1, 2) == "--" and #flag >= 3 and full:sub(1, #flag) == flag
	end
	local function is_env_split_token(tok)
		local long_flag = tok:match("^(%-%-[^=]+)")
		return tok == "-S" or tok:match("^%-S.") or (long_flag and env_long_flag_matches(long_flag, "--split-string"))
	end
	local function advance_wrapper_args(argv, start_idx, exe, strict)
		if exe == "coproc" then
			if argv[start_idx] == "{" then
				return start_idx + 1, false
			elseif argv[start_idx + 1] == "{" then
				return start_idx + 2, false
			end
			return start_idx, false
		end
		local custom_advance = CUSTOM_ADVANCE[exe]
		if custom_advance then
			local next_i, uncertain = custom_advance(argv, start_idx)
			return next_i or start_idx, (uncertain or next_i == nil)
		end
		if exe == "sg" and is_ast_grep_invocation(argv, start_idx) then
			return start_idx, true
		end
		local spec = WRAPPER_SPECS[exe] or {}
		if strict and spec.abort_strict then
			return start_idx, true
		end
		local i = start_idx
		local pos_left = spec.pos_skip or 0
		local seen_dd = false
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return i, true
			end
			if spec.stop_tokens and spec.stop_tokens[tok] then
				return i, strict
			end
			if not seen_dd then
				if tok == "--" then
					seen_dd = true
					i = i + 1
					if pos_left == 0 then
						break
					end
				elseif tok == "-" and spec.allow_bare_dash then
					i = i + 1
				elseif spec.env_assign and tok:match("^[A-Za-z_][A-Za-z0-9_]*=") then
					i = i + 1
				elseif exe == "env" and is_env_split_token(tok) then
					return i, strict
				elseif tok:sub(1, 2) == "--" then
					local raw_fn = tok:sub(3):match("^([^=]+)")
					local has_eq = tok:find("=", 1, true) ~= nil
					local fn = gnu_long_resolve(spec, raw_fn) or raw_fn
					if strict and fn and spec.abort_long and spec.abort_long[fn] then
						return i, true
					end
					if fn and spec.val3_long and spec.val3_long[fn] then
						i = i + (has_eq and 1 or 4)
					elseif fn and spec.val2_long and spec.val2_long[fn] then
						i = i + (has_eq and 1 or 3)
					elseif fn and spec.val_long and spec.val_long[fn] then
						i = i + (has_eq and 1 or 2)
					elseif fn and spec.bool_long and spec.bool_long[fn] then
						i = i + 1
					elseif strict then
						return i, true
					else
						i = i + 1
					end
				elseif tok:sub(1, 1) == "-" and #tok > 1 then
					local j = 2
					local step = 1
					local matched_all = true
					while j <= #tok do
						local ch = tok:sub(j, j)
						if exe == "env" and ch == "S" then
							return i, strict
						end
						if strict and spec.abort_short and spec.abort_short[ch] then
							return i, true
						end
						if spec.val_short and spec.val_short[ch] then
							step = (j < #tok) and 1 or 2
							break
						elseif spec.opt_val_short and spec.opt_val_short[ch] then
							if j < #tok then
								break
							end
							j = j + 1
						elseif spec.bool_short and spec.bool_short[ch] then
							j = j + 1
						else
							matched_all = false
							break
						end
					end
					if strict and not matched_all then
						return i, true
					end
					i = i + step
				elseif pos_left > 0 and (not spec.pos_skip_pred or spec.pos_skip_pred(tok)) then
					pos_left = pos_left - 1
					i = i + 1
				else
					break
				end
			elseif pos_left > 0 and (not spec.pos_skip_pred or spec.pos_skip_pred(tok)) then
				pos_left = pos_left - 1
				i = i + 1
			else
				break
			end
		end
		return i, false
	end
	local function argv_shell(argv)
		local i = 1
		local hops = 0
		while i <= #argv and hops < 16 do
			local b = bin_name(argv[i])
			local exe = b and b:lower():gsub("%.exe$", "") or ""
			if PS_BINS[exe] then
				return "powershell"
			elseif BASH_BINS[exe] then
				return "bash"
			elseif not WRAPPER_BINS[exe] then
				break
			end
			hops = hops + 1
			local custom_advance = CUSTOM_ADVANCE[exe]
			if custom_advance then
				local next_i = custom_advance(argv, i + 1)
				if not next_i then
					break
				end
				i = next_i
			else
				local next_i, stopped = advance_wrapper_args(argv, i + 1, exe, false)
				i = next_i
				if stopped then
					break
				end
			end
		end
		return mare.os == "windows" and "powershell" or "bash"
	end
	local function resolve_command(call, info)
		if not (info and info.command_tool == true) then
			return nil
		end
		local args = type(call and call.arguments) == "table" and call.arguments or {}
		local spec = info.command
		if type(spec) ~= "table" then
			return { kind = "unanalyzable", reason = "command representation is not declared" }
		end
		if type(spec.shell) == "string" and type(spec.arg) == "string" then
			local shell = spec.shell
			local raw = args[spec.arg]
			local text = type(raw) == "string" and raw or nil
			if shell ~= "bash" and shell ~= "powershell" and shell ~= "pwsh" then
				return {
					kind = "unanalyzable",
					text = text,
					reason = ("unsupported command shell `%s`"):format(shell),
				}
			end
			if shell == "pwsh" then
				shell = "powershell"
			end
			if text == nil then
				return {
					kind = "unanalyzable",
					shell = shell,
					reason = ("command argument `%s` is missing or not a string"):format(spec.arg),
				}
			end
			return { kind = "shell", shell = shell, text = text, dynamic = spec.dynamic and true or nil }
		end
		if type(spec.argv) == "table" then
			local ml = require("mare_lib")
			local argv, err
			if spec.dynamic then
				argv = ml.copy_deep(spec.argv)
			else
				argv, err = ml.expand_argv_template(spec.argv, spec.defaults, args)
			end
			if not argv then
				return { kind = "unanalyzable", reason = err }
			end
			return {
				kind = "argv",
				shell = argv_shell(argv),
				argv = argv,
				text = table.concat(argv, " "),
				dynamic = spec.dynamic and true or nil,
			}
		end
		return { kind = "unanalyzable", reason = "command representation is not declared" }
	end

	local function command_text(call, info)
		local repr = resolve_command(call, info)
		if repr then
			return repr.text
		end
		local args = type(call and call.arguments) == "table" and call.arguments or nil
		return args and type(args.command) == "string" and args.command or nil
	end

	--- Evaluate shell rules on the parsed command. Returns
	--- { parsed, segs = {{argv, op, rule}}, decision = "forbidden"|"prompt"|"allow"|nil,
	---   rule = the deciding rule, unmatched = n }
	local function shell_verdict(call, repr)
		local shell = repr.shell or (mare.os == "windows" and "powershell" or "bash")
		local popt = cfg.parse or {}
		local command = repr.text
		local parsed
		if repr.kind == "shell" then
			parsed = mare.text.shell_parse(command, { shell = shell, safe_sinks = popt.safe_sinks })
		elseif repr.kind == "argv" then
			parsed = mare.text.shell_parse(repr.argv, { shell = shell, safe_sinks = popt.safe_sinks })
		else
			parsed = {
				analyzable = false,
				reason = repr.reason or "command representation is not analyzable",
				segments = {},
			}
		end
		if parsed.analyzable and popt.deny_commands and #popt.deny_commands > 0 then
			local deny = {}
			for _, w in ipairs(popt.deny_commands) do
				deny[w] = true
			end
			for _, seg in ipairs(parsed.segments) do
				local w = bin_name(seg.argv[1])
				if w and deny[w] then
					parsed = {
						analyzable = false,
						reason = ("`%s` is configured as not analyzable"):format(w),
						segments = {},
						script = parsed.script,
						literal_paths = parsed.literal_paths,
					}
					break
				end
			end
		end
		-- the built-in parse is the only authority ( fixes its parser, a complex
		-- parse switches auto-approval off). `permission/parse` listeners get a copy and may
		-- only tighten: mark the command or single segments not analyzable, add deny reasons,
		-- add notes for the dialog. A different parse (other argv, ops, more segments) or
		-- turning "not analyzable" into segments is ignored.
		parsed = tighten_parse(parsed, command or "", call.name, shell, call.arguments)
		local v = { parsed = parsed, segs = {}, unmatched = 0 }
		if parsed.deny_reasons and #parsed.deny_reasons > 0 then
			v.decision = "forbidden"
			v.rule = { decision = "forbidden", justification = table.concat(parsed.deny_reasons, "; ") }
			return v
		end
		if not parsed.analyzable then
			-- already-parsed outer segments (e.g. a definite command paired with a wrapped
			-- shell or a literal command with a file redirection) still enforce an exact
			-- `forbidden` rule as `deny` instead of downgrading it to a word-scan `ask`
			local seg_prompt
			for _, seg in ipairs(parsed.segments or {}) do
				local r = rule_for(seg, parsed.script ~= nil, call.cwd, shell)
				if r and r.decision == "forbidden" then
					v.decision, v.rule = "forbidden", r
					return v
				end
				if r and r.decision == "prompt" and not seg_prompt then
					seg_prompt = r
				end
			end
			-- A plain literal command with only a literal file redirection (`printf x > out`)
			-- still blocks `allow` rules (`analyzable == false`), but every executable and
			-- redirect target is statically known and already checked above against `forbidden`
			-- and `prompt` rules.
			if parsed.reason == "redirection" and #(parsed.segments or {}) > 0 and not parsed.script then
				if seg_prompt then
					v.decision, v.rule = "prompt", seg_prompt
				end
				return v
			end
			-- allow rules never apply. Gate hard `forbidden` denial on a word scan for a
			-- cwd-matching forbidden executable (including assignment RHS); when no forbidden
			-- executable word appears, downgrade to `prompt` (ask without amendment) so ordinary
			-- glob/variable/loop commands stay approvable rather than hard-denied across presets.
			local seen = {}
			local scan_cmd = parsed.script or command
			if type(scan_cmd) == "string" and scan_cmd ~= "" then
				local _, commands = mare.text.dangerous(scan_cmd, { shell = shell })
				for _, argv in ipairs(commands or {}) do
					if argv[1] then
						seen[exe_key(argv[1], shell)] = true
					end
				end
				-- A syntax error or unsupported shell may have no literal parse. Over-reporting
				-- command-like words is safe for deny/prompt rules; it must never grant an allow.
				for word in scan_cmd:gmatch("[^%s;&|()<>\"'`]+") do
					for part in word:gsub("\\_", " "):gmatch("%S+") do
						seen[exe_key(part, shell)] = true
						local val = part:match("^[^=]+=(.+)$")
						if val then
							seen[exe_key(val, shell)] = true
						end
					end
				end
			end
			local best, best_decision
			for _, r in ipairs(all_rules()) do
				local err, ignored = validate_rule(r)
				-- keep the rule's directory scope: a rule for /repos/prod never applies in /repos/dev
				if
					not err
					and not ignored
					and r.argv
					and r.argv[1]
					and r.decision ~= "allow"
					and cwd_ok(r.cwd, call.cwd, true)
				then
					local decision = (r.decision == "forbidden" and seen[exe_key(r.argv[1], shell)]) and "forbidden"
						or "prompt"
					if not best or SEVERITY[decision] > SEVERITY[best_decision] then
						best, best_decision = r, decision
					end
					if best_decision == "forbidden" then
						break
					end
				end
			end
			if best then
				local resolved = copy(best)
				resolved.decision = best_decision
				if best_decision == "forbidden" then
					local why = ("not analyzable: %s — cannot verify against forbidden rule"):format(
						tostring(parsed.reason or "dynamic shell syntax")
					)
					resolved.justification = best.justification and (best.justification .. " · " .. why) or why
				end
				v.decision, v.rule = best_decision, resolved
			end
			return v
		end
		local all_allow, scope_ok, scope = true, true, nil
		for i, seg in ipairs(parsed.segments) do
			-- a segment a plugin marked not analyzable never matches an allow rule
			local r = rule_for(seg, parsed.script ~= nil, call.cwd, shell)
			if seg.unanalyzable and r and r.decision == "allow" then
				r = nil
			end
			v.segs[i] = { argv = seg.argv, op = seg.op, rule = r, note = seg.note }
			if r and r.decision == "forbidden" then
				v.decision, v.rule = "forbidden", r
				return v
			end
			if r and r.decision == "prompt" and v.decision ~= "prompt" then
				v.decision, v.rule = "prompt", r
			end
			if not (r and r.decision == "allow") then
				all_allow = false
				v.unmatched = v.unmatched + 1
			else
				-- one sandbox applies to the whole command: widen only when every segment's
				-- rule names the same scope (allow never widens beyond what rules state)
				if i == 1 then
					scope = r.scope
				elseif r.scope ~= scope then
					scope_ok = false
				end
			end
		end
		if v.decision == nil and all_allow then
			v.decision = "allow"
			v.rule = { decision = "allow", scope = scope_ok and scope or nil }
		end
		return v
	end
	--- "✓ git status && ✗ cargo test" — segments for the approval dialog
	local function segments_text(v)
		if not v or not v.parsed then
			return nil
		end
		local notes = (v.parsed.notes and #v.parsed.notes > 0) and ("  [" .. table.concat(v.parsed.notes, "; ") .. "]")
			or ""
		if not v.parsed.analyzable then
			return "not analyzable: " .. tostring(v.parsed.reason) .. notes
		end
		local has_note = false
		for _, sg in ipairs(v.segs) do
			has_note = has_note or sg.note ~= nil
		end
		if #v.segs < 2 and v.unmatched == #v.segs and not has_note then
			return notes ~= "" and notes or nil
		end
		local parts = {}
		for _, sg in ipairs(v.segs) do
			local mark = (sg.rule and sg.rule.decision == "allow") and "✓" or "✗"
			parts[#parts + 1] = (sg.op and (sg.op .. " ") or "")
				.. mark
				.. " "
				.. table.concat(sg.argv, " ")
				.. (sg.note and (" (" .. sg.note .. ")") or "")
		end
		return "segments: " .. table.concat(parts, " ") .. notes
	end

	--- "git push" — the command prefix offered for "always allow" rules (after normalizing the
	--- executable without peeling wrappers). nil when the command is too general to become a
	--- rule: interpreters and wrappers run anything, and a bare `git`/`npm`… covers every
	--- subcommand
	local NEVER_RULE = {}
	for _, w in ipairs({
		"bash",
		"sh",
		"zsh",
		"fish",
		"dash",
		"ksh",
		"pwsh",
		"powershell",
		"cmd",
		"python",
		"python3",
		"python2",
		"node",
		"deno",
		"bun",
		"ruby",
		"perl",
		"php",
		"lua",
		"osascript",
		"env",
		"sudo",
		"doas",
		"su",
		"xargs",
		"eval",
		"exec",
		"command",
		"nohup",
		"timeout",
		"nice",
		"ssh",
		"docker",
		"kubectl",
		"npx",
		"uvx",
		"pipx",
		"time",
		"stdbuf",
		"chronic",
		"busybox",
		"strace",
		"ltrace",
		"watch",
		"setsid",
		"flock",
		"ionice",
		"taskset",
		"chrt",
		"chroot",
		"unshare",
		"systemd-run",
		"parallel",
		"script",
		"nsenter",
		"rlwrap",
		"expect",
	}) do
		NEVER_RULE[w] = true
	end
	for k in pairs(WRAPPER_BINS) do
		if k ~= "ip" and k ~= "direnv" and k ~= "mise" then
			NEVER_RULE[k] = true
		end
	end
	local NEEDS_SUBCOMMAND = {}
	for _, w in ipairs({
		"git",
		"npm",
		"pnpm",
		"yarn",
		"cargo",
		"go",
		"make",
		"uv",
		"pip",
		"pip3",
		"gh",
		"brew",
		"ip",
		"direnv",
		"mise",
	}) do
		NEEDS_SUBCOMMAND[w] = true
	end
	local SECRET_VALUE_FLAGS = {}
	for _, f in ipairs({
		"password",
		"passwd",
		"passphrase",
		"secret",
		"client-secret",
		"client_secret",
		"api-secret",
		"api_secret",
		"token",
		"access-token",
		"access_token",
		"refresh-token",
		"refresh_token",
		"id-token",
		"id_token",
		"auth-token",
		"auth_token",
		"bearer",
		"bearer-token",
		"bearer_token",
		"oauth2-bearer",
		"api-key",
		"api_key",
		"apikey",
		"private-key",
		"private_key",
		"signing-key",
		"signing_key",
		"secret-key",
		"secret_key",
		"auth",
		"authorization",
		"credentials",
		"cookie",
		"http-password",
		"http-user",
		"proxy-user",
		"netrc-file",
		"aws-sigv4",
		"env-file",
		"password-file",
	}) do
		SECRET_VALUE_FLAGS[f] = true
	end
	local AUTH_ONLY_FLAGS = {}
	for _, f in ipairs({
		"netrc",
		"netrc-optional",
		"basic",
		"digest",
		"ntlm",
		"negotiate",
		"anyauth",
	}) do
		AUTH_ONLY_FLAGS[f] = true
	end
	local SECRET_FLAG_SUFFIXES = {
		"password",
		"passwd",
		"passphrase",
		"secret",
		"token",
		"apikey",
		"api-key",
		"api_key",
		"private-key",
		"private_key",
		"access-key",
		"access_key",
		"signing-key",
		"signing_key",
		"credentials",
		"cookie",
	}
	local SECRET_KV_FRAGMENTS = {
		"password",
		"passwd",
		"passphrase",
		"secret",
		"apikey",
		"api_key",
		"api-key",
		"private_key",
		"private-key",
		"access_key",
		"access-key",
		"signing_key",
		"signing-key",
		"authorization",
		"proxy-authorization",
		"proxy_authorization",
		"credential",
		"cookie",
		"bearer",
	}
	local TOKEN_COUNT_KEYS = {
		max_tokens = true,
		input_tokens = true,
		output_tokens = true,
		total_tokens = true,
		cached_tokens = true,
		reasoning_tokens = true,
	}
	local HTTP_OR_AUTH_TOOLS = {}
	for _, w in ipairs({
		"curl",
		"wget",
		"http",
		"https",
		"xh",
		"aria2c",
		"ftp",
		"lftp",
		"docker",
		"podman",
		"psql",
		"mysql",
		"mariadb",
		"mysqldump",
	}) do
		HTTP_OR_AUTH_TOOLS[w] = true
	end
	local SHORT_P_SECRET_TOOLS = {}
	for _, w in ipairs({
		"docker",
		"podman",
		"mysql",
		"mariadb",
		"mysqldump",
		"psql",
		"mongosh",
		"mongo",
		"sqlcmd",
		"7z",
		"unzip",
		"zip",
		"openssl",
	}) do
		SHORT_P_SECRET_TOOLS[w] = true
	end
	local function is_secret_flag_name(flag)
		if SECRET_VALUE_FLAGS[flag] then
			return true
		end
		if flag:match("token[_-]type$") then
			return false
		end
		for _, suf in ipairs(SECRET_FLAG_SUFFIXES) do
			local n = #suf
			if #flag > n + 1 and flag:sub(-n) == suf then
				local sep = flag:sub(-(n + 1), -(n + 1))
				if sep == "_" or sep == "-" then
					return true
				end
			end
		end
		return false
	end
	local function is_secret_kv_key(k)
		local norm = k:gsub("[_%.%-]", "")
		if k:match("token[_-]type$") or TOKEN_COUNT_KEYS[k] then
			return false
		end
		if k == "key" or k:match("[_%-]key$") or k == "token" or k:match("[_%-]token$") then
			return true
		end
		if k == "auth" or k:match("[_%-]auth$") or k:match("^x[_-].*auth") then
			return true
		end
		for _, frag in ipairs(SECRET_KV_FRAGMENTS) do
			local fnorm = frag:gsub("[_%.%-]", "")
			if norm:find(fnorm, 1, true) then
				return true
			end
		end
		return false
	end
	local function has_token_shape(arg, lower)
		if arg:find("[a-zA-Z][a-zA-Z0-9+.-]*://[^/%s@?#]+@") then
			return true
		end
		if arg:find("-----BEGIN ", 1, true) and arg:find("PRIVATE KEY", 1, true) then
			return true
		end
		if
			lower:match("^bearer%s+%S+")
			or lower:match("^basic%s+%S+")
			or lower:match("^digest%s+%S+")
			or lower:find("bearer%s+[a-z0-9%._~%+/=-][a-z0-9%._~%+/=-]+")
			or lower:find("basic%s+[a-z0-9%+/=]+")
		then
			return true
		end
		return arg:find("sk%-[A-Za-z0-9_%-][A-Za-z0-9_%-]+") ~= nil and #arg:match("sk%-[A-Za-z0-9_%-]+") >= 23
			or arg:find(
				"AKIA[0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z]"
			) ~= nil
			or arg:find(
				"ASIA[0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z][0-9A-Z]"
			) ~= nil
			or arg:find("eyJ[A-Za-z0-9_%-]+%.[A-Za-z0-9_%-]+%.[A-Za-z0-9_%-]+") ~= nil
			or arg:find("gh[pousr]_[A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9]+") ~= nil
			or arg:find("github_pat_[A-Za-z0-9_]+") ~= nil
			or arg:find("AIza[0-9A-Za-z_%-]+") ~= nil
			or arg:find("ya29%.[A-Za-z0-9%._%-]+") ~= nil
			or arg:find("xox[baprs]%-[A-Za-z0-9%-]+") ~= nil
			or arg:find("glpat%-[A-Za-z0-9_%-]+") ~= nil
			or arg:find("npm_[A-Za-z0-9]+") ~= nil
			or arg:find("hf_[A-Za-z0-9]+") ~= nil
	end
	local function has_secret_kv(s)
		local pos = 1
		while pos <= #s do
			local ks, ke, k = s:find("([a-z0-9_%-]+)['\"]?%s*[:=]%s*", pos)
			if not ks then
				break
			end
			local val = s:match("^['\"]?([^%s'\"`,&}]+)", ke + 1)
			if val and val ~= "" and is_secret_kv_key(k) then
				return true
			end
			pos = ke + 1
		end
		return false
	end
	local SHELL_BINS = {
		sh = true,
		bash = true,
		zsh = true,
		dash = true,
		ksh = true,
		fish = true,
		ash = true,
		pwsh = true,
		powershell = true,
		cmd = true,
	}
	local function unwrap_command(argv, shell)
		local i = 1
		local hops = 0
		while i <= #argv and hops < 8 do
			local a = argv[i]
			if type(a) ~= "string" then
				return i, "", true
			end
			if a:match("^[A-Za-z_][A-Za-z0-9_]*=") then
				i = i + 1
			else
				local k = exe_key(a, shell)
				if not k or not WRAPPER_BINS[k] then
					return i, k or "", (k == nil or k == "")
				end
				hops = hops + 1
				local custom_advance = CUSTOM_ADVANCE[k]
				if custom_advance then
					local next_i, uncertain = custom_advance(argv, i + 1)
					if uncertain then
						return i, "", true
					end
					if not next_i then
						return i, k, false
					end
					i = next_i
				elseif k == "sg" and is_ast_grep_invocation(argv, i + 1) then
					return i, k, false
				else
					local next_i, uncertain = advance_wrapper_args(argv, i + 1, k, true)
					i = next_i
					if uncertain then
						return i, "", true
					end
				end
			end
		end
		if i > #argv then
			return i, "", true
		end
		local a = argv[i]
		if type(a) ~= "string" then
			return i, "", true
		end
		local k = exe_key(a, shell) or ""
		if hops >= 8 or k == "" or WRAPPER_BINS[k] then
			return i, k, true
		end
		return i, k, false
	end
	--- Conservative screening for persistent "always allow" command rule eligibility.
	--- Combines the shared secret redactor floor with conservative screening of credential args,
	--- auth flags, wrapped invocations (failing closed on uncertain unwraps), and opaque shell
	--- constructs so callers refuse persistent rule generation rather than narrowing broadly.
	local function has_credential_arg(argv, shell)
		if type(argv) ~= "table" then
			return false
		end
		local cmd_idx, cmd_key, uncertain = unwrap_command(argv, shell)
		if uncertain then
			return true
		end
		for i, raw in ipairs(argv) do
			if type(raw) ~= "string" then
				return true
			end
			if
				raw:find("[\r\n%z]")
				or raw:find("`", 1, true)
				or raw:find("%$%(")
				or raw:find("<%(")
				or raw:find(">%(")
			then
				return true
			end
			if mare.text and mare.text.redact and mare.text.redact(raw) ~= raw then
				return true
			end
			if raw ~= "" then
				local lower = raw:lower()
				if has_token_shape(raw, lower) then
					return true
				end
				-- Generic inline `key=value` and `Header: value` secrets (including nested/query forms).
				if has_secret_kv(lower) then
					return true
				end
				if (lower == "bearer" or lower == "basic" or lower == "digest") and argv[i + 1] ~= nil then
					return true
				end
				if SHELL_BINS[cmd_key] and i > cmd_idx and (lower == "-c" or lower == "/c" or lower == "-command") then
					return true
				end
				local in_inner = i >= cmd_idx
				local flag, eq_val = lower:match("^%-%-([a-z0-9][a-z0-9_%-]*)=(.*)$")
				if flag then
					if is_secret_flag_name(flag) or AUTH_ONLY_FLAGS[flag] then
						return true
					end
					if
						in_inner
						and (flag == "user" or flag == "u")
						and eq_val ~= ""
						and (eq_val:find(":", 1, true) or HTTP_OR_AUTH_TOOLS[cmd_key])
					then
						return true
					end
				else
					local flag_only = lower:match("^%-%-([a-z0-9][a-z0-9_%-]*)$")
					if flag_only then
						if AUTH_ONLY_FLAGS[flag_only] or is_secret_flag_name(flag_only) then
							return true
						end
						local next_arg = type(argv[i + 1]) == "string" and argv[i + 1] or nil
						if
							in_inner
							and flag_only == "user"
							and next_arg
							and (next_arg:find(":", 1, true) or HTTP_OR_AUTH_TOOLS[cmd_key])
						then
							return true
						end
					elseif in_inner and (raw == "-u" or raw == "-U") then
						local next_arg = type(argv[i + 1]) == "string" and argv[i + 1] or nil
						if next_arg and (next_arg:find(":", 1, true) or HTTP_OR_AUTH_TOOLS[cmd_key]) then
							return true
						end
					elseif in_inner and raw:match("^%-[uU].+") then
						if raw:find(":", 1, true) or HTTP_OR_AUTH_TOOLS[cmd_key] then
							return true
						end
					elseif in_inner and (raw == "-b" or raw == "-c") and HTTP_OR_AUTH_TOOLS[cmd_key] then
						return true
					elseif in_inner and raw:match("^%-p") and SHORT_P_SECRET_TOOLS[cmd_key] then
						if #raw > 2 or argv[i + 1] ~= nil then
							return true
						end
					elseif in_inner and raw:match("^%-a") and cmd_key == "redis-cli" then
						if #raw > 2 or argv[i + 1] ~= nil then
							return true
						end
					end
				end
			end
		end
		return false
	end
	local function prefix_of(argv, shell)
		if not argv or #argv == 0 then
			return nil
		end
		if has_credential_arg(argv, shell) then
			return nil
		end
		local key = exe_key(argv[1], shell)
		if not key or NEVER_RULE[key] then
			return nil
		end
		argv = norm_argv(argv, false, shell)
		if not argv[1] then
			return nil
		end
		local out = { argv[1] }
		if argv[2] and not tostring(argv[2]):match("^%-") then
			local sub = tostring(argv[2])
			if
				(key == "ip" and IP_NETNS_OBJS[sub])
				or (key == "direnv" and sub == "exec")
				or (key == "mise" and (sub == "exec" or sub == "x"))
			then
				return nil
			end
			out[2] = argv[2]
		elseif NEEDS_SUBCOMMAND[key] then
			return nil -- `git -c x status`: no safe prefix
		end
		return out
	end
	-- flags that change what an allowed prefix does (run code, change config or directory):
	-- a saved rule refuses them by default
	local DEFAULT_DENY_ARGS =
		{ "-c", "-C", "-e", "--exec", "--eval", "--config", "--config-env", "--upload-pack", "--receive-pack" }

	return {
		validate_source = validate_source,
		invalid_deny = invalid_deny,
		path_verdict = path_verdict,
		path_globs = path_globs,
		path_suffix_after = path_suffix_after,
		sensitive_exempt = sensitive_exempt,
		resolve_command = resolve_command,
		command_text = command_text,
		tool_rule = tool_rule,
		shell_verdict = shell_verdict,
		segments_text = segments_text,
		has_credential_arg = has_credential_arg,
		prefix_of = prefix_of,
		DEFAULT_DENY_ARGS = DEFAULT_DENY_ARGS,
	}
end
