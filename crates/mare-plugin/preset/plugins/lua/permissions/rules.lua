-- permissions.rules: rule lookup (strictest wins), permission/parse tightening, the shell
-- verdict and the prefixes offered for "always allow"; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local copy, all_rules = D.copy, D.all_rules
	local norm_argv, argv_match, exe_key, cwd_ok = D.argv.norm_argv, D.argv.argv_match, D.argv.exe_key, D.argv.cwd_ok

	--- the first argv rule matching one segment's argv
	-- several rules can match one command: the strictest wins, whatever their order or
	-- specificity — forbidden > prompt > allow (Kimi permissionPolicyService, SPEC §5.9)
	local SEVERITY = { forbidden = 3, prompt = 2, allow = 1 }
	local function strictest(pred)
		local best
		for _, r in ipairs(all_rules()) do
			if pred(r) and (not best or (SEVERITY[r.decision] or 0) > (SEVERITY[best.decision] or 0)) then
				best = r
			end
		end
		return best
	end
	local tighten_parse
	local function rule_for(seg, nested_shell, cwd, shell)
		return strictest(function(r)
			if not r.argv or (nested_shell and r.decision == "allow") then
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
			return r.tool and r.tool == call.name and (r.tool_version == nil or r.tool_version == ver)
		end)
	end
	--- permission/parse: listeners see a copy of the authoritative parse; only tightening
	--- survives (analyzable → not, a segment → unanalyzable, deny reasons, notes)
	function tighten_parse(parsed, command, tool, shell)
		local wf = ctx.bus:waterfall("permission/parse", {
			parsed = copy(parsed),
			command = command,
			tool = tool,
			shell = shell,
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
	local WRAPPER_VAL_OPTS = {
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
			["-T"] = 1,
			["--user"] = 1,
			["--group"] = 1,
		},
		doas = { ["-u"] = 1, ["-C"] = 1 },
		env = { ["-u"] = 1, ["--unset"] = 1, ["-C"] = 1, ["--chdir"] = 1, ["-S"] = 1, ["--split-string"] = 1 },
		nice = { ["-n"] = 1, ["--adjustment"] = 1 },
		timeout = { ["-s"] = 1, ["--signal"] = 1, ["-k"] = 1, ["--kill-after"] = 1 },
		xargs = {
			["-I"] = 1,
			["-L"] = 1,
			["-n"] = 1,
			["-P"] = 1,
			["-s"] = 1,
			["-d"] = 1,
			["-E"] = 1,
			["-a"] = 1,
			["--delimiter"] = 1,
			["--max-args"] = 1,
		},
		exec = { ["-a"] = 1 },
		stdbuf = { ["-i"] = 1, ["-o"] = 1, ["-e"] = 1 },
	}
	local WRAPPER_BINS = {
		sudo = true,
		doas = true,
		env = true,
		command = true,
		exec = true,
		nohup = true,
		nice = true,
		timeout = true,
		xargs = true,
		time = true,
		stdbuf = true,
		chronic = true,
		busybox = true,
	}
	local function argv_shell(argv)
		local i = 1
		while i <= #argv do
			local b = bin_name(argv[i])
			local exe = b and b:lower():gsub("%.exe$", "") or ""
			if PS_BINS[exe] then
				return "powershell"
			elseif BASH_BINS[exe] then
				return "bash"
			elseif not WRAPPER_BINS[exe] then
				break
			end
			i = i + 1
			local takes = WRAPPER_VAL_OPTS[exe]
			while i <= #argv do
				local tok = argv[i]
				if tok == "--" then
					i = i + 1
					break
				elseif takes and takes[tok] then
					i = i + 2
				elseif tok:sub(1, 1) == "-" or (exe == "env" and tok:find("^[%w_]+=")) then
					i = i + 1
				elseif exe == "timeout" and tok:match("^%d") then
					i = i + 1
					break
				else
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
			return { kind = "shell", shell = shell, text = text }
		end
		if type(spec.argv) == "table" then
			local argv, err = require("mare_lib").expand_argv_template(spec.argv, spec.defaults, args)
			if not argv then
				return { kind = "unanalyzable", reason = err }
			end
			return {
				kind = "argv",
				shell = argv_shell(argv),
				argv = argv,
				text = table.concat(argv, " "),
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
					}
					break
				end
			end
		end
		-- the built-in parse is the only authority (SPEC §5.9; Codex fixes its parser, a complex
		-- parse switches auto-approval off). `permission/parse` listeners get a copy and may
		-- only tighten: mark the command or single segments not analyzable, add deny reasons,
		-- add notes for the dialog. A different parse (other argv, ops, more segments) or
		-- turning "not analyzable" into segments is ignored.
		parsed = tighten_parse(parsed, command or "", call.name, shell)
		local v = { parsed = parsed, segs = {}, unmatched = 0 }
		if parsed.deny_reasons and #parsed.deny_reasons > 0 then
			v.decision = "forbidden"
			v.rule = { decision = "forbidden", justification = table.concat(parsed.deny_reasons, "; ") }
			return v
		end
		if not parsed.analyzable then
			-- already-parsed outer segments (e.g. a definite command paired with a wrapped
			-- shell) still enforce an exact `forbidden` rule as `deny` instead of downgrading
			-- it to a word-scan `ask`
			for _, seg in ipairs(parsed.segments or {}) do
				local r = rule_for(seg, parsed.script ~= nil, call.cwd, shell)
				if r and r.decision == "forbidden" then
					v.decision, v.rule = "forbidden", r
					return v
				end
			end
			-- allow rules never apply; a forbidden/prompt rule whose command word appears
			-- anywhere in the text still asks (unanalyzable syntax must not dodge it)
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
					seen[exe_key(word, shell)] = true
				end
			end
			for _, r in ipairs(all_rules()) do
				-- the same directory scope as argv_match: a rule for /repos/prod never asks in /repos/dev
				if
					r.argv
					and r.argv[1]
					and seen[exe_key(r.argv[1], shell)]
					and r.decision ~= "allow"
					and cwd_ok(r.cwd, call.cwd)
				then
					-- the verdict is "ask", whatever the rule says: the vote keeps only a rule
					-- whose decision is the verdict's, so carry a prompt copy (PERM-ESCAPE)
					local asked = copy(r)
					asked.decision = "prompt"
					v.decision, v.rule = "prompt", asked
					break
				end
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
	--- subcommand (Codex core/src/exec_policy.rs:53-100, :949 banned prefixes)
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
	}) do
		NEVER_RULE[w] = true
	end
	local NEEDS_SUBCOMMAND = {}
	for _, w in ipairs({ "git", "npm", "pnpm", "yarn", "cargo", "go", "make", "uv", "pip", "pip3", "gh", "brew" }) do
		NEEDS_SUBCOMMAND[w] = true
	end
	local function prefix_of(argv, shell)
		if not argv or #argv == 0 then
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
			out[2] = argv[2]
		elseif NEEDS_SUBCOMMAND[key] then
			return nil -- `git -c x status`: no safe prefix
		end
		return out
	end
	-- flags that change what an allowed prefix does (run code, change config or directory):
	-- a saved rule refuses them by default (`deny_args`, SPEC §5.9)
	local DEFAULT_DENY_ARGS =
		{ "-c", "-C", "-e", "--exec", "--eval", "--config", "--config-env", "--upload-pack", "--receive-pack" }

	return {
		resolve_command = resolve_command,
		command_text = command_text,
		tool_rule = tool_rule,
		shell_verdict = shell_verdict,
		segments_text = segments_text,
		prefix_of = prefix_of,
		DEFAULT_DENY_ARGS = DEFAULT_DENY_ARGS,
	}
end
